use workbench_protocol::{handshake::WireLimits, namespaces::diagnostics::*};
fn snapshot() -> ProviderQuotas {
    ProviderQuotas {
        profiles: vec![ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: "work".into(),
            provider: QuotaProvider::Codex,
            state: QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows: vec![QuotaWindow {
                id: "primary".into(),
                label: "5h".into(),
                remaining_basis_points: Some(10000),
                resets_at_ms: Some(18000001),
                duration_seconds: Some(18000),
                usage_label: None,
            }],
            issue: None,
        }],
    }
}
#[test]
fn quota_limits_and_unknown_percent_are_validated() {
    let mut q = snapshot();
    q.validate().unwrap();
    for p in [None, Some(0), Some(10000)] {
        q.profiles[0].windows[0].remaining_basis_points = p;
        q.validate().unwrap();
    }
    q.profiles[0].windows[0].remaining_basis_points = Some(10001);
    assert!(q.validate().is_err());
    let mut q = snapshot();
    q.profiles[0].windows[0].label = "x".repeat(MAX_QUOTA_LABEL_BYTES + 1);
    assert!(q.validate().is_err());
    let mut q = snapshot();
    q.profiles[0].windows = vec![q.profiles[0].windows[0].clone(); MAX_QUOTA_WINDOWS + 1];
    assert!(q.validate().is_err());
    let mut q = snapshot();
    q.profiles = vec![q.profiles[0].clone(); MAX_PROVIDER_QUOTAS + 1];
    assert!(q.validate().is_err());
    let mut q = snapshot();
    q.profiles.push(q.profiles[0].clone());
    assert!(q.validate().is_err());
    assert_eq!(
        MAX_PROVIDER_QUOTAS,
        workbench_protocol::namespaces::settings::MAX_PROVIDERS
    );
}
#[test]
fn states_and_error_shape_cannot_smuggle_provider_text() {
    let mut q = snapshot();
    q.profiles[0].state = QuotaState::Stale;
    assert!(q.validate().is_err());
    q.profiles[0].issue = Some(QuotaIssue {
        code: QuotaIssueCode::Http,
        http_status: Some(503),
    });
    q.validate().unwrap();
    q.profiles[0].issue.as_mut().unwrap().http_status = Some(600);
    assert!(q.validate().is_err());
    assert!(
        serde_json::from_value::<QuotaIssue>(
            serde_json::json!({"code":"protocol", "body":"secret raw response"})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<QuotaIssue>(
            serde_json::json!({"code":"protocol", "message":"secret"})
        )
        .is_err()
    );
    DiagnosticsQuery::GetProviderQuotas(GetProviderQuotas {})
        .validate(&WireLimits::default())
        .unwrap();
    DiagnosticsEvent::ProviderQuotasChanged {}
        .validate()
        .unwrap();
    ProviderQuotas::default().validate().unwrap();
}
#[test]
fn hosted_gateway_wire_names_are_literal_and_their_windows_validate() {
    use workbench_protocol::namespaces::settings::{OpenaiCompatibleKind, ProviderKind};
    for (provider, name) in [
        (QuotaProvider::OpencodeGo, "opencode_go"),
        (QuotaProvider::Neuralwatt, "neuralwatt"),
        (QuotaProvider::Openrouter, "openrouter"),
    ] {
        assert_eq!(serde_json::to_value(provider).unwrap(), name);
        assert_eq!(
            serde_json::from_value::<QuotaProvider>(name.into()).unwrap(),
            provider
        );
    }
    for (kind, name) in [
        (OpenaiCompatibleKind::OpencodeGo, "opencode_go"),
        (OpenaiCompatibleKind::Neuralwatt, "neuralwatt"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), name);
    }
    for (kind, name) in [
        (ProviderKind::OpencodeGo, "opencode_go"),
        (ProviderKind::Neuralwatt, "neuralwatt"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), name);
    }
    // The fixed windows of both providers, with an absolute amount and no duration.
    let mut q = snapshot();
    q.profiles[0].provider = QuotaProvider::Neuralwatt;
    q.profiles[0].windows = vec![QuotaWindow {
        id: "balance".into(),
        label: "Balance".into(),
        remaining_basis_points: None,
        resets_at_ms: None,
        duration_seconds: None,
        usage_label: Some("$32.68 remaining".into()),
    }];
    q.validate().unwrap();
}

fn used(state: QuotaRoutingState, bp: Option<u16>) -> QuotaUsedRule {
    QuotaUsedRule {
        threshold_percent: 90,
        state,
        used_basis_points: bp,
    }
}

fn balance(state: QuotaRoutingState, cents: Option<i64>) -> QuotaBalanceRule {
    QuotaBalanceRule {
        threshold_usd: 5,
        state,
        balance_cents: cents,
    }
}

fn routed(routing: QuotaRouting) -> ProviderQuotas {
    let mut q = snapshot();
    q.profiles[0].routing = Some(routing);
    q
}

// Given: routing verdicts of one and of two rules
// Then: the overall state must be what the rules add up to, an undetermined rule carries no
//       value and a decided one does, and a rule with neither a used nor a balance part is refused
#[test]
fn routing_verdicts_must_agree_with_their_rules() {
    use QuotaRoutingState::{Open, Stopped, Undetermined};
    let ok = [
        QuotaRouting {
            waiting: 0,
            state: Stopped,
            used: Some(used(Stopped, Some(9200))),
            balance: None,
        },
        QuotaRouting {
            waiting: 0,
            state: Open,
            used: Some(used(Open, Some(100))),
            balance: Some(balance(Open, Some(500))),
        },
        QuotaRouting {
            waiting: 0,
            state: Stopped,
            used: Some(used(Undetermined, None)),
            balance: Some(balance(Stopped, Some(-120))),
        },
        QuotaRouting {
            waiting: 0,
            state: Undetermined,
            used: Some(used(Open, Some(0))),
            balance: Some(balance(Undetermined, None)),
        },
    ];
    for routing in ok {
        routed(routing).validate().unwrap();
    }
    let bad = [
        QuotaRouting {
            waiting: 0,
            state: Open,
            used: Some(used(Stopped, Some(9200))),
            balance: None,
        },
        QuotaRouting {
            waiting: 0,
            state: Open,
            used: Some(used(Open, Some(100))),
            balance: Some(balance(Undetermined, None)),
        },
        QuotaRouting {
            waiting: 0,
            state: Undetermined,
            used: Some(used(Undetermined, Some(100))),
            balance: None,
        },
        QuotaRouting {
            waiting: 0,
            state: Open,
            used: Some(used(Open, None)),
            balance: None,
        },
        QuotaRouting {
            waiting: 0,
            state: Open,
            used: Some(used(Open, Some(10001))),
            balance: None,
        },
        QuotaRouting {
            waiting: 0,
            state: Open,
            used: None,
            balance: None,
        },
    ];
    for routing in bad {
        assert!(routed(routing).validate().is_err());
    }
    for threshold_percent in [0, 101] {
        let mut rule = used(Open, Some(1));
        rule.threshold_percent = threshold_percent;
        let routing = QuotaRouting {
            waiting: 0,
            state: Open,
            used: Some(rule),
            balance: None,
        };
        assert!(routed(routing).validate().is_err());
    }
}

// Given: a stopped profile with runs waiting for it
// Then: the count is carried and round-trips; with none waiting it is left out of the wire
#[test]
fn the_waiting_count_is_carried_only_when_runs_wait() {
    let stopped = |waiting| QuotaRouting {
        state: QuotaRoutingState::Stopped,
        used: Some(used(QuotaRoutingState::Stopped, Some(9200))),
        balance: None,
        waiting,
    };
    let none = serde_json::to_value(stopped(0)).unwrap();
    assert!(none.get("waiting").is_none());
    assert_eq!(
        serde_json::from_value::<QuotaRouting>(none).unwrap(),
        stopped(0)
    );
    let some = serde_json::to_value(stopped(3)).unwrap();
    assert_eq!(some["waiting"], 3);
    assert_eq!(
        serde_json::from_value::<QuotaRouting>(some).unwrap(),
        stopped(3)
    );
    routed(stopped(3)).validate().unwrap();
}

// Given: a quota without routing and without the hide mark
// Then: neither appears on the wire, and a quota carrying them round-trips
#[test]
fn routing_and_the_hide_mark_are_left_out_of_the_wire_when_absent() {
    let q = snapshot();
    let wire = serde_json::to_value(&q.profiles[0]).unwrap();
    assert!(wire.get("routing").is_none() && wire.get("hidden_from_status_bar").is_none());
    let mut q = routed(QuotaRouting {
        waiting: 0,
        state: QuotaRoutingState::Open,
        used: Some(used(QuotaRoutingState::Open, Some(100))),
        balance: None,
    });
    q.profiles[0].hidden_from_status_bar = true;
    let wire = serde_json::to_value(&q.profiles[0]).unwrap();
    assert_eq!(wire["hidden_from_status_bar"], true);
    assert_eq!(
        serde_json::from_value::<ProviderQuota>(wire).unwrap(),
        q.profiles[0]
    );
}
