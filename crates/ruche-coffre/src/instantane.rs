//! Instantanés : ce que contient le dépôt, copie par copie.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::arbre::au_plus;
use crate::depot::INSTANTANES;
use crate::verrou::{date_ecrite, date_lue};
use crate::{CoffreError, Depot, Empreinte};

/// Étiquette restic qui porte le nom du service : `restic snapshots --tag
/// service=…` retrouve ses copies.
const ETIQUETTE: &str = "service=";
/// Étiquette d'une copie où il manque quelque chose.
const INCOMPLET: &str = "incomplet";

/// Dossiers et flux d'une copie, au plus. Pour chacun, une restauration relit
/// les dossiers qui y mènent.
pub(crate) const MAX_CHEMINS: usize = 4096;

/// Une copie finie.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instantane {
    /// Nom de l'instantané dans le dépôt.
    pub id: Empreinte,
    /// Machine d'où viennent les données.
    pub machine: String,
    /// Service copié. Vide si l'instantané ne vient pas de ce crate.
    pub service: String,
    /// Date donnée au début de la copie.
    pub date: SystemTime,
    /// Dossiers et flux, avec `/` devant, dans l'ordre demandé. Au plus 4096 :
    /// nos copies n'en ont jamais plus, celles de restic peuvent.
    pub chemins: Vec<String>,
    /// Taille des fichiers et des flux.
    pub octets: u64,
    /// Place qu'ils prennent sur un disque : un fichier creux en prend moins que sa
    /// taille, un lien dur n'en reprend pas. `None` : une copie de restic, ou d'avant
    /// ce compte.
    #[serde(default)]
    pub occupe: Option<u64>,
    /// Octets ajoutés au dépôt, compressés et chiffrés.
    pub nouveaux: u64,
    /// Tubes et prises laissés de côté : ils n'ont de sens que tant que le
    /// service tourne.
    pub sautes: u64,
    /// Nombre de fichiers modifiés ou effacés pendant qu'on les copiait.
    pub changes: u64,
    /// Leurs noms, `volume/chemin`, et ceux des dossiers dont la liste bougeait
    /// encore au second passage. Les premiers seulement s'il y en a trop.
    pub changes_pendant: Vec<String>,
    /// Faux si quelque chose n'a pas pu être lu : voir `non_copies`. Un fichier
    /// déplacé pendant les deux passages peut manquer aussi : cela, seul
    /// `changes_pendant` le dit, par le nom du dossier.
    pub complet: bool,
    /// Nombre de fichiers et de dossiers qui n'ont pas pu être copiés. Un
    /// dossier compte pour un, avec tout son contenu.
    pub non_copies_total: u64,
    /// Les premiers d'entre eux.
    pub non_copies: Vec<NonCopie>,
    /// Propriétaires hors de la plage de l'instance, rangés comme « personne ».
    pub remplaces: u64,
    /// Ce qui n'allait pas dans le dépôt ou pendant la copie, et ce qui a été
    /// fait : à montrer.
    pub alertes: Vec<String>,
}

/// Fichier ou dossier absent d'une copie, ou d'une restauration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonCopie {
    /// `volume/chemin`.
    pub chemin: String,
    /// Pourquoi, en clair.
    pub raison: String,
}

/// Copies d'un dépôt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copies {
    /// De la plus ancienne à la plus récente.
    pub instantanes: Vec<Instantane>,
    /// Instantanés illisibles, à signaler : leurs copies sont perdues.
    pub abimes: Vec<Empreinte>,
    /// Quand le dernier de ces illisibles a été écrit, si le support le dit.
    pub abimes_le: Option<SystemTime>,
}

/// Fichier de `snapshots/`. `summary` suit restic 0.17 ; `ruche` est à nous, et
/// restic l'ignore.
#[derive(Serialize, Deserialize)]
struct Fichier {
    time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<Empreinte>,
    tree: Empreinte,
    #[serde(default, deserialize_with = "au_plus::<MAX_CHEMINS, _, _>")]
    paths: Vec<String>,
    #[serde(default)]
    hostname: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excludes: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    summary: Resume,
    /// Absent : l'instantané n'est pas de nous, ou restic l'a récrit
    /// (`restic tag`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ruche: Option<Suite>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Resume {
    data_added_packed: u64,
    total_files_processed: u64,
    total_bytes_processed: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Suite {
    sautes: u64,
    changes: u64,
    changes_pendant: Vec<String>,
    non_copies_total: u64,
    non_copies: Vec<NonCopie>,
    remplaces: u64,
    alertes: Vec<String>,
    memoire: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    occupe: Option<u64>,
}

/// Ce que l'instantané garde sans que `Instantane` le montre.
pub(crate) struct Interne {
    pub(crate) parent: Option<Empreinte>,
    pub(crate) arbre: Empreinte,
    pub(crate) exclus: Vec<String>,
    pub(crate) fichiers: u64,
    /// Un volume était en mémoire (tmpfs) : rien n'y prouve qu'un fichier n'a
    /// pas changé. La copie suivante relira tout.
    pub(crate) memoire: bool,
}

/// Copie précédente d'un service.
pub(crate) struct Precedent {
    pub(crate) id: Empreinte,
    pub(crate) arbre: Empreinte,
    pub(crate) date: SystemTime,
    pub(crate) memoire: bool,
    /// Écrit par ce crate, pour un service, et pas récrit depuis.
    pub(crate) a_nous: bool,
}

/// Ce que le ménage regarde d'un instantané.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Vue {
    pub(crate) id: Empreinte,
    pub(crate) arbre: Empreinte,
    pub(crate) a_nous: bool,
    pub(crate) machine: String,
    pub(crate) service: String,
    pub(crate) date: SystemTime,
    pub(crate) octets: u64,
    pub(crate) complet: bool,
}

impl Instantane {
    /// Écrit l'instantané dans le dépôt, et lui donne son nom.
    pub(crate) fn poser(
        mut self,
        depot: &mut Depot,
        interne: Interne,
    ) -> Result<Self, CoffreError> {
        let mut tags = vec![format!("{ETIQUETTE}{}", self.service)];
        if !self.complet {
            tags.push(INCOMPLET.to_owned());
        }
        let fichier = Fichier {
            time: date_ecrite(self.date)?,
            parent: interne.parent,
            tree: interne.arbre,
            paths: self.chemins.clone(),
            hostname: self.machine.clone(),
            excludes: interne.exclus,
            tags,
            summary: Resume {
                data_added_packed: self.nouveaux,
                total_files_processed: interne.fichiers,
                total_bytes_processed: self.octets,
            },
            ruche: Some(Suite {
                sautes: self.sautes,
                changes: self.changes,
                changes_pendant: self.changes_pendant.clone(),
                non_copies_total: self.non_copies_total,
                non_copies: self.non_copies.clone(),
                remplaces: self.remplaces,
                alertes: self.alertes.clone(),
                memoire: interne.memoire,
                occupe: self.occupe,
            }),
        };
        let json = serde_json::to_vec(&fichier)
            .map_err(|_| CoffreError::Interne("instantané impossible à écrire"))?;
        self.id = depot.poser_instantane(&json)?;
        Ok(self)
    }

    /// Lit un instantané, et ce qu'il faut pour s'y comparer.
    fn lire(id: Empreinte, json: &[u8]) -> Option<(Self, Precedent)> {
        let f: Fichier = serde_json::from_slice(json).ok()?;
        let service = f.tags.iter().find_map(|t| t.strip_prefix(ETIQUETTE));
        let date = date_lue(&f.time)?;
        let services = f.tags.iter().filter(|t| t.starts_with(ETIQUETTE)).count();
        let a_nous = f.ruche.is_some() && services == 1 && service != Some("");
        let ruche = f.ruche.unwrap_or_default();
        let instantane = Instantane {
            id,
            machine: f.hostname,
            service: service.unwrap_or_default().to_owned(),
            date,
            chemins: f.paths,
            octets: f.summary.total_bytes_processed,
            occupe: ruche.occupe,
            nouveaux: f.summary.data_added_packed,
            sautes: ruche.sautes,
            changes: ruche.changes,
            changes_pendant: ruche.changes_pendant,
            complet: !f.tags.iter().any(|t| t == INCOMPLET),
            non_copies_total: ruche.non_copies_total,
            non_copies: ruche.non_copies,
            remplaces: ruche.remplaces,
            alertes: ruche.alertes,
        };
        let precedent = Precedent {
            id,
            arbre: f.tree,
            date,
            memoire: ruche.memoire,
            a_nous,
        };
        Some((instantane, precedent))
    }
}

impl Depot {
    /// La copie `id`, et l'arbre de sa racine.
    pub(crate) fn instantane(&self, id: &str) -> Result<(Instantane, Empreinte), CoffreError> {
        let absente = || CoffreError::CopieAbsente(id.to_owned());
        let nom = Empreinte::lire(id).ok_or_else(absente)?;
        let json = self.instantane_json(&nom)?.ok_or_else(absente)?;
        let (instantane, precedent) = Instantane::lire(nom, &json)
            .ok_or_else(|| CoffreError::Altere(format!("snapshots/{nom}")))?;
        Ok((instantane, precedent.arbre))
    }

    /// Toutes les copies du dépôt. Un instantané abîmé est ignoré, et nommé à
    /// part.
    pub fn instantanes(&self) -> Result<Copies, CoffreError> {
        let mut instantanes = Vec::new();
        let (mut abimes, _) = self.chaque_instantane(|i, _| instantanes.push(i))?;
        instantanes.sort_by_key(|i| (i.date, i.id));
        abimes.sort_unstable();
        let dates = abimes
            .iter()
            .map(|id| self.support.date(&format!("{INSTANTANES}/{id}")));
        let abimes_le = dates.filter_map(Result::ok).max();
        Ok(Copies {
            instantanes,
            abimes,
            abimes_le,
        })
    }

    /// Tous les instantanés, en bref. Un seul illisible est une erreur : on ne
    /// saurait pas ce dont il a besoin. De même s'il est listé puis introuvable, quand
    /// `seuls` dit que personne d'autre ne peut l'avoir effacé.
    pub(crate) fn vues(&self, seuls: bool) -> Result<Vec<Vue>, CoffreError> {
        let (vues, abimes, absents) = self.vues_lisibles()?;
        let absents = absents.iter().filter(|_| seuls);
        match abimes.iter().chain(absents).next() {
            Some(id) => Err(CoffreError::Altere(format!("{INSTANTANES}/{id}"))),
            None => Ok(vues),
        }
    }

    /// Ceux qui se lisent, puis les noms des illisibles, et de ceux qui ne sont plus là.
    #[allow(clippy::type_complexity)]
    pub(crate) fn vues_lisibles(
        &self,
    ) -> Result<(Vec<Vue>, Vec<Empreinte>, Vec<Empreinte>), CoffreError> {
        let mut vues = Vec::new();
        let (abimes, absents) = self.chaque_instantane(|i, p| {
            vues.push(Vue {
                id: i.id,
                arbre: p.arbre,
                a_nous: p.a_nous,
                machine: i.machine,
                service: i.service,
                date: i.date,
                octets: i.octets,
                complet: i.complet,
            });
        })?;
        Ok((vues, abimes, absents))
    }

    /// Dernière copie du même service sur la même machine, et les instantanés
    /// abîmés.
    pub(crate) fn precedent(
        &self,
        machine: &str,
        service: &str,
    ) -> Result<(Option<Precedent>, Vec<Empreinte>), CoffreError> {
        let mut dernier: Option<Precedent> = None;
        let (abimes, _) = self.chaque_instantane(|i, p| {
            if i.machine == machine
                && i.service == service
                && dernier.as_ref().is_none_or(|d| d.date <= p.date)
            {
                dernier = Some(p);
            }
        })?;
        Ok((dernier, abimes))
    }

    /// Passe chaque instantané à `faire`, et rend les noms des illisibles, puis de ceux
    /// qui étaient listés et ne sont plus là.
    fn chaque_instantane(
        &self,
        mut faire: impl FnMut(Instantane, Precedent),
    ) -> Result<(Vec<Empreinte>, Vec<Empreinte>), CoffreError> {
        let (mut abimes, mut absents) = (Vec::new(), Vec::new());
        for id in self.noms_instantanes()? {
            let lu = match self.instantane_json(&id) {
                Ok(None) => {
                    absents.push(id);
                    continue;
                }
                Ok(Some(j)) => Instantane::lire(id, &j),
                Err(_) => None,
            };
            match lu {
                Some((instantane, precedent)) => faire(instantane, precedent),
                None => abimes.push(id),
            }
        }
        Ok((abimes, absents))
    }
}
