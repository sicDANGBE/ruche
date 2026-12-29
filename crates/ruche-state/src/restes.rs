//! Volumes laissés : les données d'un service restent quand il part.
//!
//! Un blob par volume et par machine, `reste/<machine>/<ns>/<service>/<volume>`.
//! Une version plus ancienne ne le lit pas. Il s'écrit avant le départ ou avec
//! lui, et ne compte pas tant qu'un service déclare encore ce volume : rien à
//! effacer quand le service revient.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use ruche_config::ServiceSpec;
use ruche_core::NamespacePath;
use serde::{Deserialize, Serialize};

use crate::registre::Registre;
use crate::store::{Store, VolumeKey};

const PREFIXE: &str = "reste/";
/// Effacement commencé, mêmes noms. Écrit avant de toucher au disque : prouve
/// que l'état est à jour, et retient ce qui déclarerait ce volume.
const EFFACE: &str = "efface/";
/// Numéro écrit par une machine seule.
const SEULE: u64 = 0;

/// Volume qu'aucun service ne déclare plus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reste {
    /// Sa taille déclarée, ou la place mesurée ; 0 : pas encore mesurée.
    pub taille: u64,
    /// Machine où il est ; `None` : la seule.
    pub machine: Option<u64>,
    /// Quand il a été laissé, ou trouvé.
    pub depuis: SystemTime,
}

/// Ce qui note un reste.
pub fn noter(v: &VolumeKey, r: &Reste) -> (String, Vec<u8>) {
    let machine = r.machine.unwrap_or(SEULE);
    let cle = format!("{PREFIXE}{machine}/{}", nom(v));
    (cle, serde_json::to_vec(r).unwrap_or_default())
}

/// `<namespace>/<service>/<volume>`
pub fn nom(v: &VolumeKey) -> String {
    format!("{}/{}/{}", v.namespace, v.service, v.volume)
}

/// Le volume de ce [nom].
pub fn nomme(nom: &str) -> Option<VolumeKey> {
    let (reste, volume) = nom.rsplit_once('/')?;
    let (namespace, service) = reste.rsplit_once('/')?;
    Some(VolumeKey {
        namespace: namespace.parse().ok()?,
        service: service.parse().ok()?,
        volume: volume.parse().ok()?,
    })
}

fn cle(blob: &str) -> Option<(u64, VolumeKey)> {
    let reste = blob.strip_prefix(PREFIXE);
    let (machine, reste) = reste
        .or_else(|| blob.strip_prefix(EFFACE))?
        .split_once('/')?;
    Some((machine.parse().ok()?, nomme(reste)?))
}

/// Machine d'un service. Hors d'un cluster, il n'y en a qu'une.
fn machine(r: Option<&Registre>, s: &ServiceSpec) -> Option<u64> {
    r.and_then(|r| r.place(s.node.as_ref()))
}

type Place = (Option<u64>, VolumeKey);

/// Volumes déclarés, là où ils sont, avec leur taille.
fn declares(s: &Store) -> BTreeMap<Place, u64> {
    let r = Registre::lire(s);
    let un = |p: &ServiceSpec| {
        let ici = machine(r.as_ref(), p);
        let un = |(nom, v): (&ruche_core::Name, &ruche_config::VolumeSpec)| {
            let cle = VolumeKey {
                namespace: p.namespace.clone(),
                service: p.name.clone(),
                volume: nom.clone(),
            };
            ((ici, cle), v.size.map_or(0, |m| m.0))
        };
        p.volumes.iter().map(un).collect::<Vec<_>>()
    };
    s.programmes(None).flat_map(un).collect()
}

/// Un service, même arrêté, déclare-t-il ce volume sur cette machine ?
pub fn declare(s: &Store, machine: Option<u64>, v: &VolumeKey) -> bool {
    let machine = machine.filter(|_| Registre::lire(s).is_some());
    declares(s).contains_key(&(machine, v.clone()))
}

/// Le volume que nomme ce blob.
pub fn du_blob(blob: &str) -> Option<VolumeKey> {
    cle(blob).map(|(_, v)| v)
}

/// Blobs non vides sous ce préfixe : nom, numéro de machine, volume.
fn notes<'a>(
    s: &'a Store,
    prefixe: &'a str,
) -> impl Iterator<Item = (&'a str, u64, VolumeKey)> + 'a {
    let pleins = s.blob_keys(prefixe);
    let pleins = pleins.filter(|b| s.blob(b).is_some_and(|v| !v.is_empty()));
    pleins.filter_map(|b| cle(b).map(|(n, v)| (b, n, v)))
}

/// Machine que désigne ce numéro ; `None` : elle n'est plus là.
fn place(registre: Option<&Registre>, numero: u64) -> Option<Option<u64>> {
    match registre {
        // Noté avant le cluster, par la machine qui l'a créé.
        Some(r) if numero == SEULE => Some(Some(r.fondateur)),
        Some(r) => r.numero(numero).map(|_| Some(numero)),
        None => Some(None),
    }
}

/// Ce qui marque l'effacement de ce volume comme commencé, ou `fini`.
pub fn marquer(machine: Option<u64>, v: &VolumeKey, fini: bool) -> (String, Vec<u8>) {
    let cle = format!("{EFFACE}{}/{}", machine.unwrap_or(SEULE), nom(v));
    (cle, if fini { vec![] } else { b"1".to_vec() })
}

/// L'effacement de ce volume est-il commencé, sans être confirmé ?
pub fn en_effacement(s: &Store, machine: Option<u64>, v: &VolumeKey) -> bool {
    let r = Registre::lire(s);
    notes(s, EFFACE).any(|(_, n, w)| w == *v && place(r.as_ref(), n) == Some(machine))
}

/// Volumes que le passage d'`avant` à `apres` déclare pendant leur effacement.
pub fn repris(avant: &Store, apres: &Store) -> Vec<VolumeKey> {
    let r = Registre::lire(apres);
    let marques = notes(apres, EFFACE);
    let marques: Vec<_> = marques
        .filter_map(|(_, n, v)| Some((place(r.as_ref(), n)?, v)))
        .collect();
    if marques.is_empty() {
        return vec![];
    }
    let (avant, apres) = (declares(avant), declares(apres));
    let neufs = marques.into_iter();
    let neufs = neufs.filter(|p| apres.contains_key(p) && !avant.contains_key(p));
    neufs.map(|(_, v)| v).collect()
}

/// Ce qui retire de l'état un volume effacé de cette machine.
pub fn oublier(s: &Store, machine: Option<u64>, v: &VolumeKey) -> Vec<(String, Vec<u8>)> {
    let r = Registre::lire(s);
    let siens = notes(s, PREFIXE).chain(notes(s, EFFACE));
    let siens = siens.filter(|(_, n, w)| w == v && place(r.as_ref(), *n) == Some(machine));
    siens.map(|(b, _, _)| (b.to_owned(), vec![])).collect()
}

/// Ce qui met l'état d'accord avec le disque de `machine`, où sont `presents` :
/// les restes qui n'y sont pas s'en vont, ceux d'une machine partie aussi.
pub fn ranger(
    s: &Store,
    machine: Option<u64>,
    presents: &BTreeSet<VolumeKey>,
) -> Vec<(String, Vec<u8>)> {
    let r = Registre::lire(s);
    let declares = declares(s);
    let mut out = vec![];
    for (b, n, v) in notes(s, PREFIXE).chain(notes(s, EFFACE)) {
        let ou = place(r.as_ref(), n);
        let ici = ou == Some(machine);
        let fantome =
            ici && !presents.contains(&v) && !declares.contains_key(&(machine, v.clone()));
        // Seule de nouveau : le numéro d'avant irait à une autre machine.
        let ancien = r.is_none() && n != SEULE;
        if ou.is_none() || fantome || ancien {
            out.push((b.to_owned(), vec![]));
        }
        if ancien && !fantome && b.starts_with(PREFIXE) {
            let valeur = s.blob(b).unwrap_or_default().to_vec();
            out.push((format!("{PREFIXE}{SEULE}/{}", nom(&v)), valeur));
        }
    }
    out
}

/// Ce qui note la place de volumes `mesures` sur `machine`. Un reste garde sa
/// date, et la plus grande taille : déclarée, ou occupée. `temoin` : ne croire
/// que ce qui manque, pour un volume que l'état connaît déjà.
pub fn mesurer(
    s: &Store,
    machine: Option<u64>,
    mesures: &BTreeMap<VolumeKey, u64>,
    temoin: bool,
) -> Vec<(String, Vec<u8>)> {
    let declares = declares(s);
    let connus: BTreeMap<Place, Reste> = restes(s, None)
        .into_iter()
        .map(|(v, r)| ((r.machine, v), r))
        .collect();
    let un = |(v, taille): (&VolumeKey, &u64)| {
        let place = (machine, v.clone());
        if declares.contains_key(&place) {
            return None;
        }
        let depuis = match connus.get(&place) {
            Some(r) if *taille <= r.taille || (temoin && r.taille > 0) => return None,
            Some(r) => r.depuis,
            None if temoin => return None,
            None => SystemTime::now(),
        };
        let r = Reste {
            taille: *taille,
            machine,
            depuis,
        };
        Some(noter(v, &r))
    };
    mesures.iter().filter_map(un).collect()
}

/// Ce que le passage d'`avant` à `apres` laisse sur le disque.
pub fn laisses(avant: &Store, apres: &Store) -> Vec<(VolumeKey, Reste)> {
    let cluster = Registre::lire(apres).is_some();
    let restent = declares(apres);
    let depuis = SystemTime::now();
    let partis = declares(avant).into_iter();
    partis
        .filter(|(p, _)| !restent.contains_key(p))
        // Resté sur une machine partie : personne ne l'a plus.
        .filter(|((machine, _), _)| machine.is_some() || !cluster)
        .map(|((machine, v), taille)| {
            let r = Reste {
                taille,
                machine,
                depuis,
            };
            (v, r)
        })
        .collect()
}

/// Volumes laissés dans `ns` et ce qu'il contient, sur les machines du cluster.
pub fn restes(s: &Store, ns: Option<&NamespacePath>) -> Vec<(VolumeKey, Reste)> {
    let registre = Registre::lire(s);
    let declares = declares(s);
    let mut out = BTreeMap::new();
    for blob in s.blob_keys(PREFIXE) {
        let Some((numero, v)) = cle(blob) else {
            continue;
        };
        // Effacé : vide.
        let lu = s.blob(blob).and_then(|b| serde_json::from_slice(b).ok());
        let Some(mut r): Option<Reste> = lu else {
            continue;
        };
        let Some(machine) = place(registre.as_ref(), numero) else {
            continue;
        };
        r.machine = machine;
        let dedans = ns.is_none_or(|n| v.namespace.is_within(n));
        let place = (r.machine, v);
        if dedans && !declares.contains_key(&place) {
            out.insert(place, r);
        }
    }
    out.into_iter().map(|((_, v), r)| (v, r)).collect()
}

/// Place promise à chaque volume de `machine`, déclaré ou laissé. `None` :
/// aucune équipe au disque limité n'y a de volume.
pub fn promis(s: &Store, machine: Option<u64>) -> Option<BTreeMap<VolumeKey, u64>> {
    let laisses = restes(s, None).into_iter();
    let laisses = laisses.map(|(v, r)| ((r.machine, v), r.taille));
    let ici = declares(s).into_iter().chain(laisses);
    let ici = ici.filter(|((m, _), _)| *m == machine);
    let ici: BTreeMap<_, _> = ici.map(|((_, v), n)| (v, n)).collect();
    let limite = |v: &VolumeKey| crate::quota::disque_limite(s, &v.namespace);
    ici.keys().any(limite).then_some(ici)
}

/// Parmi les volumes `vus` sur le disque de `machine`, ceux que l'état ignore,
/// ou dont il n'a pas la place : à mesurer, puis à [noter].
pub fn inconnus(s: &Store, machine: Option<u64>, vus: &[VolumeKey]) -> Vec<VolumeKey> {
    let machine = machine.filter(|_| Registre::lire(s).is_some());
    let declares = declares(s);
    let mesures = restes(s, None).into_iter();
    let mesures = mesures.filter(|(_, r)| r.machine == machine && r.taille > 0);
    let mesures: BTreeSet<_> = mesures.map(|(v, _)| v).collect();
    let mut vus = vus.to_vec();
    vus.retain(|v| !mesures.contains(v) && !declares.contains_key(&(machine, v.clone())));
    vus
}
