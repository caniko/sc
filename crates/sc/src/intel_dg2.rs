//! GPU-only i915 control. A confirmed request is not firmware readback.
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use sc_core::intel_dg2::{
    load_intel_dg2_config, valid_bdf, validate_curve, BoardQualification, Dg2Lifecycle,
    Dg2Provenance as Provenance, IntelDg2Config,
};
use sc_hwmon::intel_dg2::{Dg2Telemetry, Dg2Transport, KernelDg2State as State, SysfsDg2Device};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct Options {
    /// Standalone DG2 settings or a configuration containing intel_dg2
    #[arg(long)]
    config: PathBuf,
    /// Emit one JSON object per report
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Inspect live telemetry and qualification without a writer lease
    Status(Options),
    /// Check the entire safety envelope without submitting a table
    Validate {
        #[command(flatten)]
        options: Options,
        /// Check configuration and board evidence only, without sysfs
        #[arg(long)]
        offline: bool,
    },
    /// Submit the qualified table once, without ongoing protection
    Apply(Options),
    /// Explicitly request factory cooling and acknowledge recovery
    Stock(Options),
    /// Submit and monitor the GPU until SIGINT or SIGTERM
    Supervise(Options),
}

fn qualify(config: &IntelDg2Config) -> Result<BoardQualification> {
    let path = &config.qualification_path;
    let bytes = fs::read(path).with_context(|| format!("read qualification {}", path.display()))?;
    let board = serde_json::from_slice(&bytes).context("parse DG2 qualification JSON")?;
    validate_curve(config, &board)?;
    Ok(board)
}

// Recovery must still work when the curve or qualification is broken.
pub fn stock_bdf(path: &Path) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Target {
        Named { pci_bdf: String },
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Named {
            pci_bdf: Option<String>,
            intel_dg2: Option<Target>,
        },
    }
    let Input::Named { pci_bdf, intel_dg2 } = if path.extension().is_some_and(|ext| ext == "json") {
        serde_json::from_slice(&fs::read(path)?)?
    } else {
        sc_core::config::load_pkl(path)?
    };
    let bdf = match (pci_bdf, intel_dg2) {
        (Some(bdf), None) | (None, Some(Target::Named { pci_bdf: bdf })) => bdf,
        _ => bail!("expected exactly one DG2 PCI target"),
    };
    ensure!(valid_bdf(&bdf), "invalid PCI BDF: {bdf}");
    Ok(bdf.to_ascii_lowercase())
}

fn trusted_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
        "{} must be a root-owned directory not writable by group or others",
        path.display()
    );
    Ok(())
}

pub struct Lease(pub(crate) File);

impl Drop for Lease {
    fn drop(&mut self) {
        // A concurrent fork may still hold this open file description until
        // exec. Release at the end of our critical section, not its last close.
        if let Err(error) = self.0.unlock() {
            eprintln!("DG2 lease unlock failed: {error}");
        }
    }
}

pub fn lease(path: &Path) -> Result<Lease> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "not a DG2 lease file");
    file.try_lock()
        .with_context(|| format!("cannot lease {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(Lease(file))
}

// Share the runtime pending record with the qualification harness. Mirror it
// outside /run: a reboot is not a witnessed increment of the old driver epoch.
pub struct Journal<'a> {
    bdf: &'a str,
    lock: PathBuf,
    pending: [PathBuf; 2],
    fault: PathBuf,
    leases: Option<(Lease, Lease)>,
}

impl<'a> Journal<'a> {
    pub fn new(bdf: &'a str, runtime: &Path, state: &Path) -> Self {
        let stem = format!("intel-dg2-{}", bdf.replace([':', '.'], "_"));
        let pending = format!("{stem}.pending.json");
        Self {
            bdf,
            lock: runtime.join(format!("{stem}.lock")),
            pending: [runtime.join(&pending), state.join(pending)],
            fault: state.join(format!("{stem}.fault")),
            leases: None,
        }
    }

    fn acquire(mut self) -> Result<Self> {
        for path in &self.pending {
            trusted_directory(path.parent().context("missing journal directory")?)?;
        }
        self.lock_writer()?;
        Ok(self)
    }

    pub fn lock_writer(&mut self) -> Result<()> {
        // A manual-daemon stop can remove RuntimeDirectory. Keep sc writers
        // mutually exclusive even if a different runtime inode is created.
        let durable = lease(&self.fault.with_extension("lock"))?;
        self.leases = Some((lease(&self.lock)?, durable));
        Ok(())
    }

    fn check_lease(&self) -> Result<()> {
        let (runtime, _) = self.leases.as_ref().context("missing DG2 writer lease")?;
        let held = runtime.0.metadata()?;
        let current = self.lock.symlink_metadata()?;
        ensure!(
            (held.dev(), held.ino()) == (current.dev(), current.ino()),
            "DG2 runtime lease replaced"
        );
        Ok(())
    }

    fn blocked(&self) -> Result<bool> {
        for path in &self.pending {
            if path.try_exists()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // The exclusive lock, not the file's existence, ties this observation to
    // a live watchdog. A crash or reset drops the lock even without cleanup.
    fn publish_response(&self, evidence: &Value) -> Result<Lease> {
        self.check_lease()?;
        let mut file = tempfile::NamedTempFile::new_in(self.lock.parent().context("runtime")?)?;
        serde_json::to_writer(&mut file, evidence)?;
        file.as_file().try_lock()?;
        Ok(Lease(file.persist(self.lock.with_extension("response"))?))
    }

    fn response_matches(&self, evidence: &Value) -> Result<bool> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.lock.with_extension("response"))
        {
            Ok(file) => file,
            // Read-only callers may have telemetry access but not access to
            // the supervisor's private evidence. Keep kernel provenance then.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(false)
            }
            Err(e) => return Err(e.into()),
        };
        let observed: Value = serde_json::from_reader(&file)?;
        if observed != *evidence {
            return Ok(false);
        }
        // Concurrent readers of a stale file must not masquerade as its writer.
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(fs::TryLockError::WouldBlock) => Ok(true),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn save(path: &Path, record: &Value) -> Result<()> {
        let dir = path.parent().context("missing journal directory")?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, record)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn clear(path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => {
                File::open(path.parent().context("missing journal directory")?)?.sync_all()?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    fn begin(&self, epoch: u64, table: &str) -> Result<()> {
        self.check_lease()?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let record = json!({
            "version": 1, "bdf": self.bdf, "boot_id": boot.trim(), "epoch": epoch,
            "operation": if table == "stock" { "stock" } else { "custom" }, "table": table,
        });
        for path in &self.pending {
            Self::save(path, &record)?;
        }
        Ok(())
    }

    fn interlock(&self, epoch: u64) -> Result<()> {
        self.check_lease()?;
        let record = json!({
            "version": 1, "bdf": self.bdf, "epoch": epoch, "operation": "recovery",
        });
        for path in self.pending.iter().rev() {
            if !path.try_exists()? {
                Self::save(path, &record)?;
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        for path in &self.pending {
            Self::clear(path)?;
        }
        Ok(())
    }

    // Both fsyncs can block long enough for a reset or PM transition.
    fn recheck(&self, device: &impl Dg2Transport, before: &Dg2Telemetry) -> Result<Dg2Telemetry> {
        self.check_lease()?;
        let current = device.recheck(before)?;
        ensure!(
            current.reset_epoch == before.reset_epoch
                && current.kernel_state == before.kernel_state,
            "DG2 state or epoch changed before submission; explicit stock required"
        );
        Ok(current)
    }
}

fn confirm(
    device: &impl Dg2Transport,
    before: &Dg2Telemetry,
    expected: State,
) -> Result<Dg2Telemetry> {
    let epoch = before.reset_epoch;
    let after = device.recheck(before)?;
    ensure!(
        after.reset_epoch == epoch && after.kernel_state == expected,
        "DG2 acknowledgement mismatch: expected {expected:?} at epoch {epoch}, got {:?} at {}",
        after.kernel_state,
        after.reset_epoch
    );
    Ok(after)
}

fn request_stock(
    device: &impl Dg2Transport,
    journal: &Journal<'_>,
    lifecycle: &mut Dg2Lifecycle<'_>,
    before: &Dg2Telemetry,
    trip: Option<&str>,
) -> Result<Dg2Telemetry> {
    let epoch = before.reset_epoch;
    if matches!(
        before.kernel_state,
        State::RecoveryRequired | State::Unknown(_)
    ) {
        journal.interlock(epoch)?;
    }
    // The transport won't open the table on an inactive device. A known
    // pre-write refusal is not an uncertain submission.
    ensure!(
        before.runtime_active,
        "GPU inactive; request stock when active"
    );
    lifecycle.request_stock()?;
    // A storage failure must not strand a hot GPU on a custom table. Never
    // waive the lease, device, epoch, state or runtime checks for this path.
    let record_error = match journal.begin(epoch, "stock") {
        Ok(()) => None,
        Err(e) if trip.is_some() => Some(e),
        Err(e) => return Err(e),
    };
    let current = journal.recheck(device, before)?;
    // Once recovery is journaled, even a pre-write refusal can leave the
    // previous custom policy running. Only confirmation clears the record.
    ensure!(current.runtime_active, "GPU inactive during stock request");
    device.write_stock(epoch)?;
    let after = confirm(device, &current, State::StockRequested)?;
    lifecycle.on_stock_requested(epoch)?;
    if let Some(reason) = trip {
        Journal::save(&journal.fault, &json!({"epoch": epoch, "fault": reason}))?;
        if let Some(error) = record_error {
            return Err(error).context("emergency stock confirmed but journal failed");
        }
    } else {
        Journal::clear(&journal.fault)?;
    }
    journal.finish()?;
    Ok(after)
}

pub fn stock(device: &impl Dg2Transport, journal: &Journal<'_>) -> Result<Dg2Telemetry> {
    let before = device.read_telemetry()?;
    let mut lifecycle = Dg2Lifecycle::new(before.reset_epoch);
    request_stock(device, journal, &mut lifecycle, &before, None)
        .context("DG2 stock request not confirmed")
}

fn hazard(config: &IntelDg2Config, sample: &Dg2Telemetry) -> Option<&'static str> {
    if !sample.runtime_active {
        return Some("GPU inactive");
    }
    match sample.package_temp_c {
        Some(temp) if temp >= f64::from(config.overheat_temp_c) => Some("overheat"),
        Some(temp) if temp.is_finite() => {
            (sample.fan_rpm.is_none() || sample.tach_eagain).then_some("tach unavailable")
        }
        _ => Some("package temperature unavailable"),
    }
}

fn kernel_state(state: &State) -> &str {
    match state {
        State::StockDefault => "stock_default",
        State::SubmittedUnverified => "submitted_unverified",
        State::StockRequested => "stock_requested",
        State::RecoveryRequired => "recovery_required",
        State::Invalidated => "invalidated",
        State::Unknown(raw) => raw,
    }
}

fn report(
    bdf: &str,
    device: &impl Dg2Transport,
    sample: &Dg2Telemetry,
    provenance: Provenance,
    qualified: Option<bool>,
    alert: Option<&str>,
) -> Value {
    let id = device.identity();
    json!({
        "pci_bdf": bdf,
        "pci_identity": {"vendor": id.vendor, "device": id.device,
            "subsys_vendor": id.subsys_vendor, "subsys_device": id.subsys_device},
        "runtime_active": sample.runtime_active,
        "package_temp_c": sample.package_temp_c,
        "fan_rpm": sample.fan_rpm,
        "tach_eagain": sample.tach_eagain,
        "dg2_fan_table_state": kernel_state(&sample.kernel_state),
        "dg2_fan_reset_epoch": sample.reset_epoch,
        "provenance": provenance, "qualification_valid": qualified, "alert": alert,
    })
}

impl Options {
    fn print(&self, value: Value) -> Result<()> {
        let mut out = io::stdout().lock();
        if self.json {
            writeln!(out, "{value}")?;
        } else if let Value::Object(fields) = value {
            for (key, value) in fields {
                writeln!(out, "{key}: {value}")?;
            }
        }
        Ok(())
    }
}

const RECOVERY: &str =
    "RecoveryRequired: stop supervision and run sc intel-dg2 stock --config <path>";
const LATCHED: &str = "safety trip latched; inspect cooling and explicitly request stock";

fn response_evidence(
    config: &IntelDg2Config,
    board: &BoardQualification,
    device: &impl Dg2Transport,
    epoch: u64,
) -> Value {
    json!({"config": config, "board": board, "hwmon": device.hwmon_inode(), "epoch": epoch})
}

pub fn inspect(
    config: &IntelDg2Config,
    journal: &Journal<'_>,
    device: &impl Dg2Transport,
) -> Result<(Value, bool)> {
    let sample = device.read_telemetry()?;
    let mut lifecycle = Dg2Lifecycle::new(sample.reset_epoch);
    let check = qualify(config).and_then(|q| {
        lifecycle.prepare(config, &q, device.identity())?;
        Ok(q)
    });
    let pending = journal.blocked()?;
    let mut provenance = match sample.kernel_state {
        _ if pending => Provenance::RecoveryRequired,
        State::RecoveryRequired | State::Unknown(_) => Provenance::RecoveryRequired,
        State::Invalidated => Provenance::Invalidated,
        State::StockRequested => Provenance::StockRequested,
        State::SubmittedUnverified => Provenance::SubmittedUnverified,
        State::StockDefault => Provenance::Unqualified,
    };
    let alert = if provenance == Provenance::RecoveryRequired {
        Some(RECOVERY)
    } else if journal.fault.try_exists()? {
        Some(LATCHED)
    } else {
        hazard(config, &sample)
    };
    let valid = check.is_ok() && alert.is_none();
    if let Ok(board) = &check {
        if valid
            && provenance == Provenance::SubmittedUnverified
            && journal.response_matches(&response_evidence(
                config,
                board,
                device,
                sample.reset_epoch,
            ))?
        {
            provenance = Provenance::ResponseObserved;
        }
    }
    let mut result = report(
        journal.bdf,
        device,
        &sample,
        provenance,
        Some(check.is_ok()),
        alert,
    );
    result["valid"] = json!(valid);
    if let Err(e) = check {
        result["error"] = json!(format!("{e:#}"));
    }
    Ok((result, valid))
}

pub fn run(command: Command, interrupt: fn() -> Result<Arc<AtomicBool>>) -> Result<()> {
    let options = match &command {
        Command::Validate { options, .. }
        | Command::Status(options)
        | Command::Apply(options)
        | Command::Stock(options)
        | Command::Supervise(options) => options,
    };
    let runtime = Path::new("/run/smartcool");
    let state = Path::new("/var/lib/smartcool");
    let sys = Path::new("/sys");
    let execute = || -> Result<bool> {
        if matches!(command, Command::Stock(_)) {
            let bdf = stock_bdf(&options.config)?;
            let journal = Journal::new(&bdf, runtime, state).acquire()?;
            let device = SysfsDg2Device::open(sys, &bdf)?;
            let sample = stock(&device, &journal)?;
            options.print(report(
                &bdf,
                &device,
                &sample,
                Provenance::StockRequested,
                None,
                None,
            ))?;
            return Ok(true);
        }
        let config = load_intel_dg2_config(&options.config)?;
        let bdf = &config.pci_bdf;
        let journal = Journal::new(bdf, runtime, state);
        let open = || SysfsDg2Device::open(sys, bdf);
        match command {
            Command::Validate { offline: true, .. } => {
                qualify(&config)?;
                options.print(json!({"pci_bdf": bdf, "offline": true, "valid": true}))?;
                Ok(true)
            }
            Command::Status(_) | Command::Validate { .. } => {
                let (report, valid) = inspect(&config, &journal, &open()?)?;
                options.print(report)?;
                Ok(matches!(command, Command::Status(_)) || valid)
            }
            Command::Apply(_) | Command::Supervise(_) => {
                let journal = journal.acquire()?;
                let stop = matches!(command, Command::Supervise(_))
                    .then(interrupt)
                    .transpose()?;
                let mut supervisor =
                    Supervisor::start(&config, &journal, &open, &Instant::now, stop.as_deref())?;
                if stop.is_some() {
                    supervisor.run(options)?;
                    Ok(true)
                } else {
                    supervisor.report(options)?;
                    Ok(supervisor.provenance() == Provenance::SubmittedUnverified)
                }
            }
            Command::Stock(_) => unreachable!(),
        }
    };
    match execute() {
        Ok(true) => Ok(()),
        Ok(false) => bail!("DG2 activation denied"),
        Err(e) => {
            if options.json {
                options.print(json!({"valid": false, "error": format!("{e:#}")}))?;
            }
            Err(e)
        }
    }
}

#[derive(Default)]
struct Watchdog {
    submitted: Option<Instant>,
    settle: Duration,
    stall_rpm: u32,
    low: Option<Instant>,
    spin_up: Option<(f64, BoardQualification)>,
    response: Option<Lease>,
}

fn sustained(since: &mut Option<Instant>, bad: bool, now: Instant, delay: Duration) -> bool {
    if !bad {
        *since = None;
        return false;
    }
    now.duration_since(*since.get_or_insert(now)) >= delay
}

// Keep the clock and discovery injectable: timestamps must be taken *after*
// the corresponding read or confirmed submission, not at loop entry.
pub struct Supervisor<'a, D> {
    config: &'a IntelDg2Config,
    journal: &'a Journal<'a>,
    open: &'a dyn Fn() -> Result<D>,
    now: &'a dyn Fn() -> Instant,
    stop: Option<&'a AtomicBool>,
    device: D,
    sample: Dg2Telemetry,
    lifecycle: Dg2Lifecycle<'a>,
    watch: Watchdog,
    fault: Option<&'static str>,
}

impl<'a, D: Dg2Transport> Supervisor<'a, D> {
    pub fn start(
        config: &'a IntelDg2Config,
        journal: &'a Journal<'a>,
        open: &'a dyn Fn() -> Result<D>,
        now: &'a dyn Fn() -> Instant,
        stop: Option<&'a AtomicBool>,
    ) -> Result<Self> {
        let device = open()?;
        let sample = device.read_telemetry()?;
        let mut supervisor = Self {
            config,
            journal,
            open,
            now,
            stop,
            device,
            lifecycle: Dg2Lifecycle::new(sample.reset_epoch),
            sample,
            watch: Watchdog::default(),
            fault: None,
        };
        supervisor.activate()?;
        Ok(supervisor)
    }

    pub fn provenance(&self) -> Provenance {
        self.lifecycle.provenance()
    }

    pub fn fault(&self) -> Option<&'static str> {
        self.fault
    }

    fn recover(&mut self) -> Result<()> {
        self.lifecycle.on_submit_uncertain();
        self.watch = Watchdog::default();
        self.fault = Some(RECOVERY);
        self.journal.interlock(self.sample.reset_epoch)
    }

    fn stopping(&self) -> bool {
        self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed))
    }

    fn activate(&mut self) -> Result<()> {
        if self.journal.blocked()?
            || matches!(
                self.sample.kernel_state,
                State::RecoveryRequired | State::Unknown(_)
            )
        {
            return self.recover();
        }
        if self.journal.fault.try_exists()? {
            self.fault = Some(LATCHED);
            return Ok(());
        }
        if !self.sample.runtime_active {
            return Ok(());
        }
        if let Some(reason) = hazard(self.config, &self.sample) {
            return self.trip(reason);
        }
        let board = qualify(self.config)?;
        self.lifecycle
            .prepare(self.config, &board, self.device.identity())?;
        // SIGTERM may arrive during qualification or resume discovery.
        if self.stopping() {
            return Ok(());
        }
        let epoch = self.sample.reset_epoch;
        let table = self.lifecycle.begin_apply()?.format_sysfs_table();
        self.journal.begin(epoch, &table)?;
        self.sample = self.journal.recheck(&self.device, &self.sample)?;
        if self.stopping() {
            self.lifecycle = Dg2Lifecycle::new(epoch);
            return self.journal.finish();
        }
        if let Some(reason) = hazard(self.config, &self.sample) {
            // Still no mailbox write. Discard the preparation before stock.
            self.lifecycle = Dg2Lifecycle::new(epoch);
            return self.trip(reason);
        }
        // Only a stopped, dedicated tach can witness spin-up. A steady
        // nonzero RPM could just as well be the previous policy.
        self.watch.settle = Duration::from_secs(board.settle_seconds);
        self.watch.stall_rpm = board.stall_rpm_threshold;
        if !board.shared_tach && self.sample.fan_rpm == Some(0) && self.stop.is_some() {
            self.watch.spin_up = self.sample.package_temp_c.map(|temp| (temp, board));
        }
        self.device.write_table(epoch, &table).context(RECOVERY)?;
        self.sample =
            confirm(&self.device, &self.sample, State::SubmittedUnverified).context(RECOVERY)?;
        self.lifecycle.on_submit_ok(epoch)?;
        self.watch.submitted = Some((self.now)());
        // Confirmation refreshes temperature and state, not the pulse delta.
        // A hot GPU must not wait for journal cleanup before falling back.
        if let Some(reason) = hazard(self.config, &self.sample) {
            return self.trip(reason);
        }
        self.journal.finish()
    }

    fn trip(&mut self, reason: &'static str) -> Result<()> {
        self.fault = Some(reason);
        self.watch = Watchdog::default();
        match request_stock(
            &self.device,
            self.journal,
            &mut self.lifecycle,
            &self.sample,
            Some(reason),
        ) {
            Ok(after) => {
                self.sample = after;
                Ok(())
            }
            Err(error) => {
                self.recover()?;
                Err(error).context(reason)
            }
        }
    }

    pub fn tick(&mut self) -> Result<()> {
        self.poll(false)
    }

    fn poll(&mut self, shutting_down: bool) -> Result<()> {
        self.journal.check_lease()?;
        let previous = self.sample.reset_epoch;
        self.sample = match self.device.read_telemetry() {
            Ok(sample) => sample,
            Err(error) => {
                self.recover()?;
                return Err(error).context("lost DG2 state or reset epoch");
            }
        };
        let epoch = self.sample.reset_epoch;
        if self.provenance() == Provenance::RecoveryRequired {
            return Ok(());
        }
        if epoch < previous
            || matches!(
                self.sample.kernel_state,
                State::RecoveryRequired | State::Unknown(_)
            )
        {
            return self.recover();
        }
        if epoch > previous {
            self.lifecycle.on_epoch_changed(epoch)?;
            self.watch = Watchdog::default();
        }
        // Thermal and stall trips require operator intervention. Neither a
        // reset, a cold sample nor a service restart may restart the curve.
        if self.fault.is_some() {
            return Ok(());
        }
        // The first active sample after reset is already evidence of a
        // hazard. Rediscovery must not replace it with a healthier sample.
        if self.watch.submitted.is_some() && self.sample.kernel_state != State::SubmittedUnverified
        {
            return self.recover();
        }
        if self.watch.submitted.is_none() && !self.sample.runtime_active {
            return Ok(());
        }
        if let Some(reason) = hazard(self.config, &self.sample) {
            return self.trip(reason);
        }
        let Some(submitted) = self.watch.submitted else {
            if !shutting_down {
                let device = (self.open)()?;
                let sample = device.recheck(&self.sample)?;
                ensure!(
                    device.identity() == self.device.identity()
                        && device.hwmon_inode() == self.device.hwmon_inode()
                        && sample.reset_epoch == epoch,
                    "DG2 target changed during rediscovery"
                );
                self.device = device;
                self.sample = sample;
                self.activate()?;
            }
            return Ok(());
        };
        let now = (self.now)();
        let delay = Duration::from_secs(self.config.stall_debounce_secs);
        if now.duration_since(submitted) < self.watch.settle {
            return Ok(());
        }
        let rpm = self.sample.fan_rpm.context("tach unavailable")?;
        let threshold = self.watch.stall_rpm;
        if sustained(&mut self.watch.low, rpm < threshold, now, delay) {
            return self.trip("sustained fan stall");
        }
        // Only the first settled sample is attributable. Don't credit a
        // later acceleration under rising load or a fan-stop request.
        if let Some((before, board)) = self.watch.spin_up.take() {
            let temp = self.sample.package_temp_c.context("missing temperature")?;
            if rpm >= threshold
                && temp <= before
                && self
                    .config
                    .curve
                    .iter()
                    .any(|p| p.percent > 0 && f64::from(p.temp_c) <= temp)
            {
                self.lifecycle.on_tach_response_observed(epoch)?;
                self.watch.response = Some(self.journal.publish_response(&response_evidence(
                    self.config,
                    &board,
                    &self.device,
                    epoch,
                ))?);
            }
        }
        Ok(())
    }

    pub fn shutdown(&mut self) -> Result<()> {
        if self.watch.submitted.is_none() {
            return Ok(());
        }
        // Use the same epoch, telemetry and continuous-stall checks as a
        // normal tick, but never activate another request while stopping.
        self.poll(true)?;
        ensure!(self.provenance() != Provenance::RecoveryRequired, RECOVERY);
        if self.watch.submitted.is_none() || !self.config.restore_stock_on_stop {
            return Ok(());
        }
        if self.journal.blocked()? {
            self.recover()?;
            bail!(RECOVERY);
        }
        self.watch = Watchdog::default();
        self.sample = match request_stock(
            &self.device,
            self.journal,
            &mut self.lifecycle,
            &self.sample,
            None,
        ) {
            Ok(after) => after,
            Err(error) => {
                self.recover()?;
                return Err(error).context(RECOVERY);
            }
        };
        Ok(())
    }

    fn report(&self, options: &Options) -> Result<()> {
        options.print(report(
            self.journal.bdf,
            &self.device,
            &self.sample,
            self.provenance(),
            self.watch.submitted.map(|_| true),
            self.fault().or_else(|| hazard(self.config, &self.sample)),
        ))
    }

    fn run(&mut self, options: &Options) -> Result<()> {
        use sd_notify::{notify, NotifyState};
        let interval = Duration::from_millis(self.config.poll_interval_ms);
        let result = (|| -> Result<()> {
            self.report(options)?;
            ensure!(
                self.watch.submitted.is_some(),
                "DG2 supervisor could not activate"
            );
            notify(&[NotifyState::Ready])?;
            while !self.stopping() {
                std::thread::sleep(interval);
                if self.stopping() {
                    break;
                }
                let before = (self.provenance(), self.sample.reset_epoch, self.fault);
                self.tick()?;
                if before != (self.provenance(), self.sample.reset_epoch, self.fault) {
                    self.report(options)?;
                }
                if let Some(reason) = self.fault {
                    bail!("{reason}");
                }
                notify(&[NotifyState::Watchdog])?;
            }
            Ok(())
        })();
        let shutdown = self.shutdown().context("DG2 stock on stop failed");
        result.and(shutdown)?;
        if let Some(reason) = self.fault {
            self.report(options)?;
            bail!("{reason}");
        }
        Ok(())
    }
}
