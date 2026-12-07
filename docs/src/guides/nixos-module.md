# NixOS Module

SmartCool's NixOS module, `nixosModules.default`, defines `services.smartcool`:

- `enable`: starts the SmartCool daemon.
- `package`: provides the daemon binary.
- `settings`: attribute set the module serializes to `/etc/smartcool/config.pkl`.

Example configuration shape:

```nix
{
  services.smartcool = {
    enable = true;
    settings = {
      poll_interval_ms = 2000;
      derivative = {
        window_size = 10;
        boost_threshold = 2.0;
        decay_rate = 0.5;
      };
      sensors = [{name = "cpu"; hwmon = "k10temp"; index = 1;}];
      fans = [{
        name = "cpu-fan";
        hwmon = "nct6799";
        pwm_index = 2;
        topology = {position = "cpu_cooler"; direction = "exhaust";};
        sensors = ["cpu"];
        curve = [{temp = 40; pwm = 100;} {temp = 90; pwm = 255;}];
      }];
    };
  };
}
```

When enabled, the service:

- Writes `/etc/smartcool/config.pkl`.
- Starts `sc daemon -c /etc/smartcool/config.pkl`.
- Uses `Type=notify`.
- Reports ready only after a successful control tick and services the systemd watchdog.
- Restarts on failure.
- Conflicts with Thinkfan and releases fan control across suspend/resume.
- Creates the runtime directory used by the IPC socket.

## asusd Firmware Curves

`services.smartcool.asusd` manages firmware curves through `asusd` without
enabling the SmartCool hwmon daemon. `services.asusd.enable` must already be `true`.

```nix
{
  services.asusd.enable = true;

  services.smartcool.asusd = {
    enable = true;
    profiles = {
      balanced = [
        {
          fan = "CPU";
          temp = [30 40 50 60 70 80 90 100];
          pwm = [0 10 30 60 100 150 210 255];
          enabled = true;
        }
        {
          fan = "GPU";
          temp = [30 40 50 60 70 80 90 100];
          pwm = [0 10 30 60 100 150 210 255];
        }
      ];
    };
  };
}
```

Profile names are `balanced`, `performance`, `quiet`, `low_power`, and `custom`; fan names are `CPU`, `GPU`, and `MID`. Every curve has exactly eight non-decreasing temperatures at or below 100°C and eight non-decreasing raw PWM values in `0..255`.

The module writes `/etc/smartcool/asusd.pkl` and starts `smartcool-asusd.service`
after and as part of `asusd.service`. The oneshot runs
`sc asusd apply --config /etc/smartcool/asusd.pkl --apply` with the CLI's
capability checks, exact read-back, and rollback. It writes neither
`fan_curves.ron` nor `services.asusd.fanCurvesConfig`.

### Laptop mode

`services.smartcool.asusd.laptopMode.fanStopTemp` requests zero PWM at
qualifying curve points to reduce fan running hours when temperatures allow:

```nix
services.smartcool.asusd.laptopMode.fanStopTemp = {
  CPU = 65;
  GPU = 60;
};
```

In every profile, points at or below a fan's stop temperature
(`laptop_fan_stop_c` in the Pkl config) request zero PWM. Firmware interpolates
the ramp from the last stopped point and owns start/stop hysteresis. SmartCool
leaves the final point intact and rejects stop temperatures at or above it.
A stored zero is only a request: confirm fan stop with
`sc asusd monitor --expect-stopped`. Choose temperatures the chassis and
battery tolerate without airflow.

`asusd` stores firmware curves and activates them on platform profile changes.
`services.smartcool.enable` instead starts a live controller that drives hwmon
PWM channels continuously from sensor readings. Do not enable it just to use
firmware curves.
