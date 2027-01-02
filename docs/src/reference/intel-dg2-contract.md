# Intel DG2 fan control contract

SmartCool can request an i915 fan table and observe cooling behavior. It
cannot read the table back. The DG2 path is independent of
`sc_core::firmware_curve`: leave that module unchanged. Never use
`Readback::Firmware`, `FirmwareReported`, a cached curve or a successful
write as evidence of firmware acceptance.

## Shared types

The qualification harness, CLI and supervisor use `sc_core::intel_dg2`:

```rust
use std::path::PathBuf;

pub enum Dg2Provenance {
    Unqualified,
    Prepared,
    SubmittedUnverified,
    ResponseObserved,
    RecoveryRequired,
    Invalidated,
    StockRequested,
    StockObserved,
}

pub struct BoardQualification {
    pub schema_version: u32,
    pub pci_vendor: u16,
    pub pci_device: u16,
    pub subsys_vendor: u16,
    pub subsys_device: u16,
    pub vbios_or_gsc_id: String,
    pub dual_fan_verified: bool,
    pub shared_tach: bool,
    pub min_steady_percent: u8,
    pub max_hot_temp_c: u8,
    pub stall_rpm_threshold: u32,
    pub settle_seconds: u64,
    pub stock_fallback_verified: bool,
    pub s3_invalidation_verified: bool,
    pub reset_invalidation_verified: bool,
    pub qualified_at_utc: String,
    pub notes: String,
}

pub struct IntelDg2CurvePoint {
    pub temp_c: u8,
    pub percent: u8,
}

pub struct IntelDg2Config {
    pub pci_bdf: String,
    pub qualification_path: PathBuf,
    pub curve: Vec<IntelDg2CurvePoint>,
    pub poll_interval_ms: u64,
    pub overheat_temp_c: u8,
    pub stall_debounce_secs: u64,
    pub restore_stock_on_stop: bool,
}
```

## Qualification and activation

The harness writes a version 1 JSON object at `qualification_path`. Use
exactly the `BoardQualification` keys and types above, decimal integers
for PCI IDs and a UTC timestamp for `qualified_at_utc`. Record the firmware
identifier, measured limits, slew time and test conditions. Set verification
flags only from witnessed tests on that board. Verify **both** physical
fans independently: one shared tach cannot prove both turned. Test stock
fallback by observing behavior, not by checking the write result. For S3
and GT/GPU reset, record epoch and state before and after each event; do
not infer one verification flag from the other.

Before every custom submission, including a restart or resume:

1. Resolve the configured PCI function, not the first GPU or a fixed
   `hwmon1`. Require the i915 driver and the unique device-level
   `hwmon/hwmonN` with `name` equal to `i915` and all three DG2 attributes.
   The kernel exposes them only on `IS_DG2(i915)` devices. Never substitute
   a per-GT sensor, another BDF or a generic PWM backend.
2. Reject a missing, unreadable, malformed or unsupported qualification.
   Require all fields, `schema_version == 1` and
   `dual_fan_verified && stock_fallback_verified && s3_invalidation_verified && reset_invalidation_verified`.
   Match `pci_vendor`, `pci_device`, `subsys_vendor`, `subsys_device`
   numerically to live `vendor`, `device`, `subsystem_vendor`,
   `subsystem_device`, respectively. Missing identity is not a match.
   `reset_invalidation_verified` records separate reset evidence, not a
   substitute for S3 verification.
3. Require `1..=9` usable points. `temp_c` is in `0..=120` and strictly
   increasing. `percent` is nondecreasing, at most `100` and at least
   `min_steady_percent` at **every** point. Only an explicitly qualified
   floor of `0` permits fan-stop. The last usable point must request
   `100` percent at or below both `qualification.max_hot_temp_c` and 85 °C.
   Reject violations; do not sort, clamp, round or append points.
4. Require `poll_interval_ms` in `500..=10000`, a positive stall RPM
   threshold and `stall_debounce_secs >= 5`. The combined settle and
   debounce time must fit in milliseconds. Require `overheat_temp_c` in
   `1..=95`, at or above the endpoint temperature. Check the recovery
   interlock and live telemetry below before writing. A failed gate never
   authorizes a custom write.

Write only the usable points, once, to `dg2_fan_table` (`0200`), for example
`40:35,60:55,75:80,85:100`. Use integer °C and percent, not m°C or PWM
bytes. The kernel adds the trailing sentinel. To request stock, write
`stock` to the same file. Never read it or retry a short write as a suffix.

## Provenance and recovery

Read `dg2_fan_table_state` and `dg2_fan_reset_epoch` (both `0444`) on the
same device. The latter is a decimal `u64` starting at zero. Each value
ends in LF. Bracket writes, state reads and observations with epoch reads;
require the same device, an unchanged epoch and the expected state before
crediting a result. An unknown state or unreadable epoch is never success.

| Driver state           | Strongest claim from that state alone                        |
| ---------------------- | ------------------------------------------------------------ |
| `stock_default`        | Initial driver state only. No observation of stock behavior. |
| `submitted_unverified` | `SubmittedUnverified`, not proof of which curve is running.  |
| `stock_requested`      | `StockRequested`, not proof of restoration.                  |
| `recovery_required`    | `RecoveryRequired`, even after process restart.              |
| `invalidated`          | `Invalidated`. Discard prior evidence.                       |

`Unqualified` means activation lacks evidence. `Prepared` means a complete
validated request, not a write. Only a complete write with matching driver
state in the same epoch establishes submission of **this** request.
`ResponseObserved` and `StockObserved` additionally require fresh, measured
post-settle behavior attributable to the corresponding request in that
epoch. A nonzero RPM alone, a shared tach, a saved request, historical
qualification or process startup cannot establish either observation.
Neither observation is table readback. Report the raw driver state separately
from local provenance; validation cannot overwrite a recovery condition.

`status` reports `ResponseObserved` only while the supervisor holds the
observation file locked in `/run/smartcool`. The hwmon instance, epoch,
settings and qualification must match, without a hazard or interlock.
Stale files after exit never count. The raw state stays `submitted_unverified`.

- S3 resume and GT/GPU reset each increment the epoch. The kernel changes
  `submitted_unverified` and `stock_requested` to `invalidated` in the same
  update. Drop prepared data, observations, timers and device handles on
  invalidation, even if a later read shows the same state string. Rediscover
  and revalidate before a new request. An increment never proves stock.
- A failed pair after the header returns `-EIO` and leaves
  `recovery_required`. Treat any uncertain write, including a short write
  or loss of confirmation, as `RecoveryRequired`. Preserve that interlock
  per device across process exits, including a crash during submission:
  durably record the pending operation and epoch before writing. Clear
  the pending record only on a confirmed outcome. Check both the record
  and kernel state under the writer lock on startup. A missing lock owner
  is not evidence of recovery.
- Never replay an uncertain submission on restart, watchdog failure or
  wake. Stop the supervisor and run `sc intel-dg2 stock --config <path>`.
  Require confirmation before preparing a new table. The kernel retains
  `recovery_required` across an increment. Neither a reset, rebind, reboot
  nor loss of the runtime directory clears the durable interlock.

## Live safety checks

Use `sc_hwmon::intel_dg2` for the bound device. Accept samples only with
`runtime_status == "active"`. Treat missing, stale, suspended, malformed or
unreadable readings as unknown, never as zero (`.unwrap_or(0)` is forbidden).
Read `temp1_input` in m°C and `fan1_input` in RPM. Retain the fractional
degrees when comparing the temperature with `overheat_temp_c`.

- On an active target, missing inputs, an unavailable tach or a package
  temperature at or above `overheat_temp_c` trigger an immediate `stock`
  request. No settle or debounce applies. Never wake a suspended GPU
  for a write. If the device goes inactive during custom control and
  fallback cannot run, require explicit recovery when active.
  Read-only commands report the hazard without writing.
  Emergency stock still runs if journal storage fails, subject to the same
  writer lease, binding, epoch, state and power checks. Report the failure
  and require explicit recovery. Never relax journaling for a custom table.
  Within one poll, recheck temperature and control state without consuming
  another pulse delta from `fan1_input`.
- To report a spin-up, require a stopped, dedicated tach before the write
  and at least the qualified RPM threshold at the first settled sample.
  The temperature must not have risen and the curve must request nonzero
  duty at that temperature. Otherwise keep `SubmittedUnverified`.
- Time from successful submission using a monotonic clock. Start counting
  low RPM only after elapsed time `>= settle_seconds`. Once
  `fan1_input < stall_rpm_threshold` holds continuously for
  `>= stall_debounce_secs` after that window, request `stock` immediately.
  A sample at or above the threshold clears the low-RPM timer. Fan-stop
  qualification does not disable the safety checks.
- Stop custom control on a trip. A confirmed stock write gives
  `StockRequested`; a failed or uncertain fallback gives `RecoveryRequired`.
  Report the trip. Never let a restart loop undo fallback. The stop policy
  cannot suppress emergency fallback.

## CLI and ownership

```text
sc intel-dg2 {status, validate, apply, stock, supervise} --config <path> [--json]
```

`--config` selects standalone Pkl or JSON settings or an `intel_dg2`
section. `validate --offline` checks the settings and qualification
without opening a device. It cannot verify the live PCI identity.
`--json` changes presentation only. Report target BDF, epoch, kernel state,
provenance and errors without inventing missing readings or an active table.
Return failure on denied activation, lock contention or uncertain writes.

| Command     | Contract                                                                                                                               |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `status`    | Read-only discovery, telemetry and provenance.                                                                                         |
| `validate`  | Check eligibility and the entire curve without writing.                                                                                |
| `apply`     | Submit once for attended use. It is not a persistent supervisor.                                                                       |
| `stock`     | Explicit recovery. Require the active DG2 target and lock, but not a valid curve, qualification or sensor readings.                    |
| `supervise` | Validate, submit and keep monitoring. Signal readiness only after successful startup; feed the watchdog from the running control loop. |

All writers, including the qualification harness, must hold the same
nonblocking exclusive `flock` on `/run/smartcool/intel-dg2-<sanitized-bdf>.lock`
(mode `0600`, `O_NOFOLLOW`). Require a zero-padded `dddd:bb:dd.f` PCI BDF,
lowercase it and replace `:` and `.` with `_` (`0000:03:00.0` becomes
`0000_03_00_0`). Use a root-owned runtime directory and one stable lock
inode. Hold the descriptor from before preflight through the final write
and confirmation, for the full lifetime of `supervise`. Never unlink a live
lock. This coordinates cooperating writers only. On orderly supervisor
stop with a live custom request, request stock before releasing the lock
if `restore_stock_on_stop` is true. Shutdown must neither clear a pending
recovery nor write a stale request to a replacement device.

## NixOS

`services.smartcool.intelDg2.enable` defaults to `false` and is independent
of `services.smartcool.enable`. `services.smartcool.intelDg2.settings`
uses the `IntelDg2Config` fields and `curve` entries above. Default
`restore_stock_on_stop` to `true`; require the remaining settings explicitly.
Render `/etc/smartcool/intel-dg2.pkl`. Do not generate a qualification or
supply a default curve. Install the SmartCool package for DG2-only use.

- `smartcool-intel-dg2.service` is a persistent `Type=notify` unit with
  `NotifyAccess=main` and a watchdog. Run
  `sc intel-dg2 supervise --config /etc/smartcool/intel-dg2.pkl`.
  A restart must honor the recovery interlock.
- `smartcool-intel-dg2-sleep.service` is a `Type=oneshot` unit wanted by and
  ordered before `sleep.target`, with `RemainAfterExit=true`,
  `StopWhenUnneeded=true` and `ExecStart = "${pkgs.coreutils}/bin/true"`.
  On resume use
  `ExecStop = systemctl try-restart --no-block smartcool-intel-dg2.service`.
  Do not stop the supervisor on sleep entry or unconditionally start it on
  wake. An intentionally stopped service stays stopped.
- Leave `services.smartcool.enable = false` to let thinkfan control CPU
  and case fans. DG2 owns only the qualified GPU table. The manual daemon
  still conflicts with `thinkfan.service`.
