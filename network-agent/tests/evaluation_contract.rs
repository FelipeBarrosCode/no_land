use noland_network_contracts::{
    evaluation::{evaluate_paths, EvaluationMode, EvaluationPolicy},
    state::{EvaluationReason, PathMetrics, TransportKind},
};

fn metrics(latency: f64) -> PathMetrics {
    PathMetrics {
        sample_count: 60,
        sent_count: 60,
        received_count: 60,
        lost_count: 0,
        sample_age_ms: 0,
        median_rtt_ms: Some(latency),
        p95_rtt_ms: Some(latency),
        p99_rtt_ms: Some(latency),
        jitter_ms: 0.0,
        loss_percent: 0.0,
        spike_percent: 0.0,
        reordering_percent: None,
    }
}

fn runtime(
    direct: PathMetrics,
    relay: PathMetrics,
    current: TransportKind,
) -> noland_network_contracts::state::ConnectionEvaluation {
    evaluate_paths(
        direct,
        relay,
        true,
        true,
        EvaluationMode::Runtime { current },
        "2026-12-13T00:00:00Z".into(),
        EvaluationPolicy::default(),
    )
}

// BE-S04-F003-T001 — exercise the shared public contract using the cached
// agent dependency graph, without changing the standalone contracts lockfile.
#[test]
fn preserves_runtime_threshold_freshness_availability_and_legacy_sample_boundaries() {
    let policy = EvaluationPolicy::default();

    let direct_threshold = runtime(metrics(100.0), metrics(88.0), TransportKind::Direct);
    assert!(direct_threshold.comparison.turn_advantage >= policy.runtime_turn_threshold);
    assert_eq!(
        direct_threshold.selected,
        Some(TransportKind::CloudflareTurn),
        "V01"
    );
    assert_eq!(direct_threshold.reason, EvaluationReason::RelayLowerLatency);

    let below_direct_threshold = runtime(metrics(100.0), metrics(88.1), TransportKind::Direct);
    assert!(below_direct_threshold.comparison.turn_advantage < policy.runtime_turn_threshold);
    assert_eq!(
        below_direct_threshold.selected,
        Some(TransportKind::Direct),
        "V02"
    );
    assert_eq!(
        below_direct_threshold.reason,
        EvaluationReason::PathsEquivalent
    );

    let relay_threshold = runtime(metrics(88.0), metrics(100.0), TransportKind::CloudflareTurn);
    assert!(relay_threshold.comparison.turn_advantage <= policy.runtime_direct_threshold);
    assert_eq!(relay_threshold.selected, Some(TransportKind::Direct), "V03");
    assert_eq!(relay_threshold.reason, EvaluationReason::DirectLowerLatency);

    let above_relay_threshold =
        runtime(metrics(88.1), metrics(100.0), TransportKind::CloudflareTurn);
    assert!(above_relay_threshold.comparison.turn_advantage > policy.runtime_direct_threshold);
    assert_eq!(
        above_relay_threshold.selected,
        Some(TransportKind::CloudflareTurn),
        "V04"
    );
    assert_eq!(
        above_relay_threshold.reason,
        EvaluationReason::PathsEquivalent
    );

    let mut low_sample_relay = metrics(80.0);
    low_sample_relay.received_count = 44;
    let low_sample = runtime(metrics(100.0), low_sample_relay, TransportKind::Direct);
    assert!(!low_sample.cloudflare_turn.scoreable);
    assert_eq!(low_sample.selected, Some(TransportKind::Direct), "V05");
    assert_eq!(low_sample.reason, EvaluationReason::InsufficientSamples);

    let mut stale_relay = metrics(80.0);
    stale_relay.sample_age_ms = 3_001;
    let stale = runtime(metrics(100.0), stale_relay, TransportKind::Direct);
    assert!(!stale.cloudflare_turn.scoreable);
    assert_eq!(stale.selected, Some(TransportKind::Direct), "V06");
    assert_eq!(stale.reason, EvaluationReason::InsufficientSamples);

    let unavailable_direct = evaluate_paths(
        metrics(100.0),
        metrics(80.0),
        false,
        true,
        EvaluationMode::Runtime {
            current: TransportKind::Direct,
        },
        "2026-12-13T00:00:00Z".into(),
        policy,
    );
    assert_eq!(
        unavailable_direct.selected,
        Some(TransportKind::CloudflareTurn),
        "V07"
    );
    assert_eq!(
        unavailable_direct.reason,
        EvaluationReason::DirectUnavailable
    );

    let unavailable_paths = evaluate_paths(
        metrics(100.0),
        metrics(80.0),
        false,
        false,
        EvaluationMode::Runtime {
            current: TransportKind::Direct,
        },
        "2026-12-13T00:00:00Z".into(),
        policy,
    );
    assert_eq!(unavailable_paths.selected, None, "V08");
    assert_eq!(
        unavailable_paths.reason,
        EvaluationReason::InsufficientSamples
    );

    let mut legacy_relay = metrics(80.0);
    legacy_relay.received_count = 0;
    assert_eq!(legacy_relay.sample_count, 60);
    let legacy = runtime(metrics(100.0), legacy_relay, TransportKind::Direct);
    assert!(legacy.cloudflare_turn.scoreable, "V09");
    assert_eq!(legacy.selected, Some(TransportKind::CloudflareTurn), "V09");
    assert_eq!(legacy.reason, EvaluationReason::RelayLowerLatency);
}
