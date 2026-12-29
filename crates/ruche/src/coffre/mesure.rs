//! Latence des disques, mesurée à part.
//!
//! Chaque mesure est un petit processus, `ruche __mesure <dossier> [<dépôt>]` :
//! un disque muet le fige, lui, pas le démon. Il est abandonné après 5 s, et
//! tant qu'il vit encore, bloqué dans le noyau, ce disque n'est plus mesuré.
//! Sur un disque de sauvegarde, il n'écrit que dans un dépôt déjà là : un
//! disque débranché laisse un dossier vide, sur le disque du serveur.
//!
//! Un disque du réseau se mesure par `ruche __coffre` ([`super::s3`], [`super::nfs`]), une
//! fois par heure, et il a 20 s.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::CString;
use std::fs::File;
use std::io::{
    self,
    ErrorKind::{QuotaExceeded, StorageFull},
};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use futures::future::{BoxFuture, join_all};
use ruche_api::Disques;
use ruche_config::{Kind, Object};
use ruche_core::Name;
use ruche_state::StateNode;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::generation::{self, Lue};
use super::processus::disque_present;
use super::{cle, service};
use crate::keyring;
use crate::sante::pris_a_plus_de;

/// Le disque de Ruche, toujours listé.
pub const INTERNE: &str = "interne";
/// Temps laissé à une mesure.
const ABANDON: Duration = Duration::from_secs(5);
/// Rythme des mesures, dès qu'un disque est déclaré.
const RYTHME: Duration = Duration::from_secs(300);
/// Les mêmes, pour un disque du réseau : un S3 facture chaque requête, un NAS doit pouvoir
/// dormir.
const RYTHME_LOIN: Duration = Duration::from_secs(3600);
/// Temps laissé à un disque du réseau : il faut d'abord le joindre, ou le monter.
const ABANDON_LOIN: Duration = Duration::from_secs(20);
/// Ce qui est gardé en mémoire.
const HISTOIRE: Duration = Duration::from_secs(24 * 3600);
/// Et au plus : 24 h de mesures, plus celles demandées.
const ENTREES: usize = 400;
/// Consultations rapprochées : la dernière mesure sert encore.
const FRAICHE: Duration = Duration::from_secs(10);
/// Écritures et lectures par mesure.
const ESSAIS: usize = 5;
/// Paquets tirés au hasard avant de conclure qu'aucun n'est ancien.
const TIRAGES: usize = 16;
/// Taille écrite, et alignement voulu par `O_DIRECT`.
pub(super) const BLOC: usize = 4096;
/// Fichier écrit puis effacé par une mesure. Un seul nom : celui qu'une mesure
/// tuée a laissé sert à la suivante, qui l'efface.
const ESSAI: &str = "ruche.mesure";
/// Fichier gardé sur le disque de Ruche, où les lectures se font.
const LECTURE: &str = "ruche.lecture";
/// Sa taille, atteinte en plusieurs mesures : ce qu'une seule y ajoute, au plus.
const TAILLE: u64 = 64 << 20;
const PAS: u64 = 8 << 20;
/// Place libre sans laquelle il ne grandit pas.
const ASSEZ: u64 = 1 << 30;
/// Temps qu'une mesure passe à l'agrandir. Un disque dont les écritures en
/// prennent déjà autant n'en reçoit pas plus.
const AGRANDIR: Duration = Duration::from_secs(1);
/// Un paquet de copies plus jeune est peut-être encore dans la mémoire du disque.
const ANCIEN: Duration = Duration::from_secs(3600);
/// Au-delà, un disque de travail est lent pour une base.
const LENT: Duration = Duration::from_millis(10);

/// Une mesure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mesure {
    /// Écriture de 4 Kio confirmée par le disque : médiane des essais.
    pub ecriture: Duration,
    /// La plus longue de ces écritures.
    pub pire: Duration,
    /// Lecture de 4 Kio au hasard : médiane des essais.
    pub lecture: Duration,
    /// Lue sur le disque, et pas peut-être en mémoire.
    pub directe: bool,
    /// Octets libres et occupés.
    pub libre: Option<u64>,
    /// Octets occupés.
    pub occupe: Option<u64>,
    /// `ruche.cle` du dépôt mesuré.
    pub cle: Option<String>,
    /// Son numéro de génération.
    pub generation: Option<u64>,
    /// Pour un stockage S3.
    #[serde(default)]
    pub garanties: Option<Garanties>,
    /// Quand.
    pub a: SystemTime,
}

/// Ce qu'un stockage S3 dit de lui.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Garanties {
    /// Il garde ce qui est effacé ou remplacé. `None` : il ne le dit pas.
    pub versions: Option<bool>,
    /// La clé d'accès peut effacer aussi ce qu'il garde. Sinon, pourquoi on ne le sait pas.
    pub efface: Result<bool, String>,
}

/// État d'un disque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EtatDisque {
    /// Rien à signaler.
    Bon,
    /// Plus de 10 ms pour écrire d'ordinaire, sur un disque de travail.
    Lent,
    /// Copies sur la machine qui porte les données.
    MemeMachine,
    /// La mesure ne revient plus.
    Muet {
        /// Depuis.
        depuis: SystemTime,
    },
    /// La mesure échoue.
    Autre {
        /// Depuis.
        depuis: SystemTime,
        /// Pourquoi.
        quoi: String,
    },
}

/// Ce qu'on sait d'un disque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    /// Écriture médiane.
    pub mediane: Option<Duration>,
    /// La plus longue des écritures, prises une à une. Un abandon compte pour
    /// ce qui lui était laissé, même s'il a duré plus.
    pub pire: Option<Duration>,
    /// Lecture médiane.
    pub lecture: Option<Duration>,
    /// Toutes les lectures retenues viennent du disque.
    pub directe: bool,
    /// Mesures abandonnées, et la dernière.
    pub silences: Option<(usize, SystemTime)>,
    /// Temps passé depuis la première mesure, tant que 24 h n'y sont pas.
    pub depuis: Option<Duration>,
    /// État.
    pub etat: EtatDisque,
}

/// Mesures d'un disque sur 24 h, en mémoire.
#[derive(Debug)]
pub struct Suivi {
    /// Première mesure, réussie ou abandonnée.
    debut: Option<SystemTime>,
    /// Disque de travail.
    travail: bool,
    /// Sur cette machine.
    ici: bool,
    /// Temps laissé à une mesure.
    abandon: Duration,
    mesures: VecDeque<Mesure>,
    /// Mesures abandonnées.
    silences: VecDeque<SystemTime>,
    /// Depuis quand la mesure échoue, et comment.
    rate: Option<(SystemTime, Rate)>,
}

/// Comment une mesure a échoué.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rate {
    /// Abandonnée.
    Muet,
    /// Refusée.
    Autre(String),
}

/// Médiane d'une liste non vide.
pub(super) fn milieu(mut v: Vec<Duration>) -> Duration {
    v.sort_unstable();
    v[v.len() / 2]
}

/// Écrit 4 Kio et les confirme.
fn chronometrer_ecriture(
    f: &File,
    confirmer: impl Fn(&File) -> io::Result<()>,
) -> io::Result<Duration> {
    let bloc = [0x52u8; BLOC];
    let debut = Instant::now();
    f.write_all_at(&bloc, 0)?;
    confirmer(f)?;
    Ok(debut.elapsed())
}

fn ouvrir_direct(
    dossier: BorrowedFd<'_>,
    nom: impl rustix::path::Arg,
) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECT;
    rustix::fs::openat(dossier, nom, flags, Mode::empty())
}

/// Un nombre au hasard sous `n`, qui n'est pas nul.
fn au_hasard(n: u64) -> io::Result<u64> {
    let mut o = [0u8; 8];
    hasard(&mut o)?;
    Ok(u64::from_ne_bytes(o) % n)
}

fn hasard(octets: &mut [u8]) -> io::Result<()> {
    let source = ring::rand::SystemRandom::new();
    let r = ring::rand::SecureRandom::fill(&source, octets);
    r.map_err(|_| io::Error::other("pas de hasard"))
}

/// Temps de lecture du bloc qui commence à `debut`.
fn chronometrer_lecture(f: &OwnedFd, debut: u64) -> rustix::io::Result<Duration> {
    // `O_DIRECT` veut un tampon aligné.
    let mut memoire = vec![0u8; 2 * BLOC];
    let aligne = memoire.as_ptr().align_offset(BLOC);
    let depart = Instant::now();
    rustix::io::pread(f, &mut memoire[aligne..aligne + BLOC], debut)?;
    Ok(depart.elapsed())
}

/// Lit des blocs au hasard, sans la mémoire du système, dans ce que rend `ouvrir`.
/// `None` : rien d'assez long, ou le disque ne le permet pas.
fn lire_au_hasard(
    ouvrir: impl Fn() -> rustix::io::Result<Option<OwnedFd>>,
) -> io::Result<Option<Vec<Duration>>> {
    use rustix::io::Errno;
    let mut temps = Vec::new();
    for _ in 0..ESSAIS {
        let f = match ouvrir() {
            Ok(Some(f)) => f,
            Ok(None) | Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let taille = u64::try_from(rustix::fs::fstat(&f)?.st_size).unwrap_or(0);
        let blocs = taille / BLOC as u64;
        if blocs == 0 {
            return Ok(None);
        }
        match chronometrer_lecture(&f, au_hasard(blocs)? * BLOC as u64) {
            Ok(t) => temps.push(t),
            Err(Errno::INVAL | Errno::OPNOTSUPP) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(temps))
}

/// Agrandit d'un pas le fichier où se font les lectures. Son contenu est au
/// hasard : des zéros, un disque peut ne pas les écrire.
fn grandir(dossier: BorrowedFd<'_>, libre: u64) -> io::Result<()> {
    if libre < ASSEZ {
        return Ok(());
    }
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let f = rustix::fs::openat(dossier, LECTURE, flags, Mode::RUSR | Mode::WUSR)?;
    let f = File::from(f);
    let debut = Instant::now();
    let depart = f.metadata()?.len();
    let mut morceau = vec![0u8; 1 << 20];
    let mut fin = depart;
    while fin < TAILLE.min(depart + PAS) && debut.elapsed() < AGRANDIR {
        hasard(&mut morceau)?;
        let n = morceau.len().min((TAILLE - fin) as usize);
        f.write_all_at(&morceau[..n], fin)?;
        f.sync_data()?;
        fin += n as u64;
    }
    Ok(())
}

/// Noms d'un dossier.
fn lister(dossier: BorrowedFd<'_>) -> rustix::io::Result<Vec<CString>> {
    let mut noms = Vec::new();
    for e in rustix::fs::Dir::read_from(dossier)? {
        let e = e?;
        if !e.file_name().to_bytes().starts_with(b".") {
            noms.push(e.file_name().to_owned());
        }
    }
    Ok(noms)
}

/// Un paquet du dépôt pris au hasard, écrit il y a assez longtemps. `sortes` : les
/// dossiers de `data`.
fn ancien_paquet(data: BorrowedFd<'_>, sortes: &[CString]) -> rustix::io::Result<Option<OwnedFd>> {
    let tirer = |noms: &[CString]| -> Option<CString> {
        let n = au_hasard(noms.len().max(1) as u64).ok()?;
        noms.get(n as usize).cloned()
    };
    let essayer = || -> rustix::io::Result<Option<OwnedFd>> {
        let Some(sorte) = tirer(sortes) else {
            return Ok(None);
        };
        let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let sorte = rustix::fs::openat(data, sorte, flags, Mode::empty())?;
        let Some(nom) = tirer(&lister(sorte.as_fd())?) else {
            return Ok(None);
        };
        let s = rustix::fs::statat(&sorte, &nom, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
        let ecrit = u64::try_from(s.st_mtime).unwrap_or(0);
        let ecrit = SystemTime::UNIX_EPOCH + Duration::from_secs(ecrit);
        let vieux = ecrit.elapsed().is_ok_and(|a| a >= ANCIEN);
        let fichier = rustix::fs::FileType::from_raw_mode(s.st_mode).is_file();
        if !vieux || !fichier || s.st_size < BLOC as i64 {
            return Ok(None);
        }
        ouvrir_direct(sorte.as_fd(), &nom).map(Some)
    };
    for _ in 0..TIRAGES {
        match essayer() {
            // Le ménage a pu l'effacer entre-temps.
            Ok(None) | Err(rustix::io::Errno::NOENT) => {}
            r => return r,
        }
    }
    Ok(None)
}

/// Écritures dans un fichier d'essai déjà créé.
fn ecritures(f: &File) -> io::Result<Vec<Duration>> {
    (0..ESSAIS)
        .map(|_| chronometrer_ecriture(f, File::sync_data))
        .collect()
}

/// Lectures dans `dossier`, et si elles viennent bien du disque. Dans un dépôt :
/// ses paquets ; sinon, le fichier gardé pour cela ; à défaut, ce qui vient d'être
/// écrit.
fn lectures(dossier: BorrowedFd<'_>, depot: bool) -> io::Result<(Vec<Duration>, bool)> {
    let directes = if depot {
        let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match rustix::fs::openat(dossier, "data", flags, Mode::empty()) {
            Ok(data) => {
                let sortes = lister(data.as_fd())?;
                lire_au_hasard(|| ancien_paquet(data.as_fd(), &sortes))?
            }
            Err(rustix::io::Errno::NOENT) => None,
            Err(e) => return Err(e.into()),
        }
    } else {
        lire_au_hasard(|| ouvrir_direct(dossier, LECTURE).map(Some))?
    };
    if let Some(d) = directes {
        return Ok((d, true));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let f = rustix::fs::openat(dossier, ESSAI, flags, Mode::empty())?;
    let mut temps = Vec::new();
    for _ in 0..ESSAIS {
        // Au moins demander que la mémoire soit oubliée.
        let _ = rustix::fs::fadvise(&f, 0, None, rustix::fs::Advice::DontNeed);
        temps.push(chronometrer_lecture(&f, 0)?);
    }
    Ok((temps, false))
}

/// Efface le fichier d'essai, s'il est là.
fn effacer(dossier: BorrowedFd<'_>) -> rustix::io::Result<()> {
    match rustix::fs::unlinkat(dossier, ESSAI, rustix::fs::AtFlags::empty()) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        r => r,
    }
}

/// Mesure le disque de `dossier`, ou celui du dépôt `depot` qui y est déjà.
pub fn mesurer(dossier: &Path, depot: Option<&str>) -> Result<Mesure, String> {
    let rate = |e: io::Error| format!("{} : {e}", dossier.display());
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
    let mut ici = rustix::fs::open(dossier, flags, Mode::empty()).map_err(|e| rate(e.into()))?;
    let (mut cle, mut generation) = (None, None);
    if let Some(d) = depot {
        if !disque_present(&ici, d).map_err(|e| rate(e.into()))? {
            return Err(format!(
                "les copies ne sont pas dans {} : le disque n'est pas monté",
                dossier.display()
            ));
        }
        ici = rustix::fs::openat(&ici, d, flags | OFlags::NOFOLLOW, Mode::empty())
            .map_err(|e| rate(e.into()))?;
        cle = lire_cle(ici.as_fd());
        if let Ok(Lue::Numero(n)) = generation::lire(ici.as_fd()) {
            generation = Some(n);
        }
    }
    let libre = || {
        let place = rustix::fs::fstatvfs(&ici).ok();
        place.map(|s| s.f_bavail * s.f_frsize)
    };
    // Celui d'une mesure tuée, que le disque a fini par écrire.
    effacer(ici.as_fd()).map_err(|e| rate(e.into()))?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let f = rustix::fs::openat(&ici, ESSAI, flags, Mode::RUSR | Mode::WUSR);
    let f = File::from(f.map_err(|e| rate(e.into()))?);
    let essayer = || {
        let ecrits = ecritures(&f)?;
        if depot.is_none() && ecrits.iter().sum::<Duration>() < AGRANDIR {
            // Plein entre-temps : les lectures se feront dans ce qu'il y a.
            match grandir(ici.as_fd(), libre().unwrap_or(0)) {
                Err(e) if !matches!(e.kind(), StorageFull | QuotaExceeded) => return Err(e),
                _ => {}
            }
        }
        Ok((ecrits, lectures(ici.as_fd(), depot.is_some())?))
    };
    let fait = essayer();
    let _ = effacer(ici.as_fd());
    let (ecrits, (lus, directe)) = fait.map_err(rate)?;
    let place = rustix::fs::fstatvfs(&ici).ok();
    Ok(Mesure {
        pire: ecrits.iter().max().copied().unwrap_or_default(),
        ecriture: milieu(ecrits),
        lecture: milieu(lus),
        directe,
        libre: place.as_ref().map(|s| s.f_bavail * s.f_frsize),
        occupe: place
            .as_ref()
            .map(|s| s.f_blocks.saturating_sub(s.f_bfree) * s.f_frsize),
        cle,
        generation,
        garanties: None,
        a: SystemTime::now(),
    })
}

/// `ruche.cle` du dépôt. Il n'a rien de secret : la clé y est chiffrée.
fn lire_cle(depot: BorrowedFd<'_>) -> Option<String> {
    String::from_utf8(generation::petit(depot, cle::FICHIER).ok()?).ok()
}

/// Point d'entrée de `ruche __mesure <dossier> [<dépôt>]` : une ligne JSON.
pub fn mesure_main(args: &[String]) -> ExitCode {
    // Il ne survit pas au démon.
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    // Un disque branché ici a pu être préparé pour tromper qui le lit.
    let r = ruche_runtime::coffre::filtrer().and_then(|()| match args {
        [dossier] => mesurer(Path::new(dossier), None),
        [dossier, depot] => mesurer(Path::new(dossier), Some(depot)),
        _ => Err("usage : ruche __mesure <dossier> [<dépôt>]".into()),
    });
    println!("{}", json!(r));
    match r {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

impl Suivi {
    /// Suivi neuf.
    pub fn new(travail: bool, ici: bool) -> Self {
        Suivi {
            debut: None,
            travail,
            ici,
            abandon: ABANDON,
            mesures: VecDeque::new(),
            silences: VecDeque::new(),
            rate: None,
        }
    }

    /// Ajoute une mesure.
    pub fn reussie(&mut self, m: Mesure) {
        let maintenant = m.a;
        self.debut.get_or_insert(maintenant);
        self.mesures.retain(|x| recente(x.a, maintenant));
        if self.mesures.len() >= ENTREES {
            self.mesures.pop_front();
        }
        self.mesures.push_back(m);
        self.rate = None;
    }

    /// Note un échec ; sa date reste celle du premier, même si le texte change.
    pub fn ratee(&mut self, a: SystemTime, r: Rate) {
        if r == Rate::Muet {
            self.debut.get_or_insert(a);
            self.silences.retain(|x| recente(*x, a));
            if self.silences.len() >= ENTREES {
                self.silences.pop_front();
            }
            self.silences.push_back(a);
        }
        let depuis = match &self.rate {
            Some((d, avant)) if std::mem::discriminant(avant) == std::mem::discriminant(&r) => *d,
            _ => a,
        };
        self.rate = Some((depuis, r));
    }

    /// Médiane, pire et état des dernières 24 heures.
    pub fn resume(&self) -> Resume {
        self.resume_a(SystemTime::now())
    }

    fn resume_a(&self, maintenant: SystemTime) -> Resume {
        let gardees = || {
            let m = self.mesures.iter();
            m.filter(|m| recente(m.a, maintenant))
        };
        let ecritures: Vec<_> = gardees().map(|m| m.ecriture).collect();
        let lectures: Vec<_> = gardees().map(|m| m.lecture).collect();
        let silences = self.silences.iter();
        let silences: Vec<_> = silences.filter(|a| recente(**a, maintenant)).collect();
        let abandon = (!silences.is_empty()).then_some(self.abandon);
        let pire = gardees().map(|m| m.pire).chain(abandon).max();
        let mediane = (!ecritures.is_empty()).then(|| milieu(ecritures));
        let etat = match &self.rate {
            Some((depuis, Rate::Muet)) => EtatDisque::Muet { depuis: *depuis },
            Some((depuis, Rate::Autre(e))) => EtatDisque::Autre {
                depuis: *depuis,
                quoi: e.clone(),
            },
            None if self.travail && mediane.is_some_and(|m| m > LENT) => EtatDisque::Lent,
            None if !self.travail && self.ici => EtatDisque::MemeMachine,
            None => EtatDisque::Bon,
        };
        let couvert = self
            .debut
            .map(|d| maintenant.duration_since(d).unwrap_or_default());
        Resume {
            mediane,
            pire,
            lecture: (!lectures.is_empty()).then(|| milieu(lectures)),
            directe: gardees().all(|m| m.directe),
            silences: silences.last().map(|a| (silences.len(), **a)),
            depuis: couvert.filter(|c| *c < HISTOIRE),
            etat,
        }
    }
}

fn recente(a: SystemTime, maintenant: SystemTime) -> bool {
    maintenant.duration_since(a).unwrap_or_default() < HISTOIRE
}

/// Ce qu'on mesure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cible {
    /// Dossier du disque.
    pub dossier: PathBuf,
    /// Dépôt qui doit y être ; `None` : le disque de Ruche.
    pub depot: Option<String>,
    /// C'est ce disque du réseau, et pas un dossier.
    pub distant: Option<Name>,
}

/// Lance une mesure. Le futur ne finit qu'une fois le processus mort ; le
/// canal demande de le tuer.
pub type Sonde = Box<
    dyn Fn(Cible, oneshot::Receiver<()>) -> BoxFuture<'static, Result<Mesure, String>>
        + Send
        + Sync,
>;

/// `ruche __mesure`, par ce programme ; un disque du réseau, par `coffre`.
pub fn sonde_processus(programme: PathBuf, coffre: Weak<service::Coffre>) -> Sonde {
    Box::new(move |cible, tuer| match cible.distant.clone() {
        None => Box::pin(lancer(programme.clone(), cible, tuer)),
        Some(nom) => Box::pin(sonder_distant(coffre.clone(), nom, tuer)),
    })
}

pub(super) async fn sonder_distant(
    coffre: Weak<service::Coffre>,
    nom: Name,
    tuer: oneshot::Receiver<()>,
) -> Result<Mesure, String> {
    let c = coffre.upgrade().ok_or("Ruche s'arrête")?;
    tokio::select! {
        r = c.sonder_distant(&nom) => r.map_err(|e| e.texte),
        // L'abandonner tue son processus.
        _ = tuer => Err("mesure abandonnée".into()),
    }
}

async fn lancer(
    programme: PathBuf,
    cible: Cible,
    tuer: oneshot::Receiver<()>,
) -> Result<Mesure, String> {
    let rate = |e: io::Error| format!("mesure impossible : {e}");
    let mut enfant = tokio::process::Command::new(programme)
        .arg("__mesure")
        .arg(&cible.dossier)
        .args(&cible.depot)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(rate)?;
    let sortie = enfant.stdout.take();
    let lire = async {
        let mut dit = String::new();
        if let Some(s) = sortie {
            let mut s = s.take(64 << 10);
            s.read_to_string(&mut dit).await.map_err(rate)?;
        }
        enfant.wait().await.map_err(rate)?;
        let lu: Result<Result<Mesure, String>, _> = serde_json::from_str(&dit);
        lu.map_err(|_| "la mesure s'est arrêtée sans répondre".to_owned())?
    };
    tokio::select! {
        r = lire => return r,
        _ = tuer => {}
    }
    // Bloqué dans le noyau, il ne meurt que quand le disque répond.
    let _ = enfant.kill().await;
    Err("mesure abandonnée".into())
}

/// Une mesure lancée, et de quoi la tuer.
type EnCours = (
    JoinHandle<Result<Mesure, String>>,
    Option<oneshot::Sender<()>>,
);

/// Un disque et ses mesures.
struct Un {
    cible: Cible,
    suivi: Suivi,
    /// Mesure pas encore finie.
    cours: Option<EnCours>,
    dernier: Option<Instant>,
}

/// Un disque à montrer.
struct Ligne {
    nom: String,
    /// `vm`, ou la sorte du lieu.
    sorte: &'static str,
    /// Vide si toutes le joignent.
    machine: String,
    travail: bool,
    /// Cette machine y copie sans passer par une autre.
    ici: bool,
    /// `None` : rien à mesurer d'ici.
    cible: Option<Cible>,
}

/// Les disques de cette machine et leurs mesures.
pub struct Mesureur {
    state: Arc<StateNode>,
    /// Dossier des données de Ruche.
    donnees: PathBuf,
    sonde: Sonde,
    abandon: Duration,
    suivis: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<Un>>>>,
    /// Disques dont le numéro de génération dépasse celui de cette machine : elle a été
    /// remontée ailleurs, et l'apprend sans attendre sa prochaine copie.
    depasses: Mutex<BTreeSet<String>>,
}

impl std::fmt::Debug for Mesureur {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mesureur").finish_non_exhaustive()
    }
}

impl Ligne {
    /// Vrai si les copies sont sur la machine qui porte les données.
    fn meme(&self) -> bool {
        !self.travail && self.ici && self.sorte == "vm"
    }

    fn suivi(&self) -> Suivi {
        let mut s = Suivi::new(self.travail, self.meme());
        if self.sorte != "vm" {
            s.abandon = ABANDON_LOIN;
        }
        s
    }
}

impl Mesureur {
    /// Prêt à mesurer ; rien ne tourne avant.
    pub fn new(state: Arc<StateNode>, donnees: PathBuf, sonde: Sonde) -> Self {
        Mesureur {
            state,
            donnees,
            sonde,
            abandon: ABANDON,
            suivis: Mutex::default(),
            depasses: Mutex::default(),
        }
    }

    /// Vrai dès qu'un disque est déclaré : sans lui, rien ne tourne au repos.
    pub fn periodique(&self) -> bool {
        !self.state.read().list(Kind::Disque, None).is_empty()
    }

    /// Mesure toutes les 5 minutes, tant qu'un disque est déclaré ; un disque du réseau,
    /// toutes les heures.
    pub async fn tourner(&self) {
        let mut rythme = tokio::time::interval(RYTHME);
        rythme.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            rythme.tick().await;
            if self.periodique() {
                let lignes = self.lignes();
                let dues = lignes.iter().map(async |l| {
                    if l.sorte == "vm" || self.passe(l, RYTHME_LOIN).await {
                        self.sonder(l, true).await;
                    }
                });
                join_all(dues).await;
            }
        }
    }

    /// Vrai si la dernière mesure est plus vieille que cela, ou s'il n'y en a pas.
    async fn passe(&self, l: &Ligne, rythme: Duration) -> bool {
        let Some(c) = &l.cible else {
            return false;
        };
        let un = self.suivi(l, c);
        let un = un.lock().await;
        // Un peu avant : les deux rythmes ne tombent pas juste ensemble.
        let assez = |t: Instant| t.elapsed() + RYTHME / 2 >= rythme;
        un.cible != *c || un.dernier.is_none_or(assez)
    }

    /// Le disque de Ruche, puis les disques déclarés. Les autres sont oubliés.
    fn lignes(&self) -> Vec<Ligne> {
        let id = self.state.vue().ok().map(|v| v.id);
        let cluster = self.state.en_cluster();
        let state = self.state.read();
        let machine = service::nom_machine(&state, id.unwrap_or_default());
        let mut lignes = vec![Ligne {
            nom: INTERNE.into(),
            sorte: "vm",
            machine: machine.clone(),
            travail: true,
            ici: true,
            cible: Some(Cible {
                dossier: self.donnees.clone(),
                depot: None,
                distant: None,
            }),
        }];
        for v in state.list(Kind::Disque, None) {
            let Object::Disque(d) = &v.value else {
                continue;
            };
            // Seule, la machine peut avoir changé de nom : le disque est ici.
            let ici = !cluster || d.lieu.joint_de(&machine);
            let depot = id
                .filter(|_| ici)
                .and_then(|id| service::depot_ecrit(&state, d, id));
            lignes.push(Ligne {
                nom: d.name.to_string(),
                sorte: d.lieu.sorte(),
                machine: d.lieu.machine().map(Name::to_string).unwrap_or_default(),
                travail: false,
                ici,
                cible: depot.map(|depot| Cible {
                    dossier: service::lieu(d).0,
                    depot: Some(depot),
                    distant: d.lieu.machine().is_none().then(|| d.name.clone()),
                }),
            });
        }
        drop(state);
        self.oublier(&lignes);
        lignes
    }

    /// Oublie les disques qui ne sont plus là, sauf ceux dont une mesure vit encore :
    /// déclarés de nouveau, ils en recevraient une seconde.
    fn oublier(&self, lignes: &[Ligne]) {
        let en_cours = |u: &tokio::sync::Mutex<Un>| {
            u.try_lock().map_or(true, |u| {
                u.cours.as_ref().is_some_and(|(t, _)| !t.is_finished())
            })
        };
        let mut tous = self.suivis.lock().unwrap_or_else(|e| e.into_inner());
        tous.retain(|nom, u| lignes.iter().any(|l| l.nom == *nom) || en_cours(u));
        let mut depasses = self.depasses.lock().unwrap_or_else(|e| e.into_inner());
        depasses.retain(|nom| lignes.iter().any(|l| l.nom == *nom));
    }

    /// Le suivi d'un disque, neuf si le disque a changé de place.
    fn suivi(&self, l: &Ligne, cible: &Cible) -> Arc<tokio::sync::Mutex<Un>> {
        let neuf = || Un {
            cible: cible.clone(),
            suivi: l.suivi(),
            cours: None,
            dernier: None,
        };
        let mut tous = self.suivis.lock().unwrap_or_else(|e| e.into_inner());
        let un = tous
            .entry(l.nom.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(neuf())));
        un.clone()
    }

    /// Mesure un disque, sauf si sa mesure abandonnée vit encore. `force` :
    /// même si la dernière est toute fraîche.
    async fn sonder(&self, l: &Ligne, force: bool) {
        let Some(cible) = &l.cible else {
            return;
        };
        let un = self.suivi(l, cible);
        let mut un = un.lock().await;
        if un.cours.as_ref().is_some_and(|(t, _)| !t.is_finished()) {
            return;
        }
        if un.cible != *cible {
            un.cible = cible.clone();
            un.suivi = l.suivi();
            un.dernier = None;
        }
        if !force && un.dernier.is_some_and(|t| t.elapsed() < FRAICHE) {
            return;
        }
        let (tuer, ordre) = oneshot::channel();
        let tache = tokio::spawn((self.sonde)(cible.clone(), ordre));
        // Gardée avant d'attendre : un appel abandonné ne l'oublie pas.
        let (tache, _) = un.cours.insert((tache, Some(tuer)));
        let abandon = match l.sorte {
            "vm" => self.abandon,
            _ => self.abandon.max(ABANDON_LOIN),
        };
        match tokio::time::timeout(abandon, tache).await {
            Ok(r) => {
                un.cours = None;
                match r.unwrap_or_else(|e| Err(e.to_string())) {
                    Ok(m) => {
                        self.comparer(&l.nom, m.generation);
                        un.suivi.reussie(m);
                    }
                    Err(e) => un.suivi.ratee(SystemTime::now(), Rate::Autre(e)),
                }
            }
            Err(_) => {
                if let Some(tuer) = un.cours.as_mut().and_then(|(_, t)| t.take()) {
                    let _ = tuer.send(());
                }
                un.suivi.ratee(SystemTime::now(), Rate::Muet);
            }
        }
        un.dernier = Some(Instant::now());
    }

    fn comparer(&self, disque: &str, sur_disque: Option<u64>) {
        let ici = service::generation(&self.state.read());
        let depasse = sur_disque.is_some_and(|n| n > ici);
        let mut tous = self.depasses.lock().unwrap_or_else(|e| e.into_inner());
        let neuf = match depasse {
            true => tous.insert(disque.to_owned()),
            false => {
                tous.remove(disque);
                false
            }
        };
        if neuf {
            ruche_journal::warn!(
                "disque « {disque} » : ses copies ont été remontées ailleurs, sur un autre serveur ; éteignez celui-ci"
            );
        }
    }

    /// Tous les disques. Sans mesures régulières, ou avant la première, mesure.
    async fn liste(&self) -> Value {
        let lignes = self.lignes();
        let periodique = self.periodique();
        let a_mesurer = lignes.iter().map(async |l| {
            let jamais = match &l.cible {
                Some(c) => self
                    .suivi(l, c)
                    .try_lock()
                    .is_ok_and(|u| u.dernier.is_none() || u.cible != *c),
                None => false,
            };
            if !periodique || jamais {
                self.sonder(l, false).await;
            }
        });
        join_all(a_mesurer).await;
        self.document(&lignes).await
    }

    /// Mesure un disque tout de suite ; `None` s'il n'existe pas.
    async fn mesurer_un(&self, nom: &str) -> Option<Value> {
        let l = self.lignes().into_iter().find(|l| l.nom == nom)?;
        self.sonder(&l, true).await;
        Some(self.document(std::slice::from_ref(&l)).await)
    }

    async fn document(&self, lignes: &[Ligne]) -> Value {
        let mut disques = Vec::new();
        for l in lignes {
            disques.push(self.montrer(l).await);
        }
        json!({
            "disques": disques,
            "periodique": self.periodique(),
        })
    }

    /// Une ligne et ce qu'elle a à signaler.
    async fn montrer(&self, l: &Ligne) -> Value {
        let mut v = json!({
            "nom": l.nom,
            "type": l.sorte,
            "machine": l.machine,
            "usage": if l.travail { "travail" } else { "sauvegarde" },
            "ecriture_ms": null,
            "pire_ms": null,
            "lecture_ms": null,
            "lecture_directe": null,
            "libre": null,
            "mesure_a": null,
            "depuis_s": null,
        });
        let meme = l.meme();
        let (etat, signe, mut remarques) = match &l.cible {
            None if !l.ici => ("distant", "-", vec![format!("mesuré sur {}", l.machine)]),
            None => {
                let quoi = "pas encore de copie ici (disque neuf, ou accepté depuis la dernière) : mesuré après la prochaine";
                ("attente", "-", vec![quoi.to_owned()])
            }
            Some(c) => {
                let un = self.suivi(l, c);
                let un = un.lock().await;
                let r = un.suivi.resume();
                let dernier = un.suivi.mesures.back();
                v["depuis_s"] = json!(r.depuis.map(|d| d.as_secs()));
                let repond = !matches!(r.etat, EtatDisque::Muet { .. } | EtatDisque::Autre { .. });
                if let Some(m) = dernier.filter(|_| repond) {
                    v["ecriture_ms"] = en_ms(r.mediane);
                    v["pire_ms"] = en_ms(r.pire);
                    v["lecture_ms"] = en_ms(r.lecture);
                    v["lecture_directe"] = json!(r.directe);
                    v["libre"] = json!(m.libre);
                    let a = m.a.duration_since(SystemTime::UNIX_EPOCH);
                    v["mesure_a"] = json!(a.unwrap_or_default().as_secs());
                }
                let (etat, mut signe, mut remarques) = dire(&r, meme);
                if let Some(m) = dernier.filter(|_| repond) {
                    let alertes = self.alertes(c, m);
                    if !alertes.is_empty() {
                        signe = "⚠";
                    }
                    remarques.extend(alertes);
                }
                (etat, signe, remarques)
            }
        };
        if l.sorte == "nfs" {
            remarques.push(
                "pas d'effacement différé : un pirate qui tient cette machine peut y détruire les copies"
                    .to_owned(),
            );
        }
        v["etat"] = json!(etat);
        v["signe"] = json!(signe);
        v["remarques"] = json!(remarques);
        v
    }

    /// Plein à plus de 90 %, ou `ruche.cle` d'avant un `ruche rekey`.
    fn alertes(&self, c: &Cible, m: &Mesure) -> Vec<String> {
        let mut alertes = Vec::new();
        if let (Some(libre), Some(occupe)) = (m.libre, m.occupe)
            && pris_a_plus_de(90, libre, occupe.saturating_add(libre))
        {
            alertes.push("plein à plus de 90 %".to_owned());
        }
        if let Some(g) = &m.garanties {
            alertes.extend(peser(g));
        }
        if self.cle_ancienne(c, m) {
            alertes.push(
                "`ruche.cle` pas à jour : gardez les anciennes parts jusqu'à la prochaine copie"
                    .to_owned(),
            );
        }
        alertes
    }

    fn cle_ancienne(&self, c: &Cible, m: &Mesure) -> bool {
        let (Some(depot), Some(lue), Ok(vue)) = (&c.depot, &m.cle, self.state.vue()) else {
            return false;
        };
        // Après `cle --renouveler`, l'ancien dépôt garde son ancienne clé.
        let Some(numero) = keyring::numero_copie(&self.state, vue.id) else {
            return false;
        };
        if *depot != format!("machine-{}-{numero}", vue.id) {
            return false;
        }
        keyring::copie_enveloppee(&self.state, vue.id)
            .is_some_and(|k| cle::fichier(&k, vue.id) != lue.as_bytes())
    }
}

/// Ce qui laisserait un pirate effacer les copies d'un stockage S3, ou ce qu'on n'a pas pu
/// savoir.
fn peser(g: &Garanties) -> Vec<String> {
    let mut dits = Vec::new();
    match g.versions {
        // Le reste n'y change rien.
        Some(false) => {
            return vec![
                "versionnage absent du seau : qui a la clé peut effacer les copies pour de bon"
                    .to_owned(),
            ];
        }
        Some(true) => {}
        None => dits.push(
            "versionnage du seau inconnu : donnez à la clé `s3:GetBucketVersioning`, ou regardez-le vous-même"
                .to_owned(),
        ),
    }
    match &g.efface {
        Ok(false) => {}
        Ok(true) => dits.push(
            "la clé peut effacer aussi les anciennes versions : retirez-lui `s3:DeleteObjectVersion`"
                .to_owned(),
        ),
        Err(e) => dits.push(format!(
            "pas vérifié si la clé peut effacer les anciennes versions, parce que : {e}"
        )),
    }
    dits
}

fn en_ms(d: Option<Duration>) -> Value {
    json!(d.map(|d| (d.as_secs_f64() * 1e5).round() / 100.0))
}

/// Temps passé : « 12 min », « 5 h ».
fn age(a: SystemTime) -> String {
    match a.elapsed().unwrap_or_default().as_secs() / 60 {
        min @ 0..120 => format!("{min} min"),
        min => format!("{} h", min / 60),
    }
}

/// L'état en mots : son code, son signe et ce qu'il faut dire.
fn dire(r: &Resume, meme: bool) -> (&'static str, &'static str, Vec<String>) {
    let (etat, signe, mut remarques) = match &r.etat {
        EtatDisque::Bon => ("bon", "✓", vec![]),
        EtatDisque::MemeMachine => ("meme-machine", "✓", vec![]),
        EtatDisque::Lent => ("lent", "⚠", vec!["lent pour une base".to_owned()]),
        EtatDisque::Muet { depuis } => {
            let quoi = format!("ne répond plus depuis {}", age(*depuis));
            ("muet", "✗", vec![quoi])
        }
        EtatDisque::Autre { depuis, quoi } => {
            let quoi = format!("{quoi}, depuis {}", age(*depuis));
            ("erreur", "✗", vec![quoi])
        }
    };
    let mut signe = signe;
    if let Some((n, dernier)) = r.silences.filter(|_| signe != "✗") {
        signe = "⚠";
        let quoi = match n {
            1 => "n'a pas répondu à une mesure".to_owned(),
            n => format!("n'a pas répondu à {n} mesures en 24 h, la dernière"),
        };
        remarques.push(format!("{quoi} il y a {}", age(dernier)));
    }
    if meme && signe != "✗" {
        remarques.push("même machine que les données".to_owned());
    }
    (etat, signe, remarques)
}

impl Disques for Mesureur {
    fn lister(&self) -> BoxFuture<'_, Value> {
        Box::pin(self.liste())
    }

    fn mesurer<'a>(&'a self, nom: &'a Name) -> BoxFuture<'a, Option<Value>> {
        Box::pin(self.mesurer_un(nom.as_str()))
    }

    fn remplacee(&self) -> bool {
        let depasses = self.depasses.lock().unwrap_or_else(|e| e.into_inner());
        !depasses.is_empty()
    }
}

#[cfg(test)]
#[path = "mesure_tests.rs"]
mod tests;
