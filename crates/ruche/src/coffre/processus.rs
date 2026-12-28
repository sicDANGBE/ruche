//! `ruche __coffre` : le processus qui lit les volumes et écrit les copies.
//!
//! Le démon le lance pour une seule copie. Son entrée standard est une paire
//! de sockets ; sa sortie standard, s'il y a un export, est le bout de lecture
//! du tube où l'export écrit. Chaque trame est une taille, puis du postcard :
//!
//! ```text
//! démon                       processus
//!  Mission (sans secret)  →   se met à part, vérifie et ouvre le disque
//!                         ←   Disque, puis il s'enferme
//!  Ouvrir (mot de passe)  →   ouvre ou crée le dépôt
//!                         ←   Pret
//!  Copier                 →   copie
//!  Export (son résultat)  →   avant l'instantané : raté, rien n'est gardé
//!                         ←   Fini ou Echec
//! ```
//!
//! Le mot de passe n'arrive qu'une fois le processus enfermé. Si la paire se
//! ferme, le démon est mort ou n'en veut plus : le processus s'arrête.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant, SystemTime};

use ruche_coffre::{Choix, CoffreError, Copie, Depot, Dossier, Instantane, Origine, Support};
use ruche_runtime::coffre::{DEPOT, VOLUMES, Vue, enfermer, preparer, tube};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use super::{Echec, cle};

/// Numéro de génération, à la racine du dépôt.
pub const GENERATION: &str = "ruche.generation";
/// Nom de l'export dans la copie.
const EXPORT: &str = "export";
/// Trame la plus longue : un instantané et ses listes bornées.
const TRAME: usize = 4 << 20;
/// Un export fini rend le tube : au-delà, un de ses programmes le garde.
const TUBE_RENDU: Duration = Duration::from_secs(10);
/// Rythme auquel un export muet est surveillé.
const VEILLE: Duration = Duration::from_millis(250);

/// Première trame : de quoi préparer l'enfermement. Aucun secret.
#[derive(Debug, Serialize, Deserialize)]
pub struct Mission {
    /// Cgroup à rejoindre.
    pub cgroup: Option<PathBuf>,
    /// Disque de destination.
    pub disque: Disque,
    /// Nom et dossier des volumes à montrer.
    pub volumes: Vec<(String, PathBuf)>,
}

/// Où écrire, et à quoi reconnaître que c'est le bon disque.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Disque {
    /// Nom de l'objet, pour les messages.
    pub nom: String,
    /// Son dossier.
    pub dossier: PathBuf,
    /// Dépôt voulu, dans ce dossier.
    pub depot: String,
    /// Un dépôt y a déjà été écrit : il doit y être.
    pub connu: bool,
    /// Dépôt d'avant un changement de clé : il prouve que c'est le bon disque.
    pub precedent: Option<String>,
    /// Quelqu'un a confirmé ce dossier.
    pub accepte: bool,
}

/// Ordres du démon.
#[derive(Debug, Serialize, Deserialize)]
pub enum Ordre {
    /// Ouvrir le dépôt, ou le créer.
    Ouvrir(Ouvrir),
    /// Copier un service.
    Copier(Copier),
    /// L'export est fini ; l'erreur dit pourquoi il ne vaut rien.
    Export(Result<(), String>),
}

/// De quoi ouvrir le dépôt.
#[derive(Serialize, Deserialize)]
pub struct Ouvrir {
    /// Mot de passe du dépôt, effacé de la mémoire après usage.
    pub mot_de_passe: String,
    /// Contenu voulu de `ruche.cle`.
    pub cle: Vec<u8>,
    /// Génération de l'état.
    pub generation: u64,
    /// Identité du dépôt déjà écrit sur ce disque.
    pub attendu: Option<String>,
}

impl Drop for Ouvrir {
    fn drop(&mut self) {
        self.mot_de_passe.zeroize();
    }
}

impl std::fmt::Debug for Ouvrir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ouvrir")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Ce qu'il faut copier.
#[derive(Debug, Serialize, Deserialize)]
pub struct Copier {
    /// Machine d'où viennent les données.
    pub machine: String,
    /// `projet/service`.
    pub service: String,
    /// Copier l'export, et pas les volumes.
    pub export: bool,
    /// `dossiers` du service.
    pub dossiers: Vec<String>,
    /// `exclure` du service.
    pub exclure: Vec<String>,
    /// Début de la plage d'uid du projet.
    pub base_uid: u32,
}

/// Réponses du processus.
#[derive(Debug, Serialize, Deserialize)]
pub enum Nouvelle {
    /// Le disque est là et répond.
    Disque,
    /// Le dépôt est ouvert ; son identité.
    Pret(String),
    /// La copie est écrite.
    Fini(Box<Instantane>),
    /// Elle ne l'est pas.
    Echec(Echec),
}

/// Trame prête à écrire. Effacée après usage : elle porte peut-être un secret.
pub fn trame<T: Serialize>(v: &T) -> io::Result<Zeroizing<Vec<u8>>> {
    // Assez grand pour qu'un ordre ne laisse pas de copie en s'étendant.
    let debut = Vec::with_capacity(64 << 10);
    let corps = postcard::to_extend(v, debut).map_err(io::Error::other)?;
    let corps = Zeroizing::new(corps);
    let mut t = Zeroizing::new(Vec::with_capacity(corps.len() + 4));
    t.extend_from_slice(&taille(corps.len())?.to_be_bytes());
    t.extend_from_slice(&corps);
    Ok(t)
}

fn taille(n: usize) -> io::Result<u32> {
    match u32::try_from(n) {
        Ok(t) if n <= TRAME => Ok(t),
        _ => Err(io::Error::other("trame trop longue")),
    }
}

/// Taille annoncée, vérifiée.
pub fn longueur(t: [u8; 4]) -> io::Result<usize> {
    let n = u32::from_be_bytes(t);
    taille(n as usize).map(|n| n as usize)
}

/// Contenu d'une trame.
pub fn decoder<T: DeserializeOwned>(corps: &[u8]) -> io::Result<T> {
    postcard::from_bytes(corps).map_err(io::Error::other)
}

fn lire<T: DeserializeOwned>(mut canal: &UnixStream) -> io::Result<T> {
    let mut t = [0u8; 4];
    canal.read_exact(&mut t)?;
    let mut corps = Zeroizing::new(vec![0u8; longueur(t)?]);
    canal.read_exact(&mut corps)?;
    decoder(&corps)
}

fn dire(mut canal: &UnixStream, n: &Nouvelle) -> Result<(), Echec> {
    let t = trame(n).and_then(|t| canal.write_all(&t));
    t.map_err(interne)
}

fn interne(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1723", format!("processus de sauvegarde : {e}"))
}

/// Point d'entrée de `ruche __coffre`.
pub fn coffre_main() -> ExitCode {
    let canal = match io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => UnixStream::from(fd),
        Err(_) => return ExitCode::FAILURE,
    };
    match mener(&canal) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = dire(&canal, &Nouvelle::Echec(e));
            ExitCode::FAILURE
        }
    }
}

fn mener(canal: &UnixStream) -> Result<(), Echec> {
    let m: Mission = lire(canal).map_err(interne)?;
    preparer(m.cgroup.as_deref()).map_err(interne)?;
    let a_part: Vec<PathBuf> = m.volumes.iter().map(|(_, p)| p.clone()).collect();
    let depot = m.disque.ouvrir(&a_part)?;
    let noms = m.volumes.iter();
    let place = Place {
        nom: m.disque.nom.clone(),
        depot: DEPOT.into(),
        volumes: noms
            .map(|(n, _)| (n.clone(), Path::new(VOLUMES).join(n)))
            .collect(),
        tube: tube().ok(),
        coupe: || std::process::exit(1),
    };
    let vue = Vue {
        depot,
        volumes: m.volumes,
    };
    enfermer(vue).map_err(interne)?;
    servir(canal, place)
}

impl Disque {
    /// Vérifie que c'est le bon disque et ouvre le dossier du dépôt, créé au
    /// besoin. N'écrit rien avant d'en être sûr. `donnees` : ce qu'on copie, qui
    /// ne doit pas être sur le même disque sans accord.
    pub fn ouvrir(&self, donnees: &[PathBuf]) -> Result<OwnedFd, Echec> {
        let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
        let injoignable = |e: rustix::io::Errno| {
            let ou = self.dossier.display();
            Echec::new(
                "R1720",
                format!("disque « {} » introuvable : {ou} : {e}", self.nom),
            )
        };
        let racine = rustix::fs::open(&self.dossier, flags, Mode::empty()).map_err(injoignable)?;
        if disque_present(&racine, &self.depot).map_err(injoignable)? {
            return self.dans(&racine);
        }
        let precedent = match &self.precedent {
            Some(p) => disque_present(&racine, p).map_err(injoignable)?,
            None => false,
        };
        if self.connu || (self.precedent.is_some() && !precedent) {
            return Err(self.mauvais());
        }
        if !precedent && !self.accepte {
            let ici = rustix::fs::fstat(&racine).map_err(injoignable)?.st_dev;
            let autres = donnees.iter().map(PathBuf::as_path);
            let meme = std::iter::once(Path::new("/"))
                .chain(autres)
                .any(|p| rustix::fs::stat(p).is_ok_and(|s| s.st_dev == ici));
            if meme {
                return Err(Echec::new(
                    "R1721",
                    format!(
                        "{} est sur le même disque que le système ou les données : le disque « {} » n'est sans doute pas monté",
                        self.dossier.display(),
                        self.nom
                    ),
                ));
            }
        }
        match rustix::fs::mkdirat(&racine, &self.depot, Mode::RWXU) {
            Ok(()) => {
                let _ = rustix::fs::fsync(&racine);
            }
            Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(injoignable(e)),
        }
        self.dans(&racine)
    }

    fn dans(&self, racine: &OwnedFd) -> Result<OwnedFd, Echec> {
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC;
        rustix::fs::openat(racine, &self.depot, flags, Mode::empty())
            .map_err(|e| Echec::new("R1720", format!("{} : {e}", self.dossier.display())))
    }

    fn mauvais(&self) -> Echec {
        mauvais_disque(&self.nom)
    }
}

fn mauvais_disque(nom: &str) -> Echec {
    Echec::new("R1703", format!("ce n'est pas le disque « {nom} »"))
}

/// Vrai si `racine` contient le dépôt `nom`. Son identité est chiffrée : elle ne
/// se vérifie qu'une fois le dépôt ouvert.
pub(super) fn disque_present(racine: &OwnedFd, nom: &str) -> rustix::io::Result<bool> {
    let config = Path::new(nom).join("config");
    match rustix::fs::statat(racine, &config, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => Ok(FileType::from_raw_mode(s.st_mode).is_file()),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Ce que [`servir`] a sous la main.
pub struct Place {
    /// Nom du disque, pour les messages.
    pub nom: String,
    /// Dossier du dépôt.
    pub depot: PathBuf,
    /// Volumes.
    pub volumes: Vec<(String, PathBuf)>,
    /// Bout de lecture du tube de l'export.
    pub tube: Option<OwnedFd>,
    /// Le démon ne répond plus.
    pub coupe: fn(),
}

/// Ouvre le dépôt, copie, et rend compte.
pub fn servir(canal: &UnixStream, mut place: Place) -> Result<(), Echec> {
    dire(canal, &Nouvelle::Disque)?;
    let Ordre::Ouvrir(ouvrir) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let mut depot = ouvrir_depot(&place, &ouvrir)?;
    drop(ouvrir);
    dire(canal, &Nouvelle::Pret(depot.id().to_owned()))?;
    let Ordre::Copier(c) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let ecoute = canal.try_clone().map_err(interne)?;
    let coupe = place.coupe;
    let (tx, verdict) = channel();
    std::thread::spawn(move || {
        while let Ok(Ordre::Export(v)) = lire(&ecoute) {
            let _ = tx.send(v);
        }
        coupe();
    });
    let fini = copier(&mut depot, &mut place, &c, verdict)?;
    dire(canal, &Nouvelle::Fini(Box::new(fini)))
}

/// Ouvre le dépôt ou le crée, puis met à jour nos deux fichiers. Rien n'est
/// écrit dans un dépôt qui n'est pas le nôtre.
fn ouvrir_depot(place: &Place, o: &Ouvrir) -> Result<Depot, Echec> {
    let rate = |e: io::Error| Echec::new("R1723", format!("disque « {} » : {e}", place.nom));
    let support = Arc::new(Dossier::ouvrir(&place.depot).map_err(rate)?);
    let ouvert = match Depot::ouvrir(support.clone(), &o.mot_de_passe) {
        Err(CoffreError::Absent) if o.attendu.is_none() => {
            Depot::creer(support.clone(), &o.mot_de_passe)
        }
        r => r,
    };
    let depot = match ouvert {
        Ok(d) => d,
        Err(CoffreError::Absent | CoffreError::MotDePasse) => {
            return Err(mauvais_disque(&place.nom));
        }
        Err(e) => return Err(echec_depot(&e)),
    };
    if o.attendu.as_ref().is_some_and(|id| id != depot.id()) {
        return Err(mauvais_disque(&place.nom));
    }
    let lu = lire_petit(&support, GENERATION).map_err(rate)?;
    let texte = lu.as_deref().map(String::from_utf8_lossy);
    let sur_disque = match texte.as_deref().map(|t| t.trim().parse::<u64>()) {
        None => 0,
        Some(Ok(n)) => n,
        Some(Err(_)) => {
            return Err(Echec::new(
                "R1713",
                format!("`{GENERATION}` illisible sur le disque « {} »", place.nom),
            ));
        }
    };
    if sur_disque > o.generation {
        return Err(Echec::new(
            "R1713",
            format!(
                "les copies du disque « {} » sont à la génération {sur_disque}, cette machine à la {} : elles ont été restaurées ailleurs",
                place.nom, o.generation
            ),
        ));
    }
    if lu.is_none() || sur_disque != o.generation {
        let n = format!("{}\n", o.generation);
        support.ecrire(GENERATION, n.as_bytes()).map_err(rate)?;
    }
    if lire_petit(&support, cle::FICHIER).map_err(rate)?.as_deref() != Some(&o.cle[..]) {
        support.ecrire(cle::FICHIER, &o.cle).map_err(rate)?;
    }
    Ok(depot)
}

/// Un de nos fichiers ; trop long, il n'est pas de nous.
fn lire_petit(s: &Dossier, nom: &str) -> io::Result<Option<Vec<u8>>> {
    match s.lire_tout(nom, 4 << 10) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => Ok(Some(vec![0xff])),
        Err(e) => Err(e),
    }
}

fn echec_depot(e: &CoffreError) -> Echec {
    Echec::new("R1723", e.to_string())
}

fn copier(
    depot: &mut Depot,
    place: &mut Place,
    c: &Copier,
    verdict: Receiver<Result<(), String>>,
) -> Result<Instantane, Echec> {
    let rate = |e: CoffreError| echec_depot(&e);
    let origine = Origine {
        machine: c.machine.clone(),
        service: c.service.clone(),
        date: SystemTime::now(),
    };
    let mut copie = Copie::commencer(depot, origine).map_err(rate)?;
    let fait = if c.export {
        match place.tube.take() {
            Some(t) => copie.flux(EXPORT, Flux::new(t, verdict)).map(drop),
            None => return Err(interne("tube de l'export absent")),
        }
    } else {
        copier_volumes(&mut copie, place, c)
    };
    match fait {
        Ok(()) => copie.finir().map_err(rate),
        Err(e) => {
            copie.abandonner();
            Err(rate(e))
        }
    }
}

fn copier_volumes(copie: &mut Copie<'_>, place: &Place, c: &Copier) -> Result<(), CoffreError> {
    let choix = Choix {
        dossiers: c.dossiers.clone(),
        exclure: c.exclure.clone(),
        base_uid: c.base_uid,
    };
    for (nom, chemin) in &place.volumes {
        let racine = File::open(chemin).map_err(|cause| CoffreError::Lecture {
            fichier: nom.clone(),
            cause,
        })?;
        copie.dossier(racine.into(), nom, &choix)?;
    }
    Ok(())
}

/// Sortie d'un export. Elle ne finit bien que si la commande a réussi : une
/// fin de tube ne suffit pas, un programme tué en laisse une aussi.
struct Flux {
    tube: File,
    verdict: Receiver<Result<(), String>>,
    /// La commande a réussi : le tube doit se fermer avant cette heure.
    jusqua: Option<Instant>,
}

impl Flux {
    fn new(tube: OwnedFd, verdict: Receiver<Result<(), String>>) -> Self {
        Flux {
            tube: tube.into(),
            verdict,
            jusqua: None,
        }
    }

    fn juger(&mut self, v: Result<(), String>) -> io::Result<()> {
        self.jusqua = Some(Instant::now() + TUBE_RENDU);
        v.map_err(io::Error::other)
    }
}

impl Read for Flux {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let coupe = || io::Error::other("copie interrompue");
        loop {
            if self.jusqua.is_none() {
                match self.verdict.try_recv() {
                    Ok(v) => self.juger(v)?,
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => return Err(coupe()),
                }
            }
            let mut fds = [PollFd::new(&self.tube, PollFlags::IN)];
            let veille = rustix::time::Timespec {
                tv_sec: 0,
                tv_nsec: VEILLE.as_nanos() as i64,
            };
            match poll(&mut fds, Some(&veille)) {
                Ok(0) if self.jusqua.is_some_and(|t| Instant::now() >= t) => {
                    return Err(io::Error::other(
                        "la commande d'export a fini, mais un programme qu'elle a lancé tient encore sa sortie",
                    ));
                }
                Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                Ok(_) => {}
                Err(e) => return Err(e.into()),
            }
            let n = self.tube.read(buf)?;
            if n > 0 {
                if self.jusqua.is_some() {
                    self.jusqua = Some(Instant::now() + TUBE_RENDU);
                }
                return Ok(n);
            }
            // Le tube est fermé ; reste à savoir comment la commande a fini.
            if self.jusqua.is_none() {
                let v = self.verdict.recv().map_err(|_| coupe())?;
                self.juger(v)?;
            }
            return Ok(0);
        }
    }
}
