use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub poll_interval_ms: u64,
    pub derivative: DerivativeConfig,
    #[serde(default)]
    pub sensors: Vec<SensorConfig>,
    #[serde(default)]
    pub fans: Vec<FanConfig>,
    #[serde(default)]
    pub nvidia: Vec<crate::nvidia::NvidiaGpu>,
    #[serde(default)]
    pub tuning: TuningConfig,
    /// Hysteresis band in °C for all hwmon profiles. The default (0) follows
    /// every reading. Rises to or above the held temperature and drops larger
    /// than the band take effect immediately. For drops smaller than or equal
    /// to the band, fan curves hold the previous temperature for up to 10
    /// accumulated seconds, then use the current filtered temperature.
    ///
    /// Emergency mode has no timeout. It ends only when the raw temperature
    /// is strictly below `limit - hysteresis`.
    #[serde(default)]
    pub hysteresis: u32,
}

/// Legacy tuning section. The daemon no longer runs closed-loop estimators, so
/// no tuning knobs remain; the empty struct keeps old configurations loading
/// because serde ignores the removed keys.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TuningConfig {}

// Serde's struct derive also accepts positional arrays. DG2 records must
// name every field, especially the evidence authorizing a zero duty. Keep
// the normal missing/duplicate/unknown field checks without buffering a map.
macro_rules! dg2_record {
    ($(#[$attr:meta])* pub struct $name:ident {
        $($(#[$setting:meta])* pub $field:ident: $ty:ty,)*
    }) => {
        $(#[$attr])*
        pub struct $name {
            $(pub $field: $ty,)*
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
                struct Record;

                impl<'de> serde::de::Visitor<'de> for Record {
                    type Value = $name;

                    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        fmt.write_str(concat!("a ", stringify!($name), " object"))
                    }

                    fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<$name, M::Error> {
                        #[derive(Deserialize)]
                        #[serde(deny_unknown_fields)]
                        struct Fields {
                            $($(#[$setting])* $field: $ty,)*
                        }
                        let fields = Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                        Ok($name { $($field: fields.$field,)* })
                    }
                }

                de.deserialize_map(Record)
            }
        }
    };
}
pub(crate) use dg2_record;

dg2_record! {
    /// One usable i915 table entry, in whole degrees Celsius and percent.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
    pub struct IntelDg2CurvePoint {
        pub temp_c: u8,
        pub percent: u8,
    }
}

dg2_record! {
    /// Separate from the motherboard/NVIDIA daemon's [`Config`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct IntelDg2Config {
        pub pci_bdf: String,
        pub qualification_path: PathBuf,
        pub curve: Vec<IntelDg2CurvePoint>,
        pub poll_interval_ms: u64,
        pub overheat_temp_c: u8,
        pub stall_debounce_secs: u64,
        #[serde(default = "default_true")]
        pub restore_stock_on_stop: bool,
    }
}

fn default_true() -> bool {
    true
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DerivativeConfig {
    /// Enable proactive derivative boost. Disable for spiky Zen 5 sensors.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Number of samples in the rolling window
    pub window_size: usize,
    /// °C/s threshold to trigger proactive fan boost
    pub boost_threshold: f64,
    /// PWM units/s to relax when dT/dt < 0
    pub decay_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorConfig {
    pub name: String,
    /// hwmon chip name (e.g. "k10temp", "nct6799")
    pub hwmon: String,
    /// Temperature sensor index (e.g. 1 → temp1_input)
    pub index: u32,
    /// When multiple hwmon chips share the same name (e.g. two "amdgpu" for
    /// iGPU + dGPU), this 0-based instance index selects which one to use.
    /// Defaults to 0 (first match). Ordered by sysfs hwmon number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwmon_instance: Option<u32>,
    /// Optional first-order EWMA smoothing time constant in seconds (0 disables smoothing).
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub smoothing_tau_s: f64,
    /// Raw temperature (°C) that bypasses smoothing, dwell, and slew immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_temp_c: Option<f64>,
}

/// Physical location of a fan in the case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FanPosition {
    Front,
    Rear,
    Top,
    Bottom,
    Side,
    CpuCooler,
    GpuCooler,
}

/// Direction of airflow relative to the case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AirflowDirection {
    /// Pulling cool air into the case
    Intake,
    /// Pushing hot air out of the case
    Exhaust,
}

/// Physical topology of a fan — where it sits and which way it blows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanTopology {
    pub position: FanPosition,
    pub direction: AirflowDirection,
    /// Optional group name — fans in the same group are benchmarked and
    /// controlled together (e.g. "front_intake", "top_exhaust").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanConfig {
    pub name: String,
    /// hwmon chip name for the fan controller
    pub hwmon: String,
    /// PWM channel index (e.g. 2 → pwm2)
    pub pwm_index: u32,
    /// When multiple hwmon chips share the same name, this 0-based instance
    /// index selects which one to use. Defaults to 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwmon_instance: Option<u32>,
    /// Physical topology — position, airflow direction, group membership
    pub topology: FanTopology,
    /// Names of sensors that drive this fan
    pub sensors: Vec<String>,
    /// Temperature-to-PWM curve points (must be sorted by temp ascending)
    pub curve: Vec<CurvePoint>,
    /// Curves for individual linked sensors whose normal range differs
    /// (e.g. GPU junction vs CPU Tctl). Sensors without one use `curve`;
    /// the fan runs at the highest PWM any linked sensor asks for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sensor_curves: Vec<SensorCurve>,
    /// Seconds desired PWM must remain above current PWM before ramping up.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub spin_up_dwell_s: f64,
    /// Maximum PWM slew rate in PWM units per second (0 = unlimited).
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub max_pwm_step_per_sec: f64,
    /// Measured minimum PWM to start a stopped fan from 0 RPM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_start_pwm: Option<u8>,
    /// Measured lowest PWM that sustains rotation once spinning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_running_pwm: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorCurve {
    pub sensor: String,
    pub curve: Vec<CurvePoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurvePoint {
    /// Temperature threshold in °C
    pub temp: u32,
    /// PWM value (0-255) at this temperature
    pub pwm: u8,
}

impl FanConfig {
    /// Linearly interpolate PWM from the curve for a given temperature.
    pub fn interpolate_pwm(&self, temp_c: f64) -> u8 {
        interpolate(&self.curve, temp_c)
    }

    /// PWM that one linked sensor asks for, via its own curve if it has one.
    pub fn sensor_pwm(&self, sensor: &str, temp_c: f64) -> u8 {
        let curve = self
            .sensor_curves
            .iter()
            .find(|c| c.sensor == sensor)
            .map_or(&self.curve, |c| &c.curve);
        interpolate(curve, temp_c)
    }
}

/// Linearly interpolate PWM from a sorted curve.
fn interpolate(curve: &[CurvePoint], temp_c: f64) -> u8 {
    if curve.is_empty() {
        return 0;
    }

    let temp = temp_c;

    // Below lowest point
    if temp <= curve[0].temp as f64 {
        return curve[0].pwm;
    }

    // Above highest point
    if temp >= curve.last().unwrap().temp as f64 {
        return curve.last().unwrap().pwm;
    }

    // Find the two surrounding points and interpolate
    for window in curve.windows(2) {
        let lo = &window[0];
        let hi = &window[1];
        let lo_temp = lo.temp as f64;
        let hi_temp = hi.temp as f64;

        if temp >= lo_temp && temp <= hi_temp {
            let ratio = (temp - lo_temp) / (hi_temp - lo_temp);
            let pwm = lo.pwm as f64 + ratio * (hi.pwm as f64 - lo.pwm as f64);
            return pwm.round() as u8;
        }
    }

    curve.last().unwrap().pwm
}

pub fn load(path: &Path) -> Result<Config> {
    let config: Config = load_pkl(path)
        .with_context(|| format!("failed to evaluate Pkl config: {}", path.display()))?;

    validate(&config)?;
    Ok(config)
}

/// Load standalone DG2 settings or the optional typed `intel_dg2` section.
/// This checks the static limits, not the board or live device. Stock recovery
/// needs only the target BDF and must not depend on custom-curve validation.
pub fn load_intel_dg2_config(path: &Path) -> Result<IntelDg2Config> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Standalone(IntelDg2Config),
        Section {
            intel_dg2: IntelDg2Config,
            pci_bdf: Option<String>,
        },
    }

    let input = if path.extension().is_some_and(|ext| ext == "json") {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read DG2 config: {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid DG2 JSON config: {}", path.display()))?
    } else {
        load_pkl(path)?
    };
    let mut config = match input {
        Input::Standalone(config) => config,
        Input::Section { intel_dg2, pci_bdf } => {
            anyhow::ensure!(
                pci_bdf.is_none(),
                "ambiguous DG2 target: both pci_bdf and intel_dg2 supplied"
            );
            intel_dg2
        }
    };
    config.validate()?;
    config.pci_bdf.make_ascii_lowercase();
    Ok(config)
}

/// Evaluate a Pkl file. The error keeps the evaluator's own message: a pklx
/// report displays only its outermost "Failed to evaluate" wrapper.
pub fn load_pkl<T>(path: &Path) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create Pkl evaluation runtime")?;

    runtime
        .block_on(pklx::eval_to_typed(
            path,
            pklx::pklr::EvalOptions::default(),
        ))
        .map_err(|e| {
            let mut causes: Vec<String> = e.chain().map(ToString::to_string).collect();
            causes.dedup();
            anyhow::anyhow!(
                "failed to evaluate Pkl {}: {}",
                path.display(),
                causes.join(": ")
            )
        })
}

fn validate(config: &Config) -> Result<()> {
    crate::nvidia::validate(&config.nvidia)?;
    // An nvidia-only host (e.g. one GPU) needs no hwmon sensors or fans.
    if config.nvidia.is_empty() || !config.fans.is_empty() {
        anyhow::ensure!(
            !config.sensors.is_empty(),
            "at least one sensor is required"
        );
        anyhow::ensure!(!config.fans.is_empty(), "at least one fan is required");
    }
    anyhow::ensure!(config.poll_interval_ms > 0, "poll_interval_ms must be > 0");
    anyhow::ensure!(
        config.derivative.window_size >= 2,
        "derivative window_size must be >= 2"
    );
    anyhow::ensure!(
        config.derivative.boost_threshold.is_finite() && config.derivative.boost_threshold >= 0.0,
        "derivative boost_threshold must be finite and >= 0"
    );
    anyhow::ensure!(
        config.derivative.decay_rate.is_finite() && config.derivative.decay_rate >= 0.0,
        "derivative decay_rate must be finite and >= 0"
    );

    let mut sensor_names = HashSet::new();
    for sensor in &config.sensors {
        anyhow::ensure!(
            !sensor.name.trim().is_empty(),
            "sensor name must not be empty"
        );
        anyhow::ensure!(
            !sensor.hwmon.trim().is_empty(),
            "sensor '{}' has empty hwmon",
            sensor.name
        );
        anyhow::ensure!(
            sensor.index > 0,
            "sensor '{}' index must be > 0",
            sensor.name
        );
        anyhow::ensure!(
            sensor.smoothing_tau_s.is_finite() && (0.0..=600.0).contains(&sensor.smoothing_tau_s),
            "sensor '{}' smoothing_tau_s must be finite and within 0..=600",
            sensor.name
        );
        if let Some(limit) = sensor.emergency_temp_c {
            anyhow::ensure!(
                limit.is_finite() && (30.0..=145.0).contains(&limit),
                "sensor '{}' emergency_temp_c must be finite and within 30..=145",
                sensor.name
            );
        }
        anyhow::ensure!(
            sensor_names.insert(sensor.name.as_str()),
            "duplicate sensor name '{}'",
            sensor.name
        );
    }

    let mut fan_names = HashSet::new();
    let mut fan_channels = HashSet::new();

    for fan in &config.fans {
        anyhow::ensure!(!fan.name.trim().is_empty(), "fan name must not be empty");
        anyhow::ensure!(
            !fan.hwmon.trim().is_empty(),
            "fan '{}' has empty hwmon",
            fan.name
        );
        anyhow::ensure!(
            fan.pwm_index > 0,
            "fan '{}' pwm_index must be > 0",
            fan.name
        );
        anyhow::ensure!(
            fan_names.insert(fan.name.as_str()),
            "duplicate fan name '{}'",
            fan.name
        );
        anyhow::ensure!(
            fan_channels.insert((&fan.hwmon, fan.hwmon_instance, fan.pwm_index)),
            "fan '{}' shares its hwmon channel with another fan",
            fan.name
        );
        anyhow::ensure!(
            fan.spin_up_dwell_s.is_finite() && (0.0..=600.0).contains(&fan.spin_up_dwell_s),
            "fan '{}' spin_up_dwell_s must be finite and within 0..=600",
            fan.name
        );
        anyhow::ensure!(
            fan.max_pwm_step_per_sec.is_finite()
                && (0.0..=255.0).contains(&fan.max_pwm_step_per_sec),
            "fan '{}' max_pwm_step_per_sec must be finite and within 0..=255",
            fan.name
        );
        if let Some(pwm) = fan.min_start_pwm {
            anyhow::ensure!(
                pwm >= 1,
                "fan '{}' min_start_pwm must be >= 1 when set",
                fan.name
            );
        }
        if let Some(pwm) = fan.min_running_pwm {
            anyhow::ensure!(
                pwm >= 1,
                "fan '{}' min_running_pwm must be >= 1 when set",
                fan.name
            );
        }
        anyhow::ensure!(
            !fan.sensors.is_empty(),
            "fan '{}' must reference at least one sensor",
            fan.name
        );
        validate_curve(&fan.name, &fan.curve)?;
        let mut curve_sensors = HashSet::new();
        for sc in &fan.sensor_curves {
            anyhow::ensure!(
                fan.sensors.contains(&sc.sensor),
                "fan '{}' has a curve for unlinked sensor '{}'",
                fan.name,
                sc.sensor
            );
            anyhow::ensure!(
                curve_sensors.insert(sc.sensor.as_str()),
                "fan '{}' has two curves for sensor '{}'",
                fan.name,
                sc.sensor
            );
            validate_curve(&format!("{} ({})", fan.name, sc.sensor), &sc.curve)?;
        }

        // Verify all referenced sensors exist
        for sensor_ref in &fan.sensors {
            anyhow::ensure!(
                sensor_names.contains(sensor_ref.as_str()),
                "fan '{}' references unknown sensor '{}'",
                fan.name,
                sensor_ref
            );
        }
    }

    Ok(())
}

fn validate_curve(fan: &str, curve: &[CurvePoint]) -> Result<()> {
    anyhow::ensure!(
        curve.len() >= 2,
        "fan '{}' curve must contain at least two points",
        fan
    );
    for window in curve.windows(2) {
        anyhow::ensure!(
            window[0].temp < window[1].temp,
            "fan '{}' curve must be sorted by ascending temperature",
            fan
        );
        anyhow::ensure!(
            window[0].pwm <= window[1].pwm,
            "fan '{}' curve PWM must be non-decreasing",
            fan
        );
    }
    for point in curve {
        anyhow::ensure!(
            point.temp <= 150,
            "fan '{}' curve temperature {}°C is outside the supported 0..=150°C range",
            fan,
            point.temp
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_fan() -> FanConfig {
        FanConfig {
            sensor_curves: Vec::new(),
            name: "test".into(),
            hwmon: "nct6799".into(),
            pwm_index: 1,
            hwmon_instance: None,
            topology: FanTopology {
                position: FanPosition::Front,
                direction: AirflowDirection::Intake,
                group: None,
            },
            sensors: vec!["cpu".into()],
            curve: vec![
                CurvePoint { temp: 45, pwm: 20 },
                CurvePoint { temp: 55, pwm: 40 },
                CurvePoint { temp: 65, pwm: 80 },
                CurvePoint { temp: 75, pwm: 130 },
                CurvePoint { temp: 85, pwm: 200 },
            ],
            spin_up_dwell_s: 0.0,
            max_pwm_step_per_sec: 0.0,
            min_start_pwm: None,
            min_running_pwm: None,
        }
    }

    fn test_config() -> Config {
        Config {
            hysteresis: 0,
            poll_interval_ms: 2000,
            derivative: DerivativeConfig {
                enabled: true,
                window_size: 10,
                boost_threshold: 2.0,
                decay_rate: 0.5,
            },
            sensors: vec![SensorConfig {
                name: "cpu".into(),
                hwmon: "k10temp".into(),
                index: 1,
                hwmon_instance: None,
                smoothing_tau_s: 0.0,
                emergency_temp_c: None,
            }],
            fans: vec![test_fan()],
            nvidia: vec![],
            tuning: Default::default(),
        }
    }

    #[test]
    fn interpolate_below_curve() {
        let fan = test_fan();
        assert_eq!(fan.interpolate_pwm(30.0), 20);
    }

    #[test]
    fn interpolate_above_curve() {
        let fan = test_fan();
        assert_eq!(fan.interpolate_pwm(100.0), 200);
    }

    #[test]
    fn interpolate_exact_point() {
        let fan = test_fan();
        assert_eq!(fan.interpolate_pwm(55.0), 40);
    }

    #[test]
    fn interpolate_midpoint() {
        let fan = test_fan();
        // Midpoint between (45, 20) and (55, 40) → 30
        assert_eq!(fan.interpolate_pwm(50.0), 30);
    }

    #[test]
    fn validation_rejects_non_monotonic_pwm() {
        let mut config = test_config();
        config.fans[0].curve[1].pwm = 10;
        let error = validate(&config).unwrap_err().to_string();
        assert!(error.contains("PWM must be non-decreasing"));
    }

    #[test]
    fn validation_rejects_duplicate_hardware_channel() {
        let mut config = test_config();
        let mut duplicate = test_fan();
        duplicate.name = "second".into();
        config.fans.push(duplicate);
        let error = validate(&config).unwrap_err().to_string();
        assert!(error.contains("shares its hwmon channel"));
    }

    #[test]
    fn legacy_tuning_keys_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-tuning.pkl");
        std::fs::write(
            &path,
            r#"
poll_interval_ms = 2000
derivative = new {
  window_size = 10
  boost_threshold = 2.0
  decay_rate = 0.5
}
tuning = new {
  ewma_span = 20
  ccf_buffer_size = 120
  ccf_max_lag = 30
  step_threshold = 15
  response_window = 60
  regression_min_samples = 60
}
sensors = new Listing {
  new {
    name = "cpu"
    hwmon = "k10temp"
    index = 1
  }
}
fans = new Listing {
  new {
    name = "test"
    hwmon = "nct6799"
    pwm_index = 1
    topology = new {
      position = "cpu_cooler"
      direction = "exhaust"
    }
    sensors = new Listing { "cpu" }
    curve = new Listing {
      new { temp = 45; pwm = 20 }
      new { temp = 85; pwm = 200 }
    }
  }
}
"#,
        )
        .unwrap();

        let config = load(&path).unwrap();
        assert_eq!(config.sensors.len(), 1);
        assert_eq!(config.fans.len(), 1);
    }

    #[test]
    fn validation_rejects_non_finite_derivative_values() {
        let mut config = test_config();
        config.derivative.boost_threshold = f64::NAN;
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("boost_threshold"));

        let mut config = test_config();
        config.derivative.decay_rate = f64::INFINITY;
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("decay_rate"));
    }

    #[test]
    fn parse_pkl_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.pkl");
        std::fs::write(
            &path,
            r#"
poll_interval_ms = 2000
derivative = new {
  window_size = 10
  boost_threshold = 2.0
  decay_rate = 0.5
}
sensors = new Listing {
  new {
    name = "cpu"
    hwmon = "k10temp"
    index = 1
  }
}
fans = new Listing {
  new {
    name = "test"
    hwmon = "nct6799"
    pwm_index = 1
    topology = new {
      position = "cpu_cooler"
      direction = "exhaust"
    }
    sensors = new Listing { "cpu" }
    curve = new Listing {
      new { temp = 45; pwm = 20 }
      new { temp = 85; pwm = 200 }
    }
  }
}
"#,
        )
        .unwrap();

        let config = load(&path).unwrap();
        assert_eq!(config.sensors.len(), 1);
        assert_eq!(config.fans.len(), 1);
        assert_eq!(config.fans[0].curve.len(), 2);
    }

    #[test]
    fn parse_sensor_curves_and_hysteresis() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.pkl");
        let fan = |extra: &str| {
            format!(
                r#"
poll_interval_ms = 2000
hysteresis = 3
derivative = new {{
  window_size = 10
  boost_threshold = 2.0
  decay_rate = 0.5
}}
sensors = new Listing {{
  new {{ name = "cpu"; hwmon = "k10temp"; index = 1 }}
  new {{ name = "gpu_junction"; hwmon = "amdgpu"; index = 2 }}
}}
fans = new Listing {{
  new {{
    name = "front"
    hwmon = "nct6799"
    pwm_index = 1
    topology = new {{ position = "front"; direction = "intake" }}
    sensors = new Listing {{ "cpu" "gpu_junction" }}
    curve = new Listing {{
      new {{ temp = 45; pwm = 0 }}
      new {{ temp = 95; pwm = 255 }}
    }}
    sensor_curves = new Listing {{
      new {{
        sensor = "{extra}"
        curve = new Listing {{
          new {{ temp = 50; pwm = 0 }}
          new {{ temp = 110; pwm = 255 }}
        }}
      }}
    }}
  }}
}}
"#
            )
        };
        std::fs::write(&path, fan("gpu_junction")).unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.hysteresis, 3);
        assert_eq!(config.fans[0].sensor_pwm("gpu_junction", 80.0), 128);
        assert_eq!(config.fans[0].sensor_pwm("cpu", 70.0), 128);

        std::fs::write(&path, fan("cpu_ccd1")).unwrap();
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("unlinked sensor"));
    }

    #[test]
    fn invalid_pkl_error_mentions_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.pkl");
        std::fs::write(&path, "not valid pkl =").unwrap();

        let err = load(&path).unwrap_err().to_string();
        assert!(err.contains("failed to evaluate Pkl config"));
        assert!(err.contains("invalid.pkl"));
    }

    #[test]
    fn pkl_config_still_requires_sensors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-sensors.pkl");
        std::fs::write(
            &path,
            r#"
poll_interval_ms = 2000
derivative = new {
  window_size = 10
  boost_threshold = 2.0
  decay_rate = 0.5
}
sensors = new Listing {}
fans = new Listing {}
"#,
        )
        .unwrap();

        let err = load(&path).unwrap_err().to_string();
        assert!(err.contains("at least one sensor is required"));
    }

    #[test]
    fn validation_checks_quiet_control_bounds() {
        let mut config = test_config();
        config.sensors[0].smoothing_tau_s = -1.0;
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("smoothing_tau_s"));

        let mut config = test_config();
        config.sensors[0].emergency_temp_c = Some(25.0);
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("emergency_temp_c"));

        let mut config = test_config();
        config.fans[0].spin_up_dwell_s = 700.0;
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("spin_up_dwell_s"));

        let mut config = test_config();
        config.fans[0].max_pwm_step_per_sec = 300.0;
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("max_pwm_step_per_sec"));

        let mut config = test_config();
        config.fans[0].min_start_pwm = Some(0);
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("min_start_pwm"));

        let mut config = test_config();
        config.fans[0].min_running_pwm = Some(0);
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("min_running_pwm"));

        let mut config = test_config();
        config.derivative.enabled = false;
        config.sensors[0].smoothing_tau_s = 15.0;
        config.sensors[0].emergency_temp_c = Some(95.5);
        config.fans[0].spin_up_dwell_s = 25.0;
        config.fans[0].max_pwm_step_per_sec = 5.0;
        config.fans[0].min_start_pwm = Some(45);
        config.fans[0].min_running_pwm = Some(30);
        validate(&config).unwrap();
    }
}
