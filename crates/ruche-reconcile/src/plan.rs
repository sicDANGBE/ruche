//! Planificateur pur : à partir de l'état voulu d'un service et des
//! instances observées, décide des actions. Aucune entrée-sortie ici.
//!
//! Règle d'or : une instance dans un état inconnu n'est jamais arrêtée ni
//! doublée ; on attend de savoir.

use std::time::Duration;

use ruche_core::{Cpu, Memory};

/// État d'une instance vu par le réconciliateur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceState {
    /// Création demandée.
    Creating,
    /// Lancée, sonde pas encore réussie.
    Starting,
    /// Sonde réussie.
    Ready,
    /// Ne répond plus : plus de visiteurs, mais pas de relance pour autant.
    Cut,
    /// À remplacer : démarrage trop long, ou sans réponse depuis trop longtemps.
    Unhealthy,
    /// Arrêt demandé.
    Stopping,
    /// Arrêtée (constat du runtime).
    Stopped,
    /// État inconnu (runtime illisible).
    Unknown,
}

impl InstanceState {
    fn live(self) -> bool {
        !matches!(self, Self::Stopped)
    }
}

/// Instance observée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// Identifiant runtime.
    pub id: String,
    /// Empreinte de configuration (image, env, volumes, ports, sonde).
    pub config: String,
    /// État.
    pub state: InstanceState,
    /// CPU appliqué.
    pub cpu: Cpu,
    /// Mémoire appliquée.
    pub memory: Memory,
}

/// État voulu d'un service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desired {
    /// Empreinte de configuration voulue.
    pub config: String,
    /// CPU voulu.
    pub cpu: Cpu,
    /// Mémoire voulue.
    pub memory: Memory,
    /// Service avec volumes : jamais deux instances à la fois.
    pub stateful: bool,
    /// Délai d'arrêt propre.
    pub grace: Duration,
    /// Une version antérieure saine est connue : un échec de la nouvelle
    /// version déclenche un retour arrière plutôt qu'un redémarrage.
    pub has_rollback: bool,
}

/// Action décidée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Créer une instance de la configuration voulue (avec prise de jeton si avec état).
    Create {
        /// Empreinte.
        config: String,
    },
    /// Arrêter une instance.
    Stop {
        /// Instance.
        id: String,
        /// Délai d'arrêt propre.
        grace: Duration,
    },
    /// Remplacée par une instance prête : ne plus lui envoyer personne, puis
    /// l'arrêter une fois son adresse oubliée. Redemandée à chaque passage.
    Retire {
        /// Instance.
        id: String,
        /// Délai d'arrêt propre.
        grace: Duration,
    },
    /// Redimensionner à chaud.
    Resize {
        /// Instance.
        id: String,
        /// CPU.
        cpu: Cpu,
        /// Mémoire.
        memory: Memory,
    },
    /// Oublier une instance arrêtée.
    Forget {
        /// Instance.
        id: String,
    },
    /// La nouvelle configuration a échoué : on la marque pour ne pas boucler.
    RolloutFailed {
        /// Empreinte en échec.
        config: String,
    },
    /// Ne rien faire pour l'instant.
    Wait {
        /// Raison, montrée à l'utilisateur.
        reason: String,
    },
}

/// Délai de chevauchement : l'ancienne instance sans état reçoit son arrêt
/// avec ce délai une fois la nouvelle prête.
pub const ROLLOUT_DRAIN: Duration = Duration::from_secs(30);
/// Plafond du délai de redémarrage.
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Délai avant de relancer après `failures` échecs consécutifs : 0, 1, 2, 4 s… plafonné à 5 min.
pub fn restart_delay(failures: u32) -> Duration {
    if failures == 0 {
        return Duration::ZERO;
    }
    let secs = 1u64.checked_shl(failures - 1).unwrap_or(u64::MAX);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

/// Décide des actions pour un service.
///
/// - `backoff_left` : temps restant avant d'avoir le droit de relancer ;
/// - `failed_config` : empreinte dont la mise à jour a déjà échoué.
pub fn plan(
    d: &Desired,
    actual: &[Instance],
    backoff_left: Duration,
    failed_config: Option<&str>,
) -> Vec<Action> {
    if let Some(u) = actual.iter().find(|i| i.state == InstanceState::Unknown) {
        return vec![Action::Wait {
            reason: format!(
                "état de l'instance {} inconnu : rien n'est arrêté ni relancé tant qu'il n'est pas constaté",
                u.id
            ),
        }];
    }
    let mut out = Vec::new();
    for i in actual.iter().filter(|i| i.state == InstanceState::Stopped) {
        out.push(Action::Forget { id: i.id.clone() });
    }
    let live: Vec<&Instance> = actual.iter().filter(|i| i.state.live()).collect();
    let (cur, old): (Vec<&Instance>, Vec<&Instance>) =
        live.iter().partition(|i| i.config == d.config);
    let stop = |i: &Instance, grace: Duration| Action::Stop {
        id: i.id.clone(),
        grace,
    };

    if failed_config == Some(d.config.as_str()) {
        for c in cur.iter().filter(|c| c.state != InstanceState::Stopping) {
            out.push(stop(c, d.grace));
        }
        out.push(Action::Wait {
            reason: "mise à jour en échec : l'ancienne version reste en service".into(),
        });
        return out;
    }

    let Some(c) = cur.first() else {
        if d.stateful && !old.is_empty() {
            for o in old.iter().filter(|o| o.state != InstanceState::Stopping) {
                out.push(stop(o, d.grace));
            }
            out.push(Action::Wait {
                reason: "arrêt de l'ancienne instance avant de reprendre le volume".into(),
            });
            return out;
        }
        if !backoff_left.is_zero() {
            out.push(Action::Wait {
                reason: format!("redémarrage dans {} s", backoff_left.as_secs().max(1)),
            });
            return out;
        }
        out.push(Action::Create {
            config: d.config.clone(),
        });
        return out;
    };

    // Une seule instance par service au jalon 1 : les surnuméraires s'arrêtent.
    for extra in cur
        .iter()
        .skip(1)
        .filter(|e| e.state != InstanceState::Stopping)
    {
        out.push(stop(extra, d.grace));
    }
    match c.state {
        InstanceState::Unhealthy => {
            if !old.is_empty() || d.has_rollback {
                out.push(Action::RolloutFailed {
                    config: d.config.clone(),
                });
            }
            out.push(stop(c, d.grace));
            return out;
        }
        InstanceState::Ready => {
            for o in old.iter().filter(|o| o.state != InstanceState::Stopping) {
                out.push(match o.state {
                    InstanceState::Ready => Action::Retire {
                        id: o.id.clone(),
                        grace: ROLLOUT_DRAIN,
                    },
                    // Personne ne l'atteint : rien à attendre.
                    _ => stop(o, ROLLOUT_DRAIN),
                });
            }
        }
        _ => {}
    }
    if c.state != InstanceState::Stopping && (c.cpu != d.cpu || c.memory != d.memory) {
        out.push(Action::Resize {
            id: c.id.clone(),
            cpu: d.cpu,
            memory: d.memory,
        });
    }
    out
}
