//! Remonter un serveur depuis un disque du réseau : export NFS, ou stockage S3. La clé
//! d'accès du second est donnée à la commande, l'ancien état n'étant pas encore là pour la
//! dire.

use std::path::{Path, PathBuf};

use ruche_config::{DisqueSpec, Lieu};
use ruche_state::Store;
use serde::{Deserialize, Serialize};

use super::super::generation::Lue;
use super::super::loin::Porte;
use super::super::nfs::{CheminNfs, Distant};
use super::super::processus::{Marque, Mission, Nouvelle, Usage, Vu};
use super::super::s3::{self, CheminS3, CleS3};
use super::super::service::{Delais, Lanceur, disques, interne, refus};
use super::super::{Echec, service};
use super::{Depot, Source, choisir_machine, declare};

/// Où est un disque : un dossier d'ici, ou une place sur le réseau.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Endroit {
    /// Dossier où il est monté.
    Dossier(PathBuf),
    /// Stockage S3.
    S3(CheminS3),
    /// Export NFS.
    Nfs(CheminNfs),
}

impl std::fmt::Display for Endroit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endroit::Dossier(d) => write!(f, "{}", d.display()),
            Endroit::S3(c) => write!(f, "{c}"),
            Endroit::Nfs(c) => write!(f, "{c}"),
        }
    }
}

impl Endroit {
    /// Celui d'un disque déclaré.
    pub(in crate::coffre) fn de(d: &DisqueSpec) -> Endroit {
        match service::lieu(d) {
            (_, Some(Distant::S3(c))) => Endroit::S3(c),
            (_, Some(Distant::Nfs(c))) => Endroit::Nfs(c),
            (dossier, None) => Endroit::Dossier(dossier),
        }
    }

    /// Son dossier, s'il en a un.
    pub(in crate::coffre) fn dossier(&self) -> Option<&Path> {
        match self {
            Endroit::Dossier(d) => Some(d),
            Endroit::S3(_) | Endroit::Nfs(_) => None,
        }
    }

    /// Comme [`service::lieu`].
    pub(in crate::coffre) fn lieu(&self) -> (PathBuf, Option<Distant>) {
        let distant = match self {
            Endroit::Dossier(d) => return (d.clone(), None),
            Endroit::S3(c) => Distant::S3(c.clone()),
            Endroit::Nfs(c) => Distant::Nfs(c.clone()),
        };
        (PathBuf::new(), Some(distant))
    }

    /// Dossier d'un dépôt, tel qu'il se montre.
    pub(super) fn chemin(&self, depot: &str) -> PathBuf {
        match self {
            Endroit::Dossier(d) => d.join(depot),
            _ => format!("{self}/{depot}").into(),
        }
    }

    /// Ne garde que le disque si c'est l'endroit d'un dépôt, et rend la machine et le numéro
    /// de celui-ci.
    fn sans_depot(&mut self) -> Option<(u64, u64)> {
        let chemin = match self {
            Endroit::Dossier(_) => return None,
            Endroit::S3(c) => &mut c.prefixe,
            Endroit::Nfs(c) => &mut c.export,
        };
        let (parent, nom) = chemin.rsplit_once('/').unwrap_or(("", chemin));
        let depot = super::nomme(nom)?;
        *chemin = match (parent, chemin.starts_with('/')) {
            ("", true) => "/".to_owned(),
            (p, _) => p.to_owned(),
        };
        Some(depot)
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
            (Endroit::Nfs(c), Lieu::Nfs { serveur, export }) => {
                serveur.clone_from(&c.serveur);
                export.clone_from(&c.export);
            }
            _ => {}
        }
        d.lieu != avant
    }
}

/// Ce que la commande sait d'un dépôt qui n'est pas dans un dossier d'ici.
#[derive(Debug, Clone)]
pub struct Lointain {
    pub(super) cle: Option<CleS3>,
    pub(super) servait: Option<u64>,
    pub(super) generation: Lue,
}

/// De quoi joindre un stockage S3. Rien pour le reste.
pub(super) fn porte(ou: &Endroit, cle: Option<&CleS3>) -> Result<Option<Porte>, Echec> {
    match (ou, cle) {
        (Endroit::S3(c), Some(cle)) => s3::porte(&c.to_string(), c, cle.clone()).map(Some),
        (Endroit::S3(c), None) => Err(interne(format!("{c} : clé d'accès absente"))),
        _ => Ok(None),
    }
}

async fn demander(
    lanceur: &Lanceur,
    ou: &Endroit,
    cle: Option<&CleS3>,
    usage: Usage,
) -> Result<Nouvelle, Echec> {
    let (dossier, distant) = ou.lieu();
    let mission = Mission::seule(usage, &ou.to_string(), dossier, distant, String::new());
    let tour = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    let tour = tour.lock_owned().await;
    let porte = porte(ou, cle)?;
    let e = lanceur.relier(porte, mission, None, tour, Delais::default().reponse);
    let mut e = e.await?;
    let r = e.lire().await;
    e.sortir().await;
    r
}

/// Comprend `--depuis https://hôte/seau[/préfixe]`, ou `nfs://serveur/export`. Rien si c'est
/// un dossier.
pub fn comprendre(
    depuis: &str,
    region: Option<&str>,
    reseau_local: bool,
) -> Option<Result<Endroit, String>> {
    let (sorte, reste) = depuis.split_once("://")?;
    if sorte == "nfs" {
        let lu = CheminNfs::comprendre(reste).map(Endroit::Nfs);
        return Some(match (region.is_some() || reseau_local, lu) {
            (false, Some(c)) => Ok(c),
            (true, _) => Err("`--region` et `--reseau-local` ne vont pas avec `nfs://`".into()),
            (_, None) => Err("`--depuis` : attendu `nfs://serveur/export`".into()),
        });
    }
    if sorte != "https" && sorte != "http" {
        return Some(Err(
            "`--depuis` : attendu un dossier, `https://hôte/seau/préfixe` ou `nfs://serveur/export`".into(),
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
    Some(Ok(Endroit::S3(c)))
}

/// Comme [`super::trouver`], sur un disque du réseau. Le dernier dossier peut être celui d'un
/// dépôt. `cle` : pour un stockage S3.
pub async fn trouver(
    lanceur: &Lanceur,
    c: &Endroit,
    cle: Option<&CleS3>,
) -> Result<Vec<Depot>, Echec> {
    let mut c = c.clone();
    let voulu = c.sans_depot();
    let vus = match demander(lanceur, &c, cle, Usage::Voir).await {
        Ok(Nouvelle::Vus(v)) => v,
        r => return Err(refus(r)),
    };
    let depot = |v: Vu| Depot {
        machine: v.machine,
        numero: v.numero,
        dossier: c.clone(),
        loin: Some(Lointain {
            cle: cle.cloned(),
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

/// Rend à l'ancien serveur le droit d'écrire sur ce disque du réseau.
pub async fn rendre(
    lanceur: &Lanceur,
    c: &Endroit,
    cle: Option<&CleS3>,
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
/// endroit.
pub(super) fn disque_de(state: &Store, s: &Source) -> Option<DisqueSpec> {
    let meme = |d: &&DisqueSpec| match (&s.dossier, Endroit::de(d)) {
        (Endroit::S3(a), Endroit::S3(b)) => a.meme(&b),
        (Endroit::Nfs(a), Endroit::Nfs(b)) => a.meme(&b),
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
        let Endroit::S3(c) = c else { panic!() };
        assert_eq!((&*c.seau, &*c.prefixe), ("copies", "a/b"));
        let c = lire("https://h:9000/copies").unwrap();
        assert!(matches!(c, Endroit::S3(c) if c.prefixe.is_empty()));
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
            // La région n'y va pas.
            "nfs://nas/copies",
        ] {
            let e = lire(faux).unwrap_err();
            assert!(!e.contains("secret"), "{e}");
        }
    }

    #[test]
    fn the_folder_of_one_repository_leads_to_its_disk() {
        for (ecrit, disque) in [
            ("nfs://nas/copies/machine-3-2", "nfs://nas/copies"),
            ("nfs://nas/machine-3-2", "nfs://nas/"),
            ("https://h/seau/a/machine-3-2", "https://h/seau/a"),
            ("https://h/seau/machine-3-2", "https://h/seau"),
        ] {
            let region = ecrit.starts_with("https").then_some("r");
            let mut c = comprendre(ecrit, region, false).unwrap().unwrap();
            assert_eq!(c.sans_depot(), Some((3, 2)), "{ecrit}");
            assert_eq!((c.to_string(), c.sans_depot()), (disque.to_owned(), None));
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
        let n = comprendre("nfs://nas/copies", None, false)
            .unwrap()
            .unwrap();
        for e in [d, c, n] {
            let lu = serde_json::from_slice(&serde_json::to_vec(&e).unwrap());
            assert_eq!(lu.ok(), Some(e));
        }
    }
}
