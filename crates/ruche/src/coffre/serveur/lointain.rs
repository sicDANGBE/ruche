//! Remonter un serveur depuis un stockage S3 : la clé d'accès est donnée à la commande,
//! l'ancien état n'étant pas encore là pour la dire.

use std::path::{Path, PathBuf};

use ruche_config::{DisqueSpec, Lieu};
use ruche_state::Store;
use serde::{Deserialize, Serialize};

use super::super::generation::Lue;
use super::super::loin::Porte;
use super::super::processus::{Marque, Mission, Nouvelle, Usage, Vu};
use super::super::s3::{self, CheminS3, CleS3};
use super::super::service::{Delais, Lanceur, disques, interne, refus};
use super::super::{Echec, service};
use super::{Depot, Source, choisir_machine, declare};

/// Où est un disque : un dossier d'ici, ou un stockage.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Endroit {
    /// Dossier où il est monté.
    Dossier(PathBuf),
    /// Stockage S3.
    S3(CheminS3),
}

impl std::fmt::Display for Endroit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endroit::Dossier(d) => write!(f, "{}", d.display()),
            Endroit::S3(c) => write!(f, "{c}"),
        }
    }
}

impl Endroit {
    /// Celui d'un disque déclaré.
    pub(in crate::coffre) fn de(d: &DisqueSpec) -> Endroit {
        match service::lieu(d) {
            (_, Some(c)) => Endroit::S3(c),
            (dossier, None) => Endroit::Dossier(dossier),
        }
    }

    /// Son dossier, s'il en a un.
    pub(in crate::coffre) fn dossier(&self) -> Option<&Path> {
        match self {
            Endroit::Dossier(d) => Some(d),
            Endroit::S3(_) => None,
        }
    }

    /// Comme [`service::lieu`].
    pub(in crate::coffre) fn lieu(&self) -> (PathBuf, Option<CheminS3>) {
        match self {
            Endroit::Dossier(d) => (d.clone(), None),
            Endroit::S3(c) => (PathBuf::new(), Some(c.clone())),
        }
    }

    /// Dossier d'un dépôt, tel qu'il se montre.
    pub(super) fn chemin(&self, depot: &str) -> PathBuf {
        match self {
            Endroit::Dossier(d) => d.join(depot),
            Endroit::S3(c) => format!("{c}/{depot}").into(),
        }
    }

    /// Fait pointer un disque ici. Faux s'il y était déjà, ou s'il n'est pas de cette sorte.
    pub(super) fn poser(&self, d: &mut DisqueSpec) -> bool {
        let avant = d.lieu.clone();
        match (self, &mut d.lieu) {
            (Endroit::Dossier(ici), Lieu::Vm { dossier, .. }) => {
                *dossier = ici.to_string_lossy().into_owned();
            }
            (
                Endroit::S3(c),
                Lieu::S3 {
                    adresse,
                    region,
                    seau,
                    prefixe,
                    reseau_local,
                    ..
                },
            ) => {
                adresse.clone_from(&c.adresse);
                region.clone_from(&c.region);
                seau.clone_from(&c.seau);
                prefixe.clone_from(&c.prefixe);
                *reseau_local = c.reseau_local;
            }
            _ => {}
        }
        d.lieu != avant
    }
}

/// Ce que la commande sait d'un dépôt qui n'est pas dans un dossier d'ici.
#[derive(Debug, Clone)]
pub struct Lointain {
    pub(super) cle: CleS3,
    pub(super) servait: Option<u64>,
    pub(super) generation: Lue,
}

/// De quoi joindre un stockage.
pub(super) fn porte(c: &CheminS3, cle: &CleS3) -> Result<Porte, Echec> {
    s3::porte(&c.to_string(), c, cle.clone())
}

async fn demander(
    lanceur: &Lanceur,
    c: &CheminS3,
    cle: &CleS3,
    usage: Usage,
) -> Result<Nouvelle, Echec> {
    let nom = c.to_string();
    let mission = Mission::seule(usage, &nom, PathBuf::new(), Some(c.clone()), String::new());
    let tour = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    let tour = tour.lock_owned().await;
    let porte = Some(porte(c, cle)?);
    let e = lanceur.relier(porte, mission, None, tour, Delais::default().reponse);
    let mut e = e.await?;
    let r = e.lire().await;
    e.sortir().await;
    r
}

/// Comprend `--depuis https://hôte/seau[/préfixe]`. Rien si c'est un dossier.
pub fn comprendre(
    depuis: &str,
    region: Option<&str>,
    reseau_local: bool,
) -> Option<Result<CheminS3, String>> {
    let (sorte, reste) = depuis.split_once("://")?;
    if sorte != "https" && sorte != "http" {
        return Some(Err(
            "attendu un dossier, ou `https://hôte/seau/préfixe`".into()
        ));
    }
    let lire = || {
        // Rien n'est répété : une clé a pu y être collée.
        let (hote, chemin) = reste.split_once('/')?;
        let chemin = chemin.trim_end_matches('/');
        let (seau, prefixe) = chemin.split_once('/').unwrap_or((chemin, ""));
        (!hote.is_empty() && !hote.contains('@') && !seau.is_empty()).then(|| CheminS3 {
            adresse: format!("{sorte}://{hote}"),
            region: region.unwrap_or_default().to_owned(),
            seau: seau.to_owned(),
            prefixe: prefixe.to_owned(),
            reseau_local,
        })
    };
    let Some(c) = lire() else {
        return Some(Err(
            "`--depuis` : attendu `https://hôte/seau/préfixe`, sans clé dedans".into(),
        ));
    };
    if c.region.is_empty() {
        return Some(Err(
            "`--depuis` est un stockage S3 : ajoutez sa région, `--region eu-west-3`".into(),
        ));
    }
    if sorte == "http" && !reseau_local {
        return Some(Err(
            "`http://` n'est accepté que sur votre réseau : ajoutez `--reseau-local`".into(),
        ));
    }
    Some(Ok(c))
}

/// Comme [`super::trouver`], dans un stockage S3. Le dernier dossier peut être celui d'un
/// dépôt.
pub async fn trouver(lanceur: &Lanceur, c: &CheminS3, cle: &CleS3) -> Result<Vec<Depot>, Echec> {
    let (mut c, mut voulu) = (c.clone(), None);
    let (parent, nom) = c.prefixe.rsplit_once('/').unwrap_or(("", &c.prefixe));
    if let Some(v) = super::nomme(nom) {
        voulu = Some(v);
        c.prefixe = parent.to_owned();
    }
    let vus = match demander(lanceur, &c, cle, Usage::Voir).await {
        Ok(Nouvelle::Vus(v)) => v,
        r => return Err(refus(r)),
    };
    let depot = |v: Vu| Depot {
        machine: v.machine,
        numero: v.numero,
        dossier: Endroit::S3(c.clone()),
        loin: Some(Lointain {
            cle: cle.clone(),
            servait: v.servait,
            generation: v.generation,
        }),
    };
    let tous: Vec<Depot> = vus.into_iter().map(depot).collect();
    if let Some(v) = voulu {
        let siens: Vec<Depot> = tous
            .into_iter()
            .filter(|d| (d.machine, d.numero) == v)
            .collect();
        return choisir_machine(&c.to_string(), siens);
    }
    choisir_machine(&c.to_string(), tous)
}

/// Rend à l'ancien serveur le droit d'écrire dans ce stockage.
pub async fn rendre(
    lanceur: &Lanceur,
    c: &CheminS3,
    cle: &CleS3,
    machine: u64,
    generation: u64,
) -> Result<(), Echec> {
    let m = Marque {
        machine,
        de: Some(generation),
        vers: generation.saturating_sub(1),
    };
    match demander(lanceur, c, cle, Usage::Marquer(m)).await {
        Ok(Nouvelle::Marques(pris)) if pris.is_empty() => Ok(()),
        Ok(Nouvelle::Marques(_)) => Err(interne("un autre serveur a repris ces copies")),
        r => Err(refus(r)),
    }
}

/// Le disque déclaré où est cette source : celui qui la porte, ou un autre nom du même
/// stockage.
pub(super) fn disque_de(state: &Store, s: &Source) -> Option<DisqueSpec> {
    let meme = |d: &&DisqueSpec| match (&s.dossier, Endroit::de(d)) {
        (Endroit::S3(a), Endroit::S3(b)) => a.meme(&b),
        _ => false,
    };
    declare(state, s).or_else(|| disques(state).find(meme).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_url_is_read_without_repeating_a_key() {
        let lire = |t: &str| comprendre(t, Some("r"), false).unwrap();
        let c = lire("https://s3.example.org/copies/a/b/").unwrap();
        assert_eq!(c.to_string(), "https://s3.example.org/copies/a/b");
        assert_eq!((&*c.seau, &*c.prefixe), ("copies", "a/b"));
        assert_eq!(lire("https://h:9000/copies").unwrap().prefixe, "");
        assert!(comprendre("/mnt/coffre", None, false).is_none());
        assert!(
            comprendre("https://h/copies", None, false)
                .unwrap()
                .is_err()
        );
        assert!(
            comprendre("http://h/copies", Some("r"), true)
                .unwrap()
                .is_ok()
        );
        for faux in [
            "http://h/copies",
            "ftp://h/copies",
            "https://h",
            "https://h/",
            "https://AKIA:secret@h/copies",
        ] {
            let e = lire(faux).unwrap_err();
            assert!(!e.contains("secret"), "{e}");
        }
    }

    /// Un avancement d'avant garde son sens.
    #[test]
    fn place_is_read_back() {
        let d = Endroit::Dossier("/mnt/coffre".into());
        assert_eq!(serde_json::to_string(&d).unwrap(), "\"/mnt/coffre\"");
        let c = comprendre("https://h/copies", Some("r"), false)
            .unwrap()
            .unwrap();
        for e in [d, Endroit::S3(c)] {
            let lu = serde_json::from_slice(&serde_json::to_vec(&e).unwrap());
            assert_eq!(lu.ok(), Some(e));
        }
    }
}
