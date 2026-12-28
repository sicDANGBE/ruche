//! Ce qu'une machine reçoit d'une autre pour faire tourner ses services sans
//! la clé maître : valeurs de secrets, clés de volumes, certificats. En
//! mémoire seulement.

use std::collections::{BTreeMap, BTreeSet};

use ruche_config::{Kind, Object, ObjectKey, SecretSource};
use ruche_core::{Name, NamespacePath};
use ruche_state::{Placement, Registre, Store};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Préfixe des blobs du proxy dans l'état, tous scellés.
pub(crate) const PROXY: &str = "proxy/";
/// Compte auprès de l'autorité de certification.
const COMPTE: &str = ruche_proxy::acme::ACCOUNT_KEY;
/// Certificat d'un nom.
const CERTIFICAT: &str = "acme/cert/";

/// Une valeur en clair, et l'empreinte de sa forme scellée : elle ne sert que
/// tant que l'état contient toujours celle-là.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub(crate) struct Valeur {
    #[zeroize(skip)]
    pub empreinte: String,
    pub clair: Vec<u8>,
}

/// Réponse d'une machine déverrouillée.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Lot {
    /// Par clé d'objet (`secret/<ns>/<nom>`) ou de blob (`proxy/…`).
    pub valeurs: BTreeMap<String, Valeur>,
    /// Clé des volumes, par namespace.
    pub volumes: BTreeMap<String, Valeur>,
}

impl std::fmt::Debug for Lot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Lot({:?})", self.noms())
    }
}

impl Lot {
    /// Ce qu'il contient, sans les valeurs.
    pub fn noms(&self) -> Vec<String> {
        let volumes = self.volumes.keys().map(|ns| format!("volumes/{ns}"));
        self.valeurs.keys().cloned().chain(volumes).collect()
    }
}

/// Ce qu'une machine doit connaître pour ses services, avec l'empreinte de
/// chaque valeur scellée.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Besoins {
    pub valeurs: BTreeMap<String, String>,
    pub volumes: BTreeSet<NamespacePath>,
    /// Son numéro : ses volumes d'avant le cluster ont leurs propres clés.
    pub machine: Option<u64>,
}

impl Besoins {
    /// Secrets et certificats, sans les volumes : leurs clés ne servent à rien
    /// sans leur disque.
    pub fn noms(&self) -> Vec<String> {
        let nom = |k: &String| k.strip_prefix(PROXY).unwrap_or(k).to_owned();
        self.valeurs.keys().map(nom).collect()
    }

    /// Ce que `lot` ne donne pas, ou plus.
    pub fn manque(&self, lot: &Lot) -> Vec<String> {
        let valeurs = self
            .valeurs
            .iter()
            .filter(|(k, e)| lot.valeurs.get(*k).is_none_or(|v| v.empreinte != **e));
        let volumes = self
            .volumes
            .iter()
            .filter(|ns| !lot.volumes.contains_key(&ns.to_string()));
        valeurs
            .map(|(k, _)| k.clone())
            .chain(volumes.map(|ns| format!("volumes/{ns}")))
            .collect()
    }
}

pub(crate) fn empreinte(morceaux: &[&[u8]]) -> String {
    let mut h = blake3::Hasher::new();
    for m in morceaux {
        h.update(&(m.len() as u64).to_be_bytes());
        h.update(m);
    }
    h.finalize().to_hex().to_string()
}

pub(crate) fn cle_secret(ns: &NamespacePath, nom: &Name) -> ObjectKey {
    ObjectKey {
        kind: Kind::Secret,
        namespace: ns.clone(),
        name: nom.clone(),
    }
}

/// Forme scellée d'un secret dans l'état, et son empreinte.
pub(crate) fn scelle<'a>(etat: &'a Store, cle: &ObjectKey) -> Option<(&'a [u8], &'a [u8], String)> {
    match etat.get(cle).map(|v| &v.value) {
        Some(Object::Secret(s)) => match &s.source {
            SecretSource::Sealed { nonce, ciphertext } => {
                Some((nonce, ciphertext, empreinte(&[nonce, ciphertext])))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Où est rangé le compte de l'autorité de certification. Un témoin a le sien :
/// celui des machines de confiance permettrait de demander un certificat pour
/// n'importe quel nom qu'elles servent.
pub(crate) fn compte(p: &Placement) -> String {
    let Placement::Cluster { moi, registre } = p else {
        return COMPTE.into();
    };
    match registre.numero(*moi) {
        Some(m) if m.role == ruche_lien::Role::Temoin => format!("{COMPTE}/{}", m.nom),
        _ => COMPTE.into(),
    }
}

/// Vrai si la machine de `p` peut confier ce blob du proxy : un certificat
/// d'une de ses portes, ou son propre compte.
pub(crate) fn a_elle(etat: &Store, p: &Placement, label: &str) -> bool {
    match label.strip_prefix(CERTIFICAT) {
        Some(h) => crate::edge::hosts(etat, p).contains_key(h),
        None => label == compte(p),
    }
}

/// Où est rangée la clé des volumes qu'une machine avait dans `ns` avant
/// d'entrer dans le cluster.
pub(crate) fn cle_confiee(machine: u64, ns: &NamespacePath) -> String {
    format!("cluster/volume/{machine}/{ns}")
}

/// Ce que doit connaître la machine de `p`, et rien d'autre.
pub(crate) fn besoins(etat: &Store, p: &Placement) -> Besoins {
    let mut b = Besoins {
        machine: match p {
            Placement::Cluster { moi, .. } => Some(*moi),
            _ => None,
        },
        ..Besoins::default()
    };
    for s in p.services(etat).unwrap_or_default() {
        for nom in s.secrets() {
            let cle = cle_secret(&s.namespace, nom);
            if let Some((_, _, e)) = scelle(etat, &cle) {
                b.valeurs.insert(cle.to_string(), e);
            }
        }
        if s.is_stateful() {
            b.volumes.insert(s.namespace.clone());
        }
    }
    let hotes = crate::edge::hosts(etat, p);
    let certificats = hotes.keys().map(|h| format!("{CERTIFICAT}{h}"));
    for label in certificats.chain([compte(p)]) {
        let cle = format!("{PROXY}{label}");
        if let Some(v) = etat.blob(&cle)
            && !v.is_empty()
            && !hotes.is_empty()
        {
            b.valeurs.insert(cle, empreinte(&[v]));
        }
    }
    b
}

/// Ce que la machine `id` doit connaître.
pub(crate) fn besoins_de(etat: &Store, registre: &Registre, id: u64) -> Besoins {
    let p = Placement::Cluster {
        moi: id,
        registre: registre.clone(),
    };
    besoins(etat, &p)
}
