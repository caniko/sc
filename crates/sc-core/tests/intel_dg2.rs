use sc_core::intel_dg2::{
    load_intel_dg2_config, validate_curve, BoardQualification, Dg2Lifecycle, Dg2Provenance::*,
    IntelDg2Config, IntelDg2CurvePoint, PciIdentity,
};
use std::fs;

const LIVE: PciIdentity = PciIdentity {
    vendor: 0x8086,
    device: 0x56a0,
    subsys_vendor: 0x8086,
    subsys_device: 0x1020,
};

fn board() -> BoardQualification {
    BoardQualification {
        schema_version: 1,
        pci_vendor: LIVE.vendor,
        pci_device: LIVE.device,
        subsys_vendor: LIVE.subsys_vendor,
        subsys_device: LIVE.subsys_device,
        vbios_or_gsc_id: "test-vbios".into(),
        dual_fan_verified: true,
        shared_tach: true,
        min_steady_percent: 35,
        max_hot_temp_c: 85,
        stall_rpm_threshold: 500,
        settle_seconds: 10,
        stock_fallback_verified: true,
        s3_invalidation_verified: true,
        reset_invalidation_verified: true,
        qualified_at_utc: "2024-02-29T01:02:03.456Z".into(),
        notes: String::new(),
    }
}

fn point(temp_c: u8, percent: u8) -> IntelDg2CurvePoint {
    IntelDg2CurvePoint { temp_c, percent }
}

fn config() -> IntelDg2Config {
    IntelDg2Config {
        pci_bdf: "0000:03:00.0".into(),
        qualification_path: "/board.json".into(),
        curve: vec![point(40, 35), point(60, 55), point(75, 80), point(85, 100)],
        poll_interval_ms: 500,
        overheat_temp_c: 95,
        stall_debounce_secs: 5,
        restore_stock_on_stop: true,
    }
}

fn prepared(config: &IntelDg2Config) -> Dg2Lifecycle<'_> {
    let mut lifecycle = Dg2Lifecycle::new(7);
    lifecycle.prepare(config, &board(), LIVE).unwrap();
    lifecycle
}

#[test]
fn a_complete_write_is_never_an_observation() {
    let config = config();
    let mut life = Dg2Lifecycle::new(0);
    assert_eq!(life.provenance(), Unqualified);
    assert!(life.begin_apply().is_err());
    life.prepare(&config, &board(), LIVE).unwrap();
    assert_eq!(life.provenance(), Prepared);
    assert!(life.on_submit_ok(0).is_err());
    assert!(life.on_tach_response_observed(0).is_err());
    let table = life.begin_apply().unwrap();
    assert_eq!(table.format_sysfs_table(), "40:35,60:55,75:80,85:100");
    assert!(life.begin_apply().is_err());
    assert!(life.prepare(&config, &board(), LIVE).is_err());
    assert!(life.request_stock().is_err());
    assert!(life.on_tach_response_observed(0).is_err());
    life.on_submit_ok(0).unwrap();
    assert_eq!(life.provenance(), SubmittedUnverified);
    assert!(life.on_submit_ok(0).is_err());
    assert!(life.on_stock_observed(0).is_err());
    life.on_tach_response_observed(0).unwrap();
    assert_eq!(life.provenance(), ResponseObserved);
    assert!(life.on_tach_response_observed(0).is_err());
    life.on_epoch_changed(1).unwrap();
    assert_eq!(life.provenance(), Invalidated);
    assert!(life.on_tach_response_observed(1).is_err());
    assert!(life.begin_apply().is_err());
}

#[test]
fn uncertainty_blocks_retry_and_late_success_until_confirmed_explicit_stock() {
    let config = config();
    let mut life = prepared(&config);
    life.begin_apply().unwrap();
    life.on_submit_uncertain();
    assert_eq!(life.provenance(), RecoveryRequired);
    assert!(life.begin_apply().is_err());
    assert!(life.on_submit_ok(7).is_err());
    assert!(life.on_stock_requested(7).is_err());
    assert!(life.prepare(&config, &board(), LIVE).is_err());
    life.request_stock().unwrap();
    assert!(life.on_stock_observed(7).is_err());
    assert!(life.prepare(&config, &board(), LIVE).is_err());
    life.on_submit_uncertain();
    assert!(life.on_stock_requested(7).is_err());
    assert_eq!(life.provenance(), RecoveryRequired);
    life.request_stock().unwrap();
    life.on_stock_requested(7).unwrap();
    assert_eq!(life.provenance(), StockRequested);
    assert!(life.on_tach_response_observed(7).is_err());
    life.on_stock_observed(7).unwrap();
    assert_eq!(life.provenance(), StockObserved);
    assert!(life.begin_apply().is_err());
    life.prepare(&config, &board(), LIVE).unwrap();
    assert_eq!(life.provenance(), Prepared);
}

#[test]
fn stock_needs_no_qualification_and_epoch_changes_revoke_it() {
    let mut life = Dg2Lifecycle::new(3);
    life.request_stock().unwrap();
    assert!(life.on_submit_ok(3).is_err());
    life.on_stock_requested(3).unwrap();
    assert!(life.on_stock_observed(4).is_err());
    assert_eq!(life.provenance(), Invalidated);
    assert!(life.on_stock_observed(3).is_err());
    life.request_stock().unwrap();
    life.on_stock_requested(4).unwrap();
    life.on_stock_observed(4).unwrap();
    life.on_epoch_changed(5).unwrap();
    assert_eq!(life.provenance(), Invalidated);
}

#[test]
fn only_a_newer_epoch_unlocks_and_never_rearms_a_request() {
    let config = config();
    let mut life = prepared(&config);
    life.on_epoch_changed(8).unwrap();
    assert!(life.begin_apply().is_err());
    life.on_submit_uncertain(); // e.g. a pending journal entry at startup
    for epoch in [8, 0, 7] {
        assert!(life.on_epoch_changed(epoch).is_err());
        assert_eq!(life.provenance(), RecoveryRequired);
        assert!(life.prepare(&config, &board(), LIVE).is_err());
    }
    life.on_epoch_changed(9).unwrap();
    assert_eq!(life.provenance(), Invalidated);
    assert!(life.begin_apply().is_err());
    life.prepare(&config, &board(), LIVE).unwrap();
    life.begin_apply().unwrap();
    life.on_submit_ok(9).unwrap();
    assert!(life.on_tach_response_observed(10).is_err());
    assert_eq!(life.provenance(), Invalidated);
    assert!(life.on_tach_response_observed(9).is_err());
}

#[test]
fn reset_during_either_write_requires_recovery_after_the_new_epoch() {
    let config = config();
    for stock in [false, true] {
        let mut life = prepared(&config);
        if stock {
            life.request_stock().unwrap();
        } else {
            life.begin_apply().unwrap();
        }
        assert!(life.on_epoch_changed(8).is_err());
        assert_eq!(life.provenance(), RecoveryRequired);
        assert!(life.on_submit_ok(8).is_err());
        assert!(life.on_stock_requested(8).is_err());
        assert!(life.on_epoch_changed(8).is_err());
        assert!(life.prepare(&config, &board(), LIVE).is_err());
        assert!(life.begin_apply().is_err());
        life.on_epoch_changed(9).unwrap();
        life.prepare(&config, &board(), LIVE).unwrap();
        assert_eq!(life.provenance(), Prepared);
    }
}

#[test]
fn mismatched_write_confirmations_are_uncertain_not_recovery_evidence() {
    let config = config();
    let mut life = prepared(&config);
    life.begin_apply().unwrap();
    assert!(life.on_submit_ok(8).is_err());
    assert!(life.on_epoch_changed(8).is_err());
    assert_eq!(life.provenance(), RecoveryRequired);
    assert!(life.on_submit_ok(7).is_err());
    life.request_stock().unwrap();
    assert!(life.on_stock_requested(7).is_err());
    assert!(life.on_stock_requested(8).is_err());
    assert_eq!(life.provenance(), RecoveryRequired);
    assert!(life.prepare(&config, &board(), LIVE).is_err());
}

#[test]
fn every_pci_id_must_match_and_failed_replacement_disarms_the_old_curve() {
    let config = config();
    for live in [
        PciIdentity { vendor: 1, ..LIVE },
        PciIdentity { device: 1, ..LIVE },
        PciIdentity {
            subsys_vendor: 1,
            ..LIVE
        },
        PciIdentity {
            subsys_device: 1,
            ..LIVE
        },
    ] {
        let mut life = prepared(&config);
        assert!(life.prepare(&config, &board(), live).is_err());
        assert_eq!(life.provenance(), Unqualified);
        assert!(life.begin_apply().is_err());
    }
}

#[test]
fn preparation_requires_each_witness_and_a_supported_qualification() {
    let config = config();
    for invalid in [
        BoardQualification {
            schema_version: 2,
            ..board()
        },
        BoardQualification {
            dual_fan_verified: false,
            ..board()
        },
        BoardQualification {
            stock_fallback_verified: false,
            ..board()
        },
        BoardQualification {
            s3_invalidation_verified: false,
            ..board()
        },
        BoardQualification {
            reset_invalidation_verified: false,
            ..board()
        },
        BoardQualification {
            vbios_or_gsc_id: "unknown".into(),
            ..board()
        },
        BoardQualification {
            stall_rpm_threshold: 0,
            ..board()
        },
        BoardQualification {
            vbios_or_gsc_id: String::new(),
            ..board()
        },
        BoardQualification {
            qualified_at_utc: "2023-02-29T00:00:00Z".into(),
            ..board()
        },
        BoardQualification {
            qualified_at_utc: "2024-01-01T00:00:00+02:00".into(),
            ..board()
        },
    ] {
        let mut life = Dg2Lifecycle::new(0);
        assert!(
            life.prepare(&config, &invalid, LIVE).is_err(),
            "{invalid:?}"
        );
        assert!(life.begin_apply().is_err());
    }
}

#[test]
fn qualification_requires_named_keys_even_for_a_complete_zero_floor_record() {
    let positional = r#"[1,32902,22176,32902,4128,"v",true,true,0,85,500,10,true,true,false,"2024-02-29T01:02:03Z",""]"#;
    assert!(serde_json::from_str::<BoardQualification>(positional).is_err());
    let mut qualified = board();
    qualified.min_steady_percent = 0;
    let json = serde_json::to_string(&qualified).unwrap();
    assert_eq!(
        serde_json::from_str::<BoardQualification>(&json).unwrap(),
        qualified
    );
    let duplicate = json.replace(
        "\"min_steady_percent\":0",
        "\"min_steady_percent\":35,\"min_steady_percent\":0",
    );
    assert!(serde_json::from_str::<BoardQualification>(&duplicate).is_err());
}

#[test]
fn unknown_floor_or_missing_evidence_cannot_deserialize_as_fan_stop() {
    for key in [
        "min_steady_percent",
        "pci_device",
        "stock_fallback_verified",
        "reset_invalidation_verified",
    ] {
        let mut json = serde_json::to_value(board()).unwrap();
        json.as_object_mut().unwrap().remove(key);
        assert!(
            serde_json::from_value::<BoardQualification>(json).is_err(),
            "{key}"
        );
    }
    let mut qualification = board();
    qualification.min_steady_percent = 101;
    assert!(validate_curve(&config(), &qualification).is_err());
}

#[test]
fn fan_stop_requires_explicit_zero_floor_and_preserves_a_plateau() {
    let mut config = config();
    config.curve[0] = point(0, 34);
    assert!(validate_curve(&config, &board()).is_err());
    config.curve[0] = point(0, 0);
    config.curve[1].percent = 0;
    assert!(validate_curve(&config, &board()).is_err());
    let mut qualified = board();
    qualified.min_steady_percent = 0;
    let curve = validate_curve(&config, &qualified).unwrap();
    assert_eq!(curve.format_sysfs_table(), "0:0,60:0,75:80,85:100");
}

#[test]
fn point_limits_count_only_usable_entries() {
    let mut config = config();
    config.curve.clear();
    assert!(validate_curve(&config, &board()).is_err());
    config.curve.push(point(85, 100));
    assert_eq!(
        validate_curve(&config, &board())
            .unwrap()
            .format_sysfs_table(),
        "85:100"
    );
    config.curve = (1..=9).map(|t| point(t, 100)).collect();
    assert_eq!(
        validate_curve(&config, &board())
            .unwrap()
            .format_sysfs_table(),
        "1:100,2:100,3:100,4:100,5:100,6:100,7:100,8:100,9:100"
    );
    config.curve.push(point(10, 100));
    assert!(validate_curve(&config, &board()).is_err());
}

#[test]
fn rejects_unordered_and_out_of_range_points_without_repair() {
    for middle in [
        point(40, 55),
        point(39, 55),
        point(60, 40),
        point(121, 55),
        point(60, 101),
    ] {
        let mut config = config();
        config.curve[0].percent = 45;
        config.curve[1] = middle;
        assert!(validate_curve(&config, &board()).is_err(), "{middle:?}");
    }
}

#[test]
fn last_usable_point_must_reach_full_speed_by_the_tighter_ceiling() {
    let mut config = config();
    let mut qualification = board();
    qualification.max_hot_temp_c = 90;
    config.curve[3] = point(85, 99);
    assert!(validate_curve(&config, &qualification).is_err());
    config.curve[2].percent = 100;
    config.curve[3] = point(86, 100);
    assert!(validate_curve(&config, &qualification).is_err());
    config.curve[3] = point(85, 100);
    qualification.max_hot_temp_c = 84;
    assert!(validate_curve(&config, &qualification).is_err());
    config.curve[3] = point(84, 100);
    assert_eq!(
        validate_curve(&config, &qualification)
            .unwrap()
            .format_sysfs_table(),
        "40:35,60:55,75:100,84:100"
    );
}

#[test]
fn safety_settings_include_boundaries_and_reject_timer_overflow() {
    let mut config = config();
    for (poll, overheat, debounce, valid) in [
        (500, 85, 5, true),
        (10_000, 95, 6, true),
        (499, 85, 5, false),
        (10_001, 85, 5, false),
        (500, 84, 5, false),
        (500, 96, 5, false),
        (500, 85, 4, false),
        (500, 85, u64::MAX, false),
    ] {
        config.poll_interval_ms = poll;
        config.overheat_temp_c = overheat;
        config.stall_debounce_secs = debounce;
        assert_eq!(
            validate_curve(&config, &board()).is_ok(),
            valid,
            "{config:?}"
        );
    }
    config.stall_debounce_secs = 5;
    let mut qualification = board();
    qualification.settle_seconds = u64::MAX / 1000;
    assert!(validate_curve(&config, &qualification).is_err());
}

#[test]
fn standalone_and_section_pkl_need_no_daemon_or_qualification_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("intel-dg2.pkl");
    let fields = r#"
        pci_bdf = "0000:0A:00.0"
        qualification_path = "/board.json"
        curve = new Listing {
            new { temp_c = 40; percent = 35 }
            new { temp_c = 85; percent = 100 }
        }
        poll_interval_ms = 500
        overheat_temp_c = 95
        stall_debounce_secs = 5
    "#;
    let mut expected = config();
    expected.pci_bdf = "0000:0a:00.0".into();
    expected.curve = vec![point(40, 35), point(85, 100)];
    fs::write(&path, fields).unwrap();
    assert_eq!(load_intel_dg2_config(&path).unwrap(), expected);
    fs::write(
        &path,
        format!("intel_dg2 = new {{ {fields} restore_stock_on_stop = false }}"),
    )
    .unwrap();
    expected.restore_stock_on_stop = false;
    assert_eq!(load_intel_dg2_config(&path).unwrap(), expected);
    fs::write(
        &path,
        format!("pci_bdf = \"0000:01:00.0\"\nintel_dg2 = new {{ {fields} }}"),
    )
    .unwrap();
    assert!(load_intel_dg2_config(&path).is_err());
}

#[test]
fn json_loader_checks_target_and_static_limits_before_activation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("intel-dg2.json");
    let mut config = config();
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert_eq!(load_intel_dg2_config(&path).unwrap(), config);
    let mut positional = serde_json::to_value(&config).unwrap();
    positional["curve"][0] = serde_json::json!([40, 35]);
    fs::write(&path, serde_json::to_vec(&positional).unwrap()).unwrap();
    assert!(load_intel_dg2_config(&path).is_err());
    for bdf in ["03:00.0", "0000:03:20.0", "0000:03:00.8", "0000:0x:00.0"] {
        config.pci_bdf = bdf.into();
        fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(load_intel_dg2_config(&path).is_err(), "{bdf}");
    }
    config.pci_bdf = "0000:03:00.0".into();
    config.curve.pop();
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(load_intel_dg2_config(&path).is_err());
}
