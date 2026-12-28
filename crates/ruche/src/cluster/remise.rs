//! Remise des secrets entre machines, par le lien. La machine qui demande ne
//! nomme rien : celle qui répond lit dans l'état ce qui lui revient.

use std::collections::BTreeSet;
use std::sync::Weak;
use std::time::{Duration, SystemTime};

use ruche_audit::{AuditEntry, Outcome};
use ruche_lien::{Machine, Role};
use ruche_state::{Command, Placement};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::Instant;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::{Cluster, DEPOT, REMISE, options, verrou};
use crate::remise::{Lot, PROXY, a_elle, besoins_de, empreinte};

/// Attente d'une réponse.
const REPONSE: Duration = Duration::from_secs(5);
/// Entre deux demandes restées sans succès.
const REPRISE: Duration = Duration::from_secs(5);
/// Un certificat et sa clé ; bien au-delà d'une vraie chaîne.
const DEPOT_MAX: usize = 128 << 10;
/// Le même, une fois lu.
const CLAIR_MAX: usize = 32 << 10;
/// Dépôts qu'un témoin peut faire d'affilée, puis un par minute : piraté, il ne
/// remplit ni l'état ni l'audit. Un certificat refusé est représenté plus tard.
const DEPOTS: f64 = 50.0;
/// Traces d'affilée des mêmes secrets remis à une machine qui dit redémarrer,
/// puis une par minute.
const REDITES: f64 = 5.0;

/// Dernière remise inscrite à l'audit pour une machine.
#[derive(Debug)]
pub(super) struct Remis {
    secrets: String,
    demarrage: Vec<u8>,
    redites: Credit,
}

/// Ce qu'une machine peut encore faire : tant d'affilée, puis un par minute.
#[derive(Debug)]
pub(super) struct Credit {
    reste: f64,
    plein: f64,
    quand: Instant,
}

impl Credit {
    pub(super) fn de(plein: f64) -> Credit {
        Credit {
            reste: plein,
            plein,
            quand: Instant::now(),
        }
    }

    pub(super) fn prendre(&mut self) -> bool {
        let gagne = self.quand.elapsed().as_secs_f64() / 60.0;
        self.quand = Instant::now();
        self.reste = (self.reste + gagne).min(self.plein);
        let bon = self.reste >= 1.0;
        self.reste -= f64::from(u8::from(bon));
        bon
    }
}

/// Certificat ou compte obtenu par un témoin, à ranger dans l'état.
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct Depot {
    label: String,
    clair: Vec<u8>,
}

impl Cluster {
    async fn inscrire_remise(
        &self,
        action: &str,
        de: &Machine,
        noms: &[String],
    ) -> Result<(), String> {
        let entree = AuditEntry {
            at: SystemTime::now(),
            actor: format!("noeud:{}", de.nom),
            action: action.into(),
            target: format!("noeud/{}", de.nom),
            outcome: Outcome::Ok,
            details: Some(json!({ "noms": noms })),
        };
        let r = self.audit.commit(entree).await;
        r.map(drop).map_err(|e| e.to_string())
    }

    /// Donne à une autre machine ce dont ses services ont besoin. `demarrage` :
    /// le sien, pour inscrire à nouveau une remise faite après un redémarrage.
    pub(super) async fn remettre(&self, de: &Machine, demarrage: &[u8]) -> Result<Vec<u8>, String> {
        let coffre = self.coffre.get().ok_or("démarrage en cours")?;
        if demarrage.len() > 64 {
            return Err("demande illisible".into());
        }
        let besoins = {
            let etat = self.state.read();
            match self.state.placement(&etat) {
                Placement::Cluster { registre, .. } => besoins_de(&etat, &registre, de.id),
                _ => return Err("copie de l'état en cours".into()),
            }
        };
        let lot = coffre.remettre(&besoins).await;
        let lot = lot.map_err(|_| "cette machine est verrouillée")?;
        let noms = lot.noms();
        if !noms.is_empty() {
            let versions: Vec<&[u8]> = besoins.valeurs.values().map(|e| e.as_bytes()).collect();
            let noms_lus: Vec<&[u8]> = noms.iter().map(|n| n.as_bytes()).collect();
            let secrets = empreinte(&[&noms_lus[..], &versions[..]].concat());
            let connue = match verrou(&self.remises).get_mut(&de.id) {
                Some(r) if r.secrets == secrets => {
                    r.demarrage == demarrage || {
                        r.demarrage = demarrage.to_vec();
                        !r.redites.prendre()
                    }
                }
                _ => false,
            };
            if !connue {
                // Aucun secret ne part sans trace.
                self.inscrire_remise("secret-remis", de, &noms).await?;
                let mut remises = verrou(&self.remises);
                let r = remises.entry(de.id).or_insert_with(|| Remis {
                    secrets: String::new(),
                    demarrage: Vec::new(),
                    redites: Credit::de(REDITES),
                });
                r.secrets = secrets;
                r.demarrage = demarrage.to_vec();
            }
        }
        serde_json::to_vec(&lot).map_err(|e| e.to_string())
    }

    /// Range dans l'état ce qu'un témoin a obtenu pour ses portes.
    pub(super) async fn ranger(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        if corps.len() > DEPOT_MAX {
            return Err("dépôt trop gros".into());
        }
        let d: Depot = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        let a_lui = {
            let etat = self.state.read();
            match self.state.placement(&etat) {
                Placement::Cluster { registre, .. } => {
                    let place = Placement::Cluster {
                        moi: de.id,
                        registre,
                    };
                    a_elle(&etat, &place, &d.label)
                }
                _ => return Err("copie de l'état en cours".into()),
            }
        };
        if !a_lui {
            return Err(format!("`{}` ne revient pas à cette machine", d.label));
        }
        if d.clair.len() > CLAIR_MAX {
            return Err("dépôt trop gros".into());
        }
        let coffre = self.coffre.get().ok_or("démarrage en cours")?;
        if coffre.deja_scelle(&d.label, &d.clair) {
            return Ok(Vec::new());
        }
        let libre = {
            let mut credits = verrou(&self.depots);
            credits
                .entry(de.id)
                .or_insert_with(|| Credit::de(DEPOTS))
                .prendre()
        };
        if !libre {
            return Err("trop de dépôts : à représenter dans une minute".into());
        }
        let value = coffre.sceller(&d.label, &d.clair)?;
        let noms = [d.label.clone()];
        self.inscrire_remise("certificat-confie", de, &noms).await?;
        let key = format!("{PROXY}{}", d.label);
        let ecrit = self.state.write(Command::PutBlob { key, value }).await;
        ecrit.map(|_| Vec::new()).map_err(|e| e.to_string())
    }

    /// Machines de confiance reliées, le maître d'abord.
    fn confidentes(&self) -> Vec<u64> {
        let Some(r) = self.registre.lire() else {
            return Vec::new();
        };
        let reliees = self.reliees();
        let sure = |id: &u64| r.numero(*id).is_some_and(|m| m.role == Role::Confiance);
        let maitre = *verrou(&self.maitre_vu);
        let ordre = maitre.into_iter().chain(r.ordre.iter().copied());
        let toutes = ordre.chain(r.machines.iter().map(|m| m.id));
        let mut vues = BTreeSet::new();
        toutes
            .filter(|id| reliees.contains(id) && sure(id) && vues.insert(*id))
            .collect()
    }

    async fn appeler_coffre(&self, genre: u8, corps: Vec<u8>) -> Result<Vec<u8>, String> {
        let marche = verrou(&self.marche).clone().ok_or("lien arrêté")?;
        let mut dernier = "aucune machine de confiance n'est reliée".to_owned();
        for id in self.confidentes() {
            match marche.lien.appeler(id, genre, corps.clone(), REPONSE).await {
                Ok(r) => return Ok(r),
                Err(e) => dernier = e.to_string(),
            }
        }
        Err(dernier)
    }

    /// Un tour : demande ce qui manque, confie ce qui a été obtenu.
    async fn completer_coffre(&self) -> Result<(), String> {
        let Some(coffre) = self.coffre.get() else {
            return Ok(());
        };
        if !coffre.manque().is_empty() {
            let demarrage = self.demarrage.to_be_bytes().to_vec();
            let r = Zeroizing::new(self.appeler_coffre(REMISE, demarrage).await?);
            let lot: Lot = serde_json::from_slice(&r).map_err(|e| e.to_string())?;
            coffre.recevoir(lot);
        }
        let mut echec = Ok(());
        for (label, clair) in coffre.a_confier() {
            let a_moi = {
                let etat = self.state.read();
                match self.state.placement(&etat) {
                    Placement::Inconnu => break,
                    p => a_elle(&etat, &p, &label),
                }
            };
            if !a_moi {
                coffre.ne_plus_confier(&label);
                continue;
            }
            let d = Depot {
                label,
                clair: clair.to_vec(),
            };
            let corps = serde_json::to_vec(&d).map_err(|e| e.to_string())?;
            // Un refus n'arrête pas les suivants.
            if let Err(e) = self.appeler_coffre(DEPOT, corps).await {
                echec = Err(e);
            }
        }
        echec
    }
}

pub(super) async fn tenir(cluster: Weak<Cluster>) {
    let mut horloge = tokio::time::interval(Duration::from_secs(1).min(options().election / 5));
    horloge.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut echec: Option<(Instant, Vec<u64>, usize)> = None;
    let mut dite = None;
    loop {
        horloge.tick().await;
        let Some(c) = cluster.upgrade() else { return };
        let Some(coffre) = c.coffre.get() else {
            continue;
        };
        coffre.rendre_la_cle();
        // Une machine arrivée ou un secret changé : on redemande aussitôt.
        let vu = (c.confidentes(), coffre.manque().len());
        if let Some((quand, qui, combien)) = &echec
            && quand.elapsed() < REPRISE
            && (qui, combien) == (&vu.0, &vu.1)
        {
            continue;
        }
        let r = c.completer_coffre().await.err();
        if let Some(e) = r.as_ref().filter(|e| dite.as_ref() != Some(*e)) {
            ruche_journal::warn!("secrets attendus d'une autre machine : {e}");
        }
        let reste = coffre.manque().len();
        echec = (r.is_some() || reste > 0).then(|| (Instant::now(), vu.0, reste));
        dite = r;
    }
}
