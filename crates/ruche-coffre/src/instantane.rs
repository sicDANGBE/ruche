//! Instantanés : ce que contient le dépôt, copie par copie.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::depot::INSTANTANES;
use crate::verrou::{date_ecrite, date_lue};
use crate::{CoffreError, Depot, Empreinte};

/// Étiquette restic qui porte le nom du service : `restic snapshots --tag
/// service=…` retrouve ses copies.
const ETIQUETTE: &str = "service=";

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
    /// Dossiers et flux, avec `/` devant, dans l'ordre demandé.
    pub chemins: Vec<String>,
    /// Taille des fichiers et des flux.
    pub octets: u64,
    /// Octets ajoutés au dépôt, compressés et chiffrés.
    pub nouveaux: u64,
    /// Tubes et prises laissés de côté : ils n'ont de sens que tant que le
    /// service tourne.
    pub sautes: u64,
    /// Nombre de fichiers modifiés ou effacés pendant qu'on les copiait.
    pub changes: u64,
    /// Leurs noms, `volume/chemin`. Les premiers seulement s'il y en a trop.
    pub changes_pendant: Vec<String>,
}

/// Fichier de `snapshots/`. `summary` suit restic 0.17 ; `ruche` est à nous, et
/// restic l'ignore.
#[derive(Serialize, Deserialize)]
struct Fichier {
    time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<Empreinte>,
    tree: Empreinte,
    #[serde(default)]
    paths: Option<Vec<String>>,
    #[serde(default)]
    hostname: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excludes: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    summary: Resume,
    #[serde(default)]
    ruche: Suite,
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
}

/// Ce que l'instantané garde sans que `Instantane` le montre.
pub(crate) struct Interne {
    pub(crate) parent: Option<Empreinte>,
    pub(crate) arbre: Empreinte,
    pub(crate) exclus: Vec<String>,
    pub(crate) fichiers: u64,
}

impl Instantane {
    /// Écrit l'instantané dans le dépôt, et lui donne son nom.
    pub(crate) fn poser(
        mut self,
        depot: &mut Depot,
        interne: Interne,
    ) -> Result<Self, CoffreError> {
        let fichier = Fichier {
            time: date_ecrite(self.date)?,
            parent: interne.parent,
            tree: interne.arbre,
            paths: Some(self.chemins.clone()),
            hostname: self.machine.clone(),
            excludes: interne.exclus,
            tags: vec![format!("{ETIQUETTE}{}", self.service)],
            summary: Resume {
                data_added_packed: self.nouveaux,
                total_files_processed: interne.fichiers,
                total_bytes_processed: self.octets,
            },
            ruche: Suite {
                sautes: self.sautes,
                changes: self.changes,
                changes_pendant: self.changes_pendant.clone(),
            },
        };
        let json = serde_json::to_vec(&fichier)
            .map_err(|_| CoffreError::Interne("instantané impossible à écrire"))?;
        self.id = depot.poser_instantane(&json)?;
        Ok(self)
    }

    /// Lit un instantané, et l'arbre qu'il désigne.
    fn lire(id: Empreinte, json: &[u8]) -> Option<(Self, Empreinte)> {
        let f: Fichier = serde_json::from_slice(json).ok()?;
        let service = f.tags.iter().find_map(|t| t.strip_prefix(ETIQUETTE));
        let instantane = Instantane {
            id,
            machine: f.hostname,
            service: service.unwrap_or_default().to_owned(),
            date: date_lue(&f.time)?,
            chemins: f.paths.unwrap_or_default(),
            octets: f.summary.total_bytes_processed,
            nouveaux: f.summary.data_added_packed,
            sautes: f.ruche.sautes,
            changes: f.ruche.changes,
            changes_pendant: f.ruche.changes_pendant,
        };
        Some((instantane, f.tree))
    }
}

impl Depot {
    /// Toutes les copies du dépôt, de la plus ancienne à la plus récente. Un
    /// instantané abîmé est une erreur qui le nomme : l'omettre cacherait la
    /// perte.
    pub fn instantanes(&self) -> Result<Vec<Instantane>, CoffreError> {
        let mut liste = Vec::new();
        self.chaque_instantane(|i, _| liste.push(i))?;
        liste.sort_by_key(|i| (i.date, i.id));
        Ok(liste)
    }

    /// Dernière copie du même service sur la même machine, et son arbre.
    pub(crate) fn precedent(
        &self,
        machine: &str,
        service: &str,
    ) -> Result<Option<(Instantane, Empreinte)>, CoffreError> {
        let mut dernier: Option<(Instantane, Empreinte)> = None;
        self.chaque_instantane(|i, arbre| {
            if i.machine == machine
                && i.service == service
                && dernier.as_ref().is_none_or(|(d, _)| d.date <= i.date)
            {
                dernier = Some((i, arbre));
            }
        })?;
        Ok(dernier)
    }

    fn chaque_instantane(
        &self,
        mut faire: impl FnMut(Instantane, Empreinte),
    ) -> Result<(), CoffreError> {
        for lu in self.instantanes_json()? {
            let (id, json) = lu?;
            let (instantane, arbre) = Instantane::lire(id, &json)
                .ok_or_else(|| CoffreError::Altere(format!("{INSTANTANES}/{id}")))?;
            faire(instantane, arbre);
        }
        Ok(())
    }
}
