//! Pure, deterministic fan-control state machine shared by the live `sc` daemon
//! and offline counterfactual policy simulation (`sc analyze`).

use std::collections::{HashMap, HashSet, VecDeque};

use crate::config::{Config, DerivativeConfig, FanConfig};

/// Nominal poll interval (seconds) used to keep derivative boost accumulation
/// gain invariant to `dt_secs` while preserving the historic 2 s poll scaling
/// (`5.0` PWM per °C/s at 2 s = `2.5 * dt_secs`).
const NOMINAL_DERIVATIVE_GAIN_PER_SEC: f64 = 2.5;

/// Continuous cooling duration (seconds) before a latched rise gate closes
/// without having returned all the way to the fan's quiet floor.
const RISE_GATE_CLOSE_COOLING_SECS: f64 = 5.0;

/// Maximum time to hold a filtered temperature above an in-band drop.
const HYSTERESIS_HOLD_SECS: f64 = 10.0;

/// Duration (seconds) to hold a stopped fan at `min_start_pwm` when starting
/// out of 0 RPM.
const KICKSTART_HOLD_SECS: f64 = 2.0;

/// Single-tick temperature reading for one configured sensor.
#[derive(Debug, Clone, Copy)]
pub struct SensorReading {
    /// Raw temperature in °C, or `None` if unavailable/unreadable.
    pub temp_c: Option<f64>,
    /// True while this sensor's GPU is runtime-suspended (parked).
    pub parked: bool,
}

/// Inputs supplied to one `ControlEngine::step`.
#[derive(Debug)]
pub struct TickInput<'a> {
    /// Elapsed seconds since the previous tick (clamped `>= 0.0`).
    pub dt_secs: f64,
    /// Map from configured sensor name to its current reading.
    pub readings: &'a HashMap<String, SensorReading>,
}

/// Per-sensor state emitted by `ControlEngine::step`.
#[derive(Debug, Clone)]
pub struct SensorTickOutput {
    pub name: String,
    pub raw_temp_c: Option<f64>,
    pub filtered_temp_c: Option<f64>,
    pub effective_temp_c: Option<f64>,
    pub dt_per_sec: f64,
    pub emergency: bool,
    pub parked: bool,
}

/// Per-fan decision emitted by `ControlEngine::step`.
#[derive(Debug, Clone)]
pub struct FanTickOutput {
    pub name: String,
    pub base_pwm: u8,
    pub boost_applied: i16,
    pub desired_pwm: u8,
    pub target_pwm: u8,
    pub emergency_bypass: bool,
    pub dwell_holding: bool,
    pub fail_safe: bool,
}

/// Complete output of one control tick.
#[derive(Debug, Clone)]
pub struct TickOutput {
    pub sensors: Vec<SensorTickOutput>,
    pub fans: Vec<FanTickOutput>,
}

/// Tracks temperature readings over a rolling window in virtual seconds and
/// computes dT/dt via ordinary least-squares linear regression.
#[derive(Debug, Clone)]
pub struct DerivativeWindow {
    buffer: VecDeque<(f64, f64)>,
    window_size: usize,
}

impl DerivativeWindow {
    pub fn new(window_size: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(window_size),
            window_size,
        }
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    pub fn push(&mut self, time_s: f64, temp_c: f64) {
        if self.buffer.len() >= self.window_size {
            self.buffer.pop_front();
        }
        self.buffer.push_back((time_s, temp_c));
    }

    /// Rate of temperature change in °C/s using least-squares regression.
    pub fn dt_per_second(&self) -> f64 {
        if self.buffer.len() < 2 {
            return 0.0;
        }

        let t0 = self.buffer[0].0;
        let n = self.buffer.len() as f64;
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        let mut sum_xy = 0.0;
        let mut sum_xx = 0.0;

        for &(t, temp) in &self.buffer {
            let x = t - t0;
            sum_x += x;
            sum_y += temp;
            sum_xy += x * temp;
            sum_xx += x * x;
        }

        let denominator = n * sum_xx - sum_x * sum_x;
        if denominator.abs() < f64::EPSILON {
            return 0.0;
        }

        (n * sum_xy - sum_x * sum_y) / denominator
    }

    pub fn latest_temp(&self) -> Option<f64> {
        self.buffer.back().map(|&(_, t)| t)
    }
    #[cfg(test)]
    fn len(&self) -> usize {
        self.buffer.len()
    }
}

#[derive(Debug, Clone)]
struct SensorState {
    derivative: DerivativeWindow,
    filtered: Option<f64>,
    held: Option<f64>,
    hold_elapsed_s: f64,
    hold_roundoff_s: f64,
    emergency: bool,
}

impl SensorState {
    fn hold(&mut self, temp: f64, hysteresis: u32, dt: f64) -> f64 {
        if let Some(h) = self
            .held
            .filter(|&h| hysteresis > 0 && temp < h && h - temp <= f64::from(hysteresis))
        {
            // Count from the first falling tick, even across rebounds below h.
            if dt.is_finite() && dt > 0.0 {
                // Kahan summation keeps fractional polls (e.g. 50 × 0.2 s)
                // from delaying expiry by a full tick.
                let corrected = dt - self.hold_roundoff_s;
                let elapsed = self.hold_elapsed_s + corrected;
                self.hold_roundoff_s = (elapsed - self.hold_elapsed_s) - corrected;
                self.hold_elapsed_s = elapsed;
            }
            if self.hold_elapsed_s < HYSTERESIS_HOLD_SECS {
                return h;
            }
        }

        self.held = Some(temp);
        self.hold_elapsed_s = 0.0;
        self.hold_roundoff_s = 0.0;
        temp
    }
}

#[derive(Debug, Clone)]
struct FanState {
    derivative_boost: f64,
    smoothed_pwm: Option<f64>,
    rise_elapsed_s: f64,
    fall_elapsed_s: f64,
    rise_gate_open: bool,
    kickstart_remaining_s: f64,
}

/// Pure, wall-clock-free SmartCool control engine.
#[derive(Debug, Clone)]
pub struct ControlEngine {
    config: Config,
    elapsed_s: f64,
    sensors: Vec<SensorState>,
    fans: Vec<FanState>,
}

impl ControlEngine {
    pub fn new(config: Config) -> Self {
        let sensors = config
            .sensors
            .iter()
            .map(|_| SensorState {
                derivative: DerivativeWindow::new(config.derivative.window_size),
                filtered: None,
                held: None,
                hold_elapsed_s: 0.0,
                hold_roundoff_s: 0.0,
                emergency: false,
            })
            .collect();
        let fans = config
            .fans
            .iter()
            .map(|_| FanState {
                derivative_boost: 0.0,
                smoothed_pwm: None,
                rise_elapsed_s: 0.0,
                fall_elapsed_s: 0.0,
                rise_gate_open: false,
                kickstart_remaining_s: 0.0,
            })
            .collect();
        Self {
            config,
            elapsed_s: 0.0,
            sensors,
            fans,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Advance the controller by one tick and compute target PWMs for every fan.
    pub fn step(&mut self, input: &TickInput<'_>) -> TickOutput {
        let dt = input.dt_secs.max(0.0);
        self.elapsed_s += dt;

        let mut effective_temps: HashMap<String, f64> =
            HashMap::with_capacity(self.config.sensors.len());
        let mut derivatives: HashMap<String, f64> =
            HashMap::with_capacity(self.config.sensors.len());
        let mut emergencies: HashSet<String> = HashSet::new();
        let mut parked_set: HashSet<String> = HashSet::new();
        let mut sensor_outputs = Vec::with_capacity(self.config.sensors.len());

        for (cfg, state) in self.config.sensors.iter().zip(self.sensors.iter_mut()) {
            let reading = input
                .readings
                .get(&cfg.name)
                .copied()
                .unwrap_or(SensorReading {
                    temp_c: None,
                    parked: false,
                });

            if reading.parked {
                state.derivative.clear();
                state.filtered = None;
                state.held = None;
                state.hold_elapsed_s = 0.0;
                state.hold_roundoff_s = 0.0;
                state.emergency = false;
                parked_set.insert(cfg.name.clone());
                sensor_outputs.push(SensorTickOutput {
                    name: cfg.name.clone(),
                    raw_temp_c: None,
                    filtered_temp_c: None,
                    effective_temp_c: None,
                    dt_per_sec: 0.0,
                    emergency: false,
                    parked: true,
                });
                continue;
            }

            let valid_raw = reading
                .temp_c
                .filter(|&t| t.is_finite() && t > 0.0 && t <= 150.0);

            if let Some(raw) = valid_raw {
                state.derivative.push(self.elapsed_s, raw);
                let dt_per_sec = state.derivative.dt_per_second();

                if let Some(limit) = cfg.emergency_temp_c {
                    if raw >= limit {
                        state.emergency = true;
                    } else if raw < limit - f64::from(self.config.hysteresis) {
                        state.emergency = false;
                    }
                } else {
                    state.emergency = false;
                }

                // Always update EWMA and falling hysteresis from the thermal-mass
                // trajectory; never overwrite `filtered` or `held` with `raw` during
                // `emergency`, so a 1-tick PBO spike cannot pin EWMA high afterward.
                let filtered_val = match (state.filtered, cfg.smoothing_tau_s) {
                    (Some(prev), tau) if tau > 0.0 && dt > 0.0 => {
                        let alpha = 1.0 - (-dt / tau).exp();
                        prev + alpha * (raw - prev)
                    }
                    _ => raw,
                };
                state.filtered = Some(filtered_val);

                let held_val = state.hold(filtered_val, self.config.hysteresis, dt);

                let effective = if state.emergency {
                    emergencies.insert(cfg.name.clone());
                    raw.max(held_val)
                } else {
                    held_val
                };

                effective_temps.insert(cfg.name.clone(), effective);
                derivatives.insert(cfg.name.clone(), dt_per_sec);

                sensor_outputs.push(SensorTickOutput {
                    name: cfg.name.clone(),
                    raw_temp_c: Some(raw),
                    filtered_temp_c: Some(filtered_val),
                    effective_temp_c: Some(effective),
                    dt_per_sec,
                    emergency: state.emergency,
                    parked: false,
                });
            } else {
                sensor_outputs.push(SensorTickOutput {
                    name: cfg.name.clone(),
                    raw_temp_c: state.derivative.latest_temp(),
                    filtered_temp_c: state.filtered,
                    effective_temp_c: state.held,
                    dt_per_sec: state.derivative.dt_per_second(),
                    emergency: false,
                    parked: false,
                });
            }
        }

        let mut fan_outputs = Vec::with_capacity(self.config.fans.len());
        for (fan_cfg, fan_state) in self.config.fans.iter().zip(self.fans.iter_mut()) {
            let out = step_fan(
                fan_cfg,
                fan_state,
                &self.config.derivative,
                dt,
                &effective_temps,
                &derivatives,
                &emergencies,
                &parked_set,
            );
            fan_outputs.push(out);
        }

        TickOutput {
            sensors: sensor_outputs,
            fans: fan_outputs,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn step_fan(
    fan: &FanConfig,
    state: &mut FanState,
    derivative_cfg: &DerivativeConfig,
    dt: f64,
    effective_temps: &HashMap<String, f64>,
    derivatives: &HashMap<String, f64>,
    emergencies: &HashSet<String>,
    parked: &HashSet<String>,
) -> FanTickOutput {
    let min_run = fan.min_running_pwm.or(fan.min_start_pwm);
    let quiet_floor_pwm = fan.curve.first().map_or(0, |p| p.pwm);

    let Some((max_temp, max_dt)) =
        linked_sensor_maxima(&fan.sensors, effective_temps, derivatives, parked)
    else {
        state.derivative_boost = 0.0;
        state.smoothed_pwm = Some(f64::from(u8::MAX));
        state.rise_elapsed_s = 0.0;
        state.fall_elapsed_s = 0.0;
        state.rise_gate_open = false;
        state.kickstart_remaining_s = 0.0;
        return FanTickOutput {
            name: fan.name.clone(),
            base_pwm: u8::MAX,
            boost_applied: 0,
            desired_pwm: u8::MAX,
            target_pwm: u8::MAX,
            emergency_bypass: false,
            dwell_holding: false,
            fail_safe: true,
        };
    };

    let base_pwm = base_pwm(fan, effective_temps, parked);
    let emergency_bypass = fan
        .sensors
        .iter()
        .any(|s| !parked.contains(s) && emergencies.contains(s));

    state.derivative_boost = next_boost(
        state.derivative_boost,
        max_temp,
        max_dt,
        base_pwm,
        dt,
        derivative_cfg,
    );
    let boost_applied = state.derivative_boost.round() as i16;
    let raw_desired = (i16::from(base_pwm) + boost_applied).clamp(0, 255) as u8;
    let desired_pwm = if raw_desired > 0 {
        min_run.map_or(raw_desired, |mr| raw_desired.max(mr))
    } else {
        0
    };

    // Startup or active emergency: jump immediately with no dwell or slew delay.
    if state.smoothed_pwm.is_none() || emergency_bypass {
        let prev_was_zero = state
            .smoothed_pwm
            .is_none_or(|p| p.round().clamp(0.0, 255.0) as u8 == 0);
        let mut target_pwm = desired_pwm;
        if prev_was_zero && target_pwm > 0 {
            if let Some(start) = fan.min_start_pwm {
                state.kickstart_remaining_s = KICKSTART_HOLD_SECS;
                target_pwm = target_pwm.max(start);
                state.kickstart_remaining_s = (state.kickstart_remaining_s - dt).max(0.0);
            }
        } else {
            state.kickstart_remaining_s = 0.0;
        }
        state.smoothed_pwm = Some(f64::from(target_pwm));
        state.rise_elapsed_s = 0.0;
        state.fall_elapsed_s = 0.0;
        state.rise_gate_open = emergency_bypass;
        return FanTickOutput {
            name: fan.name.clone(),
            base_pwm,
            boost_applied,
            desired_pwm,
            target_pwm,
            emergency_bypass,
            dwell_holding: false,
            fail_safe: false,
        };
    }

    let prev = state.smoothed_pwm.expect("checked above");
    let prev_u8 = prev.round().clamp(0.0, 255.0) as u8;
    let mut dwell_holding = false;

    if !state.rise_gate_open {
        if desired_pwm > prev_u8 {
            if fan.spin_up_dwell_s <= 0.0 {
                state.rise_gate_open = true;
                state.rise_elapsed_s = 0.0;
                state.fall_elapsed_s = 0.0;
            } else {
                state.rise_elapsed_s += dt;
                if state.rise_elapsed_s >= fan.spin_up_dwell_s {
                    state.rise_gate_open = true;
                    state.fall_elapsed_s = 0.0;
                } else {
                    dwell_holding = true;
                }
            }
        } else {
            state.rise_elapsed_s = 0.0;
        }
    } else if desired_pwm >= prev_u8 {
        // Stay latched open across plateau / catch-up ticks so slewing up to a
        // slow EWMA slope never re-arms spin-up dwell on every +1 PWM step.
        state.fall_elapsed_s = 0.0;
    } else {
        state.fall_elapsed_s += dt;
        if prev_u8 <= quiet_floor_pwm || state.fall_elapsed_s >= RISE_GATE_CLOSE_COOLING_SECS {
            state.rise_gate_open = false;
            state.rise_elapsed_s = 0.0;
            state.fall_elapsed_s = 0.0;
        }
    }

    let mut target_pwm = if dwell_holding {
        prev_u8
    } else {
        let mut next = if fan.max_pwm_step_per_sec > 0.0 && dt > 0.0 {
            let max_step = fan.max_pwm_step_per_sec * dt;
            let delta = (f64::from(desired_pwm) - prev).clamp(-max_step, max_step);
            prev + delta
        } else {
            f64::from(desired_pwm)
        };

        if desired_pwm == 0 {
            if let Some(mr) = min_run {
                if next < f64::from(mr) {
                    next = 0.0;
                }
            }
        } else if let Some(mr) = min_run {
            if next > 0.0 && next < f64::from(mr) {
                next = f64::from(mr);
            }
        }

        state.smoothed_pwm = Some(next);
        let rounded = next.round().clamp(0.0, 255.0) as u8;
        if state.rise_gate_open && rounded <= quiet_floor_pwm && desired_pwm <= quiet_floor_pwm {
            state.rise_gate_open = false;
            state.rise_elapsed_s = 0.0;
            state.fall_elapsed_s = 0.0;
        }
        rounded
    };

    // Timed 0-RPM kick-start: hold at least `min_start_pwm` for 2.0 s when
    // starting out of 0 PWM.
    if desired_pwm == 0 {
        state.kickstart_remaining_s = 0.0;
    } else {
        if prev_u8 == 0 && target_pwm > 0 && fan.min_start_pwm.is_some() {
            state.kickstart_remaining_s = KICKSTART_HOLD_SECS;
        }
        if state.kickstart_remaining_s > 0.0 {
            if let Some(start) = fan.min_start_pwm {
                target_pwm = target_pwm.max(start);
                if let Some(cur) = state.smoothed_pwm {
                    state.smoothed_pwm = Some(cur.max(f64::from(start)));
                }
            }
            state.kickstart_remaining_s = (state.kickstart_remaining_s - dt).max(0.0);
        }
    }

    FanTickOutput {
        name: fan.name.clone(),
        base_pwm,
        boost_applied,
        desired_pwm,
        target_pwm,
        emergency_bypass: false,
        dwell_holding,
        fail_safe: false,
    }
}

/// Highest PWM any active linked sensor asks for through its own curve
/// (or the fan's default curve); the curve floor when all are parked.
pub(crate) fn base_pwm(
    fan: &FanConfig,
    temps: &HashMap<String, f64>,
    parked: &HashSet<String>,
) -> u8 {
    fan.sensors
        .iter()
        .filter(|s| !parked.contains(*s))
        .filter_map(|s| temps.get(s).map(|&t| fan.sensor_pwm(s, t)))
        .max()
        .unwrap_or_else(|| fan.interpolate_pwm(f64::NEG_INFINITY))
}

/// Derivative boost for the next tick (dt-invariant).
///
/// Disabled when `!cfg.enabled`. Otherwise rises with `dT/dt` above
/// `boost_threshold` (scaled by `dt_secs`) and decays by `decay_rate * dt_secs`
/// when cooling (half rate when flat); never exceeds headroom above `base_pwm`,
/// and clears when all linked sensors are parked (`max_temp == -inf`).
pub(crate) fn next_boost(
    boost: f64,
    max_temp: f64,
    max_dt: f64,
    base_pwm: u8,
    dt_secs: f64,
    cfg: &DerivativeConfig,
) -> f64 {
    if !cfg.enabled || max_temp == f64::NEG_INFINITY {
        return 0.0;
    }
    let dt = dt_secs.max(0.0);
    let boost = if max_dt > cfg.boost_threshold {
        boost + max_dt * NOMINAL_DERIVATIVE_GAIN_PER_SEC * dt
    } else if max_dt < 0.0 {
        (boost - cfg.decay_rate * dt).max(0.0)
    } else {
        (boost - cfg.decay_rate * 0.5 * dt).max(0.0)
    };
    boost.min(f64::from(u8::MAX - base_pwm))
}

/// Hottest effective temperature and fastest rise across a fan's linked sensors.
///
/// `None` (fail-safe) if any active linked sensor is unreadable. Parked sensors
/// are skipped; if every linked sensor is parked the fan idles at its curve floor.
pub(crate) fn linked_sensor_maxima(
    sensor_names: &[String],
    temperatures: &HashMap<String, f64>,
    derivatives: &HashMap<String, f64>,
    parked: &HashSet<String>,
) -> Option<(f64, f64)> {
    let mut max_temp = f64::NEG_INFINITY;
    let mut max_dt = f64::NEG_INFINITY;

    for name in sensor_names {
        if parked.contains(name) {
            continue;
        }
        let &temp = temperatures.get(name)?;
        let &dt = derivatives.get(name)?;
        max_temp = max_temp.max(temp);
        max_dt = max_dt.max(dt);
    }

    if max_temp.is_finite() {
        Some((max_temp, max_dt))
    } else if !sensor_names.is_empty() && sensor_names.iter().all(|n| parked.contains(n)) {
        Some((f64::NEG_INFINITY, 0.0))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AirflowDirection, CurvePoint, FanPosition, FanTopology, SensorConfig, SensorCurve,
    };

    fn point(temp: u32, pwm: u8) -> CurvePoint {
        CurvePoint { temp, pwm }
    }

    fn base_sensor(name: &str) -> SensorConfig {
        SensorConfig {
            name: name.into(),
            hwmon: "k10temp".into(),
            index: 1,
            hwmon_instance: None,
            smoothing_tau_s: 0.0,
            emergency_temp_c: None,
        }
    }

    fn base_fan(name: &str, sensors: Vec<&str>, curve: Vec<CurvePoint>) -> FanConfig {
        FanConfig {
            name: name.into(),
            hwmon: "nct6799".into(),
            pwm_index: 1,
            hwmon_instance: None,
            topology: FanTopology {
                position: FanPosition::Front,
                direction: AirflowDirection::Intake,
                group: None,
            },
            sensors: sensors.into_iter().map(str::to_owned).collect(),
            curve,
            sensor_curves: Vec::new(),
            spin_up_dwell_s: 0.0,
            max_pwm_step_per_sec: 0.0,
            min_start_pwm: None,
            min_running_pwm: None,
        }
    }

    fn make_config(
        sensors: Vec<SensorConfig>,
        fans: Vec<FanConfig>,
        hysteresis: u32,
        derivative: DerivativeConfig,
    ) -> Config {
        Config {
            poll_interval_ms: 2000,
            derivative,
            sensors,
            fans,
            nvidia: Vec::new(),
            tuning: Default::default(),
            hysteresis,
        }
    }

    fn quiet_derivative() -> DerivativeConfig {
        DerivativeConfig {
            enabled: false,
            window_size: 10,
            boost_threshold: 2.0,
            decay_rate: 0.5,
        }
    }

    fn reading(temp: f64) -> HashMap<String, SensorReading> {
        HashMap::from([(
            "cpu".to_owned(),
            SensorReading {
                temp_c: Some(temp),
                parked: false,
            },
        )])
    }

    // ─── DerivativeWindow tests (migrated from sc/src/thermal/derivative.rs) ─

    #[test]
    fn empty_and_single_window_return_zero() {
        let mut w = DerivativeWindow::new(10);
        assert_eq!(w.dt_per_second(), 0.0);
        w.push(0.0, 50.0);
        assert_eq!(w.dt_per_second(), 0.0);
    }

    #[test]
    fn constant_linear_rise_drop_and_eviction() {
        let mut w = DerivativeWindow::new(10);
        for i in 0..5 {
            w.push(i as f64 * 2.0, 60.0);
        }
        assert!(w.dt_per_second().abs() < 1e-9);

        let mut rise = DerivativeWindow::new(10);
        for i in 0..5 {
            rise.push(i as f64 * 2.0, 50.0 + i as f64 * 2.0);
        }
        assert!((rise.dt_per_second() - 1.0).abs() < 1e-6);

        let mut drop = DerivativeWindow::new(10);
        for i in 0..6 {
            drop.push(i as f64, 80.0 - i as f64 * 0.5);
        }
        assert!((drop.dt_per_second() - (-0.5)).abs() < 1e-6);

        let mut evict = DerivativeWindow::new(3);
        for i in 0..10 {
            evict.push(i as f64, 40.0 + i as f64);
        }
        assert_eq!(evict.len(), 3);
        assert_eq!(evict.latest_temp(), Some(49.0));
        assert!((evict.dt_per_second() - 1.0).abs() < 1e-6);
    }

    // ─── Core helper tests (migrated from sc/src/controller.rs) ──────────────

    #[test]
    fn linked_sensor_maxima_requires_every_sensor_and_handles_parked() {
        let names = vec!["cpu".to_owned(), "gpu".to_owned()];
        let temps = HashMap::from([("cpu".to_owned(), 60.0)]);
        let dts = HashMap::from([("cpu".to_owned(), 1.0)]);
        assert_eq!(
            linked_sensor_maxima(&names, &temps, &dts, &HashSet::new()),
            None
        );

        let temps_both = HashMap::from([("cpu".to_owned(), 70.0), ("gpu".to_owned(), 80.0)]);
        let dts_both = HashMap::from([("cpu".to_owned(), -3.0), ("gpu".to_owned(), 2.0)]);
        assert_eq!(
            linked_sensor_maxima(&names, &temps_both, &dts_both, &HashSet::new()),
            Some((80.0, 2.0))
        );

        let gpu_parked = HashSet::from(["gpu".to_owned()]);
        assert_eq!(
            linked_sensor_maxima(&names, &temps, &dts, &gpu_parked),
            Some((60.0, 1.0))
        );
        let gpu_only = vec!["gpu".to_owned()];
        assert_eq!(
            linked_sensor_maxima(&gpu_only, &HashMap::new(), &HashMap::new(), &gpu_parked),
            Some((f64::NEG_INFINITY, 0.0))
        );
    }

    #[test]
    fn hysteresis_holds_small_drops_only() {
        for (hysteresis, temp, expected) in [
            (3, 78.0, 80.0),
            (3, 76.0, 76.0),
            (3, 85.0, 85.0),
            (0, 79.0, 79.0),
        ] {
            let mut engine = ControlEngine::new(make_config(
                vec![base_sensor("cpu")],
                vec![],
                hysteresis,
                quiet_derivative(),
            ));
            for (raw, effective) in [(80.0, 80.0), (temp, expected)] {
                let out = engine.step(&TickInput {
                    dt_secs: 2.0,
                    readings: &reading(raw),
                });
                assert_eq!(out.sensors[0].effective_temp_c, Some(effective));
            }
        }
    }

    #[test]
    fn each_sensor_drives_its_own_curve() {
        let mut fan = base_fan(
            "front",
            vec!["cpu", "gpu_junction"],
            vec![point(45, 0), point(95, 255)],
        );
        fan.sensor_curves.push(SensorCurve {
            sensor: "gpu_junction".into(),
            curve: vec![point(50, 0), point(110, 255)],
        });
        let temps = HashMap::from([("cpu".to_owned(), 45.0), ("gpu_junction".to_owned(), 95.0)]);
        assert_eq!(base_pwm(&fan, &temps, &HashSet::new()), 191);
        let parked = HashSet::from(["cpu".to_owned(), "gpu_junction".to_owned()]);
        assert_eq!(base_pwm(&fan, &HashMap::new(), &parked), 0);
    }

    // ─── Quiet-hold & safety behavior tests ──────────────────────────────────

    fn cpu_tick(engine: &mut ControlEngine, temp: f64, dt_secs: f64) -> TickOutput {
        engine.step(&TickInput {
            dt_secs,
            readings: &reading(temp),
        })
    }

    fn unsmoothed_engine(hysteresis: u32) -> ControlEngine {
        let mut cpu = base_sensor("cpu");
        cpu.emergency_temp_c = Some(95.5);
        let mut fan = base_fan("fan", vec!["cpu"], vec![point(50, 0), point(95, 255)]);
        fan.spin_up_dwell_s = 25.0;
        fan.max_pwm_step_per_sec = 5.0;
        ControlEngine::new(make_config(
            vec![cpu],
            vec![fan],
            hysteresis,
            quiet_derivative(),
        ))
    }

    fn assert_effective(engine: &mut ControlEngine, raw: f64, dt: f64, expected: f64) {
        let out = cpu_tick(engine, raw, dt);
        assert_eq!(
            out.sensors[0].effective_temp_c,
            Some(expected),
            "{raw} C, dt={dt}"
        );
    }

    #[test]
    fn hold_counts_partial_rebounds_and_only_elapsed_time() {
        let mut engine = unsmoothed_engine(5);
        assert_effective(&mut engine, 80.0, 1.0, 80.0);
        assert_effective(&mut engine, 75.0, 4.0, 80.0);
        assert_effective(&mut engine, 78.0, 5.5, 80.0);
        assert_effective(&mut engine, 75.0, 0.5, 75.0);

        assert_effective(&mut engine, 74.0, 9.5, 75.0);
        assert_effective(&mut engine, 74.0, 0.0, 75.0);
        assert_effective(&mut engine, 74.0, 0.25, 75.0);
        assert_effective(&mut engine, 74.0, 0.25, 74.0);
    }

    #[test]
    fn hold_expires_on_the_fiftieth_200ms_tick() {
        let mut engine = unsmoothed_engine(5);
        assert_effective(&mut engine, 80.0, 0.2, 80.0);
        for _ in 1..50 {
            assert_effective(&mut engine, 75.0, 0.2, 80.0);
        }
        assert_effective(&mut engine, 75.0, 0.2, 75.0);
    }

    #[test]
    fn matching_or_exceeding_peak_restarts_hold() {
        for peak in [80.0, 81.0] {
            let mut engine = unsmoothed_engine(5);
            assert_effective(&mut engine, 80.0, 1.0, 80.0);
            assert_effective(&mut engine, 75.0, 8.0, 80.0);
            assert_effective(&mut engine, peak, 1.0, peak);
            assert_effective(&mut engine, 78.0, 2.0, peak);
            assert_effective(&mut engine, 78.0, 8.0, 78.0);
        }
    }

    #[test]
    fn hold_releases_on_large_drop_zero_band_or_long_tick() {
        for (band, raw, dt) in [(5, 74.9, 1.0), (0, 79.9, 1.0), (5, 75.0, 10.5)] {
            let mut engine = unsmoothed_engine(band);
            assert_effective(&mut engine, 80.0, 1.0, 80.0);
            assert_effective(&mut engine, raw, dt, raw);
        }
    }

    fn cputin_engine() -> ControlEngine {
        let mut cpu = base_sensor("cpu");
        cpu.smoothing_tau_s = 6.0;
        let case_fan = |name, pwm_index, start, run| FanConfig {
            pwm_index,
            min_start_pwm: Some(start),
            min_running_pwm: Some(run),
            spin_up_dwell_s: 25.0,
            max_pwm_step_per_sec: 5.0,
            ..base_fan(name, vec!["cpu"], vec![point(58, 0), point(64, 65)])
        };
        let cpu_fan = FanConfig {
            pwm_index: 2,
            min_start_pwm: Some(55),
            min_running_pwm: Some(40),
            spin_up_dwell_s: 12.0,
            max_pwm_step_per_sec: 8.0,
            ..base_fan(
                "fan2",
                vec!["cpu"],
                vec![point(48, 50), point(56, 80), point(64, 130)],
            )
        };
        let fans = vec![
            case_fan("fan1", 1, 60, 50),
            cpu_fan,
            case_fan("fan3", 3, 55, 35),
        ];
        ControlEngine::new(make_config(vec![cpu], fans, 5, quiet_derivative()))
    }

    fn cputin_tick(engine: &mut ControlEngine, temp: f64, dt: f64) -> TickOutput {
        let out = cpu_tick(engine, temp, dt);
        assert!(!out.sensors[0].emergency);
        for fan in &out.fans {
            assert!(!fan.fail_safe && !fan.emergency_bypass, "{fan:?}");
        }
        out
    }

    fn targets(out: &TickOutput) -> [u8; 3] {
        std::array::from_fn(|i| out.fans[i].target_pwm)
    }

    #[test]
    fn cputin_startup_plateau_releases_to_filtered_temperature() {
        let mut engine = cputin_engine();
        for expected in [[60, 111, 55], [60, 111, 55], [55, 111, 50]] {
            let out = cputin_tick(&mut engine, 61.0, 1.0);
            assert_eq!(out.fans[0].desired_pwm, 50);
            assert_eq!(out.fans[2].desired_pwm, 35);
            assert_eq!(targets(&out), expected);
        }

        let mut steady = cputin_engine();
        for second in 1..=37 {
            let out = cputin_tick(&mut engine, 56.5, 1.0);
            let baseline = cputin_tick(&mut steady, 56.5, 1.0);
            assert_eq!(targets(&baseline), [0, 83, 0]);
            let sensor = &out.sensors[0];
            if second < 10 {
                assert_eq!(sensor.effective_temp_c, Some(61.0), "cool second {second}");
                if second >= 3 {
                    assert_eq!(targets(&out), [50, 111, 35]);
                }
            } else if second == 10 {
                // Closed-form EWMA after ten seconds at the cooler input.
                let expected = 56.5 + 4.5 * (-10.0_f64 / 6.0).exp();
                assert!((sensor.filtered_temp_c.unwrap() - expected).abs() < 1e-12);
                assert_eq!(sensor.raw_temp_c, Some(56.5));
                assert_eq!(sensor.effective_temp_c, sensor.filtered_temp_c);
                for fan in [&out.fans[0], &out.fans[2]] {
                    assert_eq!((fan.base_pwm, fan.desired_pwm, fan.target_pwm), (0, 0, 0));
                }
                assert_eq!(out.fans[1].base_pwm, 88);
                assert_eq!(out.fans[1].desired_pwm, 88);
                assert_eq!(out.fans[1].target_pwm, 103); // 111 - 8 PWM/s
            } else if second >= 30 {
                assert_eq!(targets(&out), targets(&baseline), "cool second {second}");
            }
        }
    }

    #[test]
    fn cputin_short_burst_never_starts_case_fans() {
        let mut engine = cputin_engine();
        assert_eq!(targets(&cputin_tick(&mut engine, 56.5, 2.0)), [0, 83, 0]);
        for tick in 1..=22 {
            let temp = if tick <= 2 { 61.0 } else { 56.5 };
            let out = cputin_tick(&mut engine, temp, 2.0);
            for fan in [&out.fans[0], &out.fans[2]] {
                assert_eq!(fan.target_pwm, 0, "burst/recovery tick {tick}: {fan:?}");
                if tick == 2 {
                    assert!(fan.desired_pwm > 0 && fan.dwell_holding);
                }
            }
        }
    }

    #[test]
    fn cputin_sustained_heat_opens_dwell_then_returns_to_quiet() {
        let mut engine = cputin_engine();
        assert_eq!(targets(&cputin_tick(&mut engine, 56.5, 2.0)), [0, 83, 0]);
        for tick in 1..=30 {
            let out = cputin_tick(&mut engine, 61.0, 2.0);
            assert_eq!(out.fans[1].dwell_holding, tick < 6, "CPU tick {tick}");
            // Case demand starts on tick 2; 24 s is short of the 25 s dwell.
            for fan in [&out.fans[0], &out.fans[2]] {
                assert_eq!(fan.dwell_holding, (2..=13).contains(&tick), "tick {tick}");
                if tick <= 13 {
                    assert_eq!(fan.target_pwm, 0);
                }
            }
            if tick == 14 {
                assert_eq!(out.fans[0].target_pwm, 60);
                assert_eq!(out.fans[2].target_pwm, 55);
            }
            if tick == 30 {
                assert_eq!(targets(&out), [50, 111, 35]);
            }
        }
        for tick in 1..=20 {
            let out = cputin_tick(&mut engine, 56.5, 2.0);
            if tick >= 15 {
                assert_eq!(targets(&out), [0, 83, 0], "cool tick {tick}");
            }
        }
    }

    #[test]
    fn fail_safe_freezes_hold_until_valid_readings_resume() {
        for temp_c in [None, Some(f64::NAN)] {
            let mut engine = unsmoothed_engine(5);
            assert_effective(&mut engine, 80.0, 1.0, 80.0);
            assert_effective(&mut engine, 75.0, 8.0, 80.0);
            let invalid = SensorReading {
                temp_c,
                parked: false,
            };
            let out = engine.step(&TickInput {
                dt_secs: 3.0,
                readings: &HashMap::from([("cpu".into(), invalid)]),
            });
            let fan = &out.fans[0];
            assert!(fan.fail_safe && !fan.emergency_bypass);
            assert_eq!(fan.target_pwm, 255);
            let resumed = cpu_tick(&mut engine, 75.0, 1.0);
            assert!(!resumed.fans[0].fail_safe);
            assert_eq!(resumed.sensors[0].effective_temp_c, Some(80.0));
            assert_effective(&mut engine, 75.0, 1.0, 75.0);
        }
    }

    #[test]
    fn park_discards_held_peak() {
        let mut engine = unsmoothed_engine(5);
        assert_effective(&mut engine, 80.0, 1.0, 80.0);
        assert_effective(&mut engine, 75.0, 8.0, 80.0);
        let parked = SensorReading {
            temp_c: None,
            parked: true,
        };
        let out = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &HashMap::from([("cpu".into(), parked)]),
        });
        assert!(out.sensors[0].parked);
        assert_eq!(out.sensors[0].effective_temp_c, None);
        assert!(!out.fans[0].fail_safe);
        assert_effective(&mut engine, 76.0, 1.0, 76.0);
        assert_effective(&mut engine, 75.0, 2.0, 76.0);
    }

    #[test]
    fn emergency_outlasts_hold_until_raw_below_release_threshold() {
        let mut engine = unsmoothed_engine(5);
        assert_effective(&mut engine, 80.0, 1.0, 80.0);
        let hot = cpu_tick(&mut engine, 95.5, 1.0);
        assert!(hot.sensors[0].emergency && hot.fans[0].emergency_bypass);
        assert_eq!(hot.fans[0].target_pwm, 255);
        for second in 1..=11 {
            let out = cpu_tick(&mut engine, 90.5, 1.0);
            assert!(out.sensors[0].emergency && out.fans[0].emergency_bypass);
            assert!(!out.fans[0].fail_safe);
            let effective = if second < 10 { 95.5 } else { 90.5 };
            assert_eq!(out.sensors[0].effective_temp_c, Some(effective));
            assert_eq!(out.fans[0].target_pwm, out.fans[0].desired_pwm);
        }
        let clear = cpu_tick(&mut engine, 90.4, 1.0);
        assert_eq!(clear.sensors[0].effective_temp_c, Some(90.5));
        assert!(!clear.sensors[0].emergency && !clear.fans[0].emergency_bypass);
        assert!(!clear.fans[0].fail_safe);
    }

    #[test]
    fn zen5_25s_burst_suppression_engages_ewma_and_dwell() {
        let mut cpu = base_sensor("cpu");
        cpu.smoothing_tau_s = 15.0;
        cpu.emergency_temp_c = Some(95.5);

        let mut case_fan = base_fan(
            "case",
            vec!["cpu"],
            vec![point(55, 0), point(82, 0), point(95, 255)],
        );
        case_fan.spin_up_dwell_s = 25.0;
        case_fan.max_pwm_step_per_sec = 5.0;

        let mut engine = ControlEngine::new(make_config(
            vec![cpu],
            vec![case_fan],
            4,
            quiet_derivative(),
        ));

        // Establish 72 C baseline.
        let r72 = reading(72.0);
        let init = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r72,
        });
        assert_eq!(init.fans[0].target_pwm, 0);

        // 25 s burst at 87 C (12 ticks of 2 s = 24 s + 1 tick of 1 s = 25 s).
        // With tau = 15 s, EWMA crosses 82 C around t ~ 16.5 s, genuinely
        // exercising spin_up_dwell_s while holding target_pwm at 0.
        let r87 = reading(87.0);
        let mut saw_dwell = false;
        let mut saw_filtered_above_82 = false;
        for step_idx in 0..13 {
            let dt = if step_idx == 12 { 1.0 } else { 2.0 };
            let out = engine.step(&TickInput {
                dt_secs: dt,
                readings: &r87,
            });
            if out.sensors[0].filtered_temp_c.unwrap() > 82.0 {
                saw_filtered_above_82 = true;
            }
            if out.fans[0].dwell_holding {
                saw_dwell = true;
            }
            assert_eq!(
                out.fans[0].target_pwm, 0,
                "fan spun up during 25 s burst at step {step_idx}"
            );
            assert!(!out.fans[0].emergency_bypass);
        }
        assert!(saw_filtered_above_82, "EWMA should cross 82 C mid-burst");
        assert!(
            saw_dwell,
            "spin_up_dwell_s must be exercised during the burst"
        );

        // Drop back to 72 C -> stays silent.
        for _ in 0..5 {
            let out = engine.step(&TickInput {
                dt_secs: 2.0,
                readings: &r72,
            });
            assert_eq!(out.fans[0].target_pwm, 0);
        }
    }

    #[test]
    fn pure_dwell_without_smoothing_and_mid_ramp_continuity() {
        let cpu = base_sensor("cpu"); // smoothing_tau_s = 0.0
        let mut fan = base_fan("fan", vec!["cpu"], vec![point(50, 0), point(90, 200)]);
        fan.spin_up_dwell_s = 10.0;
        fan.max_pwm_step_per_sec = 5.0; // +10 PWM per 2 s tick

        let mut engine =
            ControlEngine::new(make_config(vec![cpu], vec![fan], 0, quiet_derivative()));

        // Startup at 50 C -> 0 PWM.
        let r50 = reading(50.0);
        assert_eq!(
            engine
                .step(&TickInput {
                    dt_secs: 2.0,
                    readings: &r50
                })
                .fans[0]
                .target_pwm,
            0
        );

        // Short 6 s spike at 70 C (desired = 100) must stay held.
        let r70 = reading(70.0);
        for _ in 0..3 {
            let out = engine.step(&TickInput {
                dt_secs: 2.0,
                readings: &r70,
            });
            assert!(out.fans[0].dwell_holding);
            assert_eq!(out.fans[0].target_pwm, 0);
        }
        // Reset on drop back to 50 C.
        let out = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r50,
        });
        assert!(!out.fans[0].dwell_holding);

        // Sustained 54 C (desired = 20): holds for 8 s, opens at 10 s.
        let r54 = reading(54.0);
        for tick in 1..=4 {
            let out = engine.step(&TickInput {
                dt_secs: 2.0,
                readings: &r54,
            });
            assert!(out.fans[0].dwell_holding, "tick {tick} should hold");
            assert_eq!(out.fans[0].target_pwm, 0);
        }
        let open_tick = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r54,
        });
        assert!(!open_tick.fans[0].dwell_holding);
        assert_eq!(open_tick.fans[0].target_pwm, 10);

        // Slew catches up to desired = 20 (desired == prev_u8 next tick).
        let catchup = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r54,
        });
        assert_eq!(catchup.fans[0].target_pwm, 20);
        let plateau = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r54,
        });
        assert_eq!(plateau.fans[0].target_pwm, 20);
        assert!(!plateau.fans[0].dwell_holding);

        // Next +1 step (55 C -> desired = 25) MUST ramp immediately without
        // re-arming another 10 s dwell.
        let r55 = reading(55.0);
        let next_up = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r55,
        });
        assert!(
            !next_up.fans[0].dwell_holding,
            "gate must stay open across plateau"
        );
        assert_eq!(next_up.fans[0].target_pwm, 25);

        // Brief 2 s dip (< 5 s) keeps gate open; 6 s continuous cooling closes it.
        let r52 = reading(52.0); // desired = 10 < 25
        let _ = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r52,
        }); // 15
        let _ = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r52,
        }); // 10 (total 4 s)
            // Wait 2 more seconds cooling below prev_u8 (desired = 5 < 10 -> 6 s total).
        let r51 = reading(51.0); // desired = 5
        let _ = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r51,
        }); // closes gate at 6 s >= 5 s

        // Now a rise back to 70 C must re-arm dwell!
        let rearmed = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r70,
        });
        assert!(
            rearmed.fans[0].dwell_holding,
            "gate should close after >= 5 s cooling"
        );
    }

    #[test]
    fn signed_slew_deadband_snap_to_zero_and_timed_kickstart() {
        let cpu = base_sensor("cpu");
        let mut fan = base_fan("fan", vec!["cpu"], vec![point(50, 0), point(100, 200)]);
        fan.max_pwm_step_per_sec = 4.0;
        fan.min_start_pwm = Some(50);
        fan.min_running_pwm = Some(35);

        let mut engine =
            ControlEngine::new(make_config(vec![cpu], vec![fan], 0, quiet_derivative()));

        // Startup at 0 PWM.
        let r50 = reading(50.0);
        assert_eq!(
            engine
                .step(&TickInput {
                    dt_secs: 1.0,
                    readings: &r50
                })
                .fans[0]
                .target_pwm,
            0
        );

        // Curve wants 16 PWM (54 C), clamped up to min_running_pwm = 35, and
        // kick-started at min_start_pwm = 50 for 2.0 s.
        let r54 = reading(54.0);
        let k1 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r54,
        });
        assert_eq!(k1.fans[0].desired_pwm, 35);
        assert_eq!(k1.fans[0].target_pwm, 50);

        let k2 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r54,
        });
        assert_eq!(k2.fans[0].target_pwm, 50);

        // After 2.0 s elapsed, relaxes downward smoothly toward 35 (50 - 4 = 46).
        let k3 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r54,
        });
        assert_eq!(k3.fans[0].target_pwm, 46);

        // Verify signed slew never steps backward when fractional prev = 79.6, desired = 80.
        engine.fans[0].smoothed_pwm = Some(79.6);
        engine.fans[0].kickstart_remaining_s = 0.0;
        let r70 = reading(70.0); // curve(70) = 80
        let mon = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r70,
        });
        assert_eq!(mon.fans[0].target_pwm, 80);
        assert!((engine.fans[0].smoothed_pwm.unwrap() - 80.0).abs() < 1e-9);

        // Decelerate to 0 PWM from just above min_running_pwm = 35: snaps cleanly
        // straight to 0 once next < 35 instead of crawling through 1..34.
        engine.fans[0].smoothed_pwm = Some(36.0);
        let stop = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r50,
        });
        assert_eq!(stop.fans[0].target_pwm, 0);
        assert_eq!(engine.fans[0].smoothed_pwm, Some(0.0));
    }

    #[test]
    fn emergency_bypass_preserves_ewma_thermal_mass_state() {
        let mut cpu = base_sensor("cpu");
        cpu.smoothing_tau_s = 20.0;
        cpu.emergency_temp_c = Some(95.5);

        let mut fan = base_fan("fan", vec!["cpu"], vec![point(50, 30), point(95, 255)]);
        fan.spin_up_dwell_s = 30.0;
        fan.max_pwm_step_per_sec = 4.0;

        let mut engine =
            ControlEngine::new(make_config(vec![cpu], vec![fan], 4, quiet_derivative()));

        let r70 = reading(70.0);
        let init = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r70,
        });
        assert_eq!(init.fans[0].target_pwm, 130);

        // Single 96 C tick triggers instant emergency bypass (255 PWM, no dwell/slew lag).
        let r96 = reading(96.0);
        let em = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r96,
        });
        assert!(em.sensors[0].emergency);
        assert!(em.fans[0].emergency_bypass);
        assert_eq!(em.fans[0].target_pwm, 255);
        // EWMA must NOT be pinned to 96 C: 70 + (1 - e^-0.1)*(96 - 70) ~= 72.47 C.
        let filtered_after_spike = em.sensors[0].filtered_temp_c.unwrap();
        assert!(
            filtered_after_spike < 74.0,
            "EWMA should stay near thermal mass (~72.5 C), got {filtered_after_spike}"
        );

        // Next tick drops to 70 C (< 95.5 - 4 = 91.5): emergency releases immediately
        // and effective temp returns near ~72.5 C (not pinned at 96 C!).
        let recover = engine.step(&TickInput {
            dt_secs: 2.0,
            readings: &r70,
        });
        assert!(!recover.sensors[0].emergency);
        assert!(!recover.fans[0].emergency_bypass);
        assert!(recover.sensors[0].effective_temp_c.unwrap() < 74.0);
    }

    #[test]
    fn derivative_boost_is_dt_invariant_and_respects_enabled_flag() {
        let enabled_cfg = DerivativeConfig {
            enabled: true,
            window_size: 10,
            boost_threshold: 2.0,
            decay_rate: 1.0,
        };
        // Two 1 s ticks vs one 2 s tick give identical boost accumulation and decay.
        let b_one_2s = next_boost(0.0, 70.0, 4.0, 100, 2.0, &enabled_cfg);
        let b_two_1s_a = next_boost(0.0, 70.0, 4.0, 100, 1.0, &enabled_cfg);
        let b_two_1s_b = next_boost(b_two_1s_a, 70.0, 4.0, 100, 1.0, &enabled_cfg);
        assert!((b_one_2s - 20.0).abs() < 1e-9);
        assert!((b_one_2s - b_two_1s_b).abs() < 1e-9);

        let d_one_2s = next_boost(10.0, 70.0, -1.0, 100, 2.0, &enabled_cfg);
        let d_two_1s_a = next_boost(10.0, 70.0, -1.0, 100, 1.0, &enabled_cfg);
        let d_two_1s_b = next_boost(d_two_1s_a, 70.0, -1.0, 100, 1.0, &enabled_cfg);
        assert!((d_one_2s - 8.0).abs() < 1e-9);
        assert!((d_one_2s - d_two_1s_b).abs() < 1e-9);

        // Capped by headroom and cleared when parked.
        let capped = next_boost(0.0, 70.0, 40.0, 100, 2.0, &enabled_cfg);
        assert_eq!(capped, 155.0);
        assert_eq!(
            next_boost(capped, f64::NEG_INFINITY, 0.0, 0, 2.0, &enabled_cfg),
            0.0
        );

        // Disabled flag yields 0 even on a sharp +15 C/s jump.
        let disabled_cfg = DerivativeConfig {
            enabled: false,
            ..enabled_cfg
        };
        assert_eq!(next_boost(0.0, 70.0, 15.0, 100, 2.0, &disabled_cfg), 0.0);
    }

    #[test]
    fn startup_first_nonzero_command_applies_min_start_kickstart() {
        let cpu = base_sensor("cpu");
        let mut fan = base_fan("fan", vec!["cpu"], vec![point(50, 0), point(100, 200)]);
        fan.min_start_pwm = Some(50);
        fan.min_running_pwm = Some(35);

        let mut engine =
            ControlEngine::new(make_config(vec![cpu], vec![fan], 0, quiet_derivative()));

        // First tick starts at 54 C (curve wants 16 -> clamped to min_running 35,
        // below min_start 50). Unknown startup fan state must trigger the 2s kick-start.
        let r54 = reading(54.0);
        let t0 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r54,
        });
        assert_eq!(t0.fans[0].desired_pwm, 35);
        assert_eq!(t0.fans[0].target_pwm, 50);

        let t1 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r54,
        });
        assert_eq!(t1.fans[0].target_pwm, 50);

        let t2 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r54,
        });
        assert_eq!(t2.fans[0].target_pwm, 35);
    }

    #[test]
    fn upward_slew_from_zero_enforces_min_running_floor_without_start_pwm() {
        let cpu = base_sensor("cpu");
        let mut fan = base_fan("fan", vec!["cpu"], vec![point(50, 0), point(100, 200)]);
        fan.max_pwm_step_per_sec = 4.0;
        fan.min_start_pwm = None;
        fan.min_running_pwm = Some(35);

        let mut engine =
            ControlEngine::new(make_config(vec![cpu], vec![fan], 0, quiet_derivative()));

        let r50 = reading(50.0);
        assert_eq!(
            engine
                .step(&TickInput {
                    dt_secs: 1.0,
                    readings: &r50
                })
                .fans[0]
                .target_pwm,
            0
        );

        // Curve demands 40 PWM (60 C). Restarting from 0 with slew=4 PWM/s must
        // jump directly to min_running_pwm=35 instead of outputting 4, 8, 12...
        let r60 = reading(60.0);
        let t1 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r60,
        });
        assert_eq!(t1.fans[0].target_pwm, 35);

        // Next 1 s tick slews smoothly above the running floor: 35 + 4 = 39.
        let t2 = engine.step(&TickInput {
            dt_secs: 1.0,
            readings: &r60,
        });
        assert_eq!(t2.fans[0].target_pwm, 39);
    }
}
