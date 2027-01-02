//! Write-only i915 DG2 fan tables. Neither a submission nor an observed
//! response is a readback. The caller owns device discovery, the writer lock,
//! durable recovery record, telemetry and epoch-bracketed driver state checks.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt::Write;

pub use crate::config::{load_intel_dg2_config, IntelDg2Config, IntelDg2CurvePoint};

/// Numeric IDs read from the same PCI function as the DG2 attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciIdentity {
    pub vendor: u16,
    pub device: u16,
    pub subsys_vendor: u16,
    pub subsys_device: u16,
}

crate::config::dg2_record! {
    /// Version 1 qualification JSON. All fields are required: in particular, a
    /// missing floor must never deserialize as permission for fan-stop.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
}

impl BoardQualification {
    fn identity(&self) -> PciIdentity {
        PciIdentity {
            vendor: self.pci_vendor,
            device: self.pci_device,
            subsys_vendor: self.subsys_vendor,
            subsys_device: self.subsys_device,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1,
            "unsupported DG2 qualification version"
        );
        ensure!(self.pci_vendor == 0x8086, "expected an Intel PCI device");
        ensure!(
            !self.vbios_or_gsc_id.trim().is_empty()
                && !self.vbios_or_gsc_id.trim().eq_ignore_ascii_case("unknown"),
            "missing firmware ID"
        );
        ensure!(
            valid_utc(&self.qualified_at_utc),
            "invalid qualified_at_utc"
        );
        ensure!(self.dual_fan_verified, "both fans must be verified");
        ensure!(self.stock_fallback_verified, "stock fallback not verified");
        ensure!(
            self.s3_invalidation_verified,
            "S3 invalidation not verified"
        );
        ensure!(
            self.reset_invalidation_verified,
            "GPU reset invalidation not verified"
        );
        ensure!(self.min_steady_percent <= 100, "invalid min_steady_percent");
        ensure!(self.max_hot_temp_c <= 120, "invalid max_hot_temp_c");
        ensure!(
            self.stall_rpm_threshold > 0,
            "stall_rpm_threshold must be positive"
        );
        Ok(())
    }
}

// UTC RFC 3339, including fractional seconds and an explicit zero offset.
fn valid_utc(value: &str) -> bool {
    let Some(utc) = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix("+00:00"))
    else {
        return false;
    };
    let (stamp, fraction) = utc.split_once('.').unwrap_or((utc, "0"));
    if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if stamp.len() != 19
        || !stamp.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b'T',
            13 | 16 => b == b':',
            _ => b.is_ascii_digit(),
        })
    {
        return false;
    }
    let number = |range| stamp.get(range).and_then(|s: &str| s.parse::<u16>().ok());
    let Some(year) = number(0..4) else {
        return false;
    };
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match number(5..7) {
        Some(2) => 28 + u16::from(leap),
        Some(4 | 6 | 9 | 11) => 30,
        Some(1..=12) => 31,
        _ => return false,
    };
    number(8..10).is_some_and(|day| (1..=days).contains(&day))
        && matches!(number(11..13), Some(0..=23))
        && matches!(number(14..16), Some(0..=59))
        && matches!(number(17..19), Some(0..=59))
}

/// An immutable view of only the usable points. Constructed by [`validate_curve`].
#[derive(Debug, Clone, Copy)]
pub struct ValidatedDg2Curve<'a>(&'a [IntelDg2CurvePoint]);

impl ValidatedDg2Curve<'_> {
    /// Decimal °C and percent for a single write. The kernel adds the sentinel.
    pub fn format_sysfs_table(&self) -> String {
        let mut table = String::with_capacity(self.0.len() * 8);
        for point in self.0 {
            if !table.is_empty() {
                table.push(',');
            }
            write!(table, "{}:{}", point.temp_c, point.percent).expect("writing to String");
        }
        table
    }
}

/// Only a full PCI function can name a device or a writer lock.
pub fn valid_bdf(bdf: &str) -> bool {
    bdf.len() == 12
        && bdf.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b':',
            8 => matches!(b, b'0' | b'1'),
            10 => b == b'.',
            11 => matches!(b, b'0'..=b'7'),
            _ => b.is_ascii_hexdigit(),
        })
}

impl IntelDg2Config {
    /// Board-independent checks for standalone files and programmatic callers.
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            valid_bdf(&self.pci_bdf),
            "expected a zero-padded PCI BDF (dddd:bb:dd.f)"
        );
        ensure!(
            !self.qualification_path.as_os_str().is_empty(),
            "missing qualification_path"
        );
        ensure!(
            (500..=10_000).contains(&self.poll_interval_ms),
            "poll_interval_ms outside 500..=10000"
        );
        ensure!(
            self.stall_debounce_secs >= 5,
            "stall_debounce_secs must be at least 5"
        );
        ensure!(
            (1..=9).contains(&self.curve.len()),
            "expected 1..=9 usable DG2 points"
        );
        for point in &self.curve {
            ensure!(point.temp_c <= 120, "temp_c exceeds 120");
            ensure!(point.percent <= 100, "percent exceeds 100");
        }
        for pair in self.curve.windows(2) {
            ensure!(
                pair[0].temp_c < pair[1].temp_c,
                "DG2 temperatures must strictly increase"
            );
            ensure!(
                pair[0].percent <= pair[1].percent,
                "DG2 duties must not decrease"
            );
        }
        let hot = self.curve.last().context("missing DG2 endpoint")?;
        ensure!(
            hot.percent == 100 && hot.temp_c <= 85,
            "DG2 curve must end at 100% by 85 °C"
        );
        ensure!(
            (1..=95).contains(&self.overheat_temp_c) && self.overheat_temp_c >= hot.temp_c,
            "overheat_temp_c must be in 1..=95 and not below the endpoint"
        );
        Ok(())
    }
}

/// Check the full envelope without sorting or repairing a request. Live PCI
/// matching is a separate, mandatory gate in [`Dg2Lifecycle::prepare`].
pub fn validate_curve<'a>(
    config: &'a IntelDg2Config,
    qualification: &BoardQualification,
) -> Result<ValidatedDg2Curve<'a>> {
    qualification.validate()?;
    config.validate()?;
    qualification
        .settle_seconds
        .checked_add(config.stall_debounce_secs)
        .and_then(|seconds| seconds.checked_mul(1000))
        .context("DG2 settle and stall timers overflow milliseconds")?;
    for point in &config.curve {
        ensure!(
            point.percent >= qualification.min_steady_percent,
            "DG2 duty below qualified floor at {} °C",
            point.temp_c
        );
        ensure!(
            point.temp_c <= qualification.max_hot_temp_c,
            "DG2 endpoint exceeds qualified ceiling"
        );
    }
    Ok(ValidatedDg2Curve(&config.curve))
}

/// Strongest local evidence, never a firmware-reported policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug)]
enum Phase<'a> {
    Stable(Dg2Provenance),
    Prepared(ValidatedDg2Curve<'a>),
    Applying,
    RequestingStock,
}

/// One bound driver instance. Never clone or restore a prepared request or an
/// observation. At startup call [`Self::on_submit_uncertain`] for a pending
/// journal entry or `recovery_required` driver state, even after a reset.
#[derive(Debug)]
pub struct Dg2Lifecycle<'a> {
    epoch: u64,
    phase: Phase<'a>,
}

impl<'a> Dg2Lifecycle<'a> {
    /// Start without evidence at the live reset epoch (which may be zero).
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            phase: Phase::Stable(Dg2Provenance::Unqualified),
        }
    }

    /// In-flight writes are interlocked until positively confirmed.
    pub fn provenance(&self) -> Dg2Provenance {
        match self.phase {
            Phase::Stable(state) => state,
            Phase::Prepared(_) => Dg2Provenance::Prepared,
            Phase::Applying | Phase::RequestingStock => Dg2Provenance::RecoveryRequired,
        }
    }

    /// Validate afresh. A rejected replacement must not leave an older table armed.
    pub fn prepare(
        &mut self,
        config: &'a IntelDg2Config,
        qualification: &BoardQualification,
        live: PciIdentity,
    ) -> Result<()> {
        ensure!(
            self.provenance() != Dg2Provenance::RecoveryRequired,
            "DG2 recovery required"
        );
        self.phase = Phase::Stable(Dg2Provenance::Unqualified);
        ensure!(
            live == qualification.identity(),
            "DG2 PCI identity mismatch"
        );
        self.phase = Phase::Prepared(validate_curve(config, qualification)?);
        Ok(())
    }

    /// Consume the preparation once. Persist the pending epoch before writing.
    pub fn begin_apply(&mut self) -> Result<ValidatedDg2Curve<'a>> {
        let Phase::Prepared(curve) = self.phase else {
            anyhow::bail!("DG2 not prepared: {:?}", self.provenance());
        };
        self.phase = Phase::Applying;
        Ok(curve)
    }

    /// Complete write **and** matching `submitted_unverified` driver state only.
    pub fn on_submit_ok(&mut self, epoch: u64) -> Result<()> {
        ensure!(
            matches!(self.phase, Phase::Applying),
            "no DG2 submission pending"
        );
        self.record(epoch, Dg2Provenance::SubmittedUnverified)
    }

    /// Any uncertain custom or stock write revokes all prior evidence.
    pub fn on_submit_uncertain(&mut self) {
        self.phase = Phase::Stable(Dg2Provenance::RecoveryRequired);
    }

    /// Caller attests a fresh post-settle response attributable to this request,
    /// not merely a nonzero RPM or a shared tach reading.
    pub fn on_tach_response_observed(&mut self, epoch: u64) -> Result<()> {
        ensure!(
            self.provenance() == Dg2Provenance::SubmittedUnverified,
            "no unverified DG2 submission"
        );
        self.record(epoch, Dg2Provenance::ResponseObserved)
    }

    /// Only a witnessed increment on the same driver instance can lift a local
    /// interlock. Recheck kernel recovery state before any new preparation.
    /// An increment during a write establishes uncertainty, not recovery.
    pub fn on_epoch_changed(&mut self, new_epoch: u64) -> Result<()> {
        if new_epoch < self.epoch {
            // A rebind or lost baseline cannot establish either continuity or recovery.
            self.on_submit_uncertain();
        }
        ensure!(
            new_epoch > self.epoch,
            "expected a strictly newer DG2 reset epoch"
        );
        self.epoch = new_epoch;
        if self.write_pending() {
            self.on_submit_uncertain();
            anyhow::bail!("DG2 epoch changed during write");
        }
        self.phase = Phase::Stable(Dg2Provenance::Invalidated);
        Ok(())
    }

    /// Start an explicit stock operation. No qualification is needed. Emergency
    /// fallback must not use this to lift a pre-existing recovery interlock.
    pub fn request_stock(&mut self) -> Result<()> {
        ensure!(!self.write_pending(), "DG2 write already pending");
        self.phase = Phase::RequestingStock;
        Ok(())
    }

    /// Confirm the stock write and `stock_requested` state, not restoration.
    pub fn on_stock_requested(&mut self, epoch: u64) -> Result<()> {
        ensure!(
            matches!(self.phase, Phase::RequestingStock),
            "no DG2 stock request pending"
        );
        self.record(epoch, Dg2Provenance::StockRequested)
    }

    /// Caller attests measured post-settle stock behavior for this request.
    pub fn on_stock_observed(&mut self, epoch: u64) -> Result<()> {
        ensure!(
            self.provenance() == Dg2Provenance::StockRequested,
            "no confirmed DG2 stock request"
        );
        self.record(epoch, Dg2Provenance::StockObserved)
    }

    fn write_pending(&self) -> bool {
        matches!(self.phase, Phase::Applying | Phase::RequestingStock)
    }

    fn record(&mut self, epoch: u64, evidence: Dg2Provenance) -> Result<()> {
        if epoch != self.epoch {
            self.on_epoch_changed(epoch)?;
            anyhow::bail!("DG2 epoch changed during observation");
        }
        self.phase = Phase::Stable(evidence);
        Ok(())
    }
}
