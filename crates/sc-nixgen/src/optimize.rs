use clap::ValueEnum;
use sc_core::config::{Config, CurvePoint, FanPosition, SensorCurve};
use sc_core::ipc::TuningResponse;

/// Curve and daemon optimization profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OptimizationProfile {
    /// Stay quiet through short desktop/Zen bursts using measured knees,
    /// thermal-inertia smoothing, spin-up dwell, slew limiting, and raw
    /// emergency bypass.
    Quiet,
    /// Responsive curve keeping derivative boost and zero smoothing/dwell while
    /// still leveraging measured RPM floors, noise-derived hysteresis, power
    /// coupling, and strict knees.
    Balanced,
}

/// Optimized per-sensor smoothing and emergency bypass parameters.
pub struct OptimizedSensor {
    pub name: String,
    pub smoothing_tau_s: f64,
    pub emergency_temp_c: Option<f64>,
}

/// An optimized fan configuration produced from tuning data.
pub struct OptimizedFan {
    pub name: String,
    pub sensors: Vec<String>,
    pub curve: Vec<CurvePoint>,
    pub sensor_curves: Vec<SensorCurve>,
    pub spin_up_dwell_s: f64,
    pub max_pwm_step_per_sec: f64,
    pub min_start_pwm: Option<u8>,
    pub min_running_pwm: Option<u8>,
}

/// Result of optimization: per-sensor and per-fan entries plus global knobs.
pub struct OptimizedConfig {
    pub sensors: Vec<OptimizedSensor>,
    pub fans: Vec<OptimizedFan>,
    pub has_tuning_data: bool,
    /// Sensor hysteresis (°C) for the generated config.
    pub hysteresis: u32,
    /// Whether proactive derivative boost is enabled.
    pub derivative_enabled: bool,
}

/// Default hysteresis when no benchmark residual noise SD is recorded.
const BALANCED_DEFAULT_HYSTERESIS_C: u32 = 3;
const QUIET_DEFAULT_HYSTERESIS_C: u32 = 4;

/// PWM a generated curve commands at its bottom when no `fan_curves` profile
/// was measured: direct coolers keep spinning, case fans may stop.
pub fn floor_pwm(position: &FanPosition) -> u8 {
    match position {
        FanPosition::CpuCooler | FanPosition::GpuCooler => 30,
        _ => 0,
    }
}

/// Default thermal profiles per sensor type: `(t_fanon, t_target, t_throttle)`.
fn sensor_thermal_profile(sensor_name: &str, profile: OptimizationProfile) -> (f64, f64, f64) {
    let lower = sensor_name.to_ascii_lowercase();
    if lower.starts_with("cpu") {
        match profile {
            OptimizationProfile::Quiet => (55.0, 82.0, 95.0),
            OptimizationProfile::Balanced => {
                if lower.contains("ccd") {
                    (45.0, 78.0, 95.0)
                } else {
                    (45.0, 80.0, 95.0)
                }
            }
        }
    } else if lower.starts_with("gpu") {
        match profile {
            OptimizationProfile::Quiet => {
                if lower.contains("junction") {
                    (55.0, 90.0, 110.0)
                } else if lower.contains("mem") {
                    (55.0, 85.0, 100.0)
                } else {
                    (50.0, 80.0, 100.0)
                }
            }
            OptimizationProfile::Balanced => {
                if lower.contains("junction") {
                    (50.0, 90.0, 110.0)
                } else if lower.contains("mem") {
                    (50.0, 85.0, 100.0)
                } else {
                    (45.0, 80.0, 100.0)
                }
            }
        }
    } else if lower.contains("systin") || lower.contains("motherboard") {
        match profile {
            OptimizationProfile::Quiet => (38.0, 46.0, 52.0),
            OptimizationProfile::Balanced => (35.0, 45.0, 55.0),
        }
    } else {
        match profile {
            OptimizationProfile::Quiet => (42.0, 70.0, 90.0),
            OptimizationProfile::Balanced => (40.0, 70.0, 90.0),
        }
    }
}

fn has_any_tuning(tuning: &TuningResponse) -> bool {
    !tuning.coupling_matrix.is_empty()
        || !tuning.load_profiles.is_empty()
        || !tuning.fan_curves.is_empty()
        || !tuning.idle_baselines.is_empty()
        || !tuning.power_couplings.is_empty()
        || !tuning.speed_sweeps.is_empty()
}

/// Generate optimized fan and quiet-hold daemon configurations from tuning data.
pub fn optimize_config(
    config: &Config,
    tuning: Option<&TuningResponse>,
    coupling_threshold: f64,
    profile: OptimizationProfile,
) -> OptimizedConfig {
    let tuning = match tuning {
        Some(t) if has_any_tuning(t) => t,
        _ => {
            return OptimizedConfig {
                sensors: config
                    .sensors
                    .iter()
                    .map(|s| OptimizedSensor {
                        name: s.name.clone(),
                        smoothing_tau_s: s.smoothing_tau_s,
                        emergency_temp_c: s.emergency_temp_c,
                    })
                    .collect(),
                fans: config
                    .fans
                    .iter()
                    .map(|f| OptimizedFan {
                        name: f.name.clone(),
                        sensors: f.sensors.clone(),
                        curve: f.curve.clone(),
                        sensor_curves: f.sensor_curves.clone(),
                        spin_up_dwell_s: f.spin_up_dwell_s,
                        max_pwm_step_per_sec: f.max_pwm_step_per_sec,
                        min_start_pwm: f.min_start_pwm,
                        min_running_pwm: f.min_running_pwm,
                    })
                    .collect(),
                has_tuning_data: false,
                hysteresis: config.hysteresis,
                derivative_enabled: config.derivative.enabled,
            };
        }
    };

    let max_noise_sd = tuning
        .idle_baselines
        .iter()
        .filter_map(|b| b.residual_noise_c)
        .filter(|s| s.is_finite() && *s > 0.0)
        .reduce(f64::max);

    let derived_hysteresis = match profile {
        OptimizationProfile::Quiet => max_noise_sd
            .map_or(QUIET_DEFAULT_HYSTERESIS_C, |sd| (2.5 * sd).ceil() as u32)
            .clamp(3, 8),
        OptimizationProfile::Balanced => max_noise_sd
            .map_or(BALANCED_DEFAULT_HYSTERESIS_C, |sd| (2.0 * sd).ceil() as u32)
            .clamp(3, 6),
    };

    let cpu_tjmax_clamped = is_cpu_tjmax_clamped(tuning);

    let sensors: Vec<OptimizedSensor> = config
        .sensors
        .iter()
        .map(|s| match profile {
            OptimizationProfile::Balanced => OptimizedSensor {
                name: s.name.clone(),
                smoothing_tau_s: s.smoothing_tau_s,
                emergency_temp_c: s.emergency_temp_c,
            },
            OptimizationProfile::Quiet => {
                let lower = s.name.to_ascii_lowercase();
                let smoothing_tau_s = if lower.starts_with("cpu") {
                    measured_sensor_tau_s(tuning, &s.name)
                        .map(|tau| (tau * 0.5).clamp(8.0, 25.0))
                        .unwrap_or(15.0)
                } else if lower.starts_with("gpu") {
                    8.0
                } else {
                    4.0
                };
                let emergency_temp_c = if lower.starts_with("cpu") {
                    if cpu_tjmax_clamped {
                        Some(95.5)
                    } else {
                        Some(93.0)
                    }
                } else if lower.starts_with("gpu") {
                    if lower.contains("junction") {
                        Some(102.0)
                    } else if lower.contains("mem") {
                        Some(94.0)
                    } else {
                        Some(90.0)
                    }
                } else {
                    Some(85.0)
                };
                OptimizedSensor {
                    name: s.name.clone(),
                    smoothing_tau_s,
                    emergency_temp_c,
                }
            }
        })
        .collect();

    let fans = config
        .fans
        .iter()
        .map(|fan_config| {
            let is_direct = matches!(
                fan_config.topology.position,
                FanPosition::CpuCooler | FanPosition::GpuCooler
            );

            // Significant cooling couplings (negative beta = fan cools sensor).
            let mut coupled_sensors: Vec<(String, f64, f64)> = tuning
                .coupling_matrix
                .iter()
                .filter(|e| e.fan == fan_config.name && e.beta < -coupling_threshold)
                .map(|e| (e.sensor.clone(), e.beta, e.r_squared))
                .collect();
            coupled_sensors.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));

            let coupled_or_original: Vec<String> = if coupled_sensors.is_empty() {
                fan_config.sensors.clone()
            } else {
                coupled_sensors.iter().map(|(s, _, _)| s.clone()).collect()
            };

            let mut needed_sensors: Vec<String> = Vec::new();
            for lp in &tuning.load_profiles {
                if lp.needed_fans.contains(&fan_config.name) {
                    for s in &lp.sensors {
                        if !needed_sensors.contains(s) {
                            needed_sensors.push(s.clone());
                        }
                    }
                }
            }
            let rank = |s: &String| {
                coupled_sensors
                    .iter()
                    .position(|(c, _, _)| c == s)
                    .unwrap_or(usize::MAX)
            };
            needed_sensors.sort_by_key(rank);

            let reserve = !tuning.load_profiles.is_empty() && needed_sensors.is_empty();
            let mut fan_sensors = if needed_sensors.is_empty() {
                coupled_or_original
            } else {
                needed_sensors
            };

            // Quiet mode: deduplicate spiky single-CCD sensors when `cpu` (Tctl) is present.
            if profile == OptimizationProfile::Quiet && fan_sensors.iter().any(|s| s == "cpu") {
                fan_sensors.retain(|s| !s.starts_with("cpu_ccd"));
            }

            // Resolve measured floor / start / running PWM from `fan_curves`.
            let (floor, min_start_pwm, min_running_pwm) =
                resolved_fan_limits(fan_config, tuning, is_direct);

            let curve_for = |sensor: &str| {
                let load_prefix = if sensor.starts_with("cpu") {
                    Some("cpu")
                } else if sensor.starts_with("gpu") {
                    Some("gpu")
                } else {
                    None
                };
                let needed_for_load = load_prefix.is_some_and(|load| {
                    tuning
                        .load_profiles
                        .iter()
                        .any(|lp| lp.load == load && lp.needed_fans.contains(&fan_config.name))
                });
                let is_reserve_sensor =
                    reserve || (!tuning.load_profiles.is_empty() && !needed_for_load);

                if is_reserve_sensor {
                    return generate_reserve_curve_for(sensor, floor, is_direct, profile);
                }

                let (base_t_fanon, t_target, t_throttle) = sensor_thermal_profile(sensor, profile);
                let direct_t_fanon = if profile == OptimizationProfile::Quiet {
                    let idle = sensor_idle_c(tuning, sensor);
                    idle.map_or(base_t_fanon, |t| {
                        base_t_fanon.max((t + 4.0).min(t_target - 10.0))
                    })
                } else {
                    base_t_fanon
                };

                // Separate needed case fans from direct coolers on CPU sensors.
                let t_fanon = if profile == OptimizationProfile::Quiet
                    && !is_direct
                    && sensor.starts_with("cpu")
                {
                    (direct_t_fanon + 10.0)
                        .max(t_target - 6.0)
                        .min(t_throttle - 8.0)
                } else {
                    direct_t_fanon
                };

                if let Some(knee_raw) =
                    measured_knee_pwm(tuning, &fan_config.name, load_prefix, profile)
                {
                    let knee = knee_raw.max(floor.saturating_add(10));
                    let gamma = match profile {
                        OptimizationProfile::Quiet => 2.0,
                        OptimizationProfile::Balanced => 1.5,
                    };
                    return generate_knee_plateau_curve(t_fanon, t_throttle, floor, knee, gamma);
                }

                let beta = coupled_sensors
                    .iter()
                    .find(|(s, _, _)| s == sensor)
                    .map_or(0.0, |(_, b, _)| b.abs());
                let power_effective = load_prefix.is_some_and(|load| {
                    tuning.power_couplings.iter().any(|p| {
                        p.fan == fan_config.name && p.load == load && p.watts_per_10_pwm > 0.5
                    })
                });
                let gamma = match profile {
                    OptimizationProfile::Quiet => 2.0,
                    OptimizationProfile::Balanced => {
                        if power_effective {
                            effectiveness_to_gamma(beta).max(1.5)
                        } else {
                            effectiveness_to_gamma(beta)
                        }
                    }
                };
                generate_urgency_curve_from_range(t_fanon, t_throttle, floor, gamma)
            };

            let primary_sensor = fan_sensors.first().cloned().unwrap_or_default();
            let curve = curve_for(&primary_sensor);
            let sensor_curves = fan_sensors
                .iter()
                .skip(1)
                .filter_map(|s| {
                    let c = curve_for(s);
                    let same = c.len() == curve.len()
                        && c.iter()
                            .zip(&curve)
                            .all(|(a, b)| a.temp == b.temp && a.pwm == b.pwm);
                    (!same).then(|| SensorCurve {
                        sensor: s.clone(),
                        curve: c,
                    })
                })
                .collect();

            let (spin_up_dwell_s, max_pwm_step_per_sec) = match profile {
                OptimizationProfile::Quiet => {
                    if is_direct {
                        (12.0, 8.0)
                    } else if reserve {
                        (30.0, 4.0)
                    } else {
                        (25.0, 5.0)
                    }
                }
                OptimizationProfile::Balanced => {
                    (fan_config.spin_up_dwell_s, fan_config.max_pwm_step_per_sec)
                }
            };

            OptimizedFan {
                name: fan_config.name.clone(),
                sensors: fan_sensors,
                curve,
                sensor_curves,
                spin_up_dwell_s,
                max_pwm_step_per_sec,
                min_start_pwm,
                min_running_pwm,
            }
        })
        .collect();

    OptimizedConfig {
        sensors,
        fans,
        has_tuning_data: true,
        hysteresis: config.hysteresis.max(derived_hysteresis),
        derivative_enabled: match profile {
            OptimizationProfile::Quiet => false,
            OptimizationProfile::Balanced => config.derivative.enabled,
        },
    }
}

fn resolved_fan_limits(
    fan_config: &sc_core::config::FanConfig,
    tuning: &TuningResponse,
    is_direct: bool,
) -> (u8, Option<u8>, Option<u8>) {
    if let Some(rpm_profile) = tuning.fan_curves.iter().find(|p| p.fan == fan_config.name) {
        let min_run = rpm_profile.min_running_pwm.filter(|&p| p >= 1);
        let floor = if is_direct {
            rpm_profile
                .min_running_pwm
                .or(rpm_profile.start_pwm)
                .unwrap_or(30)
                .max(20)
        } else if rpm_profile.supports_zero_rpm {
            0
        } else {
            rpm_profile.min_running_pwm.unwrap_or(30)
        };
        let start = rpm_profile
            .start_pwm
            .filter(|&p| p >= 1 && (floor == 0 || p > floor))
            .map(|s| min_run.map_or(s, |mr| s.max(mr)));
        (floor, start, min_run)
    } else {
        (
            floor_pwm(&fan_config.topology.position),
            fan_config.min_start_pwm,
            fan_config.min_running_pwm,
        )
    }
}

fn is_cpu_tjmax_clamped(tuning: &TuningResponse) -> bool {
    let sweep_hot = tuning.speed_sweeps.iter().any(|sw| {
        sw.load == "cpu"
            && sw
                .points
                .iter()
                .max_by_key(|p| p.pwm)
                .is_some_and(|p| p.temps_c.values().any(|&t| t >= 93.0))
    });
    if sweep_hot {
        return true;
    }
    let has_cpu_power = tuning
        .power_couplings
        .iter()
        .any(|p| p.load == "cpu" && p.watts_per_10_pwm > 0.5);
    let max_cpu_temp_beta = tuning
        .coupling_matrix
        .iter()
        .filter(|e| e.sensor.starts_with("cpu"))
        .map(|e| e.beta.abs())
        .fold(0.0f64, f64::max);
    has_cpu_power && max_cpu_temp_beta < 0.3
}

fn measured_sensor_tau_s(tuning: &TuningResponse, sensor: &str) -> Option<f64> {
    let taus: Vec<f64> = tuning
        .step_responses
        .iter()
        .filter(|s| s.sensor == sensor)
        .filter_map(|s| {
            s.tau_secs
                .or_else(|| (s.tau_ticks > 0.0).then_some(s.tau_ticks * 2.0))
        })
        .filter(|t| t.is_finite() && *t > 0.0)
        .collect();
    (!taus.is_empty()).then(|| taus.iter().sum::<f64>() / taus.len() as f64)
}

fn sensor_idle_c(tuning: &TuningResponse, sensor: &str) -> Option<f64> {
    let b = tuning.idle_baselines.iter().find(|b| b.sensor == sensor)?;
    b.quiet_idle_c
        .filter(|t| t.is_finite() && *t > 0.0)
        .or_else(|| {
            (b.cooled_idle_c.is_finite() && b.cooled_idle_c > 0.0).then_some(b.cooled_idle_c)
        })
}

fn measured_knee_pwm(
    tuning: &TuningResponse,
    fan_name: &str,
    load_prefix: Option<&str>,
    profile: OptimizationProfile,
) -> Option<u8> {
    let load = load_prefix?;
    let sweep = tuning
        .speed_sweeps
        .iter()
        .find(|s| s.load == load && s.fans.iter().any(|f| f == fan_name))?;
    match profile {
        OptimizationProfile::Quiet => sweep.quiet_knee_pwm,
        OptimizationProfile::Balanced => sweep.knee_pwm,
    }
}

/// Map coupling effectiveness to curve shape exponent.
///
/// - High effectiveness (|beta| > 1.0): gamma = 1.5 (convex, gentle ramp — fan is effective)
/// - Medium effectiveness (0.3-1.0): gamma = 1.0 → 1.5
/// - Low effectiveness (< 0.3): gamma = 1.0 (linear)
fn effectiveness_to_gamma(beta_abs: f64) -> f64 {
    if beta_abs > 1.0 {
        1.5
    } else if beta_abs >= 0.3 {
        1.0 + (beta_abs - 0.3) / 0.7 * 0.5
    } else {
        1.0
    }
}

/// Generate a 7-point urgency-normalized curve from `t_fanon` to `t_throttle`.
fn generate_urgency_curve_from_range(
    t_fanon: f64,
    t_throttle: f64,
    floor: u8,
    gamma: f64,
) -> Vec<CurvePoint> {
    let pwm_min = f64::from(floor);
    let urgency_levels: &[f64] = &[0.0, 0.15, 0.35, 0.55, 0.75, 0.90, 1.0];
    let raw: Vec<CurvePoint> = urgency_levels
        .iter()
        .map(|&u| {
            let temp = t_fanon + u * (t_throttle - t_fanon);
            let pwm_factor = u.powf(gamma);
            let pwm = pwm_min + pwm_factor * (255.0 - pwm_min);
            CurvePoint {
                temp: temp.round() as u32,
                pwm: pwm.round().clamp(0.0, 255.0) as u8,
            }
        })
        .collect();
    dedup_curve_points(raw)
}

/// Generate a convex curve ramping from `floor` at `t_fanon` up to the measured
/// `knee_pwm` plateau at `t_throttle - 5`, with a narrow emergency escape ramp
/// from `t_throttle - 4` to `255` at `t_throttle`.
fn generate_knee_plateau_curve(
    t_fanon: f64,
    t_throttle: f64,
    floor: u8,
    knee_pwm: u8,
    gamma: f64,
) -> Vec<CurvePoint> {
    let t_plateau = (t_throttle - 5.0).max(t_fanon + 4.0);
    let pwm_min = f64::from(floor);
    let pwm_knee = f64::from(knee_pwm.max(floor));
    let mut points: Vec<CurvePoint> = [0.0, 0.25, 0.50, 0.75, 1.0]
        .iter()
        .map(|&u| {
            let temp = t_fanon + u * (t_plateau - t_fanon);
            let pwm = pwm_min + u.powf(gamma) * (pwm_knee - pwm_min);
            CurvePoint {
                temp: temp.round() as u32,
                pwm: pwm.round().clamp(0.0, 255.0) as u8,
            }
        })
        .collect();

    let t_escape_start = (t_throttle - 4.0).round() as u32;
    let t_max = t_throttle.round() as u32;
    if t_escape_start > points.last().map_or(0, |p| p.temp) && t_escape_start < t_max {
        points.push(CurvePoint {
            temp: t_escape_start,
            pwm: knee_pwm.max(floor),
        });
    }
    points.push(CurvePoint {
        temp: t_max,
        pwm: 255,
    });
    dedup_curve_points(points)
}

/// Reserve curve for a fan not needed by a load.
///
/// In `Quiet` mode, reserve case fans hold their floor through `85 °C` on CPU
/// (ramping `85 -> 95 °C` soak), ramp smoothly `55 -> 85 °C` on GPU edge, and
/// `38 -> 52 °C` on chassis ambient (`SYSTIN`/`Motherboard`).
fn generate_reserve_curve_for(
    sensor: &str,
    floor: u8,
    is_direct: bool,
    profile: OptimizationProfile,
) -> Vec<CurvePoint> {
    let lower = sensor.to_ascii_lowercase();
    let (start_t, end_t) = match profile {
        OptimizationProfile::Quiet if !is_direct => {
            if lower.starts_with("cpu") {
                (85, 95)
            } else if lower.starts_with("gpu")
                && !lower.contains("junction")
                && !lower.contains("mem")
            {
                (55, 85)
            } else if lower.contains("systin") || lower.contains("motherboard") {
                (38, 52)
            } else {
                let (_, t_target, t_throttle) = sensor_thermal_profile(sensor, profile);
                (t_target.round() as u32, t_throttle.round() as u32)
            }
        }
        _ => {
            let (_, t_target, t_throttle) = sensor_thermal_profile(sensor, profile);
            (t_target.round() as u32, t_throttle.round() as u32)
        }
    };
    vec![
        CurvePoint {
            temp: start_t,
            pwm: floor,
        },
        CurvePoint {
            temp: end_t.max(start_t + 1),
            pwm: 255,
        },
    ]
}

fn dedup_curve_points(points: Vec<CurvePoint>) -> Vec<CurvePoint> {
    let mut out: Vec<CurvePoint> = Vec::with_capacity(points.len());
    for pt in points {
        if let Some(last) = out.last_mut() {
            if pt.temp == last.temp {
                last.pwm = last.pwm.max(pt.pwm);
                continue;
            }
            if pt.temp < last.temp {
                continue;
            }
            let pwm = pt.pwm.max(last.pwm);
            out.push(CurvePoint { temp: pt.temp, pwm });
        } else {
            out.push(pt);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::config::{
        AirflowDirection, DerivativeConfig, FanConfig, FanTopology, SensorConfig,
    };
    use sc_core::ipc::{
        FanRpmProfile, LoadProfile, PowerCouplingEntry, SensorBaseline, SpeedSweepPoint,
        SpeedSweepResult, StepResponseEntry,
    };

    fn test_topology() -> FanTopology {
        FanTopology {
            position: FanPosition::Front,
            direction: AirflowDirection::Intake,
            group: None,
        }
    }

    fn make_fan(name: &str, position: FanPosition, sensors: Vec<&str>) -> FanConfig {
        FanConfig {
            sensor_curves: Vec::new(),
            name: name.into(),
            hwmon: "nct6799".into(),
            pwm_index: 1,
            hwmon_instance: None,
            topology: FanTopology {
                position,
                direction: AirflowDirection::Intake,
                group: None,
            },
            sensors: sensors.into_iter().map(str::to_owned).collect(),
            curve: vec![
                CurvePoint { temp: 45, pwm: 30 },
                CurvePoint { temp: 85, pwm: 200 },
            ],
            spin_up_dwell_s: 0.0,
            max_pwm_step_per_sec: 0.0,
            min_start_pwm: None,
            min_running_pwm: None,
        }
    }

    fn make_sensor(name: &str) -> SensorConfig {
        SensorConfig {
            name: name.into(),
            hwmon: "k10temp".into(),
            index: 1,
            hwmon_instance: None,
            smoothing_tau_s: 0.0,
            emergency_temp_c: None,
        }
    }

    fn empty_tuning() -> TuningResponse {
        TuningResponse {
            coupling_matrix: vec![],
            step_responses: vec![],
            cross_correlations: vec![],
            thermal_integrals: vec![],
            load_profiles: vec![],
            fan_curves: vec![],
            idle_baselines: vec![],
            power_couplings: vec![],
            speed_sweeps: vec![],
        }
    }

    #[test]
    fn gamma_effectiveness_buckets() {
        assert!((effectiveness_to_gamma(1.5) - 1.5).abs() < 0.01);
        assert!((effectiveness_to_gamma(0.65) - 1.25).abs() < 0.01);
        assert!((effectiveness_to_gamma(0.15) - 1.0).abs() < 0.01);
        assert!((effectiveness_to_gamma(0.0) - 1.0).abs() < 0.01);
    }

    #[test]
    fn urgency_curve_properties() {
        let curve = generate_urgency_curve_from_range(45.0, 95.0, 30, 1.0);
        assert_eq!(curve.len(), 7);
        assert_eq!(curve[0].temp, 45);
        assert_eq!(curve[0].pwm, 30);
        assert_eq!(curve[6].temp, 95);
        assert_eq!(curve[6].pwm, 255);

        let convex = generate_urgency_curve_from_range(45.0, 95.0, 0, 1.5);
        let linear = generate_urgency_curve_from_range(45.0, 95.0, 0, 1.0);
        assert!(convex[3].pwm <= linear[3].pwm);
    }

    #[test]
    fn optimize_without_tuning_keeps_original() {
        let config = Config {
            hysteresis: 0,
            poll_interval_ms: 2000,
            derivative: DerivativeConfig {
                enabled: true,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![make_sensor("cpu")],
            fans: vec![make_fan("fan", FanPosition::Front, vec!["cpu"])],
            nvidia: vec![],
            tuning: Default::default(),
        };

        let result = optimize_config(&config, None, 0.1, OptimizationProfile::Quiet);
        assert!(!result.has_tuning_data);
        assert_eq!(result.fans[0].curve[0].pwm, 30);
        assert_eq!(result.fans[0].curve[1].pwm, 200);
    }

    #[test]
    fn balanced_load_profiles_link_only_needed_fans() {
        let mut config = Config {
            hysteresis: 0,
            poll_interval_ms: 2000,
            derivative: DerivativeConfig {
                enabled: true,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![
                make_sensor("cpu"),
                make_sensor("gpu_edge"),
                make_sensor("gpu_junction"),
            ],
            fans: vec![
                make_fan("front", FanPosition::Front, vec!["cpu"]),
                make_fan("rear", FanPosition::Rear, vec!["cpu", "gpu_edge"]),
            ],
            nvidia: vec![],
            tuning: Default::default(),
        };
        config.fans[1].topology = test_topology();

        let mut tuning = empty_tuning();
        tuning.load_profiles = vec![
            LoadProfile {
                load: "cpu".into(),
                sensors: vec!["cpu".into()],
                needed_fans: vec![],
            },
            LoadProfile {
                load: "gpu".into(),
                sensors: vec!["gpu_edge".into(), "gpu_junction".into()],
                needed_fans: vec!["rear".into()],
            },
        ];

        let result = optimize_config(&config, Some(&tuning), 0.1, OptimizationProfile::Balanced);
        assert!(result.has_tuning_data);
        assert_eq!(result.fans[0].sensors, vec!["cpu"]);
        assert_eq!(result.fans[0].curve[0].pwm, 0);
        assert_eq!(result.fans[0].curve[0].temp, 80);
        assert_eq!(result.fans[1].sensors, vec!["gpu_edge", "gpu_junction"]);
        assert_eq!(result.fans[1].sensor_curves.len(), 1);
        assert_eq!(result.fans[1].sensor_curves[0].sensor, "gpu_junction");
        assert_eq!(result.hysteresis, 3);
    }

    #[test]
    fn quiet_profile_calibrates_zen5_tjmax_clamped_cooler_and_case_fans() {
        let config = Config {
            hysteresis: 0,
            poll_interval_ms: 2000,
            derivative: DerivativeConfig {
                enabled: true,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![
                make_sensor("cpu"),
                make_sensor("cpu_ccd1"),
                make_sensor("cpu_ccd2"),
            ],
            fans: vec![
                make_fan(
                    "cpu_fan",
                    FanPosition::CpuCooler,
                    vec!["cpu", "cpu_ccd1", "cpu_ccd2"],
                ),
                make_fan("front", FanPosition::Front, vec!["cpu", "cpu_ccd1"]),
                make_fan("top", FanPosition::Top, vec!["cpu"]),
            ],
            nvidia: vec![],
            tuning: Default::default(),
        };

        let mut tuning = empty_tuning();
        tuning.load_profiles = vec![LoadProfile {
            load: "cpu".into(),
            sensors: vec!["cpu".into(), "cpu_ccd1".into(), "cpu_ccd2".into()],
            needed_fans: vec!["cpu_fan".into(), "front".into()],
        }];
        tuning.idle_baselines = vec![SensorBaseline {
            sensor: "cpu".into(),
            cooled_idle_c: 58.0,
            quiet_idle_c: Some(62.0),
            residual_noise_c: Some(1.8),
        }];
        tuning.power_couplings = vec![PowerCouplingEntry {
            fan: "cpu_fan".into(),
            load: "cpu".into(),
            watts_per_10_pwm: 2.1,
            r_squared: 0.91,
        }];
        tuning.fan_curves = vec![
            FanRpmProfile {
                fan: "cpu_fan".into(),
                start_pwm: Some(35),
                min_running_pwm: Some(25),
                supports_zero_rpm: false,
                max_rpm: 2100,
                points: vec![],
            },
            FanRpmProfile {
                fan: "front".into(),
                start_pwm: Some(45),
                min_running_pwm: Some(30),
                supports_zero_rpm: true,
                max_rpm: 1500,
                points: vec![],
            },
            FanRpmProfile {
                fan: "top".into(),
                start_pwm: Some(45),
                min_running_pwm: Some(30),
                supports_zero_rpm: true,
                max_rpm: 1400,
                points: vec![],
            },
        ];
        tuning.step_responses = vec![StepResponseEntry {
            fan: "cpu_fan".into(),
            sensor: "cpu".into(),
            gain_k: -0.02,
            tau_ticks: 16.0,
            tau_secs: Some(32.0),
            n_events: 4,
        }];
        tuning.speed_sweeps = vec![SpeedSweepResult {
            load: "cpu".into(),
            fans: vec!["cpu_fan".into(), "front".into()],
            points: vec![SpeedSweepPoint {
                pwm: 255,
                fan_rpms: vec![2100, 1500],
                temps_c: std::collections::BTreeMap::from([("cpu".into(), 94.5)]),
                power_w: Some(200.0),
                device_powers_w: vec![Some(200.0)],
                mean_freq_mhz: Some(5100.0),
            }],
            knee_pwm: Some(155),
            quiet_knee_pwm: Some(115),
        }];

        let opt = optimize_config(&config, Some(&tuning), 0.02, OptimizationProfile::Quiet);
        assert!(!opt.derivative_enabled);
        assert_eq!(opt.hysteresis, 5); // ceil(2.5 * 1.8) = 5

        let cpu_sensor = opt.sensors.iter().find(|s| s.name == "cpu").unwrap();
        assert!((cpu_sensor.smoothing_tau_s - 16.0).abs() < 0.01); // 32 * 0.5
        assert_eq!(cpu_sensor.emergency_temp_c, Some(95.5));

        let cooler = opt.fans.iter().find(|f| f.name == "cpu_fan").unwrap();
        assert_eq!(cooler.sensors, vec!["cpu"]); // CCDs deduplicated
        assert!(cooler.curve[0].temp >= 66); // idle 62 + 4
        assert_eq!(cooler.curve[0].pwm, 25); // measured min_running_pwm
        assert!(cooler
            .curve
            .iter()
            .filter(|p| p.temp <= 90)
            .all(|p| p.pwm <= 115));
        assert_eq!(cooler.curve.last().unwrap().temp, 95);
        assert_eq!(cooler.curve.last().unwrap().pwm, 255);
        assert_eq!(cooler.spin_up_dwell_s, 12.0);
        assert_eq!(cooler.max_pwm_step_per_sec, 8.0);
        assert_eq!(cooler.min_start_pwm, Some(35));
        assert_eq!(cooler.min_running_pwm, Some(25));

        let needed_case = opt.fans.iter().find(|f| f.name == "front").unwrap();
        assert!(needed_case.curve[0].temp >= 76); // direct 66 + 10
        assert_eq!(needed_case.curve[0].pwm, 0);
        assert_eq!(needed_case.min_start_pwm, Some(45));
        assert_eq!(needed_case.min_running_pwm, Some(30));
        assert_eq!(needed_case.spin_up_dwell_s, 25.0);

        let reserve_case = opt.fans.iter().find(|f| f.name == "top").unwrap();
        assert_eq!(reserve_case.curve[0].temp, 85); // holds 0 PWM through 85 C
        assert_eq!(reserve_case.curve[0].pwm, 0);
        assert_eq!(reserve_case.curve[1].temp, 95);
        assert_eq!(reserve_case.spin_up_dwell_s, 30.0);
    }

    #[test]
    fn high_running_floor_with_measured_knee_does_not_panic() {
        let config = Config {
            poll_interval_ms: 2000,
            hysteresis: 3,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "cpu".into(),
                hwmon: "k10temp".into(),
                hwmon_instance: None,
                index: 1,
                smoothing_tau_s: 0.0,
                emergency_temp_c: None,
            }],
            fans: vec![FanConfig {
                name: "cpu_fan".into(),
                hwmon: "nct6799".into(),
                hwmon_instance: None,
                pwm_index: 2,
                sensors: vec!["cpu".into()],
                curve: vec![
                    CurvePoint { temp: 40, pwm: 30 },
                    CurvePoint { temp: 95, pwm: 255 },
                ],
                sensor_curves: Vec::new(),
                topology: FanTopology {
                    position: FanPosition::CpuCooler,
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

        let mut tuning = empty_tuning();
        tuning.coupling_matrix = vec![sc_core::ipc::CouplingEntry {
            fan: "cpu_fan".into(),
            sensor: "cpu".into(),
            beta: -1.5,
            r_squared: 0.9,
        }];
        tuning.load_profiles = vec![LoadProfile {
            load: "cpu".into(),
            sensors: vec!["cpu".into()],
            needed_fans: vec!["cpu_fan".into()],
        }];
        tuning.fan_curves = vec![FanRpmProfile {
            fan: "cpu_fan".into(),
            supports_zero_rpm: false,
            start_pwm: Some(255),
            min_running_pwm: Some(235),
            max_rpm: 2000,
            points: Vec::new(),
        }];
        tuning.speed_sweeps = vec![SpeedSweepResult {
            load: "cpu".into(),
            fans: vec!["cpu_fan".into()],
            points: Vec::new(),
            knee_pwm: Some(180),
            quiet_knee_pwm: Some(150),
        }];

        let opt = optimize_config(&config, Some(&tuning), 0.02, OptimizationProfile::Quiet);
        let cooler = &opt.fans[0];
        assert_eq!(cooler.curve[0].pwm, 235);
        assert_eq!(cooler.curve.last().unwrap().pwm, 255);
        assert!(cooler
            .curve
            .windows(2)
            .all(|w| w[0].temp < w[1].temp && w[0].pwm <= w[1].pwm));
    }

    #[test]
    fn measured_knee_above_220_is_preserved_without_lowering() {
        let config = Config {
            poll_interval_ms: 2000,
            hysteresis: 3,
            derivative: DerivativeConfig {
                enabled: false,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "cpu".into(),
                hwmon: "k10temp".into(),
                hwmon_instance: None,
                index: 1,
                smoothing_tau_s: 0.0,
                emergency_temp_c: None,
            }],
            fans: vec![FanConfig {
                name: "cpu_fan".into(),
                hwmon: "nct6799".into(),
                hwmon_instance: None,
                pwm_index: 2,
                sensors: vec!["cpu".into()],
                curve: vec![
                    CurvePoint { temp: 40, pwm: 30 },
                    CurvePoint { temp: 95, pwm: 255 },
                ],
                sensor_curves: Vec::new(),
                topology: FanTopology {
                    position: FanPosition::CpuCooler,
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

        let mut tuning = empty_tuning();
        tuning.coupling_matrix = vec![sc_core::ipc::CouplingEntry {
            fan: "cpu_fan".into(),
            sensor: "cpu".into(),
            beta: -1.5,
            r_squared: 0.9,
        }];
        tuning.load_profiles = vec![LoadProfile {
            load: "cpu".into(),
            sensors: vec!["cpu".into()],
            needed_fans: vec!["cpu_fan".into()],
        }];
        tuning.speed_sweeps = vec![SpeedSweepResult {
            load: "cpu".into(),
            fans: vec!["cpu_fan".into()],
            points: Vec::new(),
            knee_pwm: Some(255),
            quiet_knee_pwm: Some(255),
        }];

        let opt = optimize_config(&config, Some(&tuning), 0.02, OptimizationProfile::Balanced);
        let plateau_pt = opt.fans[0]
            .curve
            .iter()
            .find(|p| p.temp == 90)
            .expect("expected 90 C plateau point");
        assert_eq!(plateau_pt.pwm, 255);
    }
}
