# Configuration

SmartCool evaluates Pkl into `sc_core::config::Config`. User configurations
can use `amends` with the canonical schema, `pkl/SmartCoolConfig.pkl`, for
Pkl-side structure checks.

Top-level fields:

- `poll_interval_ms`: daemon poll interval in milliseconds; must be positive.
- `derivative`: derivative boost configuration.
- `sensors`: temperature sensor definitions. At least one is required unless only `nvidia` is configured.
- `fans`: PWM fan definitions. At least one is required unless only `nvidia` is configured.
- `nvidia`: optional list of NVIDIA GPUs driven through NVML (see below).
- `tuning`: accepted for backward compatibility but ignored.
- `hysteresis`: optional, in degrees C (default `0`). In all hwmon profiles,
  fan curves immediately follow rises above the held peak and drops more
  than this amount below it. For drops less than or equal to the band,
  curves accept the current filtered temperature after 10 accumulated
  seconds below the peak. A rebound below the peak still counts toward the hold.
  Emergency release depends on temperature, not the timer.
  The 10-second cap limits how long curves retain a stale peak. It is shorter
  than the rise dwell on typical profiles. It neither cancels accrued dwell
  nor guarantees that fans stop 10 seconds after a raw temperature drop.
  NVML uses the separate `nvidia[].hysteresis` setting.
  `sc-nixgen` writes `0` during detection, preserves the input when generating
  without usable tuning data, and writes at least `3` when generating with tuning data.

`derivative` fields:

- `window_size`: rolling sample window of at least `2`.
- `boost_threshold`: finite, non-negative threshold for proactive PWM boost, in C/s of temperature rise.
- `decay_rate`: finite, non-negative PWM units per tick by which derivative boost relaxes.

Each sensor has:

- `name`: logical sensor name.
- `hwmon`: hwmon chip name.
- `index`: temperature input index, for example `1` for `temp1_input`.
- `hwmon_instance`: optional zero-based chip instance when names are duplicated.

Each fan has:

- `name`: logical fan name.
- `hwmon`: hwmon chip name.
- `pwm_index`: PWM channel index, for example `2` for `pwm2`.
- `hwmon_instance`: optional zero-based chip instance when names are duplicated.
- `topology`: physical position, airflow direction, and optional group.
- `sensors`: names of sensors that drive the fan.
- `curve`: temperature-to-PWM points sorted by ascending temperature.
- `sensor_curves`: optional list of `{ sensor, curve }` for linked sensors with different normal ranges, such as a GPU junction next to CPU Tctl. Any linked sensor without a `sensor_curves` entry uses `curve`. The highest request sets the base PWM; derivative boost can raise the final PWM.

Supported fan positions are `front`, `rear`, `top`, `bottom`, `side`, `cpu_cooler`, and `gpu_cooler`.

Supported airflow directions are `intake` and `exhaust`.

Curve validation requires:

- Every fan curve has at least two points.
- Curve temperatures are strictly ascending.
- Curve PWM values are non-decreasing.
- Every sensor referenced by a fan exists in `sensors`.
- Each `sensor_curves` entry names a sensor linked to that fan, at most once, and its curve follows the same rules.

Sensor resolution errors abort startup before manual control. On every tick,
including the first, any unreadable or out-of-range (outside `0<temp<=150C`)
linked sensor that is not skipped triggers PWM `255` for that fan.
Runtime-suspended GPU sensors are skipped; if all linked sensors are skipped,
the fan idles at its default curve floor.

The daemon no longer estimates fan/sensor coupling online: the control loop
couples PWM and temperature, making those estimates structurally biased.
Measure coupling in open loop with `sc-nixgen benchmark`.

## NVIDIA fans

Each `nvidia` entry controls the fans of one GPU through NVML (`libnvidia-ml.so.1`, provided by the NixOS module from `hardware.nvidia.package`):

- `device`: PCI bus id such as `"0000:01:00.0"`, or an NVML index such as `"0"`.
- `hysteresis`: optional degrees C (default `0`); a falling temperature must drop more than this below the held value before the curve follows it down.
- `fans`: list of `{ index, disabled = false, curve }`. `curve` is a list of `{ temp, percent }` points.

Validation requires strictly ascending temperatures, non-decreasing percents
in `0..=100`, at least two points per enabled fan, and unique fan indexes. At
startup, every `index` must be below the driver's `num_fans`.

Each tick, SmartCool reads GPU temperature, gives enabled fans their
interpolated percent clamped to the driver's min/max range, and sets disabled
fans to the minimum. If at least one fan is configured as disabled and the
driver minimum is above `0`, SmartCool warns once per GPU that those fans
cannot fully stop. If it cannot read the temperature, it commands
every enabled fan to the maximum. SmartCool attempts to return the fans to
automatic driver control on shutdown, error, or panic (logging restoration
failures).

When `num_fans` is `1`, SmartCool rejects disabling the only reported fan index
at startup (one NVML fan index does not establish that multiple physical fans
share a controller; consult device-specific service guidance before altering
fan hardware).

```nix
services.smartcool.nvidia = [
  {
    device = "0000:01:00.0";
    hysteresis = 2;
    fans = [
      { index = 0; curve = [ { temp = 40; percent = 30; } { temp = 80; percent = 100; } ]; }
      { index = 1; disabled = true; }
    ];
  }
];
```
