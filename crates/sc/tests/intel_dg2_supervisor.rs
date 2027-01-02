// The sc package is binary-only. Exercise the same state machine and journal
// as the service without a second implementation or an alternate sysfs root.
#[path = "../src/intel_dg2.rs"]
pub mod intel_dg2;

use anyhow::{bail, Result};
use intel_dg2::{lease, stock, stock_bdf, Journal, Supervisor};
use sc_core::intel_dg2::{
    BoardQualification, Dg2Provenance as Provenance, IntelDg2Config, IntelDg2CurvePoint,
    PciIdentity,
};
use sc_hwmon::intel_dg2::{Dg2Telemetry, Dg2Transport, KernelDg2State as State};
use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TABLE: &str = "40:35,85:100";
const PENDING: &str = "intel-dg2-0000_0a_00_0.pending.json";

struct Rig {
    root: tempfile::TempDir,
    config: IntelDg2Config,
    clock: Cell<Instant>,
    sample: RefCell<Dg2Telemetry>,
    writes: RefCell<Vec<String>>,
    fail_write: Cell<bool>,
    reset_on_write: Cell<bool>,
    reset_after_journal: Cell<bool>,
    deactivate_after_journal: Cell<bool>,
    next_sample: Cell<Option<Dg2Telemetry>>,
    wrong_board: Cell<bool>,
    hwmon_inode: Cell<u64>,
    stopping: AtomicBool,
    lose_ack: Cell<bool>,
}

impl Rig {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("state")).unwrap();
        let config = IntelDg2Config {
            pci_bdf: "0000:0a:00.0".into(),
            qualification_path: root.path().join("board.json"),
            curve: vec![
                IntelDg2CurvePoint {
                    temp_c: 40,
                    percent: 35,
                },
                IntelDg2CurvePoint {
                    temp_c: 85,
                    percent: 100,
                },
            ],
            poll_interval_ms: 1000,
            overheat_temp_c: 88,
            stall_debounce_secs: 5,
            restore_stock_on_stop: true,
        };
        let board = BoardQualification {
            schema_version: 1,
            pci_vendor: 0x8086,
            pci_device: 0x56a0,
            subsys_vendor: 0x8086,
            subsys_device: 0x1020,
            vbios_or_gsc_id: "test-vbios".into(),
            dual_fan_verified: true,
            shared_tach: false,
            min_steady_percent: 35,
            max_hot_temp_c: 85,
            stall_rpm_threshold: 500,
            settle_seconds: 10,
            stock_fallback_verified: true,
            s3_invalidation_verified: true,
            reset_invalidation_verified: true,
            qualified_at_utc: "2026-10-01T10:00:00Z".into(),
            notes: String::new(),
        };
        fs::write(
            &config.qualification_path,
            serde_json::to_vec(&board).unwrap(),
        )
        .unwrap();
        Self {
            root,
            config,
            clock: Cell::new(Instant::now()),
            sample: RefCell::new(Dg2Telemetry {
                runtime_active: true,
                package_temp_c: Some(54.0),
                fan_rpm: Some(500),
                tach_eagain: false,
                kernel_state: State::StockDefault,
                reset_epoch: 7,
            }),
            writes: RefCell::default(),
            fail_write: Cell::new(false),
            reset_on_write: Cell::new(false),
            reset_after_journal: Cell::new(false),
            deactivate_after_journal: Cell::new(false),
            next_sample: Cell::new(None),
            wrong_board: Cell::new(false),
            hwmon_inode: Cell::new(1),
            stopping: AtomicBool::new(false),
            lose_ack: Cell::new(false),
        }
    }

    fn journal(&self) -> Journal<'_> {
        Journal::new(
            &self.config.pci_bdf,
            self.root.path(),
            &self.root.path().join("state"),
        )
    }

    fn writer(&self) -> Result<Journal<'_>> {
        let mut journal = self.journal();
        journal.lock_writer()?;
        Ok(journal)
    }

    fn supervise(&self, test: impl FnOnce(&mut Supervisor<'_, &Self>)) -> Result<()> {
        let journal = self.writer()?;
        let open = || Ok(self);
        let now = || self.clock.get();
        let mut supervisor =
            Supervisor::start(&self.config, &journal, &open, &now, Some(&self.stopping))?;
        test(&mut supervisor);
        Ok(())
    }

    fn advance(&self, seconds: u64) {
        self.clock
            .set(self.clock.get() + Duration::from_secs(seconds));
    }

    fn reset(&self) {
        let mut sample = self.sample.borrow_mut();
        sample.reset_epoch += 1;
        sample.kernel_state = State::Invalidated;
    }

    fn write(&self, table: &str, state: State) -> Result<()> {
        let path = self.root.path().join(PENDING);
        if table != "stock" || !path.is_dir() {
            let pending: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
            assert_eq!(pending["epoch"], self.sample.borrow().reset_epoch);
            assert_eq!(pending["table"], table);
        }
        self.writes.borrow_mut().push(table.to_owned());
        if self.fail_write.get() {
            bail!("uncertain mailbox write");
        }
        self.sample.borrow_mut().kernel_state = state;
        if self.reset_on_write.get() {
            self.reset();
        }
        Ok(())
    }
}

impl Dg2Transport for &Rig {
    fn identity(&self) -> PciIdentity {
        PciIdentity {
            vendor: 0x8086,
            device: 0x56a0,
            subsys_vendor: 0x8086,
            subsys_device: if self.wrong_board.get() {
                0x1234
            } else {
                0x1020
            },
        }
    }

    fn hwmon_inode(&self) -> u64 {
        self.hwmon_inode.get()
    }

    fn recheck(&self, _: &Dg2Telemetry) -> Result<Dg2Telemetry> {
        self.read_telemetry()
    }

    fn read_telemetry(&self) -> Result<Dg2Telemetry> {
        if let Some(sample) = self.next_sample.take() {
            return Ok(sample);
        }
        if self.deactivate_after_journal.get() && self.root.path().join(PENDING).exists() {
            self.sample.borrow_mut().runtime_active = false;
        }
        if self.reset_after_journal.get() && self.root.path().join(PENDING).exists() {
            self.reset_after_journal.set(false);
            self.reset();
        }
        if self.lose_ack.get() && !self.writes.borrow().is_empty() {
            bail!("lost confirmation");
        }
        Ok(self.sample.borrow().clone())
    }

    fn write_table(&self, epoch: u64, table: &str) -> Result<()> {
        assert_eq!(epoch, self.sample.borrow().reset_epoch);
        self.write(table, State::SubmittedUnverified)
    }

    fn write_stock(&self, epoch: u64) -> Result<()> {
        assert_eq!(epoch, self.sample.borrow().reset_epoch);
        self.write("stock", State::StockRequested)
    }
}

#[test]
fn confirmed_submission_needs_fresh_settled_response() -> Result<()> {
    let rig = Rig::new();
    rig.sample.borrow_mut().fan_rpm = Some(0);
    rig.supervise(|s| {
        rig.sample.borrow_mut().fan_rpm = Some(500);
        rig.advance(9);
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::SubmittedUnverified);
        rig.advance(1);
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::ResponseObserved);
        assert_eq!(*rig.writes.borrow(), [TABLE]);
    })
}

#[test]
fn status_requires_a_live_matching_response_lease() -> Result<()> {
    let rig = Rig::new();
    let status = |config: &IntelDg2Config| {
        let (report, _) = intel_dg2::inspect(config, &rig.journal(), &&rig).unwrap();
        report["provenance"].clone()
    };
    rig.sample.borrow_mut().fan_rpm = Some(0);
    rig.supervise(|s| {
        rig.sample.borrow_mut().fan_rpm = Some(600);
        assert_eq!(status(&rig.config), "SubmittedUnverified");
        rig.advance(10);
        s.tick().unwrap();
        assert_eq!(status(&rig.config), "ResponseObserved");
        let mut other = rig.config.clone();
        other.curve[0].percent += 1;
        assert_eq!(status(&other), "SubmittedUnverified");
        rig.hwmon_inode.set(2);
        assert_eq!(status(&rig.config), "SubmittedUnverified");
        rig.hwmon_inode.set(1);
        rig.sample.borrow_mut().reset_epoch += 1;
        assert_eq!(status(&rig.config), "SubmittedUnverified");
        rig.sample.borrow_mut().reset_epoch -= 1;
        fs::write(rig.root.path().join(PENDING), "uncertain").unwrap();
        assert_eq!(status(&rig.config), "RecoveryRequired");
        fs::remove_file(rig.root.path().join(PENDING)).unwrap();
        assert_eq!(status(&rig.config), "ResponseObserved");
        let response = rig.root.path().join("intel-dg2-0000_0a_00_0.response");
        fs::set_permissions(&response, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&response).is_err() {
            assert_eq!(status(&rig.config), "SubmittedUnverified");
        }
        fs::set_permissions(&response, fs::Permissions::from_mode(0o600)).unwrap();
    })?;
    assert_eq!(status(&rig.config), "SubmittedUnverified");
    Ok(())
}

#[test]
fn steady_shared_or_late_rpm_is_not_a_response() -> Result<()> {
    for (shared, baseline, first) in [(false, 500, 500), (true, 0, 500), (false, 0, 0)] {
        let rig = Rig::new();
        let path = &rig.config.qualification_path;
        let mut board: BoardQualification = serde_json::from_slice(&fs::read(path)?)?;
        board.shared_tach = shared;
        fs::write(path, serde_json::to_vec(&board)?)?;
        rig.sample.borrow_mut().fan_rpm = Some(baseline);
        rig.supervise(|s| {
            rig.advance(10);
            rig.sample.borrow_mut().fan_rpm = Some(first);
            s.tick().unwrap();
            rig.advance(1);
            rig.sample.borrow_mut().fan_rpm = Some(700);
            s.tick().unwrap();
            assert_eq!(s.provenance(), Provenance::SubmittedUnverified);
        })?;
    }
    Ok(())
}

#[test]
fn recovery_or_unknown_state_cannot_retry_on_wake_or_stop() -> Result<()> {
    for state in [
        State::RecoveryRequired,
        State::Unknown("unrecognized".into()),
    ] {
        let rig = Rig::new();
        rig.sample.borrow_mut().kernel_state = state;
        rig.supervise(|s| {
            assert_eq!(s.provenance(), Provenance::RecoveryRequired);
            assert!(s.fault().unwrap().contains("stock"));
            rig.reset();
            s.tick().unwrap();
            s.shutdown().unwrap();
            assert!(rig.writes.borrow().is_empty());
        })?;
    }
    Ok(())
}

#[test]
fn kernel_only_recovery_survives_rebind_and_reboot_until_explicit_stock() -> Result<()> {
    let rig = Rig::new();
    rig.sample.borrow_mut().kernel_state = State::RecoveryRequired;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    fs::remove_file(rig.root.path().join(PENDING))?;
    rig.sample.borrow_mut().kernel_state = State::StockDefault;
    rig.sample.borrow_mut().reset_epoch = 0;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert!(rig.writes.borrow().is_empty());
    stock(&&rig, &rig.writer()?)?;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::SubmittedUnverified))?;
    assert_eq!(*rig.writes.borrow(), ["stock", TABLE]);
    Ok(())
}

#[test]
fn reset_during_journal_sync_cannot_write_into_new_epoch() -> Result<()> {
    let rig = Rig::new();
    rig.reset_after_journal.set(true);
    assert!(rig.supervise(|_| {}).is_err());
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert!(rig.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn inactive_stock_refusal_does_not_create_uncertainty_or_clear_it() -> Result<()> {
    let rig = Rig::new();
    rig.sample.borrow_mut().runtime_active = false;
    assert!(stock(&&rig, &rig.writer()?).is_err());
    rig.sample.borrow_mut().runtime_active = true;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::SubmittedUnverified))?;
    rig.sample.borrow_mut().runtime_active = false;
    rig.sample.borrow_mut().kernel_state = State::RecoveryRequired;
    assert!(stock(&&rig, &rig.writer()?).is_err());
    rig.sample.borrow_mut().runtime_active = true;
    rig.sample.borrow_mut().kernel_state = State::StockDefault;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert_eq!(*rig.writes.borrow(), [TABLE]);
    Ok(())
}

#[test]
fn attended_apply_cannot_leave_unmonitored_custom_on_priming_eagain() -> Result<()> {
    let rig = Rig::new();
    rig.sample.borrow_mut().fan_rpm = None;
    rig.sample.borrow_mut().tach_eagain = true;
    let journal = rig.writer()?;
    let open = || Ok(&rig);
    let result = Supervisor::start(&rig.config, &journal, &open, &Instant::now, None)?;
    assert_eq!(result.provenance(), Provenance::StockRequested);
    assert_eq!(*rig.writes.borrow(), ["stock"]);
    Ok(())
}

#[test]
fn status_reports_optional_samples_and_qualification_without_a_lease() -> Result<()> {
    let rig = Rig::new();
    let _writer = lease(&rig.root.path().join("intel-dg2-0000_0a_00_0.lock"))?;
    let inspect = || intel_dg2::inspect(&rig.config, &rig.journal(), &&rig);
    rig.sample.borrow_mut().tach_eagain = true;
    rig.sample.borrow_mut().fan_rpm = None;
    let (active, _) = inspect()?;
    assert_eq!(active["qualification_valid"], true);
    assert_eq!(active["pci_identity"]["device"], 0x56a0);
    assert_eq!(active["package_temp_c"], 54.0);
    assert_eq!(active["fan_rpm"], serde_json::Value::Null);
    assert_eq!(active["tach_eagain"], true);
    assert_eq!(active["dg2_fan_reset_epoch"], 7);
    assert_eq!(active["dg2_fan_table_state"], "stock_default");
    rig.wrong_board.set(true);
    rig.sample.borrow_mut().runtime_active = false;
    rig.sample.borrow_mut().package_temp_c = None;
    let (inactive, valid) = inspect()?;
    assert!(!valid);
    assert_eq!(inactive["qualification_valid"], false);
    assert_eq!(inactive["package_temp_c"], serde_json::Value::Null);
    assert!(rig.writes.borrow().is_empty());
    Ok(())
}

#[test]
fn stop_during_resume_does_not_arm_a_new_curve() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.reset();
        rig.stopping.store(true, Ordering::Relaxed);
        s.tick().unwrap();
        s.shutdown().unwrap();
        assert_eq!(*rig.writes.borrow(), [TABLE]);
    })
}

#[test]
fn loss_of_confirmation_blocks_replay_even_when_driver_reports_submission() -> Result<()> {
    let rig = Rig::new();
    rig.lose_ack.set(true);
    assert!(rig.supervise(|_| {}).is_err());
    rig.lose_ack.set(false);
    assert_eq!(rig.sample.borrow().kernel_state, State::SubmittedUnverified);
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert_eq!(*rig.writes.borrow(), [TABLE]);
    Ok(())
}

#[test]
fn resume_waits_for_active_and_restarts_the_settle_window() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.advance(30);
        s.tick().unwrap();
        rig.reset();
        rig.sample.borrow_mut().runtime_active = false;
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::Invalidated);
        assert_eq!(*rig.writes.borrow(), [TABLE]);
        rig.advance(30);
        rig.sample.borrow_mut().runtime_active = true;
        rig.sample.borrow_mut().fan_rpm = Some(0);
        s.tick().unwrap();
        rig.sample.borrow_mut().fan_rpm = Some(500);
        rig.advance(9);
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::SubmittedUnverified);
        rig.advance(1);
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::ResponseObserved);
        assert_eq!(*rig.writes.borrow(), [TABLE, TABLE]);
    })
}

#[test]
fn invalid_qualification_or_identity_blocks_custom_including_after_reset() -> Result<()> {
    let rig = Rig::new();
    rig.wrong_board.set(true);
    assert!(rig.supervise(|_| {}).is_err());
    rig.wrong_board.set(false);
    rig.supervise(|s| {
        rig.reset();
        fs::remove_file(&rig.config.qualification_path).unwrap();
        assert!(s.tick().is_err());
        assert_eq!(*rig.writes.borrow(), [TABLE]);
    })?;
    rig.sample.borrow_mut().kernel_state = State::RecoveryRequired;
    assert_eq!(
        stock(&&rig, &rig.writer()?)?.kernel_state,
        State::StockRequested
    );
    Ok(())
}

#[test]
fn trip_at_exact_hot_limit_is_immediate_and_survives_restart() -> Result<()> {
    let mut rig = Rig::new();
    rig.config.restore_stock_on_stop = false;
    rig.supervise(|s| {
        rig.sample.borrow_mut().package_temp_c = Some(87.999);
        s.tick().unwrap();
        assert_eq!(*rig.writes.borrow(), [TABLE]);
        rig.sample.borrow_mut().package_temp_c = Some(88.0);
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::StockRequested);
        assert_eq!(s.fault(), Some("overheat"));
        rig.sample.borrow_mut().package_temp_c = Some(50.0);
        s.tick().unwrap();
    })?;
    rig.supervise(|s| assert!(s.fault().is_some()))?;
    assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    stock(&&rig, &rig.writer()?)?;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::SubmittedUnverified))?;
    assert_eq!(*rig.writes.borrow(), [TABLE, "stock", "stock", TABLE]);
    Ok(())
}

#[test]
fn unsafe_startup_only_requests_stock() -> Result<()> {
    for temp in [None, Some(88.001)] {
        let rig = Rig::new();
        rig.sample.borrow_mut().package_temp_c = temp;
        rig.supervise(|s| {
            assert_eq!(s.provenance(), Provenance::StockRequested);
            assert_eq!(*rig.writes.borrow(), ["stock"]);
        })?;
    }
    Ok(())
}

#[test]
fn eagain_is_unknown_not_zero_or_evidence_of_continuous_stall() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.advance(10);
        rig.sample.borrow_mut().fan_rpm = Some(0);
        s.tick().unwrap();
        rig.advance(5);
        rig.sample.borrow_mut().fan_rpm = None;
        rig.sample.borrow_mut().tach_eagain = true;
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::StockRequested);
        assert_eq!(s.fault(), Some("tach unavailable"));
        assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    })
}

#[test]
fn continuous_zero_only_counts_from_settled_sample_and_latches_once() -> Result<()> {
    let rig = Rig::new();
    rig.sample.borrow_mut().fan_rpm = Some(0);
    rig.supervise(|s| {
        for dt in [1, 8, 1, 4] {
            rig.advance(dt);
            s.tick().unwrap();
            assert_eq!(*rig.writes.borrow(), [TABLE]);
        }
        rig.advance(1);
        s.tick().unwrap();
        assert_eq!(s.provenance(), Provenance::StockRequested);
        assert_eq!(s.fault(), Some("sustained fan stall"));
        rig.reset();
        s.tick().unwrap();
        s.shutdown().unwrap();
        assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    })
}

#[test]
fn missing_active_temperature_trips_immediately_even_during_settling() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.sample.borrow_mut().package_temp_c = None;
        s.tick().unwrap();
        assert_eq!(s.fault(), Some("package temperature unavailable"));
        assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    })
}

#[test]
fn loss_of_driver_state_blocks_replay_across_restart() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.lose_ack.set(true);
        assert!(s.tick().is_err());
        assert_eq!(s.provenance(), Provenance::RecoveryRequired);
    })?;
    rig.lose_ack.set(false);
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert_eq!(*rig.writes.borrow(), [TABLE]);
    Ok(())
}

#[test]
fn stop_policy_does_not_suppress_a_hot_final_sample() -> Result<()> {
    let mut rig = Rig::new();
    rig.config.restore_stock_on_stop = false;
    rig.supervise(|s| {
        rig.sample.borrow_mut().package_temp_c = Some(88.0);
        s.shutdown().unwrap();
        assert_eq!(s.fault(), Some("overheat"));
        assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    })
}

#[test]
fn inactive_during_orderly_stock_sync_interlocks_restart() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.deactivate_after_journal.set(true);
        assert!(s.shutdown().is_err());
        assert_eq!(s.provenance(), Provenance::RecoveryRequired);
    })?;
    rig.deactivate_after_journal.set(false);
    rig.sample.borrow_mut().runtime_active = true;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert_eq!(*rig.writes.borrow(), [TABLE]);
    stock(&&rig, &rig.writer()?)?;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::SubmittedUnverified))?;
    Ok(())
}

#[test]
fn shutdown_at_stall_deadline_latches_even_with_restoration_disabled() -> Result<()> {
    for restore in [false, true] {
        let mut rig = Rig::new();
        rig.config.restore_stock_on_stop = restore;
        rig.supervise(|s| {
            rig.sample.borrow_mut().fan_rpm = Some(0);
            rig.advance(10);
            s.tick().unwrap();
            rig.advance(4);
            s.tick().unwrap();
            rig.advance(1);
            s.shutdown().unwrap();
            assert_eq!(s.fault(), Some("sustained fan stall"));
        })?;
        rig.supervise(|s| assert!(s.fault().is_some()))?;
        assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    }
    Ok(())
}

#[test]
fn first_unsafe_resume_sample_cannot_be_hidden_by_rediscovery() -> Result<()> {
    for hot in [false, true] {
        let rig = Rig::new();
        rig.supervise(|s| {
            rig.reset();
            let mut first = rig.sample.borrow().clone();
            if hot {
                first.package_temp_c = Some(88.0);
            } else {
                first.fan_rpm = None;
                first.tach_eagain = true;
            }
            rig.next_sample.set(Some(first));
            s.tick().unwrap();
            assert_eq!(s.provenance(), Provenance::StockRequested);
            assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
        })?;
    }
    Ok(())
}

#[test]
fn recovery_first_seen_on_shutdown_is_an_error_and_blocks_replay() -> Result<()> {
    for state in [State::RecoveryRequired, State::Unknown("future".into())] {
        let rig = Rig::new();
        rig.supervise(|s| {
            rig.sample.borrow_mut().kernel_state = state;
            let error = s.shutdown().unwrap_err();
            assert!(error.to_string().contains("RecoveryRequired"));
        })?;
        rig.reset();
        rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
        assert_eq!(*rig.writes.borrow(), [TABLE]);
    }
    Ok(())
}

#[test]
fn pending_survives_uncertain_write_reset_and_runtime_directory_loss() -> Result<()> {
    let rig = Rig::new();
    rig.reset_on_write.set(true);
    assert!(rig.supervise(|_| {}).is_err());
    rig.reset_on_write.set(false);
    fs::remove_file(rig.root.path().join(PENDING))?;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert_eq!(*rig.writes.borrow(), [TABLE]);
    stock(&&rig, &rig.writer()?)?;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::SubmittedUnverified))?;
    assert_eq!(*rig.writes.borrow(), [TABLE, "stock", TABLE]);
    Ok(())
}

#[test]
fn emergency_stock_survives_either_pending_record_failure() -> Result<()> {
    for dir in ["", "state"] {
        let rig = Rig::new();
        let blocked = rig.root.path().join(dir).join(PENDING);
        rig.supervise(|s| {
            fs::create_dir(&blocked).unwrap();
            rig.sample.borrow_mut().package_temp_c = Some(90.0);
            assert!(s.tick().is_err());
            assert_eq!(s.provenance(), Provenance::RecoveryRequired);
            assert_eq!(rig.sample.borrow().kernel_state, State::StockRequested);
            s.shutdown().unwrap();
        })?;
        fs::remove_dir(blocked)?;
        rig.sample.borrow_mut().package_temp_c = Some(50.0);
        rig.supervise(|s| assert!(s.fault().is_some()))?;
        assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    }
    Ok(())
}

#[test]
fn journal_failure_cannot_bypass_epoch_or_power_check() -> Result<()> {
    for reset in [true, false] {
        let rig = Rig::new();
        rig.supervise(|s| {
            fs::create_dir(rig.root.path().join("state").join(PENDING)).unwrap();
            rig.sample.borrow_mut().package_temp_c = Some(90.0);
            rig.reset_after_journal.set(reset);
            rig.deactivate_after_journal.set(!reset);
            assert!(s.tick().is_err());
            assert_eq!(s.provenance(), Provenance::RecoveryRequired);
            assert_eq!(*rig.writes.borrow(), [TABLE]);
        })?;
    }
    Ok(())
}

#[test]
fn failed_emergency_stock_keeps_recovery_interlock() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        rig.fail_write.set(true);
        rig.sample.borrow_mut().package_temp_c = Some(90.0);
        assert!(s.tick().is_err());
        assert_eq!(s.provenance(), Provenance::RecoveryRequired);
        rig.fail_write.set(false);
        s.tick().unwrap();
        s.shutdown().unwrap();
    })?;
    rig.supervise(|s| assert_eq!(s.provenance(), Provenance::RecoveryRequired))?;
    assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    Ok(())
}

#[test]
fn shutdown_restores_only_owned_live_request_when_enabled() -> Result<()> {
    for (enabled, reset) in [(true, false), (true, true), (false, false)] {
        let mut rig = Rig::new();
        rig.config.restore_stock_on_stop = enabled;
        rig.supervise(|s| {
            if reset {
                rig.reset();
            }
            s.shutdown().unwrap();
            s.shutdown().unwrap();
            if enabled && !reset {
                assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
            } else {
                assert_eq!(*rig.writes.borrow(), [TABLE]);
            }
        })?;
    }
    Ok(())
}

#[test]
fn per_device_lease_is_nonblocking_stable_private_and_nofollow() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("intel-dg2-0000_0a_00_0.lock");
    let lock = lease(&path)?;
    let inode = lock.0.metadata()?.ino();
    assert_eq!(lock.0.metadata()?.mode() & 0o777, 0o600);
    // Model a sibling spawning the CLI between fork and close-on-exec.
    let _inherited = lock.0.try_clone()?;
    assert!(lease(&path).is_err());
    let other = root.path().join("intel-dg2-0000_0b_00_0.lock");
    let _other = lease(&other)?;
    drop(lock);
    assert_eq!(lease(&path)?.0.metadata()?.ino(), inode);
    let link = root.path().join("link");
    symlink(path, &link)?;
    assert!(lease(&link).is_err());
    Ok(())
}

#[test]
fn replacing_runtime_anchor_cannot_admit_another_writer_or_allow_stale_shutdown() -> Result<()> {
    let rig = Rig::new();
    rig.supervise(|s| {
        let path = rig.root.path().join("intel-dg2-0000_0a_00_0.lock");
        fs::remove_file(&path).unwrap();
        drop(lease(&path).unwrap());
        assert!(rig.writer().is_err());
        assert!(s.tick().is_err());
        assert!(s.shutdown().is_err());
        assert_eq!(*rig.writes.borrow(), [TABLE]);
    })?;
    stock(&&rig, &rig.writer()?)?;
    assert_eq!(*rig.writes.borrow(), [TABLE, "stock"]);
    Ok(())
}

#[test]
fn stock_target_does_not_depend_on_valid_curve_or_board_evidence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pkl = root.path().join("broken.pkl");
    fs::write(
        &pkl,
        "intel_dg2 = new { pci_bdf = \"0000:0A:00.0\"; curve = 42 }",
    )?;
    assert_eq!(stock_bdf(&pkl)?, "0000:0a:00.0");
    let path = root.path().join("broken.json");
    for input in [
        r#"["0000:03:00.0",null]"#,
        r#"{"intel_dg2":["0000:03:00.0"]}"#,
        r#"{"pci_bdf":"../other"}"#,
        r#"{"pci_bdf":"0000:02:00.0","intel_dg2":{"pci_bdf":"0000:03:00.0"}}"#,
    ] {
        fs::write(&path, input)?;
        assert!(stock_bdf(&path).is_err());
    }
    Ok(())
}

#[test]
fn offline_cli_verdict_requires_valid_qualification_and_no_gpu() -> Result<()> {
    let rig = Rig::new();
    let path = rig.root.path().join("dg2.json");
    fs::write(&path, serde_json::to_vec(&rig.config)?)?;
    let validate = || {
        Command::new(env!("CARGO_BIN_EXE_sc"))
            .args(["intel-dg2", "validate", "--offline", "--json", "--config"])
            .arg(&path)
            .output()
    };
    let ok = validate()?;
    assert!(ok.status.success(), "{:?}", ok.stderr);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok.stdout)?["valid"],
        true
    );
    fs::write(&rig.config.qualification_path, "{}")?;
    let denied = validate()?;
    assert!(!denied.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&denied.stdout)?["valid"],
        false
    );
    Ok(())
}
