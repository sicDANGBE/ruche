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
    /// Déjà retirée du proxy et du DNS, pas encore arrêtée.
    pub draining: bool,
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
    /// Instances à garder en marche ; une seule avec des volumes.
    pub copies: u32,
    /// Délai d'arrêt propre.
    pub grace: Duration,
    /// Une version antérieure saine est connue : un échec de la nouvelle
    /// version déclenche un retour arrière plutôt qu'un redémarrage.
    pub has_rollback: bool,
    /// Une instance de plus que `copies` est permise, le temps d'une mise à jour.
    pub surplus: bool,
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
        // Celles qui servent restent : rien ne les remplacerait.
        let useless = |c: &&&Instance| {
            use InstanceState::{Creating, Starting, Unhealthy};
            matches!(c.state, Creating | Starting | Unhealthy)
        };
        for c in cur.iter().filter(useless) {
            out.push(stop(c, d.grace));
        }
        out.push(Action::Wait {
            reason: "mise à jour en échec : l'ancienne version reste en service".into(),
        });
        return out;
    }

    if d.stateful && cur.is_empty() && !old.is_empty() {
        for o in old.iter().filter(|o| o.state != InstanceState::Stopping) {
            out.push(stop(o, d.grace));
        }
        out.push(Action::Wait {
            reason: "arrêt de l'ancienne instance avant de reprendre le volume".into(),
        });
        return out;
    }

    let copies = match d.stateful {
        true => 1,
        false => d.copies.max(1) as usize,
    };
    let retire = |i: &Instance| Action::Retire {
        id: i.id.clone(),
        grace: ROLLOUT_DRAIN,
    };
    let serves = |i: &&&Instance| i.state == InstanceState::Ready && !i.draining;

    let sick = || cur.iter().filter(|c| c.state == InstanceState::Unhealthy);
    if let Some(first) = sick().next() {
        if !old.is_empty() || d.has_rollback {
            out.push(Action::RolloutFailed {
                config: d.config.clone(),
            });
            out.extend(sick().map(|c| stop(c, d.grace)));
            return out;
        }
        // Si toutes sont muettes, la cause est ailleurs : une à la fois.
        let busy = cur.iter().any(|c| {
            use InstanceState::{Creating, Starting, Stopping};
            matches!(c.state, Creating | Starting | Stopping)
        });
        if !busy && cur.len() >= copies {
            out.push(stop(first, d.grace));
            return out;
        }
    }

    // En trop : d'abord celles qui partent déjà, puis celles qui ne servent pas.
    let mut extra: Vec<(usize, &&Instance)> = cur
        .iter()
        .enumerate()
        .filter(|(_, c)| c.state != InstanceState::Stopping)
        .collect();
    let excess = extra.len().saturating_sub(copies);
    extra.sort_by_key(|(n, c)| (serves(c), !c.draining, std::cmp::Reverse(*n)));
    extra.truncate(excess);
    extra.sort_by_key(|(n, _)| *n);
    for (_, c) in &extra {
        out.push(match c.state {
            InstanceState::Ready if !d.stateful => retire(c),
            _ => stop(c, d.grace),
        });
    }

    let new = cur.iter().filter(serves).count();
    if new > 0 {
        let mut more = (new + old.iter().filter(serves).count()).saturating_sub(copies);
        for o in old.iter().filter(|o| o.state != InstanceState::Stopping) {
            match o.state {
                InstanceState::Ready if o.draining => out.push(retire(o)),
                InstanceState::Ready if more > 0 => {
                    more -= 1;
                    out.push(retire(o));
                }
                InstanceState::Ready => {}
                // Personne ne l'atteint : rien à attendre.
                _ => out.push(stop(o, ROLLOUT_DRAIN)),
            }
        }
    }

    for c in cur.iter().filter(|c| c.state != InstanceState::Stopping) {
        if c.cpu != d.cpu || c.memory != d.memory {
            out.push(Action::Resize {
                id: c.id.clone(),
                cpu: d.cpu,
                memory: d.memory,
            });
        }
    }

    // Pendant une mise à jour, une à la fois, et au plus une de plus que voulu.
    let all = copies.saturating_sub(cur.len());
    let missing = match () {
        () if old.is_empty() => all,
        () if cur.is_empty() => 1,
        () if live.len() > copies || new < cur.len() => 0,
        () => all.min(1),
    };
    if missing > 0 && !backoff_left.is_zero() {
        out.push(Action::Wait {
            reason: format!("redémarrage dans {} s", backoff_left.as_secs().max(1)),
        });
        return out;
    }
    if missing > 0 && !d.surplus && live.len() >= copies {
        out.push(Action::Wait {
            reason: "attend une autre mise à jour de l'équipe".into(),
        });
        return out;
    }
    out.extend((0..missing).map(|_| Action::Create {
        config: d.config.clone(),
    }));
    out
}
