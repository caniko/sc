//! Device-level i915 DG2 sysfs transport. A complete write is not firmware
//! readback. The caller owns qualification, locking and state confirmation.

use anyhow::{ensure, Context, Result};
use sc_core::intel_dg2::{valid_bdf, PciIdentity};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const TABLE: &str = "dg2_fan_table";
const STATE: &str = "dg2_fan_table_state";
const EPOCH: &str = "dg2_fan_reset_epoch";
// Linux asm-generic/fcntl.h on the supported x86_64 and aarch64 targets.
const O_NOFOLLOW: i32 = 0o400000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelDg2State {
    StockDefault,
    SubmittedUnverified,
    StockRequested,
    RecoveryRequired,
    Invalidated,
    Unknown(String),
}

impl From<&str> for KernelDg2State {
    fn from(value: &str) -> Self {
        match value {
            "stock_default" => Self::StockDefault,
            "submitted_unverified" => Self::SubmittedUnverified,
            "stock_requested" => Self::StockRequested,
            "recovery_required" => Self::RecoveryRequired,
            "invalidated" => Self::Invalidated,
            other => Self::Unknown(other.to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Dg2Telemetry {
    pub runtime_active: bool,
    pub package_temp_c: Option<f64>,
    pub fan_rpm: Option<u32>,
    pub tach_eagain: bool,
    pub kernel_state: KernelDg2State,
    pub reset_epoch: u64,
}

/// Test `error.is::<UncertainWrite>()` to distinguish a possibly changed
/// policy from rejection before submission. Never retry an uncertain write.
#[derive(Debug)]
pub struct UncertainWrite;

impl std::fmt::Display for UncertainWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DG2 fan table write outcome uncertain")
    }
}

pub trait Dg2Transport {
    fn identity(&self) -> PciIdentity;
    /// Binding identity, not stable across driver re-registration.
    fn hwmon_inode(&self) -> u64;
    fn read_telemetry(&self) -> Result<Dg2Telemetry>;
    /// Refresh control state and temperature within one poll without consuming
    /// another pulse delta. Never use the retained tach as a new observation.
    fn recheck(&self, sample: &Dg2Telemetry) -> Result<Dg2Telemetry>;
    fn write_table(&self, epoch: u64, formatted_table: &str) -> Result<()>;
    fn write_stock(&self, epoch: u64) -> Result<()>;
}

#[derive(Debug)]
pub struct SysfsDg2Device {
    pci: PathBuf,
    hwmon: PathBuf,
    hwmon_inode: u64,
    identity: PciIdentity,
}

fn check_driver(pci: &Path) -> Result<()> {
    let driver = fs::read_link(pci.join("driver")).context("read PCI driver binding")?;
    ensure!(driver.file_name() == Some("i915".as_ref()), "expected i915");
    Ok(())
}

fn pci_id(pci: &Path, name: &str) -> Result<u16> {
    let text = fs::read_to_string(pci.join(name)).with_context(|| format!("read PCI {name}"))?;
    let value = text.trim();
    let hex = value.strip_prefix("0x").unwrap_or(value);
    ensure!(
        hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid PCI {name}"
    );
    Ok(u16::from_str_radix(hex, 16)?)
}

fn find_hwmon(pci: &Path) -> Result<PathBuf> {
    let base = pci.join("hwmon");
    ensure!(
        base.symlink_metadata()?.is_dir(),
        "expected PCI hwmon directory"
    );
    let mut found = None;
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(index) = name.to_str().and_then(|s| s.strip_prefix("hwmon")) else {
            continue;
        };
        if index.is_empty()
            || !index.bytes().all(|b| b.is_ascii_digit())
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        if fs::read_to_string(path.join("name"))?.trim() == "i915"
            && [TABLE, STATE, EPOCH].iter().all(|attr| {
                path.join(attr)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
            })
        {
            ensure!(found.is_none(), "ambiguous i915 DG2 hwmon device");
            found = Some(path);
        }
    }
    found.context("no device-level i915 hwmon with DG2 fan attributes")
}

fn tach(read: io::Result<String>) -> (Option<u32>, bool) {
    match read {
        Ok(text) => (text.trim().parse().ok(), false),
        Err(err) => (None, err.kind() == io::ErrorKind::WouldBlock),
    }
}

impl SysfsDg2Device {
    /// `sysfs_root` is the sysfs mount (normally `/sys`), not `/sys/class/hwmon`.
    pub fn open(sysfs_root: &Path, bdf: &str) -> Result<Self> {
        ensure!(valid_bdf(bdf), "invalid PCI BDF: {bdf}");
        let bdf = bdf.to_ascii_lowercase();
        let root = sysfs_root.canonicalize()?;
        // Real sysfs uses a symlink into /sys/devices for each PCI function.
        let pci = root.join("bus/pci/devices").join(&bdf).canonicalize()?;
        ensure!(
            pci.starts_with(&root) && pci.file_name() == Some(bdf.as_ref()),
            "incorrect PCI target for {bdf}"
        );
        check_driver(&pci)?;
        let hwmon = find_hwmon(&pci)?;
        let hwmon_inode = hwmon.metadata()?.ino();
        let identity = PciIdentity {
            vendor: pci_id(&pci, "vendor")?,
            device: pci_id(&pci, "device")?,
            subsys_vendor: pci_id(&pci, "subsystem_vendor")?,
            subsys_device: pci_id(&pci, "subsystem_device")?,
        };
        Ok(Self {
            pci,
            hwmon,
            hwmon_inode,
            identity,
        })
    }

    fn runtime_active(&self) -> bool {
        fs::read_to_string(self.pci.join("power/runtime_status"))
            .is_ok_and(|s| s.trim() == "active")
    }

    fn epoch(&self) -> Result<u64> {
        check_driver(&self.pci)?;
        let dir = self.hwmon.symlink_metadata()?;
        ensure!(
            dir.is_dir() && dir.ino() == self.hwmon_inode,
            "DG2 hwmon device changed"
        );
        let text = fs::read_to_string(self.hwmon.join(EPOCH)).context("read DG2 reset epoch")?;
        let epoch = text.strip_suffix('\n').unwrap_or(&text);
        ensure!(
            epoch.bytes().all(|b| b.is_ascii_digit()),
            "invalid DG2 reset epoch"
        );
        epoch.parse().context("invalid DG2 reset epoch")
    }

    fn confirm_epoch(&self, before: u64) -> Result<()> {
        ensure!(self.epoch()? == before, "DG2 reset during sysfs operation");
        Ok(())
    }

    fn submit(&self, before: u64, payload: &str) -> Result<()> {
        // A reset between the journal recheck and open invalidates the request.
        self.confirm_epoch(before)?;
        let path = self.hwmon.join(TABLE);
        let table = path.symlink_metadata()?;
        ensure!(table.is_file(), "invalid DG2 table attribute");
        ensure!(self.runtime_active(), "DG2 runtime status is not active");
        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .custom_flags(O_NOFOLLOW)
            .open(path)
            .context("open DG2 fan table for writing")?;
        let opened = file.metadata()?;
        ensure!(
            (opened.dev(), opened.ino()) == (table.dev(), table.ino()),
            "DG2 table changed during open"
        );
        self.confirm_epoch(before)?;
        write_once(&mut file, payload)?;
        self.confirm_epoch(before).context(UncertainWrite)
    }

    fn sample(&self, previous: Option<&Dg2Telemetry>) -> Result<Dg2Telemetry> {
        let reset_epoch = self.epoch()?;
        let state = fs::read_to_string(self.hwmon.join(STATE)).context("read DG2 table state")?;
        let kernel_state = KernelDg2State::from(state.strip_suffix('\n').unwrap_or(&state));
        let mut sample = Dg2Telemetry {
            runtime_active: self.runtime_active(),
            package_temp_c: None,
            fan_rpm: None,
            tach_eagain: false,
            kernel_state,
            reset_epoch,
        };
        if sample.runtime_active {
            sample.package_temp_c = crate::read_sysfs::<i64>(&self.hwmon.join("temp1_input"))
                .ok()
                .filter(|v| (-20_000..=150_000).contains(v))
                .map(|v| v as f64 / 1000.0);
            sample.runtime_active = self.runtime_active();
            if sample.runtime_active {
                (sample.fan_rpm, sample.tach_eagain) = match previous {
                    Some(last) if last.reset_epoch == reset_epoch && last.runtime_active => {
                        (last.fan_rpm, last.tach_eagain)
                    }
                    _ => tach(fs::read_to_string(self.hwmon.join("fan1_input"))),
                };
            } else {
                sample.package_temp_c = None;
            }
        }
        self.confirm_epoch(reset_epoch)?;
        Ok(sample)
    }
}

impl Dg2Transport for SysfsDg2Device {
    fn identity(&self) -> PciIdentity {
        self.identity
    }

    fn hwmon_inode(&self) -> u64 {
        self.hwmon_inode
    }

    fn read_telemetry(&self) -> Result<Dg2Telemetry> {
        self.sample(None)
    }

    fn recheck(&self, sample: &Dg2Telemetry) -> Result<Dg2Telemetry> {
        self.sample(Some(sample))
    }

    fn write_table(&self, epoch: u64, formatted_table: &str) -> Result<()> {
        validate_table(formatted_table)?;
        self.submit(epoch, formatted_table)
    }

    fn write_stock(&self, epoch: u64) -> Result<()> {
        self.submit(epoch, "stock")
    }
}

// Validate the wire format only. Board-specific limits belong to qualification.
fn validate_table(table: &str) -> Result<()> {
    fn field(s: &str) -> Result<u8> {
        ensure!(
            s.bytes().all(|b| b.is_ascii_digit()),
            "expected unsigned decimal"
        );
        s.parse().context("invalid DG2 table field")
    }
    let mut previous_temp = None;
    let mut speed = 0;
    let points = table.strip_suffix('\n').unwrap_or(table);
    for (i, point) in points.split(',').enumerate() {
        ensure!(i < 9, "too many DG2 points");
        let (temp, percent) = point.split_once(':').context("expected temp:percent")?;
        let (temp, percent) = (field(temp)?, field(percent)?);
        ensure!(
            temp <= 120 && previous_temp.is_none_or(|t| temp > t),
            "invalid DG2 temperature sequence"
        );
        ensure!(
            (speed..=100).contains(&percent),
            "invalid DG2 speed sequence"
        );
        previous_temp = Some(temp);
        speed = percent;
    }
    ensure!(speed == 100, "DG2 table must end at 100 percent");
    Ok(())
}

fn write_once(file: &mut impl Write, payload: &str) -> Result<()> {
    let count = file.write(payload.as_bytes()).context(UncertainWrite)?;
    if count != payload.len() {
        return Err(anyhow::anyhow!(
            "short DG2 write: {count}/{} bytes",
            payload.len()
        ))
        .context(UncertainWrite);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const BDF: &str = "0000:0a:1f.7";
    const CURVE: &str = "40:35,60:55,75:80,85:100";

    fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let root = tempfile::tempdir()?;
        let pci = root.path().join("devices").join(BDF);
        let bus = root.path().join("bus/pci/devices");
        let hwmon = pci.join("hwmon/hwmon37");
        fs::create_dir_all(&bus)?;
        fs::create_dir_all(pci.join("power"))?;
        fs::create_dir_all(&hwmon)?;
        symlink(&pci, bus.join(BDF))?;
        symlink("../../bus/pci/drivers/i915", pci.join("driver"))?;
        for (attr, value) in [
            ("vendor", "0x8086\n"),
            ("device", "0x56A0\n"),
            ("subsystem_vendor", "0x1849\n"),
            ("subsystem_device", "0x6004\n"),
            ("power/runtime_status", "active\n"),
        ] {
            fs::write(pci.join(attr), value)?;
        }
        for (attr, value) in [
            ("name", "i915\n"),
            (TABLE, ""),
            (STATE, "stock_default\n"),
            (EPOCH, "0\n"),
            ("temp1_input", "41375\n"),
            ("fan1_input", "0\n"),
        ] {
            fs::write(hwmon.join(attr), value)?;
        }
        Ok((root, pci, hwmon))
    }

    #[test]
    fn submission_rechecks_preserve_pulse_sample_but_refresh_hazards() -> Result<()> {
        let (root, pci, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        fs::write(hwmon.join("fan1_input"), "1200\n")?;
        let sample = device.read_telemetry()?;
        fs::write(hwmon.join("fan1_input"), "0\n")?;
        fs::write(hwmon.join("temp1_input"), "90000\n")?;
        fs::write(hwmon.join(STATE), "submitted_unverified\n")?;
        let checked = device.recheck(&sample)?;
        assert_eq!(checked.fan_rpm, Some(1200));
        assert_eq!(checked.package_temp_c, Some(90.0));
        assert_eq!(checked.kernel_state, KernelDg2State::SubmittedUnverified);
        assert_eq!(device.read_telemetry()?.fan_rpm, Some(0));
        fs::write(pci.join("power/runtime_status"), "suspended\n")?;
        assert!(!device.recheck(&sample)?.runtime_active);
        Ok(())
    }

    #[test]
    fn resolves_pci_function_and_requires_all_four_ids() -> Result<()> {
        let (root, pci, _) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), "0000:0A:1F.7")?;
        assert_eq!(
            device.identity(),
            PciIdentity {
                vendor: 0x8086,
                device: 0x56a0,
                subsys_vendor: 0x1849,
                subsys_device: 0x6004,
            }
        );
        fs::write(pci.join("subsystem_device"), "0x10000")?;
        assert!(SysfsDg2Device::open(root.path(), BDF).is_err());
        fs::remove_file(pci.join("subsystem_device"))?;
        assert!(SysfsDg2Device::open(root.path(), BDF).is_err());
        Ok(())
    }

    #[test]
    fn rejects_path_components_and_redirected_pci_functions() -> Result<()> {
        let (root, pci, _) = fixture()?;
        for bad in [
            "",
            "0a:1f.7",
            "0000:0a:20.0",
            "0000:0a:00.8",
            "../0000:0a:1f.7",
            "/tmp",
        ] {
            assert!(!valid_bdf(bad), "{bad}");
        }
        assert!(SysfsDg2Device::open(root.path(), pci.to_str().unwrap()).is_err());
        symlink(&pci, root.path().join("bus/pci/devices/0000:00:00.0"))?;
        assert!(SysfsDg2Device::open(root.path(), "0000:00:00.0").is_err());
        let other = tempfile::tempdir()?;
        fs::create_dir_all(other.path().join("bus/pci/devices"))?;
        symlink(&pci, other.path().join("bus/pci/devices").join(BDF))?;
        assert!(SysfsDg2Device::open(other.path(), BDF).is_err());
        Ok(())
    }

    #[test]
    fn rejects_other_driver_and_stale_handle() -> Result<()> {
        let (root, pci, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        fs::remove_file(pci.join("driver"))?;
        symlink("../../bus/pci/drivers/xe", pci.join("driver"))?;
        assert!(SysfsDg2Device::open(root.path(), BDF).is_err());
        assert!(device.write_stock(0).is_err());
        assert_eq!(fs::read(hwmon.join(TABLE))?, b"");
        Ok(())
    }

    #[test]
    fn requires_unique_device_level_i915_with_all_attributes() -> Result<()> {
        let (root, pci, hwmon) = fixture()?;
        let gt = pci.join("hwmon/hwmon1");
        fs::create_dir(&gt)?;
        fs::write(gt.join("name"), "i915_gt0")?;
        for attr in [TABLE, STATE, EPOCH] {
            fs::write(gt.join(attr), "")?;
        }
        SysfsDg2Device::open(root.path(), BDF)?.write_stock(0)?;
        assert_eq!(fs::read(hwmon.join(TABLE))?, b"stock");
        fs::write(gt.join("name"), "i915")?;
        assert!(SysfsDg2Device::open(root.path(), BDF).is_err());
        fs::remove_file(gt.join(STATE))?;
        fs::remove_file(hwmon.join(EPOCH))?;
        assert!(SysfsDg2Device::open(root.path(), BDF).is_err());
        Ok(())
    }

    #[test]
    fn active_readings_distinguish_zero_missing_and_would_block() -> Result<()> {
        let (root, _, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        let sample = device.read_telemetry()?;
        assert!(sample.runtime_active);
        assert_eq!(sample.package_temp_c, Some(41.375));
        assert_eq!((sample.fan_rpm, sample.tach_eagain), (Some(0), false));
        fs::write(hwmon.join("fan1_input"), "1483")?;
        assert_eq!(device.read_telemetry()?.fan_rpm, Some(1483));
        fs::write(hwmon.join("fan1_input"), "bad")?;
        assert_eq!(device.read_telemetry()?.fan_rpm, None);
        fs::remove_file(hwmon.join("fan1_input"))?;
        fs::remove_file(hwmon.join("temp1_input"))?;
        let missing = device.read_telemetry()?;
        assert_eq!(missing.package_temp_c, None);
        assert_eq!((missing.fan_rpm, missing.tach_eagain), (None, false));
        // A regular file cannot return the kernel tach handler's EAGAIN.
        assert_eq!(tach(Err(io::ErrorKind::WouldBlock.into())), (None, true));
        Ok(())
    }

    #[test]
    fn temperature_range_is_inclusive_in_millidegrees() -> Result<()> {
        let (root, _, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        for (input, expected) in [
            ("-20001", None),
            ("-20000", Some(-20.0)),
            ("150000", Some(150.0)),
            ("150001", None),
            ("bad", None),
        ] {
            fs::write(hwmon.join("temp1_input"), input)?;
            assert_eq!(device.read_telemetry()?.package_temp_c, expected);
        }
        Ok(())
    }

    #[test]
    fn only_active_pm_permits_inputs_or_opening_the_table() -> Result<()> {
        let (root, pci, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        let status = pci.join("power/runtime_status");
        fs::write(hwmon.join(TABLE), "untouched")?;
        for state in [
            "suspended",
            "resuming",
            "suspending",
            "unsupported",
            "error",
            "",
        ] {
            if state.is_empty() {
                fs::remove_file(&status)?;
            } else {
                fs::write(&status, state)?;
            }
            let sample = device.read_telemetry()?;
            assert!(!sample.runtime_active);
            assert_eq!(sample.package_temp_c, None);
            assert_eq!((sample.fan_rpm, sample.tach_eagain), (None, false));
            assert_eq!(sample.kernel_state, KernelDg2State::StockDefault);
            assert_eq!(sample.reset_epoch, 0);
            for result in [device.write_table(0, CURVE), device.write_stock(0)] {
                assert!(!result.unwrap_err().is::<UncertainWrite>());
            }
            assert_eq!(fs::read(hwmon.join(TABLE))?, b"untouched");
        }
        Ok(())
    }

    #[test]
    fn preserves_unknown_state_and_rejects_bad_or_changed_epochs() -> Result<()> {
        use KernelDg2State::*;
        let (root, _, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        fs::write(hwmon.join(EPOCH), format!("{}\n", u64::MAX))?;
        for (raw, expected) in [
            ("stock_default", StockDefault),
            ("submitted_unverified", SubmittedUnverified),
            ("stock_requested", StockRequested),
            ("recovery_required", RecoveryRequired),
            ("invalidated", Invalidated),
            ("future_state", Unknown("future_state".into())),
        ] {
            fs::write(hwmon.join(STATE), format!("{raw}\n"))?;
            let sample = device.read_telemetry()?;
            assert_eq!(sample.kernel_state, expected);
            assert_eq!(sample.reset_epoch, u64::MAX);
        }
        assert!(device.confirm_epoch(0).is_err());
        for invalid in ["", "-1", "+0", "bad", "18446744073709551616"] {
            fs::write(hwmon.join(EPOCH), invalid)?;
            assert!(device.read_telemetry().is_err());
            assert!(device.write_stock(0).is_err());
        }
        Ok(())
    }

    #[test]
    fn writes_only_the_exact_request() -> Result<()> {
        let (root, _, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        let transport: &dyn Dg2Transport = &device;
        assert!(transport.write_table(1, CURVE).is_err());
        assert!(transport.write_stock(1).is_err());
        assert_eq!(fs::read(hwmon.join(TABLE))?, b"");
        for table in [CURVE, "120:100\n", "0:0,1:0,2:1,3:2,4:3,5:4,6:5,7:6,8:100"] {
            transport.write_table(0, table)?;
            assert_eq!(fs::read(hwmon.join(TABLE))?, table.as_bytes());
        }
        transport.write_stock(0)?;
        assert_eq!(fs::read(hwmon.join(TABLE))?, b"stock");
        Ok(())
    }

    #[test]
    fn invalid_payloads_and_redirected_table_never_reach_write() -> Result<()> {
        let (root, _, hwmon) = fixture()?;
        let device = SysfsDg2Device::open(root.path(), BDF)?;
        fs::write(hwmon.join(TABLE), "untouched")?;
        for invalid in [
            "",
            "stock",
            ":100",
            "40:",
            "+1:100",
            "40: 100",
            "40:100,",
            "40:100\0",
            "40:100\n\n",
            "256:100",
            "121:100",
            "40:101",
            "40:99",
            "40:30,40:100",
            "40:30,39:100",
            "40:60,50:30,60:100",
            "0:0,1:0,2:1,3:2,4:3,5:4,6:5,7:6,8:7,9:100",
        ] {
            let err = device.write_table(0, invalid).unwrap_err();
            assert!(!err.is::<UncertainWrite>(), "{invalid:?}");
            assert_eq!(fs::read(hwmon.join(TABLE))?, b"untouched");
        }
        fs::remove_file(hwmon.join(TABLE))?;
        assert!(device.write_stock(0).is_err());
        symlink(hwmon.join(STATE), hwmon.join(TABLE))?;
        assert!(device.write_stock(0).is_err());
        assert_eq!(fs::read(hwmon.join(STATE))?, b"stock_default\n");
        Ok(())
    }

    #[test]
    fn short_and_failed_writes_are_uncertain_and_never_retried() {
        struct Writer(usize, io::Result<usize>);
        impl Write for Writer {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.0 += 1;
                std::mem::replace(&mut self.1, Ok(0))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for result in [
            Ok(2),
            Err(io::ErrorKind::Interrupted.into()),
            Err(io::ErrorKind::Other.into()),
        ] {
            let mut writer = Writer(0, result);
            assert!(write_once(&mut writer, "stock")
                .unwrap_err()
                .is::<UncertainWrite>());
            assert_eq!(writer.0, 1);
        }
    }
}
