//! Dernières versions de chaque service, pour y revenir.
//!
//! Un blob par service. Une version plus ancienne de Ruche le garde sans le
//! lire : [`Store`] ne doit donc jamais y toucher de lui-même, sinon deux
//! machines de versions différentes n'auraient plus le même état.

use std::time::SystemTime;

use ruche_config::{Kind, Object, ObjectKey, ServiceSpec};
use serde::{Deserialize, Serialize};

use crate::store::Store;

/// Versions gardées par service, celle en place comprise.
pub const GARDEES: usize = 5;

/// Une version d'un service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// Numéro, croissant pour ce service.
    pub numero: u64,
    /// Date de la déclaration ; inconnue si elle n'a pas été notée.
    pub quand: Option<SystemTime>,
    /// Qui l'a déclarée.
    pub par: Option<String>,
    /// La déclaration.
    pub service: ServiceSpec,
}

fn blob(k: &ObjectKey) -> String {
    format!("historique/{}/{}", k.namespace, k.name)
}

/// Versions de ce service, la plus récente d'abord.
pub fn lire(s: &Store, k: &ObjectKey) -> Vec<Version> {
    let b = s.blob(&blob(k)).unwrap_or_default();
    serde_json::from_slice(b).unwrap_or_default()
}

/// Historique à écrire si `neuf` remplace la version de `s` ; rien si c'est la
/// même.
pub fn noter(
    s: &Store,
    neuf: &ServiceSpec,
    par: &str,
    quand: SystemTime,
) -> Option<(String, Vec<u8>)> {
    let k = ObjectKey {
        kind: Kind::Service,
        namespace: neuf.namespace.clone(),
        name: neuf.name.clone(),
    };
    let mut versions = lire(s, &k);
    let mut ajouter = |service: &ServiceSpec, par: Option<String>, quand| {
        if versions.first().is_some_and(|v| v.service == *service) {
            return false;
        }
        let numero = versions.first().map_or(1, |v| v.numero + 1);
        let service = service.clone();
        versions.insert(
            0,
            Version {
                numero,
                quand,
                par,
                service,
            },
        );
        true
    };
    let en_place = match s.get(&k).map(|v| &v.value) {
        Some(Object::Service(vieux)) => ajouter(vieux, None, None),
        _ => false,
    };
    let change = ajouter(neuf, Some(par.to_owned()), Some(quand));
    if !change && !en_place {
        return None;
    }
    versions.truncate(GARDEES);
    Some((blob(&k), serde_json::to_vec(&versions).ok()?))
}

/// Écriture qui oublie les versions d'un service supprimé.
pub fn oublier(k: &ObjectKey) -> (String, Vec<u8>) {
    (blob(k), vec![])
}
