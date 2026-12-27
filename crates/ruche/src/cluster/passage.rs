//! Administrer une machine à travers une autre : celle du milieu porte les
//! octets d'une connexion `ruche-admin/1` qu'elle ne peut ni lire ni changer.

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{NoeudError, Tuyau};
use ruche_lien::{Annuaire, Carte, Flux, Identite, Machine, Role};

use super::{ADMIN, Cluster, verrou};

/// Attente de l'autre machine, rappel compris.
const OUVERTURE: Duration = Duration::from_secs(10);

/// Sert une connexion d'administration arrivée par le lien.
pub trait Guichet: Send + Sync {
    /// `par` : machine qui la porte.
    fn servir(self: Arc<Self>, par: String, flux: Flux) -> BoxFuture<'static, ()>;
}

/// Carte d'une machine du registre ; vide si elle ne s'écrit pas.
pub(super) fn carte(m: &Machine) -> String {
    let c = Carte {
        cle: m.cle,
        adresses: m.adresses.clone(),
    };
    c.texte().unwrap_or_default()
}

impl Cluster {
    /// Confie les passages à `g`, tant qu'il existe.
    pub fn confier(&self, g: Weak<dyn Guichet>) {
        *verrou(&self.guichet) = Some(g);
    }

    /// Un témoin ne porte personne : piraté, il n'atteint pas la poignée de
    /// main des autres.
    pub(super) async fn passage_ici(&self, de: &Machine, flux: Flux) {
        if de.role != Role::Confiance {
            return;
        }
        let g = verrou(&self.guichet).as_ref().and_then(Weak::upgrade);
        if let Some(g) = g {
            g.servir(de.nom.to_string(), flux).await;
        }
    }

    pub(super) async fn passage_vers(&self, nom: &str) -> Result<Box<dyn Tuyau>, NoeudError> {
        let refus = |raison: &str| {
            NoeudError::new(
                "R1806",
                format!("« {nom} » n'est pas joignable d'ici : {raison}"),
                "machines reliées à celle-ci : `ruche node`",
            )
        };
        let registre = self.registre.lire().filter(|r| !r.attend());
        let marche = verrou(&self.marche).clone();
        let (Some(r), Some(marche)) = (registre, marche) else {
            return Err(refus("cette machine est seule"));
        };
        let Some(m) = r.nommee(nom) else {
            return Err(refus("elle n'est pas dans le cluster"));
        };
        if m.cle == marche.cle {
            return Err(refus("c'est cette machine-ci"));
        }
        if r.par_cle(&marche.cle)
            .is_none_or(|n| n.role != Role::Confiance)
        {
            return Err(refus("un témoin ne mène pas aux autres machines"));
        }
        let flux = marche.lien.flux(m.id, vec![ADMIN]);
        match tokio::time::timeout(OUVERTURE, flux).await {
            Ok(Ok(f)) => Ok(Box::new(f)),
            Ok(Err(e)) => Err(refus(&e.to_string())),
            Err(_) => Err(refus("pas de réponse")),
        }
    }

    pub(super) fn signer(&self, message: &[u8]) -> Result<(String, Vec<u8>), NoeudError> {
        let refus =
            |r: String| NoeudError::new("R1804", format!("attestation impossible : {r}"), "");
        let nom = self.nom().ok_or_else(|| refus("machine seule".into()))?;
        let moi = Identite::ouvrir(&self.data).map_err(|e| refus(e.to_string()))?;
        Ok((nom, moi.signer(message)))
    }

    pub(super) fn signe(&self, par: &str, message: &[u8], signature: &[u8]) -> bool {
        let r = self.registre.lire().filter(|r| !r.attend());
        r.as_ref()
            .and_then(|r| r.nommee(par))
            .filter(|m| m.role == Role::Confiance)
            .is_some_and(|m| m.cle.verifier(message, signature))
    }

    pub(super) fn nom(&self) -> Option<String> {
        let cle = verrou(&self.marche).as_ref()?.cle;
        let r = self.registre.lire().filter(|r| !r.attend())?;
        Some(r.par_cle(&cle)?.nom.to_string())
    }
}
