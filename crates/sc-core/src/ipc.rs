use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

pub const SOCKET_PATH: &str = "/run/smartcool/sc.sock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    Status,
    Tuning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Status(StatusResponse),
    Tuning(TuningResponse),
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub sensors: Vec<SensorStatus>,
    pub fans: Vec<FanStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorStatus {
    pub name: String,
    pub temp_c: f64,
    pub dt_per_sec: f64,
    /// Effective temperature seen by curves after EWMA smoothing, hysteresis,
    /// and emergency bypass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_temp_c: Option<f64>,
    /// True while raw temperature is in emergency bypass.
    #[serde(default)]
    pub emergency: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanStatus {
    pub name: String,
    pub pwm: u8,
    pub rpm: u32,
    pub base_pwm: u8,
    pub boost_applied: i16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuningResponse {
    pub coupling_matrix: Vec<CouplingEntry>,
    pub step_responses: Vec<StepResponseEntry>,
    pub cross_correlations: Vec<CorrelationEntry>,
    pub thermal_integrals: Vec<IntegralEntry>,
    /// Minimal fan sets per heat source, measured by `sc-nixgen benchmark`.
    #[serde(default)]
    pub load_profiles: Vec<LoadProfile>,
    /// Measured PWM-to-RPM characterization per controllable fan.
    #[serde(default)]
    pub fan_curves: Vec<FanRpmProfile>,
    /// Measured idle temperatures and steady-state residual noise per sensor.
    #[serde(default)]
    pub idle_baselines: Vec<SensorBaseline>,
    /// Measured heat-source power couplings (W per +10 PWM) for Tjmax-limited loads.
    #[serde(default)]
    pub power_couplings: Vec<PowerCouplingEntry>,
    /// Intermediate PWM diminishing-returns sweeps per load.
    #[serde(default)]
    pub speed_sweeps: Vec<SpeedSweepResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PwmRpmPoint {
    pub pwm: u8,
    pub rpm: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanRpmProfile {
    pub fan: String,
    /// Minimum PWM that starts rotation from 0 RPM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_pwm: Option<u8>,
    /// Lowest PWM that sustains rotation once spinning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_running_pwm: Option<u8>,
    /// True when PWM 0 yields 0 RPM.
    pub supports_zero_rpm: bool,
    /// Measured RPM at PWM 255.
    pub max_rpm: u32,
    /// Measured (pwm, rpm) sweep points.
    pub points: Vec<PwmRpmPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorBaseline {
    pub sensor: String,
    /// Idle mean temperature (°C) with fans at full speed.
    pub cooled_idle_c: f64,
    /// Idle mean temperature (°C) with fans at floor PWM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_idle_c: Option<f64>,
    /// Measured steady-state residual noise standard deviation (°C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual_noise_c: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PowerCouplingEntry {
    pub fan: String,
    /// Heat source: "cpu" or "gpu".
    pub load: String,
    /// Power change in W per +10 PWM (positive = faster fan unlocks more watts).
    pub watts_per_10_pwm: f64,
    pub r_squared: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeedSweepPoint {
    pub pwm: u8,
    pub fan_rpms: Vec<u32>,
    pub temps_c: std::collections::BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_w: Option<f64>,
    /// Per-device power readings (W) in meter order (`None` when a meter is
    /// unavailable or failed to read) so multi-GPU sweeps preserve working
    /// meters and detect incomplete coverage instead of silently dropping them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub device_powers_w: Vec<Option<f64>>,
    pub mean_freq_mhz: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeedSweepResult {
    pub load: String,
    pub fans: Vec<String>,
    pub points: Vec<SpeedSweepPoint>,
    /// Strict knee PWM retaining cooling/power/clock near PWM 255.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knee_pwm: Option<u8>,
    /// Quiet-first knee PWM allowing a small controlled thermal/power budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_knee_pwm: Option<u8>,
}

/// The cheapest fan set that keeps one heat source as cool, and as
/// unthrottled, as running every fan at full speed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadProfile {
    /// Heat source: "cpu" or "gpu".
    pub load: String,
    /// Sensors that represent this heat source.
    pub sensors: Vec<String>,
    /// Fans that must ramp for this load; the rest can stay at their floor.
    pub needed_fans: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingEntry {
    pub fan: String,
    pub sensor: String,
    /// °C change per +10 PWM (from multivariate OLS)
    pub beta: f64,
    pub r_squared: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResponseEntry {
    pub fan: String,
    pub sensor: String,
    /// Static gain: °C per unit PWM
    pub gain_k: f64,
    /// Time constant in ticks (63% of response)
    pub tau_ticks: f64,
    /// Time constant in seconds (63% of response), when measured in open-loop time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tau_secs: Option<f64>,
    pub n_events: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorrelationEntry {
    pub fan: String,
    pub sensor: String,
    /// Peak normalized cross-correlation coefficient
    pub peak_ccf: f64,
    /// Lag in ticks at peak correlation
    pub optimal_lag: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegralEntry {
    pub sensor: String,
    /// Cumulative thermal energy (°C·s above baseline)
    pub integral: f64,
    pub baseline: f64,
}

/// Send a request to the daemon and return the response.
pub fn query(request: Request) -> Result<Response> {
    let mut stream = UnixStream::connect(SOCKET_PATH)
        .context("failed to connect to smartcool daemon (is it running?)")?;

    let mut request_json = serde_json::to_string(&request)?;
    request_json.push('\n');
    stream.write_all(request_json.as_bytes())?;
    stream.flush()?;

    let reader = BufReader::new(&stream);
    let line = reader
        .lines()
        .next()
        .context("no response from daemon")?
        .context("failed to read response")?;

    let response: Response = serde_json::from_str(&line)?;
    Ok(response)
}
