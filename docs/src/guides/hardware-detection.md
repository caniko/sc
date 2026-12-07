# Hardware Detection

`sc-nixgen detect` scans `/sys/class/hwmon` for temperature sensors and controllable PWM channels.

By default, sensor discovery focuses on CPU and GPU chips. Detection scans
every discovered chip for fan PWM channels, which often live on motherboard
embedded controllers.

Run detection:

```sh
nix run .#sc-nixgen -- detect --output smartcool.nix
```

Detection inventories hardware and generates a disabled module
(`services.smartcool.enable = false`). Review the hardware mapping and curves
before enabling it. Finding a PWM channel is not enough.

Inspect one channel without writing sysfs:

```sh
nix run .#sc-nixgen -- identify --fan fan1
```

Opt in to the short, reversible test:

```sh
nix run .#sc-nixgen -- identify --fan fan1 --apply --duration 5
```

The command records the original PWM and control mode and attempts to restore
both on normal exit, errors, panics, and handled SIGINT/SIGTERM; verify fan
control after a failure or abrupt termination. Do not use `--apply` while a
different fan-control daemon is managing the same channel.

Include motherboard embedded-controller sensors:

```sh
nix run .#sc-nixgen -- detect --include-ec --output smartcool.nix
```

Generate a topology template for benchmarking:

```sh
nix run .#sc-nixgen -- detect \
  --output smartcool.nix \
  --topology-template topology.pkl
```

Edit the topology template to match the case layout, then run:

```sh
nix run .#sc-nixgen -- benchmark --topology topology.pkl
```

The benchmark is read-only unless you pass `--apply`. Like `identify --apply`,
`benchmark --apply` takes manual PWM control without coordinating with an
existing controller—stop any controller managing the affected channels, review
the topology, and confirm a recovery path first:

```sh
nix run .#sc-nixgen -- benchmark --topology topology.pkl --apply
```

Benchmark fan PWM writes use the same transaction-safe restoration path; GPU
stress separately changes the performance mode on **every** discovered `amdgpu`
card that exposes the sysfs control (not only cards whose sensors the benchmark
resolved) and attempts to restore them. Verify fan control and every affected
AMD GPU's performance mode after a failure or abrupt exit.
`--generate-nix` requires an applied run, can still write a module even when no
CPU or GPU stress phase ran, and—unlike detection output—sets
`services.smartcool.enable = true`; review the generated module before
importing and activating it.

Each controllable direct cooler and ungrouped case-fan channel is a sweep unit;
controllable channels in a case-fan `group` are swept together. The benchmark
runs only phases with corresponding sensors, and the built-in GPU stressor
requires AMD GPU clock controls (forcing AMD clocks does not launch a GPU
workload). If a GPU sensor resolves without a compatible AMD card—for example
on an NVIDIA-only system—the GPU phase fails rather than skips, so the
benchmark can finish its CPU sweep and then abort without writing tuning data. Under CPU stress and then GPU stress, each
unit runs at full speed or its requested floor (30 PWM for coolers, 0 for case
fans; if a driver rejects a request with `EINVAL`, the benchmark tries higher
PWM values). With up to four units, the benchmark tests every combination in
Gray-code order and then in reverse, balancing run order; the analysis fits
linear drift using actual sample times.
With more units, it starts all fans at full speed and uses backward elimination.
It tries dropping one unit at a time, largest first, measures each candidate
twice around an all-max reference, and keeps the drop if the reduced set passes. That
takes 2 + 3k runs instead of 2·2^k but can miss cheaper sets that cannot be
reached by dropping one unit at a time.

Both methods record the cheapest measured set by configured fan count (summing
topology-declared fan counts per sweep unit, including undriveable followers in
the unit's group, though not an undriveable original group representative) that
keeps every target sensor no more than the larger of measured noise and 1 °C
above the all-max temperature. To distinguish throttling from headroom, the
benchmark reads the first readable CPU RAPL package meter (requires root) and
only GPU hwmon directories represented by resolved sensors, rejecting power
drops beyond the larger of measured noise and 3% of all-max power. If no power
meter is available, it uses temperature-only selection. It falls back to keeping
every fan if only some of those resolved GPU directories report power or if a
selected meter fails to read.
When measured load profiles are available, `--generate-nix` links each fan only
to loads that need it; fans no measured load needs still keep their coupled or
original sensors, and their reserve curve holds **base** PWM at the floor until
the sensor passes its target temperature (derivative boost can raise the actual
command sooner). If no stress phase ran, `--generate-nix` keeps the original
sensor links and curves for the remaining controllable fans rather than
generating tuned load curves. Because it can still emit `services.smartcool.enable = true`
even when no sensors resolved (leaving empty sensor links that the daemon
rejects at startup), keep the service disabled until at least one valid sensor
is configured and every fan has a valid sensor link.

The detector classifies known CPU chips such as `k10temp`, `coretemp`, and `zenpower`; GPU chips such as `amdgpu`, `nvidia`, and `nouveau`; and common motherboard EC prefixes such as `nct6`, `it8`, `w83`, `f71`, and `asus`.

When hwmon chips share a name, the generated config can use `hwmon_instance`
to select a specific sysfs instance.
