use serde_json::json;
use workbench_protocol::{
    events::{Subscribe, SubscriptionScope, UiEvent},
    namespaces::diagnostics::{ByteUsage, DiagnosticsEvent, MAX_CPU_BASIS_POINTS, SystemStats},
};

fn usage(used: u64, total: u64) -> ByteUsage {
    ByteUsage {
        used_bytes: used,
        total_bytes: total,
    }
}

#[test]
fn the_scope_has_its_own_wire_name_and_every_other_scope_keeps_its_shape() {
    let subscribe: Subscribe = serde_json::from_value(json!({
        "scope": {"type": "all_with_system_stats"}
    }))
    .unwrap();
    assert_eq!(subscribe.scope, SubscriptionScope::AllWithSystemStats);
    assert_eq!(
        serde_json::to_value(SubscriptionScope::AllWithSystemStats).unwrap(),
        json!({"type": "all_with_system_stats"})
    );
    assert_eq!(
        serde_json::to_value(SubscriptionScope::All).unwrap(),
        json!({"type": "all"})
    );
}

#[test]
fn a_reading_round_trips_and_bytes_above_two_to_the_53_stay_exact() {
    let total = (1u64 << 53) + 7;
    let stats = SystemStats {
        cpu_basis_points: Some(3750),
        memory: Some(usage(total - 1, total)),
        disk: Some(usage(0, 512_110_190_592)),
    };
    let event = UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { stats });
    let wire = serde_json::to_value(&event).unwrap();
    assert_eq!(
        wire["payload"]["payload"]["stats"]["memory"]["total_bytes"],
        json!("9007199254740999")
    );
    assert_eq!(serde_json::from_value::<UiEvent>(wire).unwrap(), event);
    stats.validate().unwrap();
}

#[test]
fn a_missing_part_is_not_a_measured_zero() {
    let missing = SystemStats {
        cpu_basis_points: None,
        memory: None,
        disk: None,
    };
    let zero = SystemStats {
        cpu_basis_points: Some(0),
        memory: None,
        disk: Some(usage(0, 1)),
    };
    assert_eq!(serde_json::to_value(missing).unwrap(), json!({}));
    assert_eq!(
        serde_json::to_value(zero).unwrap(),
        json!({"cpu_basis_points": 0, "disk": {"used_bytes": "0", "total_bytes": "1"}})
    );
    let back: SystemStats = serde_json::from_value(json!({})).unwrap();
    assert_eq!(back, missing);
    assert_ne!(back, zero);
    missing.validate().unwrap();
    zero.validate().unwrap();
}

#[test]
fn a_reading_that_cannot_be_true_is_refused() {
    let base = SystemStats {
        cpu_basis_points: Some(MAX_CPU_BASIS_POINTS),
        memory: Some(usage(10, 10)),
        disk: Some(usage(1, 2)),
    };
    base.validate().unwrap();
    let mut over_cpu = base;
    over_cpu.cpu_basis_points = Some(MAX_CPU_BASIS_POINTS + 1);
    assert_eq!(over_cpu.validate().unwrap_err().field(), "cpu_basis_points");
    let mut over_used = base;
    over_used.memory = Some(usage(11, 10));
    assert_eq!(over_used.validate().unwrap_err().field(), "memory");
    let mut zero_total = base;
    zero_total.disk = Some(usage(0, 0));
    assert_eq!(zero_total.validate().unwrap_err().field(), "disk");
    assert!(
        DiagnosticsEvent::SystemStatsChanged { stats: zero_total }
            .validate()
            .is_err()
    );
}

#[test]
fn a_byte_count_must_be_a_canonical_decimal_string() {
    for bad in [json!(5), json!("05"), json!("-1"), json!(" 5")] {
        let parsed = serde_json::from_value::<ByteUsage>(json!({
            "used_bytes": bad, "total_bytes": "10"
        }));
        assert!(parsed.is_err(), "{bad}");
    }
}
