# Acoustic learning on ASUS firmware-controlled laptops

SmartCool uses an explicitly selected raw internal microphone to measure fan
noise and reversible joint CPU/GPU firmware fan sweeps to find a repeatable
noise increase with little extra cooling. Raw audio stays in memory; reports
retain derived digital-level measurements, thermal/fan observations, and
experiment metadata (including workload arguments, hardware identity, and
capture setup).

These measurements are relative **dBFS**, not calibrated dB(A). The built-in
microphone does not measure sound at the listener's ear. Keep the laptop
position, lid, room, microphone port and gain fixed. Speech, music, movement,
clipping, silence, gain changes and capture loss invalidate learning. Test in a
quiet environment even if external noise is steady.

## Observe a spin-up cycle

Run capture as the logged-in desktop user with the internal-microphone port
active. SmartCool rejects the processed/default microphone and playback monitors.

```sh
sc acoustic capture --source alsa_input.pci-0000_65_00.6.analog-stereo --duration-seconds 30
sc asusd acoustics --microphone alsa_input.pci-0000_65_00.6.analog-stereo --duration-seconds 120
```

The second command emits timestamped microphone metrics, actual RPM and
temperatures, then peak noise, equivalent digital level, fan-start counts and
peak RPM. An interrupted observation fails acceptance. `--maximum-noise-dbfs`
is meaningful only with the same qualified capture setup.

## Guarded learning

Preview first: `--apply` runs the foreground workload and changes curves.
Run the controller with hardware-control privileges and use `--capture-user`
to access audio in the desktop user's session. Stop any active
`smartcool-asusd-quiet.service` before benchmarking. On managed hosts, also
run mutating experiments within the host's execution lease.

```sh
sc asusd benchmark \
  --microphone alsa_input.pci-0000_65_00.6.analog-stereo --capture-user can \
  --context atlas-adjacent-ac-lid-open --gpu 0000:01:00.0 \
  --levels 70:70,100:100,130:130,160:160 \
  --cpu-ppt 15,25,35 --cpu-stop-c 85 --gpu-stop-c 70 \
  --report /run/nomad-cpu-acoustic.json \
  -- stress-ng --cpu 8 --verify --timeout 2h --metrics-brief
```

Add `--apply` before `--` to execute. For GPU and combined loads, supply a
working NVIDIA workload and `--require-gpu-load`. On hosts where an NVIDIA
display device is present, pass it with `--gpu`, even in CPU-only trials;
CPU-only runs on hosts without an NVIDIA display device can omit `--gpu`,
while hosts with multiple NVIDIA display devices remain unsupported for
applied benchmarks.
`--gpu-clock-mhz` takes exclusive ownership of the trial's NVIDIA clock request
and attempts to reset it to driver defaults during cleanup (check the clock
policy after a failure or abrupt exit); it cannot preserve an unrelated
pre-existing lock. Do not share that control with another clock manager.

The benchmark:

- uses asusd curve transactions rather than manual hwmon PWM;
- preserves the original full-speed emergency endpoint and stops **before**
  its interpolation band, including before the first workload is started;
- rejects requested normal PWM above 200/255;
- checks stored and active driver tables, real RPM, temperature, package power,
  NVIDIA utilization/power/effective clocks, and microphone freshness;
- requires a stable temperature window; a settling timeout is inconclusive;
- repeats at least three times, reversing alternate sweeps;
- matches CPU and GPU heat input separately and requires every repetition to
  support the selected noise/cooling knee;
- stops the workload's process group before restoring fan and power requests
  on normal failure, deadline or interruption;
- preserves newer externally written curves/PPT rather than overwriting them;
- writes a metrics-only report (including failure/restoration status)
  atomically when report generation succeeds; any failure before atomic
  replacement (during setup, hardware-identity collection, or writing the
  report) can leave an earlier report at a reused path, so use a unique
  `--report` path per trial.

Foreground workloads must stay in their process group. For workloads with
descendants, use a systemd control group to contain crashes. The direct child
also receives a parent-death signal. If the controller is killed, firmware
retains emergency cooling, but restoration of mutable asusd/PPT/clock state is
not guaranteed. Verify/reapply the declaration after an abrupt controller exit
before resuming qualification.

`--yield-to-amc[=AMC]` shares the machine with [AMC](https://github.com/caniko/amc)
admission. When any request in the capture user's coordinator (the caller's
without `--capture-user`) waits for capacity, the benchmark stops the workload
and keeps the trial curve until those requests finish. It then restarts the
workload and repeats the interrupted settle/measurement window. The report
counts `amc_yields`. The benchmark ignores requests blocked only by a pause
marker or an unavailable native manager. Yield time counts against
`--duration-seconds`; the workload must tolerate restarts. Do not admit the
workload through that coordinator: its own queued request would look like a
waiter.

Optional `--throughput-counter` uses a monotonically increasing counter owned
by the workload to track completed work. Keep workload verification and
throughput results with the report: a cooling sweep alone does not prove
acceptable application performance.

```sh
sc acoustic analyze --report /run/nomad-cpu-acoustic.json
sc acoustic envelope --reports /path/to/case-1.json /path/to/case-2.json --out /path/to/common-envelope.json
```

These commands cannot promote failed, unrestored, inconsistent or inconclusive
reports. Envelope synthesis intersects **measured joint pairs**; it does not
combine independent CPU/GPU minima into an untested pair.
The output remains a candidate until all intended scopes pass acceptance.

## Everyday enforcement

`services.smartcool.asusd.quietControl` provides a watchdog-supervised power
controller. `QuietPolicy.pkl` defines the input, which you can validate without
hardware:

```sh
sc acoustic validate-policy --config /path/to/quiet.pkl
```

Start live control on the qualified NixOS host through
`smartcool-asusd-quiet.service` (configured by
`services.smartcool.asusd.quietControl`, which provides the systemd watchdog,
restart-on-failure, and resume handling). For a manual foreground run without
those service protections:

```sh
sc asusd supervise --config /path/to/quiet.pkl
```

All three platform profiles must share the learned fan ceiling. The firmware
table stays below it until its narrow emergency interpolation band. Predictive
temperature rise reduces CPU PPT and NVIDIA clocks first; recovery requires a
cool margin and dwell. Emergency fan requests use actual emergency temperature
or a telemetry/fan fault and remain protected by hysteresis across profile
changes. NVIDIA runtime suspension is distinct from missing required telemetry.
Driver/curve/RPM errors do not count as silence.

The policy records measured fan-start PWM, a qualification identifier and exact
DMI, BIOS, kernel, NVIDIA-driver and GPU identities. Requalify if an identity
changes. ASUS PPT limits are discovered and read back. Reduced power
uses device minima, not one assumed minimum for all three controls. While
active, the supervisor owns NVIDIA locked clocks. Firmware, asusd and the
supervisor have distinct responsibilities; the manual SmartCool hwmon daemon
must not control those fans.

Before runtime promotion, qualify CPU, verified NVIDIA GPU, combined load,
short bursts, recovery, all platform profiles, physical/mobile states,
AC/battery changes, GameMode, suspend/resume and interruption. Verify that
reducing power reduces heat under load. Test emergency/fault decisions with
simulated telemetry; do not deliberately overheat the machine. Acoustic knees,
safe emergency boundaries and performance cost are measurement outputs; a
successful build does not establish them.
