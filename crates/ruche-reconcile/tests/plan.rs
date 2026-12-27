use std::time::Duration;

use ruche_core::{Cpu, Memory};
use ruche_reconcile::plan::{
    Action, Desired, Instance, InstanceState, ROLLOUT_DRAIN, plan, restart_delay,
};

const MIB: u64 = 1024 * 1024;

fn desired(config: &str, stateful: bool) -> Desired {
    Desired {
        config: config.into(),
        cpu: Cpu(500),
        memory: Memory(256 * MIB),
        stateful,
        grace: Duration::from_secs(10),
        has_rollback: false,
    }
}

fn inst(id: &str, config: &str, state: InstanceState) -> Instance {
    Instance {
        id: id.into(),
        config: config.into(),
        state,
        cpu: Cpu(500),
        memory: Memory(256 * MIB),
    }
}

fn stop(id: &str, grace: u64) -> Action {
    Action::Stop {
        id: id.into(),
        grace: Duration::from_secs(grace),
    }
}

#[test]
fn creates_missing_instance() {
    assert_eq!(
        plan(&desired("v1", false), &[], Duration::ZERO, None),
        vec![Action::Create {
            config: "v1".into()
        }]
    );
}

#[test]
fn restart_backoff_1_2_4_capped_5min() {
    let d: Vec<u64> = (0..12).map(|n| restart_delay(n).as_secs()).collect();
    assert_eq!(d, vec![0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
    assert_eq!(restart_delay(u32::MAX).as_secs(), 300);
    let p = plan(&desired("v1", false), &[], Duration::from_secs(4), None);
    assert!(
        matches!(&p[..], [Action::Wait { reason }] if reason.contains("4 s")),
        "{p:?}"
    );
}

#[test]
fn unknown_is_never_stopped() {
    for stateful in [false, true] {
        let actual = [
            inst("a", "v0", InstanceState::Unknown),
            inst("b", "v1", InstanceState::Unhealthy),
        ];
        let p = plan(&desired("v1", stateful), &actual, Duration::ZERO, None);
        assert!(matches!(&p[..], [Action::Wait { .. }]), "{p:?}");
    }
}

#[test]
fn stateless_rollout_overlaps() {
    let d = desired("v2", false);
    // Nouvelle version créée pendant que l'ancienne sert encore.
    assert_eq!(
        plan(
            &d,
            &[inst("old", "v1", InstanceState::Ready)],
            Duration::ZERO,
            None
        ),
        vec![Action::Create {
            config: "v2".into()
        }]
    );
    // Nouvelle en démarrage : l'ancienne n'est pas touchée.
    let p = plan(
        &d,
        &[
            inst("old", "v1", InstanceState::Ready),
            inst("new", "v2", InstanceState::Starting),
        ],
        Duration::ZERO,
        None,
    );
    assert!(p.is_empty(), "{p:?}");
    // Nouvelle prête : retrait de l'ancienne, puis arrêt avec 30 s de vidange.
    let p = plan(
        &d,
        &[
            inst("old", "v1", InstanceState::Ready),
            inst("new", "v2", InstanceState::Ready),
        ],
        Duration::ZERO,
        None,
    );
    assert_eq!(
        p,
        vec![Action::Retire {
            id: "old".into(),
            grace: ROLLOUT_DRAIN
        }]
    );
    assert_eq!(ROLLOUT_DRAIN, Duration::from_secs(30));
}

#[test]
fn stateless_rollout_failed_keeps_old() {
    let d = desired("v2", false);
    let actual = [
        inst("old", "v1", InstanceState::Ready),
        inst("new", "v2", InstanceState::Unhealthy),
    ];
    let p = plan(&d, &actual, Duration::ZERO, None);
    assert_eq!(
        p,
        vec![
            Action::RolloutFailed {
                config: "v2".into()
            },
            stop("new", 10)
        ]
    );
    // Une fois marquée en échec : pas de nouvel essai, l'ancienne reste.
    let p = plan(
        &d,
        &[inst("old", "v1", InstanceState::Ready)],
        Duration::ZERO,
        Some("v2"),
    );
    assert!(matches!(&p[..], [Action::Wait { .. }]), "{p:?}");
}

#[test]
fn stateful_replace_waits_for_stop() {
    let d = desired("v2", true);
    let p = plan(
        &d,
        &[inst("old", "v1", InstanceState::Ready)],
        Duration::ZERO,
        None,
    );
    assert!(
        matches!(&p[..], [Action::Stop { id, .. }, Action::Wait { .. }] if id == "old"),
        "{p:?}"
    );
    let p = plan(
        &d,
        &[inst("old", "v1", InstanceState::Stopping)],
        Duration::ZERO,
        None,
    );
    assert!(
        matches!(&p[..], [Action::Wait { .. }]),
        "pas de second arrêt ni de création : {p:?}"
    );
    let p = plan(
        &d,
        &[inst("old", "v1", InstanceState::Stopped)],
        Duration::ZERO,
        None,
    );
    assert_eq!(
        p,
        vec![
            Action::Forget { id: "old".into() },
            Action::Create {
                config: "v2".into()
            }
        ]
    );
}

#[test]
fn unhealthy_without_rollout_restarts() {
    let p = plan(
        &desired("v1", false),
        &[inst("a", "v1", InstanceState::Unhealthy)],
        Duration::ZERO,
        None,
    );
    assert_eq!(p, vec![stop("a", 10)]);
}

#[test]
fn hot_resize_emits_resize_not_restart() {
    let mut d = desired("v1", true);
    d.memory = Memory(512 * MIB);
    d.cpu = Cpu(1000);
    let p = plan(
        &d,
        &[inst("a", "v1", InstanceState::Ready)],
        Duration::ZERO,
        None,
    );
    assert_eq!(
        p,
        vec![Action::Resize {
            id: "a".into(),
            cpu: Cpu(1000),
            memory: Memory(512 * MIB)
        }]
    );
}
