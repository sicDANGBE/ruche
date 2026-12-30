//! Relire ce qu'un disque garde, sans la clé du dépôt.
//!
//! Le nom d'un paquet, d'un index, d'une copie ou d'une clé est l'empreinte de son
//! contenu : les comparer suffit. Chaque nuit relit un trentième des noms possibles, et
//! non des fichiers présents : un dépôt qui grandit ne retarde donc rien, et chaque
//! fichier revient tous les 30 jours.

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::depot::{CLES, INSTANTANES};
use crate::fichier::refuse;
use crate::{Dossier, Empreinte, Support, index};

/// Nuits pour relire tout un dépôt.
pub const NUITS: u8 = 30;
/// Ce qui se relit : tout ce qui porte l'empreinte de son contenu.
const RELUS: [&str; 4] = ["data", index::DOSSIER, INSTANTANES, CLES];
/// Fichiers abîmés retenus, au plus. Les autres se retrouvent une fois ceux-là réglés.
const RETENUS: usize = 1000;
/// Autant de fichiers de suite illisibles : c'est le disque qui ne répond plus.
const DE_SUITE: u32 = 3;
/// Avant de relire ce qui ne s'est pas lu : une panne passagère n'est pas un fichier abîmé.
pub(crate) const REPOS: Duration = Duration::from_millis(500);
/// Fichiers essayés pour savoir si le disque répond encore.
const TEMOINS: usize = 3;
/// Plus longue pause entre deux tranches : un disque très lent n'en demande pas plus.
const PAUSE: Duration = Duration::from_secs(1);
/// Où celui qui tient le dépôt d'une autre machine note ce qui ne se relit pas : un
/// fichier vide par nom. Elle le lit, et ne peut pas y écrire.
pub(crate) const NOTES: &str = "corbeille/.relus";

/// Où en est la relecture d'un dépôt. À garder d'une nuit à l'autre.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ronde {
    /// Jour où la part en cours est due, compté depuis 1970. Rien : jamais commencée.
    jour: Option<i64>,
    /// Cette part, de 0 à 29.
    part: u8,
    /// Dernier nom relu dans cette part.
    apres: Option<Empreinte>,
}

impl Ronde {
    /// Vrai s'il reste quelque chose à relire ce jour-là.
    pub fn due(&self, jour: i64) -> bool {
        // Après demain : l'horloge a reculé.
        self.jour.is_none_or(|j| j <= jour || j > jour + 1)
    }

    /// Rattrape au plus un tour entier : le relire deux fois ne dirait rien de plus.
    fn caler(&mut self, jour: i64) {
        let retard = i64::from(NUITS) - 1;
        let du = self.jour.filter(|j| *j <= jour + 1).unwrap_or(jour);
        self.jour = Some(du.max(jour - retard));
    }

    fn finir_part(&mut self) {
        self.part = (self.part + 1) % NUITS;
        self.apres = None;
        self.jour = self.jour.map(|j| j + 1);
    }
}

/// Part d'un nom, de 0 à 29.
fn part(id: &Empreinte) -> u8 {
    let [a, b, ..] = *id.octets();
    let n = u32::from(u16::from_be_bytes([a, b]));
    // Toujours sous 30.
    ((n * u32::from(NUITS)) >> 16) as u8
}

/// Ce qu'une relecture a donné jusqu'ici.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relu {
    /// Où elle en est.
    pub ronde: Ronde,
    /// Fichiers relus.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
    /// Fichiers dont le contenu n'est pas celui de leur nom, ceux d'avant compris s'ils le
    /// sont encore.
    pub abimes: BTreeSet<String>,
    /// Vrai si tout ce qui était dû est relu.
    pub fini: bool,
}

/// Laisse le disque aux autres : jamais plus que ce débit, ni que la moitié de son temps.
struct Frein {
    debit: u64,
    depuis: Instant,
}

impl Frein {
    fn passer(&mut self, octets: usize) {
        let pris = self.depuis.elapsed();
        let voulu = Duration::from_secs_f64(octets as f64 / self.debit.max(1) as f64);
        std::thread::sleep(voulu.saturating_sub(pris).max(pris).min(PAUSE.max(voulu)));
        self.depuis = Instant::now();
    }
}

/// Comment un fichier s'est relu.
enum Etat {
    Bon,
    Abime,
    /// Il n'est plus là : un ménage l'a retiré.
    Parti,
    /// Il fallait s'arrêter.
    Arrete,
}

/// Relit ce qui est dû le jour `jour`, compté depuis 1970, à `debit` octets par seconde au
/// plus. `relu` vient avec l'avancée de la dernière fois et les abîmés connus, relus à la
/// fin : souvent dérangée, la relecture avance quand même. Il est juste même après une
/// erreur. `suivi` : appelé souvent, il arrête.
///
/// Un fichier qui ne se lit pas n'arrête pas les autres, sauf si le disque ne rend plus
/// rien.
pub fn relire(
    support: &dyn Support,
    relu: &mut Relu,
    jour: i64,
    debit: u64,
    suivi: &mut dyn FnMut(&Relu) -> ControlFlow<()>,
) -> io::Result<()> {
    support.sans_cache();
    let depuis = Instant::now();
    let mut frein = Frein { debit, depuis };
    relu.ronde.caler(jour);
    relu.fini = false;
    let connus = relu.abimes.clone();
    let mut noms: Vec<(Empreinte, String)> = Vec::new();
    for dossier in RELUS {
        for (nom, _) in support.lister(dossier)? {
            let id = nom.rsplit('/').next().and_then(Empreinte::lire);
            noms.extend(id.map(|id| (id, format!("{dossier}/{nom}"))));
        }
    }
    noms.sort_unstable();
    let mut de_suite = 0;
    while relu.ronde.jour.is_some_and(|j| j <= jour) {
        let ici = relu.ronde.part;
        let debut = noms.partition_point(|(id, _)| {
            part(id) < ici
                || relu
                    .ronde
                    .apres
                    .is_some_and(|a| part(id) == ici && *id <= a)
        });
        for (id, nom) in noms[debut..].iter().take_while(|(id, _)| part(id) == ici) {
            let mut lu = un(support, nom, relu, &mut frein, suivi);
            if !matches!(lu, Ok(Etat::Bon | Etat::Parti | Etat::Arrete)) {
                std::thread::sleep(REPOS);
                lu = un(support, nom, relu, &mut frein, suivi);
            }
            let abime = match lu {
                Ok(Etat::Arrete) => return Ok(()),
                Ok(e) => {
                    de_suite = 0;
                    matches!(e, Etat::Abime)
                }
                Err(e) => {
                    de_suite += 1;
                    if de_suite >= DE_SUITE {
                        // Loin de là : des fichiers voisins peuvent s'abîmer ensemble.
                        let pas = noms.len().div_ceil(TEMOINS);
                        let temoins = noms.iter().map(|n| &n.1);
                        let temoins = temoins.filter(|n| !relu.abimes.contains(*n) && *n != nom);
                        if !repond(support, temoins.step_by(pas)) {
                            return Err(e);
                        }
                        de_suite = 0;
                    }
                    true
                }
            };
            relu.fichiers += 1;
            if abime && relu.abimes.len() < RETENUS {
                relu.abimes.insert(nom.clone());
            }
            relu.ronde.apres = Some(*id);
        }
        relu.ronde.finir_part();
        if suivi(relu).is_break() {
            return Ok(());
        }
    }
    let mut de_suite = 0;
    for nom in connus {
        match un(support, &nom, relu, &mut frein, suivi) {
            Ok(Etat::Arrete) => return Ok(()),
            Ok(Etat::Bon | Etat::Parti) => {
                relu.abimes.remove(&nom);
                de_suite = 0;
            }
            Ok(Etat::Abime) => de_suite = 0,
            Err(_) => de_suite += 1,
        }
        // Le disque ne répond plus : ils restent connus.
        if de_suite >= DE_SUITE {
            break;
        }
    }
    relu.fini = true;
    Ok(())
}

/// Vrai si le disque rend encore au moins un de ces fichiers. Aucun à essayer : dans le
/// doute, il ne répond plus.
pub(crate) fn repond(
    support: &dyn Support,
    temoins: impl Iterator<Item = impl AsRef<str>>,
) -> bool {
    temoins.take(TEMOINS).any(|nom| {
        match support.derouler(nom.as_ref(), &mut |_| ControlFlow::Break(())) {
            Ok(()) => true,
            // Absent, ou coupé : c'est une réponse.
            Err(e) => e.kind() == ErrorKind::NotFound || abime(&e),
        }
    })
}

/// Vrai si ce dépôt répond encore : sa configuration, ou une clé, se lit. Un disque débranché
/// ou un stockage éteint refuse tout, et aucun refus ne dit alors rien d'une copie.
pub fn repond_encore(support: &dyn Support) -> bool {
    let lit = |nom: &str| {
        let lu = support.derouler(nom, &mut |_| ControlFlow::Break(()));
        // Coupé, c'est une réponse ; absent, non : le disque a peut-être été démonté.
        lu.map_or_else(|e| abime(&e), |()| true)
    };
    let cles = || support.lister(CLES).unwrap_or_default().into_iter();
    lit("config")
        || cles()
            .take(TEMOINS)
            .any(|(n, _)| lit(&format!("{CLES}/{n}")))
}

fn un(
    support: &dyn Support,
    nom: &str,
    relu: &mut Relu,
    frein: &mut Frein,
    suivi: &mut dyn FnMut(&Relu) -> ControlFlow<()>,
) -> io::Result<Etat> {
    let (mut arrete, mut octets) = (false, 0);
    let lue = empreinte(support, nom, &mut |tranche| {
        octets += tranche.len() as u64;
        frein.passer(tranche.len());
        let suite = suivi(relu);
        arrete = suite.is_break();
        suite
    });
    relu.octets += octets;
    let bon = match lue {
        _ if arrete => return Ok(Etat::Arrete),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Etat::Parti),
        Err(e) if abime(&e) => false,
        lue => nom.ends_with(&lue?.to_string()),
    };
    Ok(if bon { Etat::Bon } else { Etat::Abime })
}

/// Coupé pendant sa lecture, ou plus un vrai fichier.
fn abime(e: &io::Error) -> bool {
    use ErrorKind::{FileTooLarge, InvalidData, UnexpectedEof};
    matches!(e.kind(), FileTooLarge | InvalidData | UnexpectedEof)
}

/// Empreinte de tout un fichier, relu là où il est vraiment.
pub(crate) fn empreinte(
    support: &dyn Support,
    nom: &str,
    suivi: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
) -> io::Result<Empreinte> {
    let mut somme = Context::new(&SHA256);
    support.derouler(nom, &mut |tranche| {
        somme.update(tranche);
        suivi(tranche)
    })?;
    let mut octets = [0; 32];
    octets.copy_from_slice(somme.finish().as_ref());
    Ok(Empreinte(octets))
}

/// Relit des paquets tirés au sort par `graine`, `max` octets au plus, et rend les abîmés.
/// Là où tout relire coûterait trop cher.
pub fn sonder(
    support: &dyn Support,
    graine: u64,
    max: u64,
    suivi: &mut dyn FnMut() -> ControlFlow<()>,
) -> io::Result<BTreeSet<Empreinte>> {
    let mut tires = Vec::new();
    for (nom, taille) in support.lister("data")? {
        if let Some(id) = nom.rsplit('/').next().and_then(Empreinte::lire) {
            let tirage = Empreinte::de(&[&graine.to_be_bytes()[..], id.octets()].concat());
            tires.push((tirage, id, taille));
        }
    }
    tires.sort_unstable();
    let (mut reste, mut abimes) = (max, BTreeSet::new());
    for (_, id, taille) in tires {
        if suivi().is_break() {
            break;
        }
        if taille > reste {
            continue;
        }
        reste -= taille;
        let nom = crate::paquet::chemin(&id);
        match empreinte(support, &nom, &mut |_| ControlFlow::Continue(())) {
            Ok(lue) if lue == id => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if !abime(&e) && !refuse(&e) => return Err(e),
            _ => drop(abimes.insert(id)),
        }
    }
    Ok(abimes)
}

/// Laisse à la machine dont on tient le dépôt les noms de ce qui ne se relit pas, à la
/// place des précédents. Rien d'autre du dépôt ne change.
pub fn noter_relus(dossier: &Dossier, abimes: &BTreeSet<String>) -> io::Result<()> {
    let avant: BTreeSet<String> = dossier.lister(NOTES)?.into_iter().map(|(n, _)| n).collect();
    for nom in avant.difference(abimes) {
        dossier.effacer(&format!("{NOTES}/{nom}"))?;
    }
    for nom in abimes.difference(&avant) {
        dossier.ecrire(&format!("{NOTES}/{nom}"), b"")?;
    }
    Ok(())
}

/// Ce que celui qui tient ce dépôt a noté, si quelqu'un le tient. Il a pu mentir, ou ne
/// pas connaître ces notes.
pub fn lire_relus(support: &dyn Support) -> io::Result<BTreeSet<String>> {
    match support.lister(NOTES) {
        Ok(l) => Ok(l.into_iter().map(|(n, _)| n).take(RETENUS).collect()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Ok(BTreeSet::new()),
        Err(e) => Err(e),
    }
}
