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
        copies: 1,
        grace: Duration::from_secs(10),
        has_rollback: false,
        surplus: true,
    }
}

fn inst(id: &str, config: &str, state: InstanceState) -> Instance {
    Instance {
        id: id.into(),
        config: config.into(),
        state,
        draining: false,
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

use InstanceState::{Cut, Ready, Starting, Unhealthy};

fn copies(config: &str, n: u32) -> Desired {
    Desired {
        copies: n,
        ..desired(config, false)
    }
}

fn next(d: &Desired, actual: &[Instance]) -> Vec<Action> {
    plan(d, actual, Duration::ZERO, None)
}

fn create(config: &str) -> Action {
    Action::Create {
        config: config.into(),
    }
}

fn retire(id: &str) -> Action {
    Action::Retire {
        id: id.into(),
        grace: ROLLOUT_DRAIN,
    }
}

#[test]
fn missing_copies_are_created_together() {
    assert_eq!(next(&copies("v1", 3), &[]), vec![create("v1"); 3]);
    let one = [inst("a", "v1", Ready)];
    assert_eq!(next(&copies("v1", 3), &one), vec![create("v1"); 2]);
}

/// Au plus une de plus, jamais une prête de moins.
#[test]
fn copies_are_replaced_one_by_one() {
    let d = copies("v2", 2);
    let (a, b) = (inst("a", "v1", Ready), inst("b", "v1", Ready));
    assert_eq!(next(&d, &[a.clone(), b.clone()]), [create("v2")]);
    let c = |state| inst("c", "v2", state);
    assert_eq!(next(&d, &[a.clone(), b.clone(), c(Starting)]), []);
    assert_eq!(next(&d, &[a.clone(), b.clone(), c(Ready)]), [retire("a")]);
    // Son retrait se poursuit ; rien de plus tant qu'elle est là.
    let mut leaving = a.clone();
    leaving.draining = true;
    assert_eq!(next(&d, &[leaving, b.clone(), c(Ready)]), [retire("a")]);
    assert_eq!(next(&d, &[b.clone(), c(Ready)]), [create("v2")]);
    let e = inst("e", "v2", Ready);
    assert_eq!(next(&d, &[b, c(Ready), e]), [retire("b")]);
}

#[test]
fn a_failed_copy_stops_the_update() {
    let d = copies("v2", 2);
    let actual = [
        inst("a", "v1", Ready),
        inst("b", "v2", Ready),
        inst("c", "v2", Unhealthy),
    ];
    let failed = Action::RolloutFailed {
        config: "v2".into(),
    };
    assert_eq!(next(&d, &actual), [failed, stop("c", 10)]);
    // Sans autre version à remettre, celles qui servent restent.
    let p = plan(&d, &actual[..2], Duration::ZERO, Some("v2"));
    assert!(matches!(&p[..], [Action::Wait { .. }]), "{p:?}");
}

#[test]
fn copies_in_excess_leave_the_proxy_first() {
    let all = ["a", "b", "c"].map(|i| inst(i, "v1", Ready));
    assert_eq!(next(&copies("v1", 1), &all), [retire("b"), retire("c")]);
    // D'abord celle qui ne sert à personne.
    let some = [inst("a", "v1", Cut), inst("b", "v1", Ready)];
    assert_eq!(next(&copies("v1", 1), &some), [stop("a", 10)]);
}

/// La cause est ailleurs : en relancer une, et voir.
#[test]
fn silent_copies_are_restarted_one_at_a_time() {
    let d = copies("v1", 3);
    let all = ["a", "b", "c"].map(|i| inst(i, "v1", Unhealthy));
    assert_eq!(next(&d, &all), [stop("a", 10)]);
    let [_, b, c] = all;
    let gone = inst("a", "v1", InstanceState::Stopping);
    assert_eq!(next(&d, &[gone, b.clone(), c.clone()]), []);
    assert_eq!(next(&d, &[b.clone(), c.clone()]), [create("v1")]);
    let new = inst("d", "v1", Starting);
    assert_eq!(next(&d, &[b.clone(), c.clone(), new]), []);
    let new = inst("d", "v1", Ready);
    assert_eq!(next(&d, &[b, c, new]), [stop("b", 10)]);
}

/// Sans place pour une instance de plus, l'ancienne sert et la mise à jour attend.
#[test]
fn a_waiting_update_keeps_the_old_one_serving() {
    let d = Desired {
        surplus: false,
        ..copies("v2", 2)
    };
    let (a, b) = (inst("a", "v1", Ready), inst("b", "v1", Ready));
    let p = next(&d, &[a.clone(), b]);
    let [Action::Wait { reason }] = &p[..] else {
        panic!("{p:?}")
    };
    assert_eq!(reason, "attend une autre mise à jour de l'équipe");
    // Une copie manque : la remplacer ne dépasse rien.
    assert_eq!(next(&d, &[a]), [create("v2")]);
}

/// Une copie tombée, ou jamais lancée, n'est pas une instance en plus.
#[test]
fn a_missing_copy_is_never_delayed() {
    let d = Desired {
        surplus: false,
        ..copies("v1", 3)
    };
    assert_eq!(next(&d, &[]), vec![create("v1"); 3]);
    let one = [inst("a", "v1", Ready)];
    assert_eq!(next(&d, &one), vec![create("v1"); 2]);
}
