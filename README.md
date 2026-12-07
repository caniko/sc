# SmartCool

<!-- simit:badges:start -->

![CI](https://img.shields.io/badge/CI-managed-2088ff) [![docs](https://img.shields.io/badge/docs-enabled-6f42c1)](docs)

<!-- simit:badges:end -->

SmartCool is a Linux fan control daemon for systems with temperature sensors and PWM controls in `/sys/class/hwmon`. It controls NVIDIA GPU fans individually through NVML (`nvidia` config, `sc nvidia`) and can hold a faulty fan at the firmware minimum.

The repository includes the `sc` daemon and CLI, shared configuration and IPC types, hwmon helpers, hardware detection, and `sc-nixgen`, which generates NixOS configurations from detected hardware and optional tuning data.

## Development

Build the daemon:

```sh
nix build .#smartcool
```

Run the full flake checks:

```sh
nix flake check
```

Enter the development shell:

```sh
nix develop
```

## NixOS

Import the flake's `nixosModules.default` and enable the service on the host:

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

Before enabling control, configure the host's sensors, fans, and conservative fan curves. Sensor resolution errors abort startup before manual control. Once control starts, an unreadable or out-of-range linked sensor triggers PWM `255`, even on the first tick; runtime-suspended GPU sensors are skipped.

`sc-nixgen detect` emits a disabled starter module for review. Review the
`sc-nixgen benchmark` plan before passing `--apply`; without it, the benchmark
is read-only, and `sc-nixgen identify --fan <name>`
supports single-channel inspection/test runs. Applied identification and benchmark
transactions attempt to restore each fan's original PWM and control mode on
normal exit, errors, panics, and handled SIGINT/SIGTERM; verify fan control
after a failure or abrupt termination.

`sc asusd` separately discovers, previews, transactionally applies, and resets
ASUS firmware fan curves over D-Bus. Read-only `status`, `verify`, and bounded
`monitor --expect-stopped` distinguish stored/driver curve state from observed
RPM, even on firmware fans without writable PWM controls. The independent
NixOS option `services.smartcool.asusd` configures these curves without enabling
the live hwmon daemon.

The shared [firmware-table contract](docs/src/reference/firmware-tables.md)
provides offline full-table validation and transaction-state tests for future
backends, not Intel GPU control. Intel i915/Xe monitoring skips input reads when
runtime PM is inactive or unknown and preserves zero RPM without inferring which
physical fan it represents.
