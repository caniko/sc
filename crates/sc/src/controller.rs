use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::thermal::tuning::ThermalSystem;
use sc_core::config::Config;
use sc_core::control::{ControlEngine, SensorReading, TickInput};
use sc_core::ipc;
use sc_hwmon::{
    fan::{Fan, FanControlGuard},
    sensor::Sensor,
};

pub fn run_daemon(config_path: &Path) -> Result<()> {
    init_tracing();

    tracing::info!(config = %config_path.display(), "starting SmartCool daemon");

    let config = sc_core::config::load(config_path)?;

    let mut sensors: Vec<Sensor> = Vec::new();
    for sc in &config.sensors {
        let sensor = Sensor::from_config(&sc.name, &sc.hwmon, sc.index, sc.hwmon_instance)
            .with_context(|| format!("failed to initialize sensor '{}'", sc.name))?;
        tracing::info!(
            sensor = %sc.name,
            hwmon = %sc.hwmon,
            index = sc.index,
            "initialized sensor"
        );
        sensors.push(sensor);
    }

    // NVML fans: validated against the hardware before any are touched. The
    // controllers restore driver control on drop, so declare them after `nvml`.
    let nvml = (!config.nvidia.is_empty())
        .then(|| nvml_wrapper::Nvml::init().context("failed to initialize NVML"))
        .transpose()?;
    let mut gpus = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(nvml) = &nvml {
        for gpu in &config.nvidia {
            let ctl = sc_hwmon::nvidia::GpuController::new(nvml, gpu.clone())?;
            let id = ctl.bus_id()?;
            anyhow::ensure!(
                !seen.contains(&id),
                "nvidia device '{}' resolves to {id}, already configured",
                gpu.device
            );
            seen.push(id);
            gpus.push(ctl);
        }
    }

    // Resolve every fan before taking control of any of them.
    let mut fans = Vec::new();
    for fc in &config.fans {
        let fan = Fan::from_config(&fc.name, &fc.hwmon, fc.pwm_index, fc.hwmon_instance)
            .with_context(|| format!("failed to initialize fan '{}'", fc.name))?;
        fans.push(fan);
    }

    // The guard restores every acquired channel on all ordinary error, panic,
    // signal, and shutdown paths.
    let mut fan_control = FanControlGuard::new(&mut fans);
    for (fan, fc) in fan_control.fans_mut().iter_mut().zip(config.fans.iter()) {
        fan.set_manual()
            .with_context(|| format!("failed to set fan '{}' to manual mode", fc.name))?;
        tracing::info!(
            fan = %fc.name,
            hwmon = %fc.hwmon,
            pwm_index = fc.pwm_index,
            "initialized fan (manual mode)"
        );
    }

    let sensor_baselines = sensor_baselines_from_config(&config);
    let mut thermal_system =
        ThermalSystem::new(config.poll_interval_ms as f64 / 1000.0, &sensor_baselines);
    let mut engine = ControlEngine::new(config.clone());
    tracing::info!("initialized control engine and thermal integral tracking");

    // Set up shared state for IPC
    let shared_state = Arc::new(Mutex::new(crate::ipc_server::DaemonState {
        status: ipc::StatusResponse {
            sensors: Vec::new(),
            fans: Vec::new(),
        },
        tuning: ipc::TuningResponse {
            coupling_matrix: Vec::new(),
            step_responses: Vec::new(),
            load_profiles: Vec::new(),
            cross_correlations: Vec::new(),
            thermal_integrals: Vec::new(),
            fan_curves: Vec::new(),
            idle_baselines: Vec::new(),
            power_couplings: Vec::new(),
            speed_sweeps: Vec::new(),
        },
    }));

    // Start IPC server
    crate::ipc_server::start(Arc::clone(&shared_state))?;

    // Set up signal handling
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))?;

    let poll_interval = Duration::from_millis(config.poll_interval_ms);
    let nominal_dt = config.poll_interval_ms as f64 / 1000.0;
    let mut last_tick: Option<Instant> = None;
    let mut ready = false;

    // Main control loop
    while !shutdown.load(Ordering::Relaxed) {
        let tick_start = Instant::now();
        let dt_secs = last_tick.map_or(nominal_dt, |prev| {
            tick_start.duration_since(prev).as_secs_f64()
        });
        last_tick = Some(tick_start);

        for gpu in &mut gpus {
            gpu.tick();
        }
        control_tick(
            &sensors,
            fan_control.fans_mut(),
            &mut engine,
            dt_secs,
            &mut thermal_system,
            &shared_state,
        )
        .context("control tick failed")?;

        if ready {
            sd_notify::notify(&[sd_notify::NotifyState::Watchdog])
                .context("notify systemd watchdog")?;
        } else {
            sd_notify::notify(&[sd_notify::NotifyState::Ready])
                .context("notify systemd readiness")?;
            ready = true;
            tracing::info!(
                poll_ms = config.poll_interval_ms,
                sensors = sensors.len(),
                fans = fan_control.fans_mut().len(),
                "daemon ready"
            );
        }

        let elapsed = tick_start.elapsed();
        if elapsed < poll_interval {
            sleep_interruptibly(&shutdown, poll_interval - elapsed);
        }
    }

    tracing::info!("shutting down, restoring fan control modes");
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
    fan_control
        .restore()
        .context("failed to restore fan control modes")?;
    drop(fan_control);
    drop(gpus);

    let _ = std::fs::remove_file(ipc::SOCKET_PATH);

    tracing::info!("shutdown complete");
    Ok(())
}

/// Derive each sensor's thermal-integral baseline from the lowest first-point
/// temperature of curves referencing that sensor (checking per-sensor
/// `sensor_curves` before `fan.curve`), defaulting to `40.0` °C.
fn sensor_baselines_from_config(config: &Config) -> Vec<(String, f64)> {
    config
        .sensors
        .iter()
        .map(|sensor| {
            let baseline = config
                .fans
                .iter()
                .filter(|fan| fan.sensors.iter().any(|s| s == &sensor.name))
                .filter_map(|fan| {
                    fan.sensor_curves
                        .iter()
                        .find(|sc| sc.sensor == sensor.name)
                        .map(|sc| &sc.curve)
                        .unwrap_or(&fan.curve)
                        .first()
                        .map(|pt| f64::from(pt.temp))
                })
                .reduce(f64::min)
                .unwrap_or(40.0);
            (sensor.name.clone(), baseline)
        })
        .collect()
}

fn sleep_interruptibly(shutdown: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !shutdown.load(Ordering::Relaxed) && Instant::now() < deadline {
        std::thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn control_tick(
    sensors: &[Sensor],
    fans: &mut [Fan],
    engine: &mut ControlEngine,
    dt_secs: f64,
    thermal_system: &mut ThermalSystem,
    shared_state: &Arc<Mutex<crate::ipc_server::DaemonState>>,
) -> Result<()> {
    anyhow::ensure!(
        fans.len() == engine.config().fans.len(),
        "fan controller state is inconsistent"
    );
    let mut readings: HashMap<String, SensorReading> = HashMap::with_capacity(sensors.len());

    for sensor in sensors {
        if sensor.is_parked() {
            readings.insert(
                sensor.name.clone(),
                SensorReading {
                    temp_c: None,
                    parked: true,
                },
            );
            continue;
        }
        match sensor.read_temp_c() {
            Ok(temp) if temp > 0.0 && temp <= 150.0 => {
                readings.insert(
                    sensor.name.clone(),
                    SensorReading {
                        temp_c: Some(temp),
                        parked: false,
                    },
                );
            }
            Ok(temp) => {
                tracing::warn!(sensor = %sensor.name, temp, "sensor reading is outside 0<temp<=150C");
                readings.insert(
                    sensor.name.clone(),
                    SensorReading {
                        temp_c: None,
                        parked: false,
                    },
                );
            }
            Err(e) => {
                tracing::warn!(sensor = %sensor.name, error = %e, "failed to read sensor");
                readings.insert(
                    sensor.name.clone(),
                    SensorReading {
                        temp_c: None,
                        parked: false,
                    },
                );
            }
        }
    }

    let output = engine.step(&TickInput {
        dt_secs,
        readings: &readings,
    });

    let mut status_fans = Vec::with_capacity(fans.len());
    for (fan, fan_out) in fans.iter_mut().zip(output.fans.iter()) {
        if fan_out.fail_safe {
            tracing::error!(
                fan = %fan.name,
                "linked sensor unavailable; commanding fail-safe PWM"
            );
        }

        fan.write_pwm(fan_out.target_pwm)
            .with_context(|| format!("failed to write PWM for fan '{}'", fan.name))?;
        let actual_pwm = fan
            .read_pwm()
            .with_context(|| format!("failed to verify PWM for fan '{}'", fan.name))?;
        anyhow::ensure!(
            actual_pwm == fan_out.target_pwm,
            "fan '{}': requested PWM {}, read back {}",
            fan.name,
            fan_out.target_pwm,
            actual_pwm
        );

        let rpm = fan.read_rpm().unwrap_or(0);

        status_fans.push(ipc::FanStatus {
            name: fan.name.clone(),
            pwm: actual_pwm,
            rpm,
            base_pwm: fan_out.base_pwm,
            boost_applied: fan_out.boost_applied,
        });
    }

    let effective_temps: HashMap<String, f64> = output
        .sensors
        .iter()
        .filter_map(|s| s.effective_temp_c.map(|t| (s.name.clone(), t)))
        .collect();
    thermal_system.update(&effective_temps);

    let status_sensors: Vec<ipc::SensorStatus> = output
        .sensors
        .iter()
        .map(|s| ipc::SensorStatus {
            name: s.name.clone(),
            temp_c: s.raw_temp_c.unwrap_or(0.0),
            dt_per_sec: s.dt_per_sec,
            effective_temp_c: s.effective_temp_c,
            emergency: s.emergency,
        })
        .collect();

    let tuning_response = ipc::TuningResponse {
        coupling_matrix: Vec::new(),
        step_responses: Vec::new(),
        cross_correlations: Vec::new(),
        thermal_integrals: thermal_system
            .thermal_integrals()
            .into_iter()
            .map(|i| ipc::IntegralEntry {
                sensor: i.sensor,
                integral: i.integral,
                baseline: i.baseline,
            })
            .collect(),
        load_profiles: Vec::new(),
        fan_curves: Vec::new(),
        idle_baselines: Vec::new(),
        power_couplings: Vec::new(),
        speed_sweeps: Vec::new(),
    };

    if let Ok(mut state) = shared_state.lock() {
        state.status = ipc::StatusResponse {
            sensors: status_sensors,
            fans: status_fans,
        };
        state.tuning = tuning_response;
    }

    Ok(())
}

fn init_tracing() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let registry = tracing_subscriber::registry().with(filter);

    if let Ok(journald) = tracing_journald::layer() {
        registry.with(journald).init();
    } else {
        registry
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::config::{
        AirflowDirection, CurvePoint, DerivativeConfig, FanConfig, FanPosition, FanTopology,
        SensorConfig, SensorCurve,
    };

    #[test]
    fn poll_sleep_returns_promptly_after_shutdown() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            signal.store(true, Ordering::Relaxed);
        });

        let started = Instant::now();
        sleep_interruptibly(&shutdown, Duration::from_secs(2));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn sensor_baselines_prefer_per_sensor_curves() {
        let cfg = Config {
            poll_interval_ms: 2000,
            hysteresis: 0,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![
                SensorConfig {
                    name: "cpu".into(),
                    hwmon: "k10temp".into(),
                    index: 1,
                    hwmon_instance: None,
                    smoothing_tau_s: 0.0,
                    emergency_temp_c: None,
                },
                SensorConfig {
                    name: "gpu_junction".into(),
                    hwmon: "amdgpu".into(),
                    index: 2,
                    hwmon_instance: None,
                    smoothing_tau_s: 0.0,
                    emergency_temp_c: None,
                },
            ],
            fans: vec![FanConfig {
                name: "case".into(),
                hwmon: "nct6799".into(),
                pwm_index: 1,
                hwmon_instance: None,
                topology: FanTopology {
                    position: FanPosition::Front,
                    direction: AirflowDirection::Intake,
                    group: None,
                },
                sensors: vec!["cpu".into(), "gpu_junction".into()],
                curve: vec![
                    CurvePoint { temp: 55, pwm: 0 },
                    CurvePoint { temp: 95, pwm: 255 },
                ],
                sensor_curves: vec![SensorCurve {
                    sensor: "gpu_junction".into(),
                    curve: vec![
                        CurvePoint { temp: 65, pwm: 0 },
                        CurvePoint {
                            temp: 110,
                            pwm: 255,
                        },
                    ],
                }],
                spin_up_dwell_s: 0.0,
                max_pwm_step_per_sec: 0.0,
                min_start_pwm: None,
                min_running_pwm: None,
            }],
            nvidia: Vec::new(),
            tuning: Default::default(),
        };

        let baselines: HashMap<_, _> = sensor_baselines_from_config(&cfg).into_iter().collect();
        assert_eq!(baselines["cpu"], 55.0);
        assert_eq!(baselines["gpu_junction"], 65.0);
    }
}
