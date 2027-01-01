//! Read-only desktop hwmon trace observer (`sc observe`).
//!
//! Records multi-sensor temperatures, PWM/RPM fan state, optional GPU/RAPL power,
//! and host CPU utilization as versioned JSONL without touching fan control modes.

use anyhow::{Context, Result};
use clap::Args;
use sc_core::trace::{
    write_record, TraceFanMeta, TraceFanSample, TraceHeader, TraceRecord, TraceSample,
    TraceSensorMeta, TRACE_SCHEMA_VERSION,
};
use sc_detect::{ChipClass, DetectionResult};
use sc_hwmon::{sensor::Sensor, GpuRuntime};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Args)]
pub struct ObserveArgs {
    /// Observation duration in seconds (Ctrl-C stops cleanly with partial trace)
    #[arg(
        long,
        default_value_t = 300,
        value_parser = clap::value_parser!(u64).range(10..=86400)
    )]
    pub duration_seconds: u64,

    /// Sampling interval in milliseconds
    #[arg(
        long,
        default_value_t = 1000,
        value_parser = clap::value_parser!(u64).range(250..=10000)
    )]
    pub interval_ms: u64,

    /// Exclude motherboard embedded-controller sensors (included by default)
    #[arg(long)]
    pub no_ec: bool,

    /// Write JSONL trace to this path (defaults to stdout)
    #[arg(short, long)]
    pub out: Option<PathBuf>,
}

struct ReadOnlyFan {
    name: String,
    pwm_path: PathBuf,
    rpm_path: PathBuf,
    enable_path: PathBuf,
    runtime: Option<GpuRuntime>,
}

struct TachOnlyFan {
    name: String,
    rpm_path: PathBuf,
    runtime: Option<GpuRuntime>,
}

struct GpuPowerSource {
    label: String,
    hwmon_dir: PathBuf,
    runtime: GpuRuntime,
}

struct RaplMeter {
    energy_path: PathBuf,
    max_uj: u64,
    prev: Option<(Instant, u64)>,
}

impl RaplMeter {
    fn open_cpu_package() -> Option<Self> {
        Self::open_cpu_package_in(Path::new("/sys/class/powercap"))
    }

    fn open_cpu_package_in(root: &Path) -> Option<Self> {
        let mut zones: Vec<PathBuf> = fs::read_dir(root)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        zones.sort();
        for zone in zones {
            let Ok(name) = fs::read_to_string(zone.join("name")) else {
                continue;
            };
            if !name.trim().starts_with("package") {
                continue;
            }
            let energy_path = zone.join("energy_uj");
            let Some(initial) = read_u64(&energy_path) else {
                continue;
            };
            let max_uj = read_u64(&zone.join("max_energy_range_uj")).unwrap_or(u64::MAX);
            return Some(Self {
                energy_path,
                max_uj,
                prev: Some((Instant::now(), initial)),
            });
        }
        None
    }

    fn sample_watts(&mut self) -> Option<f64> {
        let now_uj = read_u64(&self.energy_path)?;
        let now_t = Instant::now();
        let watts = self.prev.and_then(|(prev_t, prev_uj)| {
            let dt = now_t.duration_since(prev_t).as_secs_f64();
            (dt > 0.0).then(|| rapl_energy_delta_uj(prev_uj, now_uj, self.max_uj) as f64 / 1e6 / dt)
        });
        self.prev = Some((now_t, now_uj));
        watts
    }
}

/// Compute wrapped RAPL energy counter delta in microjoules.
pub(crate) fn rapl_energy_delta_uj(start: u64, end: u64, max_uj: u64) -> u64 {
    if end >= start {
        end - start
    } else if max_uj >= start {
        max_uj - start + end
    } else {
        0
    }
}

pub fn run(args: ObserveArgs) -> Result<()> {
    let include_ec = !args.no_ec;
    let detected = sc_detect::detect_hardware(include_ec)?;
    let instance_map = build_instance_map(&detected);

    let mut sensors = Vec::new();
    let mut sensor_meta = Vec::new();
    for ds in &detected.sensors {
        if let Ok(sensor) = Sensor::from_path(&ds.auto_name, &ds.hwmon_path, ds.index) {
            sensor_meta.push(TraceSensorMeta {
                name: ds.auto_name.clone(),
                hwmon: ds.hwmon_chip.clone(),
                index: ds.index,
                hwmon_instance: hwmon_instance_for(&instance_map, &ds.hwmon_chip, &ds.hwmon_path),
                label: ds.label.clone(),
            });
            sensors.push(sensor);
        }
    }

    let mut fans = Vec::new();
    let mut fan_meta = Vec::new();
    for df in &detected.fans {
        fan_meta.push(TraceFanMeta {
            name: df.auto_name.clone(),
            hwmon: df.hwmon_chip.clone(),
            pwm_index: df.pwm_index,
            hwmon_instance: hwmon_instance_for(&instance_map, &df.hwmon_chip, &df.hwmon_path),
        });
        fans.push(ReadOnlyFan {
            name: df.auto_name.clone(),
            pwm_path: df.hwmon_path.join(format!("pwm{}", df.pwm_index)),
            rpm_path: df.hwmon_path.join(format!("fan{}_input", df.pwm_index)),
            enable_path: df.hwmon_path.join(format!("pwm{}_enable", df.pwm_index)),
            runtime: sc_hwmon::is_gpu_chip(&df.hwmon_chip)
                .then(|| GpuRuntime::new(&df.hwmon_chip, &df.hwmon_path)),
        });
    }

    // Discover tachometer-only fans (e.g. asusec CPU_Opt) not exposed with pwmN.
    let known_rpm_paths: std::collections::HashSet<PathBuf> =
        fans.iter().map(|f| f.rpm_path.clone()).collect();
    let tach_only_fans = discover_tach_only_fans(&known_rpm_paths, include_ec);

    // Discover GPU power meters, labeling dual-GPU hosts unambiguously.
    let gpu_power_sources = discover_gpu_power_sources(&detected, &instance_map);
    let mut rapl = RaplMeter::open_cpu_package();

    let started_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let header = TraceHeader {
        schema_version: TRACE_SCHEMA_VERSION,
        host: read_hostname(),
        started_at_unix_s: started_unix,
        interval_ms: args.interval_ms,
        include_ec,
        sensors: sensor_meta,
        fans: fan_meta,
    };

    let mut writer: Box<dyn Write> = match &args.out {
        Some(path) => {
            let file = File::create(path)
                .with_context(|| format!("failed to create trace output {}", path.display()))?;
            Box::new(BufWriter::new(file))
        }
        None => Box::new(BufWriter::new(std::io::stdout().lock())),
    };

    write_record(&mut writer, &TraceRecord::Header(header))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))?;

    let interval = Duration::from_millis(args.interval_ms);
    let deadline = Duration::from_secs(args.duration_seconds);
    let start = Instant::now();
    let mut prev_cpu_stat = read_proc_stat();
    let mut sample_count = 0usize;

    if args.out.is_some() {
        eprintln!(
            "Observing {} sensor(s), {} PWM fan(s), {} tach-only fan(s) for {}s (interval {}ms, read-only)...",
            sensors.len(),
            fans.len(),
            tach_only_fans.len(),
            args.duration_seconds,
            args.interval_ms
        );
    }

    while !shutdown.load(Ordering::Relaxed) {
        let tick_start = Instant::now();
        let elapsed_s = start.elapsed().as_secs_f64();
        let unix_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();

        let mut temps_c = BTreeMap::new();
        let mut parked_sensors = Vec::new();
        for sensor in &sensors {
            match sensor.read_temp_c() {
                Ok(t) if (-20.0..=150.0).contains(&t) => {
                    temps_c.insert(sensor.name.clone(), t);
                }
                Err(_) if sensor.is_parked() => parked_sensors.push(sensor.name.clone()),
                _ => {}
            }
        }

        let mut fan_samples = BTreeMap::new();
        for fan in &fans {
            if let Some(sample) = sample_pwm_fan(fan) {
                fan_samples.insert(fan.name.clone(), sample);
            }
        }
        for fan in &tach_only_fans {
            if fan.runtime.as_ref().is_some_and(GpuRuntime::blocked) {
                continue;
            }
            let rpm = read_u32(&fan.rpm_path);
            fan_samples.insert(
                fan.name.clone(),
                TraceFanSample {
                    pwm: None,
                    rpm,
                    enable: None,
                },
            );
        }

        let mut power_w = BTreeMap::new();
        if let Some(watts) = rapl.as_mut().and_then(RaplMeter::sample_watts) {
            power_w.insert("cpu".to_owned(), watts);
        }
        for gpu in &gpu_power_sources {
            if let Some(watts) = read_hwmon_power_w(gpu) {
                power_w.insert(gpu.label.clone(), watts);
            }
        }

        let cur_cpu_stat = read_proc_stat();
        let cpu_util_pct = match (prev_cpu_stat, cur_cpu_stat) {
            (Some(prev), Some(cur)) => cpu_busy_pct(prev, cur),
            _ => None,
        };
        prev_cpu_stat = cur_cpu_stat;

        let sample = TraceSample {
            elapsed_s,
            unix_s,
            temps_c,
            parked_sensors,
            fans: fan_samples,
            power_w,
            load_avg_1m: read_load_avg_1m(),
            cpu_util_pct,
        };
        write_record(&mut writer, &TraceRecord::Sample(sample))?;
        sample_count += 1;

        if start.elapsed() >= deadline {
            break;
        }
        let step_elapsed = tick_start.elapsed();
        if step_elapsed < interval {
            let remaining = (interval - step_elapsed).min(deadline.saturating_sub(start.elapsed()));
            sleep_interruptibly(&shutdown, remaining);
        }
    }

    writer.flush().context("flush final trace")?;
    if let Some(path) = &args.out {
        eprintln!(
            "Recorded {} samples ({:.1}s) to {}",
            sample_count,
            start.elapsed().as_secs_f64(),
            path.display()
        );
    }
    Ok(())
}

fn sleep_interruptibly(shutdown: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !shutdown.load(Ordering::Relaxed) && Instant::now() < deadline {
        std::thread::sleep(
            Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn sample_pwm_fan(fan: &ReadOnlyFan) -> Option<TraceFanSample> {
    if fan.runtime.as_ref().is_some_and(GpuRuntime::blocked) {
        return None;
    }
    let pwm = read_u8(&fan.pwm_path);
    let rpm = read_u32(&fan.rpm_path);
    let enable = read_u8(&fan.enable_path);
    Some(TraceFanSample { pwm, rpm, enable })
}

fn discover_tach_only_fans(
    known_rpm_paths: &std::collections::HashSet<PathBuf>,
    include_ec: bool,
) -> Vec<TachOnlyFan> {
    discover_tach_only_fans_in(Path::new("/sys/class/hwmon"), known_rpm_paths, include_ec)
}

fn discover_tach_only_fans_in(
    hwmon_root: &Path,
    known_rpm_paths: &std::collections::HashSet<PathBuf>,
    include_ec: bool,
) -> Vec<TachOnlyFan> {
    let Ok(entries) = fs::read_dir(hwmon_root) else {
        return Vec::new();
    };
    let mut chips: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    chips.sort();

    let mut out = Vec::new();
    let mut seen_names = std::collections::HashSet::new();
    for chip_dir in chips {
        let Ok(chip_raw) = fs::read_to_string(chip_dir.join("name")) else {
            continue;
        };
        let chip = chip_raw.trim().to_owned();
        if !include_ec && sc_detect::classify_chip(&chip) == ChipClass::MotherboardEc {
            continue;
        }
        let Ok(files) = fs::read_dir(&chip_dir) else {
            continue;
        };
        let mut fan_inputs: Vec<(u32, PathBuf)> = files
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let fname = e.file_name();
                let s = fname.to_str()?;
                let idx: u32 = s
                    .strip_prefix("fan")?
                    .strip_suffix("_input")?
                    .parse()
                    .ok()?;
                Some((idx, e.path()))
            })
            .collect();
        fan_inputs.sort_by_key(|(idx, _)| *idx);

        let runtime = sc_hwmon::is_gpu_chip(&chip).then(|| GpuRuntime::new(&chip, &chip_dir));
        for (index, path) in fan_inputs {
            if known_rpm_paths.contains(&path) {
                continue;
            }
            let label = fs::read_to_string(chip_dir.join(format!("fan{index}_label")))
                .ok()
                .map(|l| l.trim().to_owned());
            let suffix = label
                .as_deref()
                .map(|l| {
                    l.to_ascii_lowercase()
                        .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("fan{index}"));
            let mut name = format!("{chip}_{suffix}");
            if !seen_names.insert(name.clone()) {
                name = format!("{name}_{index}");
                seen_names.insert(name.clone());
            }
            out.push(TachOnlyFan {
                name,
                rpm_path: path,
                runtime: runtime.clone(),
            });
        }
    }
    out
}

fn discover_gpu_power_sources(
    detected: &DetectionResult,
    instance_map: &HashMap<String, Vec<PathBuf>>,
) -> Vec<GpuPowerSource> {
    let mut gpu_chips: Vec<_> = detected
        .chips
        .iter()
        .filter(|c| c.class == ChipClass::GpuTemp)
        .collect();
    gpu_chips.sort_by(|a, b| a.path.cmp(&b.path));
    let multi = gpu_chips.len() > 1;
    let mut out = Vec::new();
    for chip in gpu_chips {
        let inst = hwmon_instance_for(instance_map, &chip.name, &chip.path);
        let label = if multi {
            let is_discrete = chip.path.join("temp2_input").exists()
                || read_u64(&chip.path.join("device/mem_info_vram_total"))
                    .is_some_and(|v| v > 2 * 1024 * 1024 * 1024);
            let tag = if is_discrete { "dgpu" } else { "igpu" };
            format!("{}_{}_{}", tag, chip.name, inst.unwrap_or(0))
        } else {
            "gpu".to_owned()
        };
        out.push(GpuPowerSource {
            label,
            hwmon_dir: chip.path.clone(),
            runtime: GpuRuntime::new(&chip.name, &chip.path),
        });
    }
    out
}

fn read_hwmon_power_w(gpu: &GpuPowerSource) -> Option<f64> {
    if gpu.runtime.blocked() {
        return None;
    }
    ["power1_average", "power1_input"]
        .iter()
        .map(|f| gpu.hwmon_dir.join(f))
        .find_map(|p| read_u64(&p))
        .map(|uw| uw as f64 / 1e6)
}

fn build_instance_map(result: &DetectionResult) -> HashMap<String, Vec<PathBuf>> {
    let mut map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for chip in &result.chips {
        let paths = map.entry(chip.name.clone()).or_default();
        if !paths.contains(&chip.path) {
            paths.push(chip.path.clone());
        }
    }
    for paths in map.values_mut() {
        paths.sort();
    }
    map
}

fn hwmon_instance_for(
    map: &HashMap<String, Vec<PathBuf>>,
    chip_name: &str,
    hwmon_path: &Path,
) -> Option<u32> {
    let paths = map.get(chip_name)?;
    if paths.len() <= 1 {
        return None;
    }
    paths.iter().position(|p| p == hwmon_path).map(|i| i as u32)
}

fn read_hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn read_load_avg_1m() -> Option<f64> {
    fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn read_proc_stat() -> Option<(u64, u64)> {
    let content = fs::read_to_string("/proc/stat").ok()?;
    let line = content.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = parts.filter_map(|p| p.parse().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    Some((total.saturating_sub(idle), total))
}

fn cpu_busy_pct(prev: (u64, u64), cur: (u64, u64)) -> Option<f64> {
    let dt = cur.1.saturating_sub(prev.1);
    let db = cur.0.saturating_sub(prev.0);
    (dt > 0).then(|| (100.0 * db as f64 / dt as f64).clamp(0.0, 100.0))
}

fn read_u8(path: &Path) -> Option<u8> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapl_delta_handles_wraparound() {
        assert_eq!(rapl_energy_delta_uj(100, 350, 1000), 250);
        assert_eq!(rapl_energy_delta_uj(900, 50, 1000), 150);
        assert_eq!(rapl_energy_delta_uj(1200, 50, 1000), 0);
    }

    #[test]
    fn cpu_busy_percentage_computes_delta() {
        assert!((cpu_busy_pct((100, 1000), (150, 1200)).unwrap() - 25.0).abs() < 1e-6);
        assert_eq!(cpu_busy_pct((100, 1000), (100, 1000)), None);
    }

    #[test]
    fn rapl_discovery_skips_unreadable_entries_and_finds_package() {
        let dir = tempfile::tempdir().unwrap();
        // Sorts before the valid package zone and lacks a `name` file.
        fs::create_dir(dir.path().join("00-empty")).unwrap();
        // Valid package name, but missing energy_uj (simulates unreadable counter).
        let broken_pkg = dir.path().join("01-broken-pkg");
        fs::create_dir(&broken_pkg).unwrap();
        fs::write(broken_pkg.join("name"), "package-0\n").unwrap();
        // Valid readable package zone later in sorted order.
        let valid_pkg = dir.path().join("02-valid-pkg");
        fs::create_dir(&valid_pkg).unwrap();
        fs::write(valid_pkg.join("name"), "package-0\n").unwrap();
        fs::write(valid_pkg.join("energy_uj"), "123456\n").unwrap();
        fs::write(valid_pkg.join("max_energy_range_uj"), "999999\n").unwrap();

        let meter = RaplMeter::open_cpu_package_in(dir.path())
            .expect("should skip unreadable entries and open later package zone");
        assert_eq!(meter.energy_path, valid_pkg.join("energy_uj"));
        assert_eq!(meter.max_uj, 999_999);
    }

    #[test]
    fn tach_only_discovery_retains_initially_stopped_fans() {
        let dir = tempfile::tempdir().unwrap();
        let hw0 = dir.path().join("hwmon0");
        fs::create_dir(&hw0).unwrap();
        fs::write(hw0.join("name"), "asusec\n").unwrap();
        fs::write(hw0.join("fan1_label"), "CPU_Opt\n").unwrap();
        fs::write(hw0.join("fan1_input"), "0\n").unwrap();
        fs::write(hw0.join("fan2_label"), "W_PUMP\n").unwrap();
        fs::write(hw0.join("fan2_input"), "1800\n").unwrap();

        let known = std::collections::HashSet::new();
        let found_ec = discover_tach_only_fans_in(dir.path(), &known, true);
        assert_eq!(found_ec.len(), 2);
        assert!(found_ec.iter().any(|f| f.name == "asusec_cpu_opt"));
        assert!(found_ec.iter().any(|f| f.name == "asusec_w_pump"));

        // `--no-ec` must skip EC chips before touching their tach inputs.
        let found_no_ec = discover_tach_only_fans_in(dir.path(), &known, false);
        assert!(found_no_ec.is_empty());
    }

    #[test]
    fn intel_power_requires_active_runtime_pm() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let hw = dir.path();
        fs::create_dir_all(hw.join("device/power"))?;
        fs::write(hw.join("power1_average"), "5300000")?;
        let gpu = GpuPowerSource {
            label: "gpu".into(),
            hwmon_dir: hw.into(),
            runtime: GpuRuntime::new("i915", hw),
        };
        assert_eq!(read_hwmon_power_w(&gpu), None);
        let status = hw.join("device/power/runtime_status");
        fs::write(&status, "active")?;
        assert_eq!(read_hwmon_power_w(&gpu), Some(5.3));
        fs::write(&status, "resuming")?;
        assert_eq!(read_hwmon_power_w(&gpu), None);
        Ok(())
    }

    #[test]
    fn sample_pwm_fan_skips_suspended_gpu_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let hw = dir.path().join("hwmon0");
        let power_dir = hw.join("device/power");
        fs::create_dir_all(&power_dir).unwrap();
        fs::write(hw.join("pwm1"), "120\n").unwrap();
        fs::write(hw.join("fan1_input"), "1400\n").unwrap();
        fs::write(hw.join("pwm1_enable"), "2\n").unwrap();
        let runtime_status = power_dir.join("runtime_status");
        fs::write(&runtime_status, "suspended\n").unwrap();

        let fan = ReadOnlyFan {
            name: "gpu_fan".into(),
            pwm_path: hw.join("pwm1"),
            rpm_path: hw.join("fan1_input"),
            enable_path: hw.join("pwm1_enable"),
            runtime: Some(GpuRuntime::new("amdgpu", &hw)),
        };
        assert!(sample_pwm_fan(&fan).is_none());

        fs::write(&runtime_status, "active\n").unwrap();
        let active = sample_pwm_fan(&fan).expect("active GPU fan should be sampled");
        assert_eq!(active.pwm, Some(120));
        assert_eq!(active.rpm, Some(1400));
        assert_eq!(active.enable, Some(2));
    }
}
