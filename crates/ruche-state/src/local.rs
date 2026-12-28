//! État propre à cette machine, jamais copié ailleurs : adresses et plages
//! d'uid de ses projets, jetons d'isolement de ses volumes. Il s'écrit sans
//! majorité : ses services tournent même quand elle est isolée.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

use crate::noeud::StateError;
use crate::store::{Store, VolumeKey};

const FICHIER: &str = "local.redb";
const VALEURS: TableDefinition<&str, &[u8]> = TableDefinition::new("valeurs");
const EPOQUES: TableDefinition<&str, u64> = TableDefinition::new("epoques");
/// Présente dès que l'état d'avant a été repris.
const REPRIS: &str = "repris";
/// Où l'état répliqué rangeait ces valeurs avant, et leur clé ici.
const AVANT: [(&str, &str); 2] = [("node/1/alloc", "alloc"), ("cluster/adresses", "adresses")];

fn io_err(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

fn cle(v: &VolumeKey) -> String {
    format!("{}/{}/{}", v.namespace, v.service, v.volume)
}

/// État local. Chaque écriture est sur le disque quand elle rend la main.
#[derive(Debug)]
pub struct Local {
    base: Database,
    /// Disque et numéro de son fichier.
    fichier: (u64, u64),
}

impl Local {
    /// Ouvre l'état local de `dossier`. La toute première fois, reprend de
    /// `depuis` ce que les versions d'avant rangeaient dans l'état répliqué.
    pub fn ouvrir(dossier: &Path, depuis: &Store) -> Result<Self, StateError> {
        let path = dossier.join(FICHIER);
        Self::reprendre(&path, depuis).map_err(|e| StateError::Storage {
            path,
            source: e.into(),
        })
    }

    fn reprendre(path: &Path, depuis: &Store) -> io::Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let db = Database::create(path).map_err(io_err)?;
        let tx = db.begin_write().map_err(io_err)?;
        {
            let mut v = tx.open_table(VALEURS).map_err(io_err)?;
            let mut e = tx.open_table(EPOQUES).map_err(io_err)?;
            if v.get(REPRIS).map_err(io_err)?.is_none() {
                for (avant, ici) in AVANT {
                    if let Some(b) = depuis.blob(avant) {
                        v.insert(ici, b).map_err(io_err)?;
                    }
                }
                for (vol, n) in depuis.fences() {
                    e.insert(cle(vol).as_str(), n).map_err(io_err)?;
                }
                v.insert(REPRIS, &[][..]).map_err(io_err)?;
            }
        }
        tx.commit().map_err(io_err)?;
        let m = std::fs::metadata(path)?;
        Ok(Local {
            base: db,
            fichier: (m.dev(), m.ino()),
        })
    }

    /// Disque et numéro du fichier ouvert. Un seul processus peut l'ouvrir : tant que la
    /// machine ne redémarre pas, qui l'a ouvert avant celui-ci n'est plus là. Recopié
    /// ailleurs, il en a d'autres.
    pub fn fichier(&self) -> (u64, u64) {
        self.fichier
    }

    /// Valeur rangée sous `cle`.
    pub fn lire(&self, cle: &str) -> io::Result<Option<Vec<u8>>> {
        let tx = self.base.begin_read().map_err(io_err)?;
        let t = tx.open_table(VALEURS).map_err(io_err)?;
        let v = t.get(cle).map_err(io_err)?;
        Ok(v.map(|v| v.value().to_vec()))
    }

    /// Range `valeur` sous `cle`.
    pub fn ecrire(&self, cle: &str, valeur: &[u8]) -> io::Result<()> {
        let tx = self.base.begin_write().map_err(io_err)?;
        {
            let mut t = tx.open_table(VALEURS).map_err(io_err)?;
            t.insert(cle, valeur).map_err(io_err)?;
        }
        tx.commit().map_err(io_err)
    }

    /// Clés qui commencent par `prefixe`.
    pub fn cles(&self, prefixe: &str) -> io::Result<Vec<String>> {
        let tx = self.base.begin_read().map_err(io_err)?;
        let t = tx.open_table(VALEURS).map_err(io_err)?;
        let mut cles = vec![];
        for e in t.range(prefixe..).map_err(io_err)? {
            let (k, _) = e.map_err(io_err)?;
            if !k.value().starts_with(prefixe) {
                break;
            }
            cles.push(k.value().to_owned());
        }
        Ok(cles)
    }

    /// Jeton d'isolement en cours d'un volume ; 0 s'il n'a jamais servi.
    pub fn epoque(&self, v: &VolumeKey) -> io::Result<u64> {
        let tx = self.base.begin_read().map_err(io_err)?;
        let t = tx.open_table(EPOQUES).map_err(io_err)?;
        let n = t.get(cle(v).as_str()).map_err(io_err)?;
        Ok(n.map_or(0, |n| n.value()))
    }

    /// Jetons de tous les volumes, par `projet/service/volume`.
    pub fn epoques(&self) -> io::Result<BTreeMap<String, u64>> {
        let tx = self.base.begin_read().map_err(io_err)?;
        let t = tx.open_table(EPOQUES).map_err(io_err)?;
        let tous = t.iter().map_err(io_err)?;
        tous.map(|e| {
            let (k, n) = e.map_err(io_err)?;
            Ok((k.value().to_owned(), n.value()))
        })
        .collect()
    }

    /// Reprend les jetons d'une autre machine ([`Local::epoques`]) : le prochain
    /// de chaque volume dépassera les siens. Aucun ne recule.
    pub fn relever_epoques(&self, epoques: &BTreeMap<String, u64>) -> io::Result<()> {
        let tx = self.base.begin_write().map_err(io_err)?;
        {
            let mut t = tx.open_table(EPOQUES).map_err(io_err)?;
            for (k, n) in epoques {
                let ici = t.get(k.as_str()).map_err(io_err)?.map_or(0, |n| n.value());
                t.insert(k.as_str(), ici.max(*n)).map_err(io_err)?;
            }
        }
        tx.commit().map_err(io_err)
    }

    /// Jeton d'isolement neuf : les instances d'avant n'écrivent plus.
    pub fn epoque_suivante(&self, v: &VolumeKey) -> io::Result<u64> {
        let tx = self.base.begin_write().map_err(io_err)?;
        let n = {
            let mut t = tx.open_table(EPOQUES).map_err(io_err)?;
            let n = t.get(cle(v).as_str()).map_err(io_err)?;
            let n = n.map_or(0, |n| n.value()) + 1;
            t.insert(cle(v).as_str(), n).map_err(io_err)?;
            n
        };
        tx.commit().map_err(io_err)?;
        Ok(n)
    }
}
