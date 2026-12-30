//! Échange des volumes d'une restauration : où ils sont, où en est l'échange, et
//! comment le finir ou le défaire après une coupure.
//!
//! ```text
//! volumes/<projet_service>/<volume>               en place
//! volumes/_neufs/<projet_service>/<e>/<volume>    en préparation, essai e
//! volumes/_neufs/<projet_service>/essai-<e>/…     de même, et ne servira jamais
//! volumes/_gardes/<projet_service>/<n>/<volume>   gardé 7 jours
//! volumes/<projet_service>/.suite/<n>/<volume>    fichiers à venir ([`super::reste`])
//! volumes/_corbeille/<n>                          à effacer
//! ```
//!
//! Un projet ne commence jamais par `_`. Un volume qui a servi n'est jamais dans
//! `_neufs`, qu'un démarrage efface sans rien lire d'autre.
//!
//! Un échange se note une seule fois, **avant** de toucher aux volumes : la garde, et
//! l'inode et la naissance de chaque volume avant et après. Ensuite :
//!
//! 1. le dossier des neufs devient la garde `n`, d'un seul renommage ;
//! 2. chaque volume en place s'échange avec celui de la garde, d'un coup aussi.
//!
//! `--annuler` fait seulement 2, avec une garde qui existe. Refaire 2 le défait.
//!
//! Où en est l'échange se lit donc sur le disque, pas dans la note : tous échangés, il
//! est fini, et les volumes restaurés restent ; un seul ne l'est pas, tout est défait.
//! Seule exception : le service n'est pas reparti, et la note dit de revenir. Si elle
//! n'a pas pu le dire, il garde un volume entier, et `--annuler` revient.
//! Rien d'écrit après les volumes ne peut manquer. Et ce qui quitte la place va
//! toujours dans une garde, qui ne s'efface qu'après 7 jours.
//!
//! Les notes sont dans l'état propre à la machine, comme les volumes : elles ne
//! dépendent pas des autres machines, et aucune copie de l'état ne les emporte.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use ruche_config::{Kind, ObjectKey};
use ruche_runtime::RuntimeError;
use ruche_runtime::volume::{self, Identite, memes};
use ruche_state::Local;
use serde::{Deserialize, Serialize};

use super::Echec;
use super::etat::secondes;
use super::reste::Reste;

/// Ce que dure la garde d'un volume remplacé.
pub const GARDE: Duration = Duration::from_secs(7 * 24 * 3600);
/// Préfixe des notes, dans l'état local.
const PREFIXE: &str = "coffre/reprise/";

/// Dossier des ateliers d'un service ([`super::reste`]). Un nom de volume ne commence pas
/// par un point.
pub(super) const ATELIERS: &str = ".suite";

/// Début du nom d'un dossier de volumes neufs d'un essai de restauration.
pub(crate) const A_L_ESSAI: &str = "essai-";

/// Un volume à échanger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mouvement {
    /// Son nom.
    pub volume: String,
    /// Inode de celui qui est en place avant ; `None` : il n'y en a pas.
    pub ancien: Option<u64>,
    /// Inode de celui qui le remplace ; `None` : aucun, l'ancien est seulement
    /// retiré.
    pub neuf: Option<u64>,
    /// Naissance de chacun ([`Identite`]). Absente des notes d'un Ruche plus ancien.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancien_ne: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neuf_ne: Option<u64>,
}

impl Mouvement {
    /// Celui d'avant.
    pub fn ancien(&self) -> Option<Identite> {
        let ne = self.ancien_ne;
        self.ancien.map(|inode| Identite { inode, ne })
    }

    /// Celui qui le remplace.
    pub fn neuf(&self) -> Option<Identite> {
        let ne = self.neuf_ne;
        self.neuf.map(|inode| Identite { inode, ne })
    }
}

/// Échange commencé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echange {
    /// Garde d'où viennent les neufs, et où vont les anciens.
    pub garde: u64,
    /// Volumes.
    pub mouvements: Vec<Mouvement>,
    /// Le service n'est pas reparti : à défaire, même allé au bout.
    pub retour: bool,
}

/// Un volume d'une garde.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Garde {
    /// Son nom.
    pub volume: String,
    /// Il existait : il doit être dans le dossier.
    pub existait: bool,
}

/// Volumes retirés de leur place, gardés quelques jours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gardee {
    /// Son dossier.
    pub numero: u64,
    /// Heure de l'échange, en secondes, pour la montrer.
    pub date: u64,
    /// Secondes comptées depuis, Ruche en marche ; `None` avant le premier passage : ce
    /// qu'il compte a commencé avant elle.
    pub age: Option<u64>,
    /// Volumes échangés, même ceux qui n'existaient pas avant.
    pub volumes: Vec<Garde>,
    /// Des volumes restaurés qui n'ont pas été retenus : `--annuler` n'y va pas.
    pub ecartee: bool,
}

/// Fichiers d'une copie qui ne sont pas revenus dans un volume remis en service avant la
/// fin. Elle suit ce volume partout, jusqu'à ce que quelqu'un y renonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Perte {
    /// Volume, son inode et sa naissance ([`Identite`]).
    pub volume: String,
    pub inode: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ne: Option<u64>,
    /// Numéro de la copie, et sa date.
    pub copie: String,
    pub date: u64,
    /// Leur nombre.
    pub total: u64,
    /// Les premiers.
    pub fichiers: Vec<ruche_coffre::NonCopie>,
}

impl Perte {
    /// Le volume qu'elle suit.
    pub fn id(&self) -> Identite {
        let (inode, ne) = (self.inode, self.ne);
        Identite { inode, ne }
    }
}

/// Ce qui est noté pour un service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reprise {
    /// Échange commencé.
    pub echange: Option<Echange>,
    /// Du plus ancien au plus récent.
    pub gardes: Vec<Gardee>,
    /// Ce qui doit encore arriver dans des volumes restaurés, en place ou gardés.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restes: Vec<Reste>,
    /// Ce qui n'y est pas arrivé.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pertes: Vec<Perte>,
}

/// Ce qu'est devenu un échange commencé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issue {
    /// Il était allé au bout : les volumes restaurés restent.
    Fini,
    /// Il est défait : les volumes d'avant sont en place.
    Defait,
    /// De même, mais le service en avait créé d'autres depuis : `--annuler` y revient.
    DefaitGarde,
}

/// Pannes d'essai : chaque écriture et chaque renommage d'un dossier de volumes est une
/// étape, faite ou non.
#[cfg(test)]
pub(super) mod pannes {
    use std::collections::BTreeMap;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Mode {
        /// L'étape n'est pas faite, et le dit.
        Ratee,
        /// Elle est faite, et se dit ratée.
        FaiteRatee,
        /// Elle rate, et toutes les suivantes aussi.
        Durable,
        /// Ruche meurt juste avant.
        CoupeeAvant,
        /// Ruche meurt juste après.
        CoupeeApres,
    }

    #[derive(Debug, Clone, Copy)]
    pub struct Plan {
        /// Étape visée, et combien sont passées.
        pub a: usize,
        pub vues: usize,
        pub mode: Mode,
        pub mort: bool,
    }

    static PLANS: Mutex<BTreeMap<PathBuf, Plan>> = Mutex::new(BTreeMap::new());

    pub fn poser(racine: &Path, a: usize, mode: Mode) {
        let (vues, mort) = (0, false);
        let plan = Plan {
            a,
            vues,
            mode,
            mort,
        };
        PLANS.lock().unwrap().insert(racine.to_owned(), plan);
    }

    pub fn lire(racine: &Path) -> Option<Plan> {
        PLANS.lock().unwrap().get(racine).copied()
    }

    pub fn oter(racine: &Path) -> Option<Plan> {
        PLANS.lock().unwrap().remove(racine)
    }

    pub fn passer<T>(racine: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let mode = {
            let mut plans = PLANS.lock().unwrap();
            let Some(p) = plans.get_mut(racine) else {
                drop(plans);
                return f();
            };
            p.vues += 1;
            let ici = p.vues - 1;
            let vise = ici == p.a || p.mode == Mode::Durable && ici > p.a;
            if p.mort {
                Some(Mode::CoupeeAvant)
            } else if vise {
                p.mort = matches!(p.mode, Mode::CoupeeAvant | Mode::CoupeeApres);
                Some(p.mode)
            } else {
                None
            }
        };
        let panne = Err(io::Error::other("panne d'essai"));
        match mode {
            None => f(),
            Some(Mode::FaiteRatee | Mode::CoupeeApres) => f().and(panne),
            Some(_) => panne,
        }
    }
}

/// Les notes de cette machine.
#[derive(Debug)]
pub struct Notes {
    local: Arc<Local>,
    /// Services dont l'échange est à défaire, même si l'écrire a échoué : le ménage ne
    /// doit pas prendre leurs volumes pour les bons.
    retours: Mutex<BTreeSet<String>>,
    /// Dossier des volumes dont les pannes d'essai valent aussi ici.
    #[cfg(test)]
    pub essai: Mutex<PathBuf>,
    /// La prochaine liste des services ne se lit pas.
    #[cfg(test)]
    pub illisible: Mutex<bool>,
    /// Écritures à rater, dans l'ordre : `Some(vrai)` écrit quand même.
    #[cfg(test)]
    pub pannes: Mutex<std::collections::VecDeque<Option<bool>>>,
}

impl Notes {
    /// Celles de cet état local.
    pub fn new(local: Arc<Local>) -> Self {
        Notes {
            local,
            retours: Mutex::default(),
            #[cfg(test)]
            essai: Mutex::default(),
            #[cfg(test)]
            illisible: Mutex::default(),
            #[cfg(test)]
            pannes: Mutex::default(),
        }
    }

    /// Ce qui est noté pour `projet/service`.
    pub fn lire(&self, service: &str) -> Result<Reprise, Echec> {
        let lu = self.local.lire(&format!("{PREFIXE}{service}"));
        let lu = lu.and_then(|b| match b.unwrap_or_default() {
            b if b.is_empty() => Ok(Reprise::default()),
            b => Ok(serde_json::from_slice(&b)?),
        });
        let lu = lu.map(|mut r: Reprise| {
            if let Some(e) = &mut r.echange {
                e.retour |= self.retours().contains(service);
            }
            r
        });
        lu.map_err(|e| {
            Echec::new(
                "R1728",
                format!("suivi des restaurations de `{service}` illisible : {e}"),
            )
        })
    }

    fn retours(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.retours.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// L'enregistre : sur le disque quand elle rend la main. Un retour à faire se retient
    /// même si elle échoue.
    pub fn ecrire(&self, service: &str, r: &Reprise) -> Result<(), Echec> {
        match r.echange.as_ref().is_some_and(|e| e.retour) {
            true => self.retours().insert(service.to_owned()),
            false => self.retours().remove(service),
        };
        let octets = match *r == Reprise::default() {
            true => vec![],
            false => serde_json::to_vec(r).expect("sérialisation sans échec"),
        };
        let rate = |e| Echec::new("R1728", format!("restauration non enregistrée : {e}"));
        #[cfg(test)]
        let panne = self.pannes.lock().unwrap().pop_front().flatten();
        #[cfg(test)]
        if panne == Some(false) {
            return Err(rate(io::Error::other("panne")));
        }
        let ecrire = || self.local.ecrire(&format!("{PREFIXE}{service}"), &octets);
        #[cfg(test)]
        let ecrire = || pannes::passer(&self.essai.lock().unwrap().clone(), ecrire);
        ecrire().map_err(rate)?;
        #[cfg(test)]
        if panne == Some(true) {
            return Err(rate(io::Error::other("panne")));
        }
        Ok(())
    }

    /// Services notés.
    pub fn services(&self) -> Result<Vec<String>, Echec> {
        let cles = self.local.cles(PREFIXE);
        #[cfg(test)]
        let cles = match std::mem::take(&mut *self.illisible.lock().unwrap()) {
            true => Err(io::Error::other("panne")),
            false => cles,
        };
        let cles = cles
            .map_err(|e| Echec::new("R1728", format!("suivi des restaurations illisible : {e}")))?;
        let noms = cles.iter().filter_map(|k| k.strip_prefix(PREFIXE));
        Ok(noms.map(str::to_owned).collect())
    }
}

/// Les dossiers d'un service.
#[derive(Debug, Clone)]
pub struct Lieux {
    racine: PathBuf,
    /// `projet_service`.
    service: PathBuf,
}

/// Volumes en préparation. Les abandonner les efface ; échangés, ils n'y sont plus.
#[derive(Debug)]
pub struct Neufs {
    racine: PathBuf,
    /// Leur dossier.
    pub dossier: PathBuf,
}

impl Drop for Neufs {
    fn drop(&mut self) {
        if let Err(e) = jeter(&self.racine, &self.dossier) {
            ruche_journal::warn!("{} non effacé : {e}", self.dossier.display());
        }
        // Refusé s'il reste un autre essai, et c'est voulu.
        let _ = self.dossier.parent().map(std::fs::remove_dir);
    }
}

fn introuvable(v: &str) -> Echec {
    Echec::new(
        "R1735",
        format!("le volume `{v}` d'avant n'est ni en place, ni gardé"),
    )
}

fn rate(e: RuntimeError) -> Echec {
    Echec::new("R1728", format!("échange des volumes : {e}"))
}

impl Lieux {
    /// Ceux de `projet/service`, sous le dossier des volumes.
    pub fn new(racine: &Path, service: &str) -> Self {
        let dossier = volume::volume_dir(Path::new(""), service, "");
        Lieux {
            racine: racine.to_owned(),
            service: dossier.components().collect(),
        }
    }

    /// Nom du dossier du service : `projet_service`.
    pub fn dossier(&self) -> &Path {
        &self.service
    }

    /// Un dossier pour des volumes neufs, à cette fois seulement. `essai` : ils ne serviront
    /// jamais, et les images peuvent compter sur leur place.
    pub fn neufs(&self, essai: bool) -> Neufs {
        static ESSAI: AtomicU64 = AtomicU64::new(0);
        let tous = self.racine.join("_neufs").join(&self.service);
        loop {
            let n = ESSAI.fetch_add(1, SeqCst);
            let dossier = tous.join(match essai {
                true => format!("{A_L_ESSAI}{n}"),
                false => n.to_string(),
            });
            if !dossier.exists() {
                let racine = self.racine.clone();
                return Neufs { racine, dossier };
            }
        }
    }

    /// Sa garde `n`.
    pub fn garde(&self, n: u64) -> PathBuf {
        let gardes = self.racine.join("_gardes").join(&self.service);
        gardes.join(n.to_string())
    }

    /// Où le service attend ce volume.
    pub fn en_place(&self, volume: &str) -> PathBuf {
        self.racine.join(&self.service).join(volume)
    }

    /// Où la suite d'une restauration prépare les fichiers de ces volumes.
    pub fn atelier(&self, n: u64) -> PathBuf {
        self.en_place(ATELIERS).join(n.to_string())
    }

    /// Le met à côté des volumes en place : il a suivi les neufs dans la garde `n`.
    pub fn ranger_atelier(&self, n: u64) -> Result<(), Echec> {
        let la = self.atelier(n);
        match la.exists() {
            true => Ok(()),
            false => volume::deplacer(&self.garde(n).join(ATELIERS), &la).map_err(rate),
        }
    }

    /// Efface un atelier qui ne sert plus, où qu'il soit.
    /// Avec un volume, sa part seulement : les autres se remplissent encore.
    pub fn jeter_atelier(&self, n: u64, volume: Option<&str>) {
        for mut d in [self.atelier(n), self.garde(n).join(ATELIERS)] {
            d.extend(volume);
            if let Err(e) = jeter(&self.racine, &d) {
                ruche_journal::warn!("{} non effacé : {e}", d.display());
            }
        }
        // Refusé s'il en reste un autre, et c'est voulu.
        let _ = std::fs::remove_dir(self.en_place(ATELIERS));
    }

    /// Ateliers rangés.
    fn ateliers(&self) -> Vec<u64> {
        let lus = std::fs::read_dir(self.en_place(ATELIERS));
        let lus = lus.into_iter().flatten().flatten();
        lus.filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    fn deux(&self, e: &Echange, volume: &str) -> [PathBuf; 2] {
        [self.en_place(volume), self.garde(e.garde).join(volume)]
    }

    /// Volumes de cette garde qui ont disparu.
    pub fn disparus(&self, g: &Gardee) -> Vec<String> {
        let la = |v: &str| self.garde(g.numero).join(v).is_dir();
        let attendus = g.volumes.iter().filter(|v| v.existait);
        let absents = attendus.filter(|v| !la(&v.volume));
        absents.map(|v| v.volume.clone()).collect()
    }

    /// Prépare l'échange de ces volumes avec ceux de `de`. Un volume qui doit y être
    /// et n'y est pas arrête tout : rien ne remplace un volume par du vide.
    pub fn prevoir(&self, volumes: &[Garde], de: &Path, garde: u64) -> Result<Echange, Echec> {
        let mut mouvements = vec![];
        for v in volumes {
            let en_place = self.en_place(&v.volume);
            let neuf = volume::identite(&de.join(&v.volume)).map_err(rate)?;
            if v.existait != neuf.is_some() {
                return Err(Echec::new(
                    "R1728",
                    format!("le volume `{}` à remettre a disparu", v.volume),
                ));
            }
            let ancien = volume::identite(&en_place).map_err(rate)?;
            mouvements.push(Mouvement {
                volume: v.volume.clone(),
                ancien: ancien.map(|i| i.inode),
                neuf: neuf.map(|i| i.inode),
                ancien_ne: ancien.and_then(|i| i.ne),
                neuf_ne: neuf.and_then(|i| i.ne),
            });
        }
        Ok(Echange {
            garde,
            mouvements,
            retour: false,
        })
    }

    /// Met les volumes neufs en place. `de` : leur dossier, qui devient la garde ;
    /// absent, ils y sont déjà.
    pub fn echanger(&self, e: &Echange, de: Option<&Path>) -> Result<(), RuntimeError> {
        // Une coupure de courant ne doit pas laisser des noms sans contenu.
        volume::confirmer(&self.racine)?;
        if let Some(d) = de {
            self.bouger(d, |d| volume::deplacer(d, &self.garde(e.garde)))?;
        }
        for m in &e.mouvements {
            let [place, garde] = self.deux(e, &m.volume);
            self.bouger(&place, |p| volume::echanger(p, &garde))?;
        }
        Ok(())
    }

    fn bouger(
        &self,
        quoi: &Path,
        f: impl FnOnce(&Path) -> Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        #[cfg(test)]
        return pannes::passer(&self.racine, || f(quoi).map_err(io::Error::other)).map_err(
            |source| RuntimeError::Io {
                path: quoi.to_owned(),
                source,
            },
        );
        #[cfg(not(test))]
        f(quoi)
    }

    /// Vrai si ce volume est échangé ; `None` s'il n'y en a ni avant, ni après.
    ///
    /// C'est la garde qui le dit, jamais ce qui est en place : le service a pu y créer un
    /// volume depuis, et même un inode sert à nouveau. Sans dossier de garde, les neufs
    /// n'ont pas quitté `_neufs` : rien n'a bougé.
    fn echange(&self, e: &Echange, m: &Mouvement) -> Result<Option<bool>, Echec> {
        if m.ancien.is_none() && m.neuf.is_none() {
            return Ok(None);
        }
        if !self.garde(e.garde).exists() {
            return Ok(Some(false));
        }
        let [place, garde] = self.deux(e, &m.volume);
        let place = volume::identite(&place).map_err(rate)?;
        let garde = volume::identite(&garde).map_err(rate)?;
        let connu = |v: Option<Identite>| v.is_some() && (memes(v, place) || memes(v, garde));
        if m.ancien.is_some() && !connu(m.ancien()) && !connu(m.neuf()) {
            return Err(introuvable(&m.volume));
        }
        Ok(Some(match m.neuf {
            Some(_) => !memes(garde, m.neuf()),
            None => memes(garde, m.ancien()),
        }))
    }

    /// Dit quels volumes ne sont plus nulle part en place : le service repartira avec des
    /// volumes vides. Rien s'il n'y en a pas.
    pub fn vides(&self, e: &Echange) -> String {
        let nus = e.mouvements.iter().filter(|m| {
            let [place, _] = self.deux(e, &m.volume);
            (m.ancien.is_some() || m.neuf.is_some()) && !place.exists()
        });
        let nus: Vec<_> = nus.map(|m| format!("`{}`", m.volume)).collect();
        match nus.is_empty() {
            true => String::new(),
            false => format!(
                " ; rien à remettre pour {} : le service repart avec un volume vide",
                nus.join(", ")
            ),
        }
    }

    /// Vrai si l'échange est allé au bout.
    pub fn fini(&self, e: &Echange) -> Result<bool, Echec> {
        for m in &e.mouvements {
            if self.echange(e, m)? == Some(false) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Vrai si au moins un volume est échangé.
    fn entame(&self, e: &Echange) -> Result<bool, Echec> {
        for m in &e.mouvements {
            if self.echange(e, m)? == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Vrai s'il faut arrêter le service pour régler cet échange.
    pub fn a_defaire(&self, e: &Echange) -> Result<bool, Echec> {
        Ok(self.entame(e)? && (e.retour || !self.fini(e)?))
    }

    /// Remet les anciens, où que l'échange se soit arrêté. Le refaire ne change rien. Vrai
    /// si un volume parti en garde n'est pas celui que l'échange avait mis en place : le
    /// service l'a créé, et s'en est servi.
    pub fn defaire(&self, e: &Echange) -> Result<bool, Echec> {
        let mut faits = vec![];
        let mut du_service = false;
        for m in &e.mouvements {
            if self.echange(e, m)? == Some(true) {
                let [place, garde] = self.deux(e, &m.volume);
                // Rien ne quitte la place sans l'ancien pour l'y remplacer.
                if !memes(m.ancien(), volume::identite(&garde).map_err(rate)?) {
                    return Err(introuvable(&m.volume));
                }
                let parti = volume::identite(&place).map_err(rate)?;
                du_service |= parti.is_some() && !memes(parti, m.neuf());
                faits.push((place, garde));
            }
        }
        for (place, garde) in faits {
            self.bouger(&place, |p| volume::echanger(p, &garde))
                .map_err(rate)?;
        }
        Ok(du_service)
    }
}

/// Vrai si ce volume en place est celui-là.
fn la(lieux: &Lieux, volume: &str, id: Identite) -> bool {
    matches!(volume::identite(&lieux.en_place(volume)), Ok(Some(i)) if i.est(id))
}

impl Reprise {
    /// La garde que `--annuler` remet.
    pub fn a_remettre(&self) -> Option<&Gardee> {
        self.gardes.iter().rfind(|g| !g.ecartee)
    }

    /// Ce qui doit encore arriver dans chaque volume en place. Rien pendant un échange.
    pub fn actifs(&self, lieux: &Lieux) -> Vec<&Reste> {
        let restes = self.restes.iter().filter(|_| self.echange.is_none());
        restes.filter(|r| la(lieux, &r.volume, r.id())).collect()
    }

    /// Ce qui n'est pas arrivé dans les volumes en place.
    pub fn pertes(&self, lieux: &Lieux) -> Vec<&Perte> {
        let pertes = self.pertes.iter();
        pertes.filter(|p| la(lieux, &p.volume, p.id())).collect()
    }

    /// Vrai si ce volume est encore quelque part. Dans le doute, oui.
    fn existe(&self, lieux: &Lieux, volume: &str, id: Identite) -> bool {
        let gardes = self.gardes.iter();
        let gardes = gardes.map(|g| lieux.garde(g.numero).join(volume));
        let mut tous = gardes.chain([lieux.en_place(volume)]);
        tous.any(|d| volume::identite(&d).map_or(true, |x| memes(x, Some(id))))
    }

    /// Un numéro de garde qui n'a jamais servi à ce service.
    pub fn numero_libre(&self, lieux: &Lieux) -> u64 {
        let mut n = secondes(SystemTime::now());
        while self.gardes.iter().any(|g| g.numero >= n) || lieux.garde(n).exists() {
            n += 1;
        }
        n
    }

    /// Règle l'échange commencé, d'après ce qui est sur le disque : fini s'il est
    /// allé au bout et devait y rester, défait sinon. `None` : il n'y en a pas. En cas d'erreur, le
    /// service ne doit pas tourner, et la note reste.
    pub fn regler(&mut self, lieux: &Lieux) -> Result<Option<Issue>, Echec> {
        let Some(e) = &self.echange else {
            return Ok(None);
        };
        if !e.retour && lieux.fini(e)? {
            self.finir();
            return Ok(Some(Issue::Fini));
        }
        Ok(Some(match self.defaire(lieux)? {
            true => Issue::DefaitGarde,
            false => Issue::Defait,
        }))
    }

    /// De même, et dit sur quels volumes le service repart.
    fn regler_et_dire(&mut self, lieux: &Lieux) -> Result<Option<String>, Echec> {
        let Some(e) = self.echange.clone() else {
            return Ok(None);
        };
        // Déjà une garde : c'est elle que `--annuler` remettait.
        let retour = self.gardes.iter().any(|g| g.numero == e.garde);
        let issue = self.regler(lieux)?;
        let annulable = self.a_remettre().is_some_and(|g| g.numero == e.garde);
        let dit = match issue {
            Some(Issue::Fini) if retour => {
                "`--annuler` coupé après l'échange des volumes : ceux d'avant la restauration sont en place"
            }
            Some(Issue::Fini) if annulable => {
                "restauration coupée après l'échange des volumes, les volumes restaurés restent ; `ruche restaurer … --annuler` remet ceux d'avant"
            }
            Some(Issue::Fini) => {
                "restauration coupée après l'échange des volumes, les volumes restaurés restent ; il n'y en avait pas avant"
            }
            Some(Issue::DefaitGarde) => {
                "échange de volumes coupé et défait : ceux d'avant sont en place ; ceux que le service avait créés depuis sont gardés 7 jours, `ruche restaurer … --annuler` y revient"
            }
            _ if !lieux.garde(e.garde).exists() => {
                "échange de volumes coupé avant de commencer : ceux du service n'ont pas bougé"
            }
            _ => {
                "échange de volumes coupé et défait : ceux d'avant sont en place ; ce qui avait commencé à les remplacer est gardé 7 jours"
            }
        };
        Ok(Some(format!("{dit}{}", lieux.vides(&e))))
    }

    /// L'échange a réussi : ce qu'il a remplacé est gardé.
    pub fn finir(&mut self) {
        let Some(e) = self.echange.take() else { return };
        let mouvements = e.mouvements.iter();
        let volumes: Vec<Garde> = mouvements
            .map(|m| Garde {
                volume: m.volume.clone(),
                existait: m.ancien.is_some(),
            })
            .collect();
        self.gardes.retain(|g| g.numero != e.garde);
        // Sans aucun volume avant, il n'y a rien à remettre.
        let ecartee = !volumes.iter().any(|v| v.existait);
        self.garder(e.garde, volumes, ecartee);
    }

    /// Remet les volumes d'avant l'échange commencé. Les autres vont en garde, à part ;
    /// sauf si le service s'en est servi : alors `--annuler` y revient, et c'est vrai.
    pub fn defaire(&mut self, lieux: &Lieux) -> Result<bool, Echec> {
        let Some(e) = &self.echange else {
            return Ok(false);
        };
        let du_service = lieux.defaire(e)?;
        let (n, mouvements) = (e.garde, e.mouvements.iter());
        let volumes = mouvements.map(|m| Garde {
            volume: m.volume.clone(),
            existait: lieux.garde(n).join(&m.volume).is_dir(),
        });
        let volumes = volumes.collect();
        self.echange = None;
        // Une garde remise puis défaite est de nouveau comme avant.
        let connue = self.gardes.iter().any(|g| g.numero == n);
        if lieux.garde(n).exists() && (du_service || !connue) {
            self.gardes.retain(|g| g.numero != n);
            self.garder(n, volumes, !du_service);
        }
        // Les volumes de cet échange sont jetés, ou à part pour toujours : plus rien ne doit
        // y arriver. Sauf si `--annuler` peut y revenir.
        let revient = connue || du_service;
        let restes = std::mem::take(&mut self.restes).into_iter();
        let restes =
            restes.filter(|r| r.numero != n || revient && self.existe(lieux, &r.volume, r.id()));
        self.restes = restes.collect();
        Ok(du_service)
    }

    fn garder(&mut self, numero: u64, volumes: Vec<Garde>, ecartee: bool) {
        self.gardes.push(Gardee {
            numero,
            date: secondes(SystemTime::now()),
            age: None,
            volumes,
            ecartee,
        });
    }
}

/// Dossiers en cours d'effacement.
static EFFACES: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

fn effaces() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    EFFACES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Met un dossier de côté tout de suite, et l'efface en arrière-plan. Absent, il
/// n'y a rien à faire.
fn jeter(racine: &Path, dossier: &Path) -> io::Result<()> {
    static SUITE: AtomicU64 = AtomicU64::new(0);
    if !dossier.exists() {
        return Ok(());
    }
    let corbeille = racine.join("_corbeille");
    std::fs::create_dir_all(&corbeille)?;
    let heure = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let nanos = heure.map_or(0, |d| d.as_nanos());
    let vers = corbeille.join(format!("{nanos}-{}", SUITE.fetch_add(1, SeqCst)));
    let ranger = || std::fs::rename(dossier, &vers);
    #[cfg(test)]
    let ranger = || pannes::passer(racine, ranger);
    ranger()?;
    effaces().push(vers.clone());
    std::thread::spawn(move || {
        if let Err(e) = std::fs::remove_dir_all(&vers) {
            ruche_journal::warn!("{} non effacé : {e}", vers.display());
        }
        effaces().retain(|d| *d != vers);
    });
    Ok(())
}

/// Efface un seul volume d'une préparation, qui ne sert plus.
pub fn jeter_un(n: &Neufs, volume: &str) {
    if let Err(e) = jeter(&n.racine, &n.dossier.join(volume)) {
        ruche_journal::warn!("volume `{volume}` en préparation non effacé : {e}");
    }
}

/// Attend la fin des effacements : la place libre lue avant serait trop petite.
pub async fn attendre_effacements(racine: &Path) {
    while effaces().iter().any(|d| d.starts_with(racine)) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Ce qu'une reprise a trouvé.
#[derive(Debug, Default)]
pub struct Reprises {
    /// Services qui n'ont pas leurs volumes, et pourquoi : ils ne doivent pas
    /// démarrer.
    pub bloques: Vec<(ObjectKey, String)>,
    /// Ce qui est dit des autres, déjà au journal.
    pub dits: Vec<String>,
}

/// Règle ce qu'une coupure a laissé, avant de lancer un service : chacun doit
/// trouver un volume entier. `avec_volumes` : les services qui en ont, si plus rien ne
/// dit lesquels étaient en cours d'échange.
pub fn reprendre(
    notes: &Notes,
    racine: &Path,
    avec_volumes: impl FnOnce() -> Vec<ObjectKey>,
) -> Reprises {
    let mut fait = Reprises::default();
    let services = notes.services().unwrap_or_else(|e| {
        ruche_journal::error!("aucun service à volumes n'est démarré : {e}");
        let raison = format!(
            "arrêté : Ruche ne sait plus si ses volumes sont les bons ({e}) ; rien n'est effacé, relancez Ruche"
        );
        let tous = avec_volumes().into_iter();
        fait.bloques.extend(tous.map(|k| (k, raison.clone())));
        vec![]
    });
    for service in services {
        let lieux = Lieux::new(racine, &service);
        let regle = notes.lire(&service).and_then(|mut r| {
            let dit = r.regler_et_dire(&lieux)?;
            // Refaire tout cela ne change rien : une écriture manquée n'est pas grave.
            if dit.is_some()
                && let Err(e) = notes.ecrire(&service, &r)
            {
                ruche_journal::warn!("{service} : {e}");
            }
            Ok(dit)
        });
        match regle {
            Ok(None) => {}
            Ok(Some(dit)) => {
                let dit = format!("{service} : {dit}");
                ruche_journal::warn!("{dit}");
                fait.dits.push(dit);
            }
            Err(e) => {
                ruche_journal::error!("{service} : pas démarré : {e}");
                if let Some(k) = cle(&service) {
                    fait.bloques.push((k, raison(&e)));
                }
            }
        }
    }
    for d in sans_note(notes, racine).into_values().flatten() {
        ruche_journal::warn!("{}", oubliee(&d));
    }
    // Ce qui y reste n'a jamais servi.
    if let Err(e) = jeter_restes(racine) {
        ruche_journal::warn!("volumes d'une restauration coupée non effacés : {e}");
    }
    fait
}

/// Gardes que plus aucune note ne connaît, par dossier de service (`projet_service`).
/// Rien ne les effacera, et `--annuler` n'y va pas. Une note illisible ne dit rien des
/// siennes : elle est dite à part.
pub fn sans_note(notes: &Notes, racine: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    let mut trouvees = BTreeMap::new();
    let Ok(services) = notes.services() else {
        return trouvees;
    };
    // `None` : note illisible.
    let mut connues: BTreeMap<PathBuf, Option<BTreeSet<u64>>> = BTreeMap::new();
    for s in services {
        let siennes = notes.lire(&s).ok().map(|r| {
            let gardes = r.gardes.iter().map(|g| g.numero);
            gardes.chain(r.echange.map(|e| e.garde)).collect()
        });
        connues.insert(Lieux::new(racine, &s).service, siennes);
    }
    let dossiers = |d: &Path| {
        let lus = std::fs::read_dir(d).into_iter().flatten().flatten();
        lus.map(|e| e.path()).filter(|p| p.is_dir())
    };
    for service in dossiers(&racine.join("_gardes")) {
        let Some(nom) = service.file_name().map(PathBuf::from) else {
            continue;
        };
        let vide = Some(BTreeSet::new());
        let Some(siennes) = connues.get(&nom).unwrap_or(&vide) else {
            continue;
        };
        let connue = |d: &PathBuf| {
            let n = d.file_name().and_then(|n| n.to_str()?.parse().ok());
            n.is_some_and(|n| siennes.contains(&n))
        };
        let reste: Vec<_> = dossiers(&service).filter(|d| !connue(d)).collect();
        if !reste.is_empty() {
            trouvees.insert(nom, reste);
        }
    }
    trouvees
}

/// Dit une garde sans note.
pub fn oubliee(garde: &Path) -> String {
    format!(
        "volumes gardés sans note : {} ; ni Ruche ni `--annuler` n'y toucheront, regardez ce qu'ils contiennent avant de les effacer",
        garde.display()
    )
}

/// Ce que `ruche status` montre d'un service qui ne doit pas démarrer.
pub fn raison(e: &Echec) -> String {
    format!(
        "arrêté : ses volumes d'avant une restauration ne sont pas remis ({e}) ; rien n'est effacé, `ruche restaurer … --annuler` réessaie"
    )
}

fn jeter_restes(racine: &Path) -> io::Result<()> {
    // Un effacement coupé : son contenu, repris un par un.
    let restes = std::fs::read_dir(racine.join("_corbeille"));
    let restes: Vec<_> = restes.into_iter().flatten().flatten().collect();
    for e in restes {
        jeter(racine, &e.path())?;
    }
    jeter(racine, &racine.join("_neufs"))
}

/// Fait vieillir les gardes d'un service, et efface celles de plus de 7 jours. Le
/// temps est compté d'un passage à l'autre : une horloge qui saute ne l'abrège pas.
/// À faire quand rien d'autre ne touche à ce service. Rend ce qui a été réglé d'un
/// échange resté en suspens ; `Err` si ses volumes ne sont pas encore les bons.
pub fn vieillir(
    notes: &Notes,
    racine: &Path,
    service: &str,
    ecoule: Duration,
) -> Result<Option<String>, ()> {
    let lieux = Lieux::new(racine, service);
    let mut r = match notes.lire(service) {
        Ok(r) => r,
        Err(e) => {
            ruche_journal::warn!("{e}");
            return Err(());
        }
    };
    let mut dit = None;
    if let Some(e) = &r.echange {
        // Sa fin n'a pas pu s'écrire ; à défaire, il attend l'arrêt du service.
        if !matches!(lieux.a_defaire(e), Ok(false)) {
            return Err(());
        }
        dit = r.regler_et_dire(&lieux).map_err(|_| ())?;
        dit = dit.map(|d| format!("{service} : {d}"));
        dit.iter().for_each(|d| ruche_journal::warn!("{d}"));
    }
    let avant = r.clone();
    // Tant que ses volumes se remplissent, une restauration n'est pas finie : ce qu'elle a
    // remplacé ne vieillit pas.
    let actifs: Vec<u64> = r.actifs(&lieux).iter().map(|x| x.numero).collect();
    let calmes = r.gardes.iter_mut();
    for g in calmes.filter(|g| !actifs.contains(&g.numero)) {
        g.age = Some(g.age.map_or(0, |a| a.saturating_add(ecoule.as_secs())));
    }
    // D'abord les volumes : coupé ici, `--annuler` voit qu'ils ont disparu. Dans
    // l'autre ordre, plus rien ne saurait les effacer.
    r.gardes.retain(|g| {
        if g.age < Some(GARDE.as_secs()) {
            return true;
        }
        let d = lieux.garde(g.numero);
        // Un de ses volumes, gardé ailleurs depuis, a encore besoin de son atelier.
        if r.restes.iter().any(|x| x.numero == g.numero)
            && let Err(e) = lieux.ranger_atelier(g.numero)
        {
            ruche_journal::warn!("{service} : volume gardé non effacé : {e}");
            return true;
        }
        if let Err(e) = jeter(racine, &d) {
            ruche_journal::warn!("{service} : volume gardé non effacé : {e}");
            return true;
        }
        let _ = d.parent().map(std::fs::remove_dir);
        ruche_journal::info!("{service} : volume gardé effacé (7 jours)");
        false
    });
    let restes = std::mem::take(&mut r.restes);
    let restes = restes.into_iter();
    r.restes = restes
        .filter(|x| r.existe(&lieux, &x.volume, x.id()))
        .collect();
    let pertes = std::mem::take(&mut r.pertes).into_iter();
    r.pertes = pertes
        .filter(|x| r.existe(&lieux, &x.volume, x.id()))
        .collect();
    if (r != avant || !ecoule.is_zero())
        && let Err(e) = notes.ecrire(service, &r)
    {
        ruche_journal::warn!("{service} : {e}");
        return Ok(dit);
    }
    // Après la note : un atelier qu'elle nomme encore doit rester.
    for n in lieux.ateliers() {
        if !r.restes.iter().any(|x| x.numero == n) {
            lieux.jeter_atelier(n, None);
        }
    }
    Ok(dit)
}

/// `projet/service`.
pub fn nom(k: &ObjectKey) -> String {
    debug_assert_eq!(k.kind, Kind::Service);
    format!("{}/{}", k.namespace, k.name)
}

/// L'inverse.
pub fn cle(service: &str) -> Option<ObjectKey> {
    let (ns, nom) = service.rsplit_once('/')?;
    Some(ObjectKey {
        kind: Kind::Service,
        namespace: ns.parse().ok()?,
        name: nom.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use ruche_state::{Bus, Store};

    use super::*;

    fn poser(d: &Path, texte: &str) {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("quoi"), texte).unwrap();
    }

    fn lu(d: &Path) -> Option<String> {
        std::fs::read_to_string(d.join("quoi")).ok()
    }

    struct Essai {
        d: tempfile::TempDir,
        notes: Notes,
        lieux: Lieux,
    }

    impl Essai {
        fn new() -> Essai {
            let d = tempfile::tempdir().unwrap();
            let local = Local::ouvrir(d.path(), &Store::new(Bus::new(1))).unwrap();
            let lieux = Lieux::new(d.path(), "m/base");
            let notes = Notes::new(local.into());
            Essai { d, notes, lieux }
        }

        /// `a` et `b` en place, `a`, `b` et `c` neufs, et l'échange noté.
        fn prets(&self) -> (Neufs, Echange) {
            let neufs = self.lieux.neufs(false);
            for v in ["a", "b"] {
                poser(&self.place(v), "ancien");
            }
            for v in ["a", "b", "c"] {
                poser(&neufs.dossier.join(v), "neuf");
            }
            let volumes = ["a", "b", "c"].map(|v| Garde {
                volume: v.into(),
                existait: true,
            });
            let e = self.lieux.prevoir(&volumes, &neufs.dossier, 5).unwrap();
            let r = Reprise {
                echange: Some(e.clone()),
                gardes: vec![],
                restes: vec![],
                pertes: vec![],
            };
            self.notes.ecrire("m/base", &r).unwrap();
            (neufs, e)
        }

        fn reprendre(&self) -> Vec<(ObjectKey, String)> {
            reprendre(&self.notes, self.d.path(), Vec::new).bloques
        }

        fn id(&self, v: &str) -> Identite {
            volume::identite(&self.place(v)).unwrap().unwrap()
        }

        fn place(&self, v: &str) -> PathBuf {
            self.d.path().join("m_base").join(v)
        }

        fn note(&self) -> Reprise {
            self.notes.lire("m/base").unwrap()
        }

        fn places(&self) -> [Option<String>; 3] {
            ["a", "b", "c"].map(|v| lu(&self.place(v)))
        }
    }

    /// Ce qui manque encore au volume `c` de l'échange 5.
    fn reste(id: Identite) -> Reste {
        Reste {
            numero: 5,
            volume: "c".into(),
            inode: id.inode,
            ne: id.ne,
            depuis: crate::coffre::restaurer::Depuis::d_essai(),
            copie: "ab".into(),
            date: 0,
            tot: vec![],
            fichiers: 1,
            octets: 1,
        }
    }

    const ANCIENS: [Option<&str>; 3] = [Some("ancien"), Some("ancien"), None];
    const NEUFS: [Option<&str>; 3] = [Some("neuf"); 3];

    fn textes(t: [Option<&str>; 3]) -> [Option<String>; 3] {
        t.map(|t| t.map(str::to_owned))
    }

    /// Ruche meurt après chaque renommage, à l'aller comme au retour : au démarrage
    /// suivant, le service a tous ses volumes d'avant, ou tous ceux d'après ; les
    /// autres sont gardés.
    #[test]
    fn cut_at_any_step_ends_on_whole_volumes() {
        for retour in [false, true] {
            for etapes in 0..=4 {
                let e = Essai::new();
                let (neufs, x) = e.prets();
                let l = &e.lieux;
                let mut faites = 0;
                let mut faire = |f: &dyn Fn()| {
                    if retour || faites < etapes {
                        f();
                    }
                    faites += 1;
                };
                faire(&|| volume::deplacer(&neufs.dossier, &l.garde(5)).unwrap());
                let echanger = |v: &str| {
                    let [p, g] = l.deux(&x, v);
                    volume::echanger(&p, &g).unwrap();
                };
                for v in ["a", "b", "c"] {
                    faire(&|| echanger(v));
                }
                // Au retour, 0 : rien n'est encore défait.
                if retour {
                    ["a", "b", "c"]
                        .iter()
                        .take(etapes)
                        .for_each(|v| echanger(v));
                }
                // Coupé : rien ne se range.
                std::mem::forget(neufs);
                let entier = etapes == if retour { 0 } else { 4 };
                let voulu = textes(if entier { NEUFS } else { ANCIENS });
                // Deux fois : la première n'a pas pu s'enregistrer.
                e.notes.pannes.lock().unwrap().push_back(Some(false));
                for _ in 0..2 {
                    assert!(e.reprendre().is_empty());
                    assert_eq!(e.places(), voulu, "{retour} {etapes}");
                    assert!(!e.d.path().join("_neufs").exists());
                }
                let r = e.note();
                assert_eq!(r.echange, None);
                assert_eq!(r.a_remettre().is_some(), entier);
                // Rien n'était parti de `_neufs` : rien à garder.
                let vide = !retour && etapes == 0;
                assert_eq!(r.gardes.len(), usize::from(!vide), "{retour} {etapes}");
                if !vide {
                    let autre = if entier { "ancien" } else { "neuf" };
                    assert_eq!(lu(&l.garde(5).join("a")).as_deref(), Some(autre));
                }
            }
        }
    }

    /// La fin n'a pas pu s'écrire : le service a servi des mois sur le volume
    /// restauré, et a recréé un volume.
    #[test]
    fn served_volume_stays_when_the_end_was_not_written() {
        let e = Essai::new();
        let (neufs, x) = e.prets();
        e.lieux.echanger(&x, Some(&neufs.dossier)).unwrap();
        poser(&e.place("a"), "servi");
        std::fs::remove_dir_all(e.place("b")).unwrap();
        poser(&e.place("b"), "recree");
        assert!(e.reprendre().is_empty());
        assert_eq!(
            e.places(),
            textes([Some("servi"), Some("recree"), Some("neuf")])
        );
        assert_eq!(lu(&e.lieux.garde(5).join("a")).as_deref(), Some("ancien"));
        assert_eq!(e.note().a_remettre().unwrap().numero, 5);
    }

    /// Un volume qui ne se remet pas : le service ne démarre pas, rien n'est effacé, et
    /// le démarrage suivant réessaie.
    #[test]
    fn volume_not_put_back_blocks_its_service() {
        let e = Essai::new();
        let (neufs, x) = e.prets();
        volume::deplacer(&neufs.dossier, &e.lieux.garde(5)).unwrap();
        let [p, g] = e.lieux.deux(&x, "a");
        volume::echanger(&p, &g).unwrap();
        let ailleurs = e.d.path().join("ailleurs");
        std::fs::rename(&g, &ailleurs).unwrap();
        let bloques = e.reprendre();
        assert_eq!(nom(&bloques[0].0), "m/base");
        assert!(bloques[0].1.contains("R1735"), "{bloques:?}");
        assert_eq!(e.note().echange, Some(x));
        vieillir(&e.notes, e.d.path(), "m/base", GARDE).unwrap_err();
        assert!(e.lieux.garde(5).exists());
        std::fs::rename(&ailleurs, &g).unwrap();
        assert!(e.reprendre().is_empty());
        assert_eq!(e.places(), textes(ANCIENS));
    }

    /// Pendant un échange, rien n'arrive nulle part, même si le volume est déjà en place.
    #[test]
    fn nothing_comes_during_a_swap() {
        let e = Essai::new();
        let (_neufs, x) = e.prets();
        let r = Reste {
            volume: "a".into(),
            ..reste(e.id("a"))
        };
        let mut note = Reprise {
            restes: vec![r],
            ..Reprise::default()
        };
        assert_eq!(note.actifs(&e.lieux).len(), 1);
        note.echange = Some(x);
        assert!(note.actifs(&e.lieux).is_empty());
    }

    /// Un échange défait avant d'avoir bougé : ses volumes sont effacés, et rien ne les attend
    /// plus. Le service recrée le sien, et il reçoit le même inode.
    #[test]
    fn undone_swap_leaves_nothing_to_come() {
        let e = Essai::new();
        let (neufs, x) = e.prets();
        let mut r = e.note();
        r.restes = vec![reste(x.mouvements[2].neuf().unwrap())];
        e.notes.ecrire("m/base", &r).unwrap();
        drop(neufs);
        assert!(e.reprendre().is_empty());
        assert_eq!(e.note().echange, None);
        assert_eq!(e.note().restes, []);
    }

    /// Même inode, autre naissance : ce n'est pas le volume restauré. Une note d'avant n'a
    /// que l'inode : il décide seul.
    #[test]
    fn volume_with_a_reused_inode_is_another_one() {
        let e = Essai::new();
        poser(&e.place("c"), "servi");
        let id = e.id("c");
        let perte = |id: Identite| Perte {
            volume: "c".into(),
            inode: id.inode,
            ne: id.ne,
            copie: "ab".into(),
            date: 0,
            total: 1,
            fichiers: vec![],
        };
        let note = |id: Identite| Reprise {
            restes: vec![reste(id)],
            pertes: vec![perte(id)],
            ..Reprise::default()
        };
        let combien = |r: &Reprise| (r.actifs(&e.lieux).len(), r.pertes(&e.lieux).len());
        assert_eq!(combien(&note(id)), (1, 1));
        let ne = id.ne.map(|n| n - 1);
        assert!(ne.is_some());
        let avant = note(Identite { ne, ..id });
        assert_eq!(combien(&avant), (0, 0));
        e.notes.ecrire("m/base", &avant).unwrap();
        vieillir(&e.notes, e.d.path(), "m/base", Duration::ZERO).unwrap();
        assert_eq!(e.note(), Reprise::default());
        // Comme un Ruche plus ancien l'aurait écrite.
        let vieille = serde_json::to_string(&note(Identite { ne: None, ..id })).unwrap();
        assert!(!vieille.contains("\"ne\""), "{vieille}");
        assert_eq!(combien(&serde_json::from_str(&vieille).unwrap()), (1, 1));
        let m = r#"{"volume":"c","ancien":null,"neuf":7}"#;
        let m: Mouvement = serde_json::from_str(m).unwrap();
        assert!(m.neuf().is_some_and(|i| i.inode == 7 && i.ne.is_none()));
    }

    /// Rien n'a bougé, et le volume que le service a créé a reçu l'inode du neuf effacé :
    /// il reste à sa place.
    #[test]
    fn reused_inode_is_not_a_swap() {
        let e = Essai::new();
        poser(&e.place("c"), "servi");
        let x = Echange {
            garde: 5,
            mouvements: vec![Mouvement {
                volume: "c".into(),
                ancien: None,
                neuf: Some(e.id("c").inode),
                ancien_ne: None,
                neuf_ne: None,
            }],
            retour: true,
        };
        let r = Reprise {
            echange: Some(x),
            gardes: vec![],
            restes: vec![],
            pertes: vec![],
        };
        e.notes.ecrire("m/base", &r).unwrap();
        assert!(e.reprendre().is_empty());
        assert_eq!(lu(&e.place("c")).as_deref(), Some("servi"));
        assert_eq!(e.note(), Reprise::default());
    }

    /// Défait alors que le service avait recréé un volume : `--annuler` y revient.
    #[test]
    fn volume_made_by_the_service_leaves_for_a_guard_undo_can_reach() {
        let e = Essai::new();
        let (neufs, mut x) = e.prets();
        e.lieux.echanger(&x, Some(&neufs.dossier)).unwrap();
        std::fs::remove_dir_all(e.place("b")).unwrap();
        poser(&e.place("b"), "servi");
        // Le pire cas, sans attendre la chance : il a reçu l'inode du volume effacé.
        x.mouvements[1].neuf = Some(e.id("b").inode);
        x.retour = true;
        let neuf_b = x.mouvements[1].neuf().unwrap();
        let r = Reprise {
            echange: Some(x),
            gardes: vec![],
            restes: vec![
                Reste {
                    volume: "a".into(),
                    ..reste(e.id("a"))
                },
                Reste {
                    volume: "b".into(),
                    ..reste(neuf_b)
                },
            ],
            pertes: vec![],
        };
        e.notes.ecrire("m/base", &r).unwrap();
        let fait = reprendre(&e.notes, e.d.path(), Vec::new);
        // `--annuler` revient à `a`, encore incomplet ; `b` n'est plus le volume restauré.
        let suivis: Vec<_> = e.note().restes.into_iter().map(|r| r.volume).collect();
        assert_eq!(suivis, ["a"]);
        assert!(
            fait.dits[0].contains("que le service avait créés"),
            "{fait:?}"
        );
        assert!(
            fait.dits[0].contains("rien à remettre pour `c`"),
            "{fait:?}"
        );
        assert_eq!(e.places(), textes(ANCIENS));
        let g = e.note().a_remettre().cloned().unwrap();
        assert!(e.lieux.disparus(&g).is_empty());
        let garde = e.lieux.garde(5);
        assert_eq!(lu(&garde.join("b")).as_deref(), Some("servi"));
        // Et l'échange qui y revient se prépare.
        e.lieux.prevoir(&g.volumes, &garde, 5).unwrap();
    }

    /// Plus aucune liste : aucun service à volumes ne démarre, et c'est dit.
    #[test]
    fn unreadable_list_stops_every_service_with_volumes() {
        let e = Essai::new();
        let tous = || vec![cle("m/base").unwrap(), cle("m/site").unwrap()];
        *e.notes.illisible.lock().unwrap() = true;
        let bloques = reprendre(&e.notes, e.d.path(), tous).bloques;
        assert_eq!(bloques.len(), 2);
        assert!(bloques[0].1.contains("relancez Ruche"), "{bloques:?}");
        assert!(reprendre(&e.notes, e.d.path(), tous).bloques.is_empty());
    }

    #[test]
    fn guard_without_a_note_is_told() {
        let e = Essai::new();
        let mut r = Reprise::default();
        r.garder(5, vec![], false);
        e.notes.ecrire("m/base", &r).unwrap();
        for n in [5, 6] {
            poser(&e.lieux.garde(n).join("a"), "ancien");
        }
        poser(&Lieux::new(e.d.path(), "m/perdu").garde(1).join("a"), "x");
        let vues = sans_note(&e.notes, e.d.path());
        assert_eq!(vues.len(), 2, "{vues:?}");
        assert_eq!(vues[e.lieux.dossier()], [e.lieux.garde(6)]);
        assert!(e.reprendre().is_empty());
        assert!(e.lieux.garde(6).exists(), "jamais effacée");
    }

    #[test]
    fn missing_new_volume_is_refused() {
        let e = Essai::new();
        let neufs = e.lieux.neufs(false);
        let v = [Garde {
            volume: "a".into(),
            existait: true,
        }];
        assert!(e.lieux.prevoir(&v, &neufs.dossier, 5).is_err());
    }

    /// Sept jours de marche, comptés d'un passage à l'autre.
    #[test]
    fn old_volume_is_removed_after_7_days() {
        let e = Essai::new();
        let mut r = Reprise::default();
        // L'une vient d'une horloge en avance, l'autre en retard.
        for (n, age) in [(9_000_000_000, 3600), (1, 0)] {
            poser(&e.lieux.garde(n).join("a"), "ancien");
            r.garder(n, vec![], n == 1);
            r.gardes.last_mut().unwrap().age = Some(age);
        }
        e.notes.ecrire("m/base", &r).unwrap();
        let gardes = |secondes: u64| {
            let t = Duration::from_secs(secondes);
            vieillir(&e.notes, e.d.path(), "m/base", t).unwrap();
            let n: Vec<u64> = e.note().gardes.iter().map(|g| g.numero).collect();
            for g in [9_000_000_000, 1] {
                assert_eq!(e.lieux.garde(g).exists(), n.contains(&g));
            }
            n
        };
        // Une garde neuve n'a pas vécu l'heure passée avant elle.
        r.garder(7, vec![], false);
        poser(&e.lieux.garde(7).join("a"), "neuve");
        e.notes.ecrire("m/base", &r).unwrap();
        vieillir(&e.notes, e.d.path(), "m/base", Duration::from_secs(60)).unwrap();
        assert_eq!(e.note().gardes[2].age, Some(0));
        r.gardes.pop();
        e.notes.ecrire("m/base", &r).unwrap();
        assert_eq!(gardes(0).len(), 2);
        assert_eq!(gardes(GARDE.as_secs() - 3601).len(), 2);
        assert_eq!(gardes(1), [1]);
        assert_eq!(gardes(3599), [1]);
        assert!(gardes(1).is_empty());
        assert_eq!(e.note(), Reprise::default());
    }
}
