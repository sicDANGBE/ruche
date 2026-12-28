//! Ensembles : à quel dossier appartient chaque objet.
//!
//! Un blob par objet, qui contient le nom de l'ensemble : un objet n'en a
//! jamais deux. [`Store`] l'efface avec l'objet.

use ruche_config::{Kind, ObjectKey};
use ruche_core::Name;

use crate::store::Store;

const PREFIXE: &str = "ensemble/";

pub(crate) fn blob(k: &ObjectKey) -> String {
    format!("{PREFIXE}{k}")
}

/// Ce qui met cet objet dans l'ensemble `nom`.
pub fn donner(k: &ObjectKey, nom: &Name) -> (String, Vec<u8>) {
    (blob(k), nom.as_str().into())
}

/// Ce qui sort cet objet de son ensemble.
pub fn liberer(k: &ObjectKey) -> (String, Vec<u8>) {
    (blob(k), vec![])
}

/// Ensemble de cet objet.
pub fn de(s: &Store, k: &ObjectKey) -> Option<Name> {
    std::str::from_utf8(s.blob(&blob(k))?).ok()?.parse().ok()
}

/// Objets d'un ensemble.
pub fn membres(s: &Store, nom: &Name) -> Vec<ObjectKey> {
    let cles = s.blob_keys(PREFIXE);
    let cles = cles.filter(|c| s.blob(c) == Some(nom.as_str().as_bytes()));
    cles.filter_map(|c| {
        let (kind, reste) = c[PREFIXE.len()..].split_once('/')?;
        let (namespace, name) = reste.rsplit_once('/')?;
        Some(ObjectKey {
            kind: Kind::parse(kind)?,
            namespace: namespace.parse().ok()?,
            name: name.parse().ok()?,
        })
    })
    .collect()
}
