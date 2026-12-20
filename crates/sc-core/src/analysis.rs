//! Post-hoc thermal/fan trace analysis, `thinkfan` journal auditing, and
//! deterministic counterfactual policy simulation driven by `ControlEngine`.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::config::Config;
use crate::control::{ControlEngine, SensorReading, TickInput};
use crate::trace::{TraceHeader, TraceSample};

pub const FAN_LAW_NOTE: &str = "fan-law PWM^5 acoustic power proxy, not calibrated dB(A)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisOptions {
    pub quiet_pwm_threshold: u8,
    pub loud_pwm_threshold: u8,
    pub spike_threshold_c: f64,
    pub transition_min_delta_pwm: u8,
    pub temp_offset_c: f64,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            quiet_pwm_threshold: 100,
            loud_pwm_threshold: 160,
            spike_threshold_c: 80.0,
            transition_min_delta_pwm: 5,
            temp_offset_c: 0.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DurationBuckets {
    pub le_10s: usize,
    pub s11_30: usize,
    pub s31_60: usize,
    pub s61_180: usize,
    pub s181_600: usize,
    pub gt_600s: usize,
}

impl DurationBuckets {
    pub fn record(&mut self, duration_s: f64) {
        if duration_s <= 10.0 {
            self.le_10s += 1;
        } else if duration_s <= 30.0 {
            self.s11_30 += 1;
        } else if duration_s <= 60.0 {
            self.s31_60 += 1;
        } else if duration_s <= 180.0 {
            self.s61_180 += 1;
        } else if duration_s <= 600.0 {
            self.s181_600 += 1;
        } else {
            self.gt_600s += 1;
        }
    }

    pub fn le_60s(&self) -> usize {
        self.le_10s + self.s11_30 + self.s31_60
    }

    pub fn total(&self) -> usize {
        self.le_10s + self.s11_30 + self.s31_60 + self.s61_180 + self.s181_600 + self.gt_600s
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorAnalysis {
    pub name: String,
    pub samples: usize,
    pub min_c: f64,
    pub p50_c: f64,
    pub p90_c: f64,
    pub p95_c: f64,
    pub p99_c: f64,
    pub max_c: f64,
    pub step_jitter_p95_c: f64,
    pub step_jitter_max_c: f64,
    pub excursion_threshold_c: f64,
    pub excursion_count: usize,
    pub excursion_buckets: DurationBuckets,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThermalMassPair {
    pub fast_sensor: String,
    pub slow_sensor: String,
    pub pearson_r: f64,
    pub mean_delta_c: f64,
    pub p95_delta_c: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanBehaviorAnalysis {
    pub name: String,
    pub samples: usize,
    pub min_pwm: u8,
    pub p50_pwm: u8,
    pub p90_pwm: u8,
    pub max_pwm: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_rpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rpm: Option<u32>,
    pub pct_stopped: f64,
    pub pct_quiet: f64,
    pub pct_loud: f64,
    pub mean_pwm: f64,
    pub fan_law_acoustic_proxy: f64,
    pub transitions_per_hour: f64,
    pub loud_episodes: usize,
    pub loud_buckets: DurationBuckets,
    pub short_burst_loud_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TachFanAnalysis {
    pub name: String,
    pub samples: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_rpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rpm: Option<u32>,
    pub pct_stopped: f64,
    pub start_stop_transitions_per_hour: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceReport {
    pub duration_s: f64,
    pub sample_count: usize,
    pub sensors: Vec<SensorAnalysis>,
    pub thermal_mass_pairs: Vec<ThermalMassPair>,
    pub fans: Vec<FanBehaviorAnalysis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tach_only_fans: Vec<TachFanAnalysis>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulationFanReport {
    pub behavior: FanBehaviorAnalysis,
    pub emergency_bypass_ticks: usize,
    pub dwell_held_ticks: usize,
    pub fail_safe_ticks: usize,
    pub max_ramp_lag_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_acoustic_db_vs_observed: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulationReport {
    pub label: String,
    pub temp_offset_c: f64,
    pub fans: Vec<SimulationFanReport>,
    pub aggregate_pct_quiet: f64,
    pub aggregate_pct_loud: f64,
    pub aggregate_transitions_per_hour: f64,
    pub fan_law_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThinkfanStateSummary {
    pub state: String,
    pub total_secs: f64,
    pub pct_time: f64,
    pub visits: usize,
    pub buckets: DurationBuckets,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThinkfanJournalReport {
    pub entries: usize,
    pub min_temp_c: i32,
    pub max_temp_c: i32,
    pub total_tracked_secs: f64,
    pub states: Vec<ThinkfanStateSummary>,
    pub transitions_per_hour: f64,
    pub hourly_transitions: [usize; 24],
}

/// Analyze a recorded hwmon trace: per-sensor percentiles/jitter/bursts,
/// fast-vs-slow thermal-mass correlations, and observed fan behavior.
pub fn analyze_trace(
    header: Option<&TraceHeader>,
    samples: &[TraceSample],
    opts: &AnalysisOptions,
) -> Result<TraceReport> {
    ensure!(!samples.is_empty(), "cannot analyze an empty trace");

    let duration_s =
        (samples.last().unwrap().elapsed_s - samples.first().unwrap().elapsed_s).max(0.0);
    let nominal_step_s = estimate_step_secs(header, samples);

    let mut sensor_names: BTreeSet<String> = BTreeSet::new();
    let mut fan_names: BTreeSet<String> = BTreeSet::new();
    for s in samples {
        sensor_names.extend(s.temps_c.keys().cloned());
        fan_names.extend(s.fans.keys().cloned());
    }

    let mut sensors = Vec::new();
    for name in &sensor_names {
        let series: Vec<(f64, f64)> = samples
            .iter()
            .filter_map(|s| s.temps_c.get(name).map(|&t| (s.elapsed_s, t)))
            .collect();
        if series.is_empty() {
            continue;
        }
        let mut sorted: Vec<f64> = series.iter().map(|&(_, t)| t).collect();
        sorted.sort_by(f64::total_cmp);

        let gap_threshold_s = (nominal_step_s * 1.75).max(1e-6);
        let mut jitters: Vec<f64> = series
            .windows(2)
            .filter(|w| w[1].0 - w[0].0 <= gap_threshold_s)
            .map(|w| (w[1].1 - w[0].1).abs())
            .collect();
        jitters.sort_by(f64::total_cmp);

        let threshold = excursion_threshold(name, opts.spike_threshold_c);
        let buckets = collect_episode_buckets(&series, |t| t >= threshold, nominal_step_s);

        sensors.push(SensorAnalysis {
            name: name.clone(),
            samples: series.len(),
            min_c: *sorted.first().unwrap(),
            p50_c: percentile(&sorted, 0.50),
            p90_c: percentile(&sorted, 0.90),
            p95_c: percentile(&sorted, 0.95),
            p99_c: percentile(&sorted, 0.99),
            max_c: *sorted.last().unwrap(),
            step_jitter_p95_c: if jitters.is_empty() {
                0.0
            } else {
                percentile(&jitters, 0.95)
            },
            step_jitter_max_c: jitters.last().copied().unwrap_or(0.0),
            excursion_threshold_c: threshold,
            excursion_count: buckets.total(),
            excursion_buckets: buckets,
        });
    }

    let thermal_mass_pairs = compute_thermal_mass_pairs(&sensor_names, samples);

    let mut fans = Vec::new();
    let mut tach_only_fans = Vec::new();
    for name in &fan_names {
        let pwm_series: Vec<(f64, u8)> = samples
            .iter()
            .filter_map(|s| {
                s.fans
                    .get(name)
                    .and_then(|f| f.pwm)
                    .map(|p| (s.elapsed_s, p))
            })
            .collect();
        let rpm_series: Vec<(f64, u32)> = samples
            .iter()
            .filter_map(|s| {
                s.fans
                    .get(name)
                    .and_then(|f| f.rpm)
                    .map(|r| (s.elapsed_s, r))
            })
            .collect();
        if pwm_series.is_empty() {
            tach_only_fans.push(summarize_tach_only_fan(name, &rpm_series, duration_s));
            continue;
        }
        let rpms: Vec<u32> = rpm_series.iter().map(|&(_, r)| r).collect();
        let summary =
            summarize_fan_series(name, &pwm_series, &rpms, duration_s, nominal_step_s, opts);
        // Skip empty headers (0 RPM even while driven at PWM >= 128), while keeping
        // genuinely stopped fans (0 RPM at low PWM like zero-RPM GPU/case fans).
        if summary.max_rpm == Some(0) && summary.min_pwm >= 128 {
            continue;
        }
        fans.push(summary);
    }

    Ok(TraceReport {
        duration_s,
        sample_count: samples.len(),
        sensors,
        thermal_mass_pairs,
        fans,
        tach_only_fans,
    })
}

/// Replay a recorded trace through `ControlEngine` using the candidate `Config`.
pub fn simulate_config(
    label: impl Into<String>,
    header: Option<&TraceHeader>,
    samples: &[TraceSample],
    config: &Config,
    opts: &AnalysisOptions,
) -> Result<SimulationReport> {
    ensure!(!samples.is_empty(), "cannot simulate an empty trace");
    ensure!(config.poll_interval_ms > 0, "poll_interval_ms must be > 0");
    ensure!(
        opts.temp_offset_c.is_finite(),
        "temp_offset_c must be finite"
    );

    let poll_s = config.poll_interval_ms as f64 / 1000.0;
    let sensor_map = resolve_sensor_mapping(header, samples, config);
    let fan_map = resolve_fan_mapping(header, samples, config);
    let observed_proxies = compute_observed_fan_proxies(samples);

    let mut engine = ControlEngine::new(config.clone());
    let n_fans = config.fans.len();
    let mut fan_pwm_series: Vec<Vec<(f64, u8)>> = vec![Vec::new(); n_fans];
    let mut emergency_ticks = vec![0usize; n_fans];
    let mut dwell_ticks = vec![0usize; n_fans];
    let mut fail_safe_ticks = vec![0usize; n_fans];
    let mut cur_lag_s = vec![0.0f64; n_fans];
    let mut max_lag_s = vec![0.0f64; n_fans];

    let nominal_step_s = estimate_step_secs(header, samples);
    let gap_threshold_s = (nominal_step_s.max(poll_s) * 1.75).max(1e-6);
    let t_end = samples.last().unwrap().elapsed_s;
    let mut tick_t = samples[0].elapsed_s;
    let mut sample_idx = 0usize;
    let mut prev_tick_t: Option<f64> = None;

    while tick_t <= t_end + 1e-6 {
        while sample_idx + 1 < samples.len() && samples[sample_idx + 1].elapsed_s <= tick_t + 1e-6 {
            sample_idx += 1;
        }
        let sample = &samples[sample_idx];
        let dt_secs = match prev_tick_t {
            None => poll_s.clamp(0.001, 60.0),
            Some(prev) => (tick_t - prev).clamp(0.001, 60.0),
        };
        prev_tick_t = Some(tick_t);
        let mut readings: HashMap<String, SensorReading> =
            HashMap::with_capacity(config.sensors.len());
        let mut raw_active: HashMap<String, f64> = HashMap::with_capacity(config.sensors.len());

        for sc in &config.sensors {
            let mapped = sensor_map.get(&sc.name).and_then(|o| o.as_deref());
            let reading = match mapped {
                Some(trace_name) => {
                    if sample.parked_sensors.iter().any(|p| p == trace_name) {
                        SensorReading {
                            temp_c: None,
                            parked: true,
                        }
                    } else if let Some(&raw) = sample.temps_c.get(trace_name) {
                        let temp_c = if raw.is_finite() && raw > 0.0 && raw <= 150.0 {
                            let shifted = raw + opts.temp_offset_c;
                            if shifted.is_finite() && shifted > 0.0 && shifted <= 150.0 {
                                raw_active.insert(sc.name.clone(), shifted);
                            }
                            Some(shifted)
                        } else {
                            // Preserve out-of-range readings (e.g. 0 C unpopulated EC channels
                            // or negative sensor faults) so ControlEngine triggers fail-safe
                            // identically to the live daemon.
                            Some(raw)
                        };
                        SensorReading {
                            temp_c,
                            parked: false,
                        }
                    } else {
                        SensorReading {
                            temp_c: None,
                            parked: false,
                        }
                    }
                }
                None => SensorReading {
                    temp_c: None,
                    parked: false,
                },
            };
            readings.insert(sc.name.clone(), reading);
        }

        let tick = engine.step(&TickInput {
            dt_secs,
            readings: &readings,
        });

        for (fi, (fan_cfg, fan_out)) in config.fans.iter().zip(tick.fans.iter()).enumerate() {
            fan_pwm_series[fi].push((tick_t, fan_out.target_pwm));
            if fan_out.emergency_bypass {
                emergency_ticks[fi] += 1;
            }
            if fan_out.dwell_holding {
                dwell_ticks[fi] += 1;
            }
            if fan_out.fail_safe {
                fail_safe_ticks[fi] += 1;
            }

            // Ramp lag measures genuine quiet-filter response lag against the
            // static curve evaluated at the raw sensor temperature while raw
            // temperature is above `spike_threshold_c`.
            let mut hot_raw = false;
            let mut raw_static_pwm = 0u8;
            for s in &fan_cfg.sensors {
                if let Some(&raw_t) = raw_active.get(s) {
                    if raw_t >= opts.spike_threshold_c {
                        hot_raw = true;
                    }
                    raw_static_pwm = raw_static_pwm.max(fan_cfg.sensor_pwm(s, raw_t));
                }
            }
            if hot_raw && i16::from(fan_out.target_pwm) + 5 < i16::from(raw_static_pwm) {
                cur_lag_s[fi] += dt_secs;
                max_lag_s[fi] = max_lag_s[fi].max(cur_lag_s[fi]);
            } else {
                cur_lag_s[fi] = 0.0;
            }
        }

        let next_t = tick_t + poll_s;
        if sample_idx + 1 < samples.len() {
            let next_sample_t = samples[sample_idx + 1].elapsed_s;
            if next_sample_t - sample.elapsed_s > gap_threshold_s && next_t < next_sample_t - 1e-6 {
                tick_t = next_sample_t;
                continue;
            }
        }
        tick_t = next_t;
    }

    let duration_s =
        (samples.last().unwrap().elapsed_s - samples.first().unwrap().elapsed_s).max(0.0);
    let mut fan_reports = Vec::with_capacity(n_fans);

    for (fi, fan_cfg) in config.fans.iter().enumerate() {
        let behavior = summarize_fan_series(
            &fan_cfg.name,
            &fan_pwm_series[fi],
            &[],
            duration_s,
            poll_s,
            opts,
        );
        let obs_proxy = fan_map
            .get(&fan_cfg.name)
            .and_then(|m| m.as_deref())
            .and_then(|trace_name| observed_proxies.get(trace_name).copied());
        let relative_acoustic_db_vs_observed = match obs_proxy {
            Some(obs) if obs > 1e-12 && behavior.fan_law_acoustic_proxy > 1e-12 => {
                Some(10.0 * (behavior.fan_law_acoustic_proxy / obs).log10())
            }
            _ => None,
        };
        fan_reports.push(SimulationFanReport {
            behavior,
            emergency_bypass_ticks: emergency_ticks[fi],
            dwell_held_ticks: dwell_ticks[fi],
            fail_safe_ticks: fail_safe_ticks[fi],
            max_ramp_lag_s: max_lag_s[fi],
            relative_acoustic_db_vs_observed,
        });
    }

    let count = fan_reports.len().max(1) as f64;
    let aggregate_pct_quiet = fan_reports
        .iter()
        .map(|f| f.behavior.pct_quiet)
        .sum::<f64>()
        / count;
    let aggregate_pct_loud = fan_reports.iter().map(|f| f.behavior.pct_loud).sum::<f64>() / count;
    let aggregate_transitions_per_hour = fan_reports
        .iter()
        .map(|f| f.behavior.transitions_per_hour)
        .sum::<f64>()
        / count;

    Ok(SimulationReport {
        label: label.into(),
        temp_offset_c: opts.temp_offset_c,
        fans: fan_reports,
        aggregate_pct_quiet,
        aggregate_pct_loud,
        aggregate_transitions_per_hour,
        fan_law_note: FAN_LAW_NOTE.to_owned(),
    })
}

/// Parse `journalctl -u thinkfan.service -o short-unix` text into dwell-time,
/// transition-rate, and burst-duration statistics.
pub fn analyze_thinkfan_journal(text: &str) -> Result<ThinkfanJournalReport> {
    let mut entries = 0usize;
    let mut min_temp_c = i32::MAX;
    let mut max_temp_c = i32::MIN;
    let mut prev: Option<(f64, String)> = None;
    let mut state_secs: BTreeMap<String, f64> = BTreeMap::new();
    let mut state_visits: BTreeMap<String, usize> = BTreeMap::new();
    let mut state_buckets: BTreeMap<String, DurationBuckets> = BTreeMap::new();
    let mut hourly_transitions = [0usize; 24];
    let mut transition_count = 0usize;

    for line in text.lines() {
        let Some((ts, temp_c, state)) = parse_thinkfan_line(line) else {
            continue;
        };
        entries += 1;
        min_temp_c = min_temp_c.min(temp_c);
        max_temp_c = max_temp_c.max(temp_c);

        if let Some((prev_ts, prev_state)) = prev.as_ref() {
            let dt = ts - prev_ts;
            if (0.0..86400.0).contains(&dt) {
                *state_secs.entry(prev_state.clone()).or_default() += dt;
                *state_visits.entry(prev_state.clone()).or_default() += 1;
                state_buckets
                    .entry(prev_state.clone())
                    .or_default()
                    .record(dt);
                let hour = ((prev_ts.floor() as i64).rem_euclid(86400) / 3600) as usize;
                hourly_transitions[hour] += 1;
                transition_count += 1;
            }
        }
        prev = Some((ts, state));
    }

    ensure!(entries > 0, "no valid thinkfan journal entries found");

    let total_tracked_secs: f64 = state_secs.values().sum();
    let mut states: Vec<ThinkfanStateSummary> = state_secs
        .into_iter()
        .map(|(state, total_secs)| {
            let pct_time = if total_tracked_secs > 0.0 {
                100.0 * total_secs / total_tracked_secs
            } else {
                0.0
            };
            let visits = state_visits.get(&state).copied().unwrap_or(0);
            let buckets = state_buckets.remove(&state).unwrap_or_default();
            ThinkfanStateSummary {
                state,
                total_secs,
                pct_time,
                visits,
                buckets,
            }
        })
        .collect();
    states.sort_by(|a, b| b.total_secs.total_cmp(&a.total_secs));

    let transitions_per_hour = if total_tracked_secs > 0.0 {
        transition_count as f64 * 3600.0 / total_tracked_secs
    } else {
        0.0
    };

    Ok(ThinkfanJournalReport {
        entries,
        min_temp_c,
        max_temp_c,
        total_tracked_secs,
        states,
        transitions_per_hour,
        hourly_transitions,
    })
}

fn parse_thinkfan_line(line: &str) -> Option<(f64, i32, String)> {
    let ts_str = line.split_whitespace().next()?;
    let ts: f64 = ts_str.parse().ok()?;
    let temps_marker = "Temperatures(bias):";
    let temps_pos = line.find(temps_marker)?;
    let after_temps = &line[temps_pos + temps_marker.len()..];
    let arrow_pos = after_temps.find("->")?;
    let temps_part = &after_temps[..arrow_pos];
    let fan_part = after_temps[arrow_pos + 2..].trim();

    let mut max_active_temp: Option<i32> = None;
    for tok in temps_part.split(|c: char| c.is_whitespace() || c == ',') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some((raw_str, rest)) = tok.split_once('(') {
            if let Some(bias_str) = rest.strip_suffix(')') {
                if let (Ok(raw), Ok(bias)) = (raw_str.parse::<i32>(), bias_str.parse::<i32>()) {
                    if raw <= -100 {
                        // Sleeping or disconnected thinkfan sensor (e.g. -128(0)).
                        continue;
                    }
                    let biased = raw.saturating_add(bias);
                    max_active_temp = Some(max_active_temp.map_or(biased, |m| m.max(biased)));
                }
            }
        }
    }
    let temp = max_active_temp?;

    let state_raw = fan_part
        .strip_prefix("Fans:")
        .map(str::trim)
        .unwrap_or(fan_part);
    if state_raw.is_empty() {
        return None;
    }
    let state = if state_raw.contains(',') {
        state_raw
            .split(',')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(",")
    } else {
        state_raw.to_owned()
    };

    Some((ts, temp, state))
}

fn summarize_fan_series(
    name: &str,
    pwm_series: &[(f64, u8)],
    rpms: &[u32],
    duration_s: f64,
    nominal_step_s: f64,
    opts: &AnalysisOptions,
) -> FanBehaviorAnalysis {
    let n = pwm_series.len();
    let mut sorted_pwm: Vec<u8> = pwm_series.iter().map(|&(_, p)| p).collect();
    sorted_pwm.sort_unstable();

    let stopped = pwm_series.iter().filter(|&&(_, p)| p == 0).count();
    let quiet = pwm_series
        .iter()
        .filter(|&&(_, p)| p <= opts.quiet_pwm_threshold)
        .count();
    let loud = pwm_series
        .iter()
        .filter(|&&(_, p)| p >= opts.loud_pwm_threshold)
        .count();
    let mean_pwm = pwm_series.iter().map(|&(_, p)| f64::from(p)).sum::<f64>() / n as f64;
    let fan_law_acoustic_proxy = pwm_series
        .iter()
        .map(|&(_, p)| (f64::from(p) / 255.0).powi(5))
        .sum::<f64>()
        / n as f64;

    let transitions = pwm_series
        .windows(2)
        .filter(|w| w[1].1.abs_diff(w[0].1) >= opts.transition_min_delta_pwm)
        .count();
    let transitions_per_hour = if duration_s > 0.0 {
        transitions as f64 * 3600.0 / duration_s
    } else {
        0.0
    };

    let loud_buckets =
        collect_episode_buckets(pwm_series, |p| p >= opts.loud_pwm_threshold, nominal_step_s);
    let loud_episodes = loud_buckets.total();
    let short_burst_loud_pct = if loud_episodes > 0 {
        100.0 * loud_buckets.le_60s() as f64 / loud_episodes as f64
    } else {
        0.0
    };

    let (min_rpm, p50_rpm, max_rpm) = if rpms.is_empty() {
        (None, None, None)
    } else {
        let mut sorted_rpm = rpms.to_vec();
        sorted_rpm.sort_unstable();
        (
            sorted_rpm.first().copied(),
            Some(sorted_rpm[sorted_rpm.len() / 2]),
            sorted_rpm.last().copied(),
        )
    };

    FanBehaviorAnalysis {
        name: name.to_owned(),
        samples: n,
        min_pwm: sorted_pwm[0],
        p50_pwm: sorted_pwm[n / 2],
        p90_pwm: sorted_pwm[((n - 1) as f64 * 0.90).round() as usize],
        max_pwm: *sorted_pwm.last().unwrap(),
        min_rpm,
        p50_rpm,
        max_rpm,
        pct_stopped: 100.0 * stopped as f64 / n as f64,
        pct_quiet: 100.0 * quiet as f64 / n as f64,
        pct_loud: 100.0 * loud as f64 / n as f64,
        mean_pwm,
        fan_law_acoustic_proxy,
        transitions_per_hour,
        loud_episodes,
        loud_buckets,
        short_burst_loud_pct,
    }
}

fn summarize_tach_only_fan(
    name: &str,
    rpm_series: &[(f64, u32)],
    duration_s: f64,
) -> TachFanAnalysis {
    if rpm_series.is_empty() {
        return TachFanAnalysis {
            name: name.to_owned(),
            samples: 0,
            min_rpm: None,
            p50_rpm: None,
            max_rpm: None,
            pct_stopped: 0.0,
            start_stop_transitions_per_hour: 0.0,
        };
    }
    let n = rpm_series.len();
    let mut sorted_rpm: Vec<u32> = rpm_series.iter().map(|&(_, r)| r).collect();
    sorted_rpm.sort_unstable();
    let stopped = rpm_series.iter().filter(|&&(_, r)| r == 0).count();
    let transitions = rpm_series
        .windows(2)
        .filter(|w| (w[0].1 == 0) != (w[1].1 == 0))
        .count();
    let start_stop_transitions_per_hour = if duration_s > 0.0 {
        transitions as f64 * 3600.0 / duration_s
    } else {
        0.0
    };
    TachFanAnalysis {
        name: name.to_owned(),
        samples: n,
        min_rpm: sorted_rpm.first().copied(),
        p50_rpm: Some(sorted_rpm[n / 2]),
        max_rpm: sorted_rpm.last().copied(),
        pct_stopped: 100.0 * stopped as f64 / n as f64,
        start_stop_transitions_per_hour,
    }
}

fn collect_episode_buckets<T: Copy>(
    series: &[(f64, T)],
    active: impl Fn(T) -> bool,
    nominal_step_s: f64,
) -> DurationBuckets {
    let mut buckets = DurationBuckets::default();
    let mut start_t: Option<f64> = None;
    let mut last_active_t = 0.0;
    let gap_threshold_s = (nominal_step_s * 1.75).max(1e-6);

    for &(t, val) in series {
        if let Some(s) = start_t {
            if t - last_active_t > gap_threshold_s {
                buckets.record((last_active_t - s).max(0.0) + nominal_step_s);
                start_t = None;
            }
        }
        if active(val) {
            if start_t.is_none() {
                start_t = Some(t);
            }
            last_active_t = t;
        } else if let Some(s) = start_t.take() {
            buckets.record((last_active_t - s).max(0.0) + nominal_step_s);
        }
    }
    if let Some(s) = start_t {
        buckets.record((last_active_t - s).max(0.0) + nominal_step_s);
    }
    buckets
}

fn compute_thermal_mass_pairs(
    sensor_names: &BTreeSet<String>,
    samples: &[TraceSample],
) -> Vec<ThermalMassPair> {
    let fast: Vec<&String> = sensor_names
        .iter()
        .filter(|n| n.starts_with("cpu"))
        .collect();
    let slow: Vec<&String> = sensor_names
        .iter()
        .filter(|n| !n.starts_with("cpu") && !n.starts_with("gpu"))
        .collect();

    let mut pairs = Vec::new();
    for f in &fast {
        for s in &slow {
            let joined: Vec<(f64, f64)> = samples
                .iter()
                .filter_map(|row| Some((*row.temps_c.get(*f)?, *row.temps_c.get(*s)?)))
                .collect();
            if joined.len() < 5 {
                continue;
            }
            let slow_max = joined
                .iter()
                .map(|&(_, sv)| sv)
                .fold(f64::NEG_INFINITY, f64::max);
            if slow_max <= 5.0 {
                // Skip unpopulated 0 C EC channels.
                continue;
            }
            let r = pearson_r(&joined);
            let mut deltas: Vec<f64> = joined.iter().map(|&(fv, sv)| fv - sv).collect();
            let mean_delta_c = deltas.iter().sum::<f64>() / deltas.len() as f64;
            deltas.sort_by(f64::total_cmp);
            let p95_delta_c = percentile(&deltas, 0.95);
            pairs.push(ThermalMassPair {
                fast_sensor: (*f).clone(),
                slow_sensor: (*s).clone(),
                pearson_r: r,
                mean_delta_c,
                p95_delta_c,
            });
        }
    }
    pairs
}

fn pearson_r(pairs: &[(f64, f64)]) -> f64 {
    let n = pairs.len() as f64;
    if n < 2.0 {
        return 0.0;
    }
    let mx = pairs.iter().map(|&(x, _)| x).sum::<f64>() / n;
    let my = pairs.iter().map(|&(_, y)| y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut sx = 0.0;
    let mut sy = 0.0;
    for &(x, y) in pairs {
        let dx = x - mx;
        let dy = y - my;
        num += dx * dy;
        sx += dx * dx;
        sy += dy * dy;
    }
    let denom = (sx * sy).sqrt();
    if denom < 1e-12 {
        0.0
    } else {
        (num / denom).clamp(-1.0, 1.0)
    }
}

fn resolve_sensor_mapping(
    header: Option<&TraceHeader>,
    samples: &[TraceSample],
    config: &Config,
) -> HashMap<String, Option<String>> {
    let mut present: BTreeSet<&str> = BTreeSet::new();
    for s in samples {
        for k in s.temps_c.keys() {
            present.insert(k.as_str());
        }
        for k in &s.parked_sensors {
            present.insert(k.as_str());
        }
    }

    let has_header_sensors = header.is_some_and(|h| !h.sensors.is_empty());
    config
        .sensors
        .iter()
        .map(|sc| {
            let mapped = if has_header_sensors {
                header.and_then(|h| {
                    h.sensors
                        .iter()
                        .filter(|m| {
                            m.hwmon == sc.hwmon
                                && m.index == sc.index
                                && instance_matches(m.hwmon_instance, sc.hwmon_instance)
                        })
                        .min_by_key(|m| m.hwmon_instance.unwrap_or(0))
                        .map(|m| m.name.clone())
                })
            } else {
                present.contains(sc.name.as_str()).then(|| sc.name.clone())
            };
            (sc.name.clone(), mapped)
        })
        .collect()
}

fn resolve_fan_mapping(
    header: Option<&TraceHeader>,
    samples: &[TraceSample],
    config: &Config,
) -> HashMap<String, Option<String>> {
    let mut present: BTreeSet<&str> = BTreeSet::new();
    for s in samples {
        for k in s.fans.keys() {
            present.insert(k.as_str());
        }
    }

    let has_header_fans = header.is_some_and(|h| !h.fans.is_empty());
    config
        .fans
        .iter()
        .map(|fc| {
            let mapped = if has_header_fans {
                header.and_then(|h| {
                    h.fans
                        .iter()
                        .filter(|m| {
                            m.hwmon == fc.hwmon
                                && m.pwm_index == fc.pwm_index
                                && instance_matches(m.hwmon_instance, fc.hwmon_instance)
                        })
                        .min_by_key(|m| m.hwmon_instance.unwrap_or(0))
                        .map(|m| m.name.clone())
                })
            } else {
                present.contains(fc.name.as_str()).then(|| fc.name.clone())
            };
            (fc.name.clone(), mapped)
        })
        .collect()
}

fn instance_matches(meta: Option<u32>, cfg: Option<u32>) -> bool {
    match cfg {
        Some(req) => meta.unwrap_or(0) == req,
        None => true,
    }
}

fn compute_observed_fan_proxies(samples: &[TraceSample]) -> HashMap<String, f64> {
    let mut accum: HashMap<String, (f64, usize)> = HashMap::new();
    for s in samples {
        for (name, f) in &s.fans {
            if let Some(pwm) = f.pwm {
                let entry = accum.entry(name.clone()).or_default();
                entry.0 += (f64::from(pwm) / 255.0).powi(5);
                entry.1 += 1;
            }
        }
    }
    accum
        .into_iter()
        .filter_map(|(k, (sum, n))| (n > 0).then_some((k, sum / n as f64)))
        .collect()
}

fn excursion_threshold(sensor_name: &str, cpu_spike_threshold_c: f64) -> f64 {
    if sensor_name.starts_with("cpu") {
        cpu_spike_threshold_c
    } else if sensor_name.starts_with("gpu") {
        if sensor_name.contains("junction") {
            90.0
        } else {
            80.0
        }
    } else {
        65.0
    }
}

fn estimate_step_secs(header: Option<&TraceHeader>, samples: &[TraceSample]) -> f64 {
    if let Some(h) = header {
        if h.interval_ms > 0 {
            return (h.interval_ms as f64 / 1000.0).max(0.05);
        }
    }
    if samples.len() >= 2 {
        let mut diffs: Vec<f64> = samples
            .windows(2)
            .map(|w| (w[1].elapsed_s - w[0].elapsed_s).max(0.0))
            .filter(|&d| d > 0.0)
            .collect();
        if !diffs.is_empty() {
            diffs.sort_by(f64::total_cmp);
            return diffs[(diffs.len() - 1) / 2];
        }
    }
    1.0
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AirflowDirection, CurvePoint, DerivativeConfig, FanConfig, FanPosition, FanTopology,
        SensorConfig,
    };
    use crate::trace::{TraceFanMeta, TraceFanSample, TraceSensorMeta, TRACE_SCHEMA_VERSION};

    fn synthetic_burst_trace() -> (TraceHeader, Vec<TraceSample>) {
        let header = TraceHeader {
            schema_version: TRACE_SCHEMA_VERSION,
            host: "atlas".into(),
            started_at_unix_s: 1_700_000_000,
            interval_ms: 1000,
            include_ec: true,
            sensors: vec![
                TraceSensorMeta {
                    name: "cpu".into(),
                    hwmon: "k10temp".into(),
                    index: 1,
                    hwmon_instance: None,
                    label: Some("Tctl".into()),
                },
                TraceSensorMeta {
                    name: "ec_cputin".into(),
                    hwmon: "nct6799".into(),
                    index: 2,
                    hwmon_instance: None,
                    label: Some("CPUTIN".into()),
                },
            ],
            fans: vec![TraceFanMeta {
                name: "fan1".into(),
                hwmon: "nct6799".into(),
                pwm_index: 1,
                hwmon_instance: None,
            }],
        };

        // 120 s trace at 1 s intervals with two 20 s bursts to 86 C.
        let mut samples = Vec::new();
        for sec in 0..120 {
            let burst = (20..40).contains(&sec) || (70..90).contains(&sec);
            let cpu = if burst { 86.0 } else { 72.0 };
            let cputin = if burst { 54.0 } else { 53.0 };
            let obs_pwm = if burst { 180 } else { 100 };
            samples.push(TraceSample {
                elapsed_s: sec as f64,
                unix_s: 1_700_000_000.0 + sec as f64,
                temps_c: BTreeMap::from([("cpu".into(), cpu), ("ec_cputin".into(), cputin)]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "fan1".into(),
                    TraceFanSample {
                        pwm: Some(obs_pwm),
                        rpm: Some(if burst { 1200 } else { 700 }),
                        enable: Some(1),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: Some(2.0),
                cpu_util_pct: Some(25.0),
            });
        }
        (header, samples)
    }

    #[test]
    fn analyze_and_simulate_compare_quiet_policy_with_hwmon_fallback_and_offset() {
        let (header, samples) = synthetic_burst_trace();
        let opts = AnalysisOptions::default();

        let report = analyze_trace(Some(&header), &samples, &opts).unwrap();
        assert_eq!(report.sample_count, 120);
        assert_eq!(report.fans[0].loud_episodes, 2);
        assert!((report.fans[0].short_burst_loud_pct - 100.0).abs() < 1e-6);
        assert_eq!(report.thermal_mass_pairs.len(), 1);

        // Candidate uses different logical names ("cpu_tctl", "front_intake")
        // to prove (hwmon, index/pwm_index, hwmon_instance) fallback resolution.
        let quiet_cfg = Config {
            poll_interval_ms: 2000,
            hysteresis: 4,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "cpu_tctl".into(),
                hwmon: "k10temp".into(),
                index: 1,
                hwmon_instance: None,
                smoothing_tau_s: 15.0,
                emergency_temp_c: Some(95.5),
            }],
            fans: vec![FanConfig {
                name: "front_intake".into(),
                hwmon: "nct6799".into(),
                pwm_index: 1,
                hwmon_instance: None,
                topology: FanTopology {
                    position: FanPosition::Front,
                    direction: AirflowDirection::Intake,
                    group: None,
                },
                sensors: vec!["cpu_tctl".into()],
                curve: vec![
                    CurvePoint { temp: 55, pwm: 0 },
                    CurvePoint { temp: 82, pwm: 0 },
                    CurvePoint { temp: 95, pwm: 255 },
                ],
                sensor_curves: Vec::new(),
                spin_up_dwell_s: 25.0,
                max_pwm_step_per_sec: 5.0,
                min_start_pwm: None,
                min_running_pwm: None,
            }],
            nvidia: Vec::new(),
            tuning: Default::default(),
        };

        let sim = simulate_config("quiet", Some(&header), &samples, &quiet_cfg, &opts).unwrap();
        assert_eq!(sim.fans[0].fail_safe_ticks, 0);
        assert_eq!(sim.fans[0].behavior.samples, 60); // 120 s trace subsampled at 2 s poll
        assert!(sim.aggregate_pct_quiet > report.fans[0].pct_quiet);
        assert_eq!(sim.fans[0].behavior.max_pwm, 0);
        assert!(
            sim.fans[0].max_ramp_lag_s >= 18.0,
            "max_ramp_lag_s should measure quiet-filter lag against raw static curve, got {}",
            sim.fans[0].max_ramp_lag_s
        );

        // With +10 C offset, 86 + 10 = 96 C crosses emergency_temp_c = 95.5 -> bypasses immediately.
        let hot_opts = AnalysisOptions {
            temp_offset_c: 10.0,
            ..opts
        };
        let sim_hot =
            simulate_config("quiet+10C", Some(&header), &samples, &quiet_cfg, &hot_opts).unwrap();
        assert!(sim_hot.fans[0].emergency_bypass_ticks > 0);
        assert_eq!(sim_hot.fans[0].behavior.max_pwm, 255);
    }

    #[test]
    fn thinkfan_journal_parses_multi_sensor_negative_sleeping_and_level_states() {
        let log = "\
1700000000.0 atlas thinkfan[1]: Temperatures(bias): 72(0), -128(0), 65(2) -> Fans: 100, 60, 60
1700000020.0 atlas thinkfan[1]: Temperatures(bias): 81(0), -128(0), 79(2) -> Fans: 180, 120, 120
1700000045.0 atlas thinkfan[1]: Temperatures(bias): 73(0), -128(0), 64(0) -> level 3
1700000105.0 atlas thinkfan[1]: Temperatures(bias): -5(0), 70(0) -> Fans: 100, 60, 60
";
        let report = analyze_thinkfan_journal(log).unwrap();
        assert_eq!(report.entries, 4);
        assert_eq!(report.min_temp_c, 70);
        assert_eq!(report.max_temp_c, 81);
        assert!((report.total_tracked_secs - 105.0).abs() < 1e-6);
        assert_eq!(report.states.len(), 3);
        assert!(report.states.iter().any(|s| s.state == "level 3"));
        assert!(report
            .states
            .iter()
            .any(|s| s.state == "180,120,120" && s.buckets.s11_30 == 1));
    }

    #[test]
    fn simulate_preserves_zero_and_negative_temperatures_as_fail_safe() {
        let header = TraceHeader {
            schema_version: 1,
            host: "test".into(),
            started_at_unix_s: 1_700_000_000,
            interval_ms: 1000,
            include_ec: true,
            sensors: vec![TraceSensorMeta {
                name: "board_pch_chip_temp".into(),
                hwmon: "asusec".into(),
                hwmon_instance: None,
                index: 1,
                label: Some("PCH".into()),
            }],
            fans: vec![TraceFanMeta {
                name: "fan1".into(),
                hwmon: "nct6799".into(),
                hwmon_instance: None,
                pwm_index: 1,
            }],
        };

        let samples: Vec<TraceSample> = [0.0, -5.0, 0.0]
            .into_iter()
            .enumerate()
            .map(|(i, t)| TraceSample {
                elapsed_s: (i * 2) as f64,
                unix_s: 1_700_000_000.0 + (i * 2) as f64,
                temps_c: BTreeMap::from([("board_pch_chip_temp".into(), t)]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "fan1".into(),
                    TraceFanSample {
                        pwm: Some(60),
                        rpm: Some(700),
                        enable: Some(1),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: None,
                cpu_util_pct: None,
            })
            .collect();

        let cfg = Config {
            poll_interval_ms: 2000,
            hysteresis: 4,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "board_pch_chip_temp".into(),
                hwmon: "asusec".into(),
                hwmon_instance: None,
                index: 1,
                smoothing_tau_s: 0.0,
                emergency_temp_c: None,
            }],
            fans: vec![FanConfig {
                name: "fan1".into(),
                hwmon: "nct6799".into(),
                hwmon_instance: None,
                pwm_index: 1,
                sensors: vec!["board_pch_chip_temp".into()],
                curve: vec![
                    CurvePoint { temp: 40, pwm: 0 },
                    CurvePoint { temp: 80, pwm: 255 },
                ],
                sensor_curves: Vec::new(),
                topology: FanTopology {
                    position: FanPosition::Front,
                    direction: AirflowDirection::Intake,
                    group: None,
                },
                spin_up_dwell_s: 0.0,
                max_pwm_step_per_sec: 0.0,
                min_start_pwm: None,
                min_running_pwm: None,
            }],
            nvidia: Vec::new(),
            tuning: Default::default(),
        };

        // Even with a positive temp offset, invalid raw readings stay invalid -> fail-safe 255.
        for offset in [0.0, 3.0] {
            let opts = AnalysisOptions {
                temp_offset_c: offset,
                ..AnalysisOptions::default()
            };
            let sim = simulate_config("invalid", Some(&header), &samples, &cfg, &opts).unwrap();
            assert_eq!(sim.fans[0].fail_safe_ticks, samples.len());
            assert_eq!(sim.fans[0].behavior.min_pwm, 255);
        }
    }

    #[test]
    fn analyze_trace_retains_tach_only_fans_with_stop_start_stats() {
        let samples: Vec<TraceSample> = [0u32, 0, 1100, 1150, 0]
            .into_iter()
            .enumerate()
            .map(|(i, rpm)| TraceSample {
                elapsed_s: (i * 10) as f64,
                unix_s: 1_700_000_000.0 + (i * 10) as f64,
                temps_c: BTreeMap::from([("cpu".into(), 55.0)]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "asusec_cpu_opt".into(),
                    TraceFanSample {
                        pwm: None,
                        rpm: Some(rpm),
                        enable: None,
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: None,
                cpu_util_pct: None,
            })
            .collect();

        let report = analyze_trace(None, &samples, &AnalysisOptions::default()).unwrap();
        assert!(report.fans.is_empty());
        assert_eq!(report.tach_only_fans.len(), 1);
        let tach = &report.tach_only_fans[0];
        assert_eq!(tach.name, "asusec_cpu_opt");
        assert_eq!(tach.samples, 5);
        assert_eq!(tach.min_rpm, Some(0));
        assert_eq!(tach.max_rpm, Some(1150));
        assert!((tach.pct_stopped - 60.0).abs() < 1e-6);
        // 2 start/stop transitions over 40 s = 180/h.
        assert!((tach.start_stop_transitions_per_hour - 180.0).abs() < 1e-6);
    }

    #[test]
    fn omitted_hwmon_instance_resolves_first_matching_input_and_breaks_gap_episodes() {
        let header = TraceHeader {
            schema_version: 1,
            host: "dual-gpu".into(),
            started_at_unix_s: 1_700_000_000,
            interval_ms: 1000,
            include_ec: false,
            sensors: vec![
                TraceSensorMeta {
                    name: "igpu_edge".into(),
                    hwmon: "amdgpu".into(),
                    hwmon_instance: Some(0),
                    index: 1,
                    label: Some("edge".into()),
                },
                TraceSensorMeta {
                    name: "dgpu_junction".into(),
                    hwmon: "amdgpu".into(),
                    hwmon_instance: Some(1),
                    index: 2,
                    label: Some("junction".into()),
                },
            ],
            fans: vec![TraceFanMeta {
                name: "dgpu_fan".into(),
                hwmon: "amdgpu".into(),
                hwmon_instance: Some(1),
                pwm_index: 1,
            }],
        };

        // Active at t=0, suspended from t=1..599 (omitted), active again at t=600, quiet at t=601.
        let samples = vec![
            TraceSample {
                elapsed_s: 0.0,
                unix_s: 1_700_000_000.0,
                temps_c: BTreeMap::from([
                    ("igpu_edge".into(), 40.0),
                    ("dgpu_junction".into(), 70.0),
                ]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "dgpu_fan".into(),
                    TraceFanSample {
                        pwm: Some(200),
                        rpm: Some(1800),
                        enable: Some(2),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: None,
                cpu_util_pct: None,
            },
            TraceSample {
                elapsed_s: 600.0,
                unix_s: 1_700_000_600.0,
                temps_c: BTreeMap::from([
                    ("igpu_edge".into(), 40.0),
                    ("dgpu_junction".into(), 70.0),
                ]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "dgpu_fan".into(),
                    TraceFanSample {
                        pwm: Some(200),
                        rpm: Some(1800),
                        enable: Some(2),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: None,
                cpu_util_pct: None,
            },
            TraceSample {
                elapsed_s: 601.0,
                unix_s: 1_700_000_601.0,
                temps_c: BTreeMap::from([
                    ("igpu_edge".into(), 40.0),
                    ("dgpu_junction".into(), 50.0),
                ]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "dgpu_fan".into(),
                    TraceFanSample {
                        pwm: Some(0),
                        rpm: Some(0),
                        enable: Some(2),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: None,
                cpu_util_pct: None,
            },
        ];

        let opts = AnalysisOptions::default();
        let report = analyze_trace(Some(&header), &samples, &opts).unwrap();
        assert_eq!(report.fans[0].loud_episodes, 2);
        assert_eq!(report.fans[0].loud_buckets.le_10s, 2);
        assert_eq!(report.fans[0].loud_buckets.gt_600s, 0);
        assert_eq!(report.fans[0].loud_buckets.s181_600, 0);

        // Custom-named sensor with omitted hwmon_instance must match dgpu (instance 1)
        // because instance 0 only exposes index 1 (matches Sensor::from_config).
        let cfg = Config {
            poll_interval_ms: 1000,
            hysteresis: 3,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "custom_junc".into(),
                hwmon: "amdgpu".into(),
                hwmon_instance: None,
                index: 2,
                smoothing_tau_s: 0.0,
                emergency_temp_c: None,
            }],
            fans: vec![FanConfig {
                name: "custom_gpu_fan".into(),
                hwmon: "amdgpu".into(),
                hwmon_instance: None,
                pwm_index: 1,
                sensors: vec!["custom_junc".into()],
                curve: vec![
                    CurvePoint { temp: 40, pwm: 0 },
                    CurvePoint { temp: 90, pwm: 200 },
                ],
                sensor_curves: Vec::new(),
                topology: FanTopology {
                    position: FanPosition::GpuCooler,
                    direction: AirflowDirection::Exhaust,
                    group: None,
                },
                spin_up_dwell_s: 0.0,
                max_pwm_step_per_sec: 0.0,
                min_start_pwm: None,
                min_running_pwm: None,
            }],
            nvidia: Vec::new(),
            tuning: Default::default(),
        };

        let sim = simulate_config("dual-gpu", Some(&header), &samples, &cfg, &opts).unwrap();
        assert_eq!(sim.fans[0].fail_safe_ticks, 0);
        assert!(sim.fans[0].relative_acoustic_db_vs_observed.is_some());
    }

    #[test]
    fn hardware_identity_precedes_name_and_poll_schedule_catches_non_integer_spike() {
        let header = TraceHeader {
            schema_version: 1,
            host: "test".into(),
            started_at_unix_s: 1_700_000_000,
            interval_ms: 1000,
            include_ec: false,
            sensors: vec![
                TraceSensorMeta {
                    name: "cpu".into(),
                    hwmon: "k10temp".into(),
                    hwmon_instance: None,
                    index: 1,
                    label: Some("Tctl".into()),
                },
                TraceSensorMeta {
                    name: "cpu_ccd1".into(),
                    hwmon: "k10temp".into(),
                    hwmon_instance: None,
                    index: 3,
                    label: Some("Tccd1".into()),
                },
            ],
            fans: vec![TraceFanMeta {
                name: "fan2".into(),
                hwmon: "nct6799".into(),
                hwmon_instance: None,
                pwm_index: 2,
            }],
        };

        // 1 s trace where Tctl ("cpu") stays at 60 C while Tccd1 ("cpu_ccd1", index 3)
        // spikes to 96 C at t=3 s. Candidate names its sensor "cpu" targeting index 3
        // with poll_interval_ms = 1500 (schedule 0, 1.5, 3.0, 4.5, 6.0).
        let samples: Vec<TraceSample> = (0..=6)
            .map(|t| TraceSample {
                elapsed_s: t as f64,
                unix_s: 1_700_000_000.0 + t as f64,
                temps_c: BTreeMap::from([
                    ("cpu".into(), 60.0),
                    ("cpu_ccd1".into(), if t == 3 { 96.0 } else { 55.0 }),
                ]),
                parked_sensors: Vec::new(),
                fans: BTreeMap::from([(
                    "fan2".into(),
                    TraceFanSample {
                        pwm: Some(80),
                        rpm: Some(900),
                        enable: Some(1),
                    },
                )]),
                power_w: BTreeMap::new(),
                load_avg_1m: None,
                cpu_util_pct: None,
            })
            .collect();

        let cfg = Config {
            poll_interval_ms: 1500,
            hysteresis: 3,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "cpu".into(), // collides with trace's index-1 name, targets index 3!
                hwmon: "k10temp".into(),
                hwmon_instance: None,
                index: 3,
                smoothing_tau_s: 15.0,
                emergency_temp_c: Some(95.0),
            }],
            fans: vec![FanConfig {
                name: "fan2".into(),
                hwmon: "nct6799".into(),
                hwmon_instance: None,
                pwm_index: 2,
                sensors: vec!["cpu".into()],
                curve: vec![
                    CurvePoint { temp: 50, pwm: 40 },
                    CurvePoint { temp: 95, pwm: 255 },
                ],
                sensor_curves: Vec::new(),
                topology: FanTopology {
                    position: FanPosition::CpuCooler,
                    direction: AirflowDirection::Exhaust,
                    group: None,
                },
                spin_up_dwell_s: 12.0,
                max_pwm_step_per_sec: 8.0,
                min_start_pwm: None,
                min_running_pwm: None,
            }],
            nvidia: Vec::new(),
            tuning: Default::default(),
        };

        let sim = simulate_config(
            "poll-1500",
            Some(&header),
            &samples,
            &cfg,
            &AnalysisOptions::default(),
        )
        .unwrap();
        assert_eq!(sim.fans[0].fail_safe_ticks, 0);
        assert_eq!(sim.fans[0].behavior.samples, 5); // 0.0, 1.5, 3.0, 4.5, 6.0
        assert_eq!(sim.fans[0].emergency_bypass_ticks, 1); // caught 96 C at t=3.0 on index 3
        assert_eq!(sim.fans[0].behavior.max_pwm, 255);
    }
}
