# Runtime Commands

Use `sc` to run the daemon and query it.

Start the daemon with the default configuration path:

```sh
sc daemon
```

Or specify a Pkl file:

```sh
sc daemon --config /path/to/config.pkl
```

Validate a Pkl configuration:

```sh
sc config --validate /path/to/config.pkl
```

Query current sensor and fan state:

```sh
sc status
```

Show thermal integral data:

```sh
sc tuning
```

Fan/sensor coupling is measured by `sc-nixgen benchmark`; the daemon no longer
reports closed-loop online estimates.

Queries connect to `/run/smartcool/sc.sock`. If the daemon is down or the socket
is unavailable, the IPC client reports a failed connection to SmartCool.

## asusd Firmware Curves

`sc asusd` talks directly to the running `asusd` service over the system D-Bus.
It discovers platform profiles and CPU, GPU, or MID fan support at runtime.
`sc asusd` neither uses model allowlists nor invokes `asusctl`.

Show supported profiles, stored curves, kernel-exposed curves, and observed RPM/temperatures:

```sh
sc asusd status
sc asusd status --json
```

Preview a typed Pkl configuration without changing firmware state:

```sh
sc asusd apply --config /path/to/asusd.pkl
```

Apply it explicitly:

```sh
sc asusd apply --config /path/to/asusd.pkl --apply
```

Before writing, SmartCool verifies every requested profile and fan and
snapshots each affected curve. It reads back each write exactly from asusd's
stored configuration. If a write or verification fails, SmartCool attempts to
roll back the attempted curves in reverse order and reports any rollback
failures. Raw PWM stays on the firmware's `0..255` scale, including zero-PWM
fan-stop regions.

Verify all declared profiles against stored configuration and the **active** profile's enable state against the kernel (comparing kernel-exposed curve points for enabled curves):

```sh
sc asusd verify --config /etc/smartcool/asusd.pkl --json
```

Verification never switches profiles, checks inactive profiles only in asusd
storage, and compares kernel curve points only for enabled curves on the active
profile (for a disabled active curve, only the kernel enable state is checked).
Unsupported, mismatched, ambiguous, or unreadable active curves fail.
Kernel curve attributes show driver state, not an independent EC read-back;
matching points do not prove the physical fans stopped.

Measure a settled 15-minute fan-stop window:

```sh
sc asusd monitor --duration-seconds 900 --interval-ms 5000 --expect-stopped --json
```

Read-only monitoring needs neither the SmartCool daemon nor writable PWM
controls. Each sample rediscovers hwmon chips and labels, including ASUS
RPM-only fans. Missing/unreadable RPM is unknown, never zero. Monitoring polls
GPU inputs only when runtime PM reports the device active. A sample fails if
either profile read (before or after the sample) differs from the starting
profile; with `--expect-stopped`, any failed sample fails the run.

JSON monitoring emits a `type: "sample"` object per sample, then a
`type: "summary"` object with sample counts and maximum RPM per expected fan
across samples with valid readings for every expected fan; the map can be empty.
`--expect-stopped` exits unsuccessfully unless **every** sample reports
readable zero RPM for every fan listed by `asusd` for that profile. Duration is
bounded to 1–86400 seconds and intervals to 250–60000 milliseconds. This proves
zero reported RPM at sample times for those fans, not continuous physical
silence between samples or under untested workloads.

Reset one profile to its firmware defaults, first as a preview and then explicitly:

```sh
sc asusd reset --profile quiet
sc asusd reset --profile quiet --apply
```

Reset also snapshots the profile; if reset or read-back verification fails,
SmartCool attempts to restore the saved curves and original active profile, and
reports rollback failures. Verify fan control after a failure. Apply and reset
both check that the active profile is unchanged. Reset read-back checks the fan
set, not the default curve points.

These persistent `asusd` firmware curves are separate from `sc daemon`, which
continuously reads hwmon temperatures and writes live hwmon PWM from fan curves
and derivative boost, reporting thermal integrals separately through
`sc tuning`.

## NVIDIA fans

Show every GPU's name, driver, temperature, power, fan count, min/max range, and per-fan speed and control policy (read-only):

```sh
sc nvidia status
```

Stop any fan controller managing the target GPU's fans before running
`sc nvidia identify` or `sc-nixgen benchmark-nvidia --apply`: both write NVML
fan speeds without coordinating with other controllers, and cleanup requests
automatic driver defaults rather than restoring a previous manual policy.

Find which physical fan is which: command the selected fan to the driver-reported maximum and the others to the minimum, then attempt to restore automatic control (also on Ctrl-C; confirm with `sc nvidia status`):

```sh
sc nvidia identify --device 0000:01:00.0 --fan 1 --seconds 15
```

Suggest a curve for healthy fans. Start your own GPU load first; the benchmark
does not generate NVIDIA load. Without `--apply`, it only prints the plan. An
applied run writes NVML fan speeds directly (stop any controller managing the
target GPU's fans first) and attempts to return the fans to automatic driver
control on exit rather than restoring a previous manual policy (verify automatic
control afterward, e.g. with `sc nvidia status`, as restore failures may not be
surfaced):

```sh
sc-nixgen benchmark-nvidia --device 0000:01:00.0 --disabled-fan 1 --target-c 75 --apply
```
