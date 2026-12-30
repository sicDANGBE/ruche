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
//!  Copier                 →   copie ; volumes : Lu une fois tout lu
//!  Verdict                →   avant l'instantané : refusé, rien n'est gardé
//!                         ←   Fini ou Echec
//! ```
//!
//! Le verdict dit comment la commande d'export a fini, ou si le service est
//! resté arrêté comme prévu. Dès Disque, des Avance disent que le disque de
//! destination répond ([`super::veille`]).
//!
//! Pour le ménage, Menage remplace Copier, et la réponse aussi. De même Soigner, pendant
//! lequel le processus demande ce qui lui manque (Cherche). Relire, lui, suit Disque : il
//! n'a pas de clé.
//!
//! Pour relire une copie ([`Usage`]), après Disque : Cle donne `ruche.cle`, puis,
//! après Pret, viennent les ordres de [`super::lecture`].
//!
//! Si le disque est un stockage S3 ([`super::s3`]), sa clé d'accès suit la mission, et le
//! processus ne la lit qu'une fois enfermé ; il ne joint le stockage qu'ensuite.
//!
//! Le mot de passe n'arrive qu'une fois le processus enfermé. Si la paire se
//! ferme, le démon est mort ou n'en veut plus : le processus s'arrête.

use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ruche_coffre::{
    Choix, CoffreError, Copie, Depot, Instantane, Jeton, NonCopie, Origine, Support,
};
use ruche_runtime::coffre::{CACHE, DEPOT, VOLUMES, Vue, enfermer, filtrer, preparer, tube};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use super::generation::{self, Lue};
use super::nfs::{self, Distant};
use super::s3::{Attente, Ouvert};
use super::service::nom_depot;
use super::veille::{Battement, Surveille};
use super::{Echec, cle, lecture, menage, mesure, recevoir, relecture};

/// Numéro de génération, à la racine du dépôt.
pub const GENERATION: &str = "ruche.generation";
/// Nom de l'export dans la copie.
pub(super) const EXPORT: &str = "export";
/// Trame la plus longue : un instantané et ses listes bornées.
const TRAME: usize = 4 << 20;
/// Dépôts dits au plus : chaque `cle --renouveler` en ajoute un.
const PRESENTS: usize = 1000;
/// Plus grand numéro de dépôt suivi.
const NUMERO_MAX: u64 = 1_000_000;
/// Rythme auquel un export muet est surveillé.
const VEILLE: Duration = Duration::from_millis(250);

/// Ce que le processus vient faire : ses droits en dépendent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Usage {
    /// Copier. Le dépôt est créé au besoin.
    Copier,
    /// Retirer les vieilles copies d'un dépôt déjà écrit.
    Menage,
    /// Remettre dans un dépôt déjà écrit ce qui ne s'y lit plus.
    Soigner,
    /// Comparer les fichiers d'un dépôt à leur nom, sans sa clé.
    Relire,
    /// Relire un dépôt, sans rien y changer.
    Lire,
    /// De même, pour un essai de restauration, qui cède à tout le reste.
    Essayer,
    /// Relire un dépôt, et rendre une copie dans des volumes neufs.
    Rendre,
    /// De même, pour un essai de restauration.
    RendreAPart,
    /// Relire un dépôt, et finir de rendre une copie à un service qui tourne.
    Suivre,
    /// Dire quels dépôts de cette machine sont sur le disque, sans en ouvrir un.
    Chercher(u64),
    /// Mesurer un disque du réseau, et dire ce qu'il garantit.
    Sonder,
    /// Dire quels dépôts sont sur un disque du réseau, toutes machines ensemble.
    Voir,
    /// Écrire ce numéro de génération dans les dépôts d'une machine, sur un disque du réseau.
    Marquer(Marque),
    /// Tenir le dépôt d'une autre machine, qui y vient pour cela.
    Recevoir(But),
}

/// Numéro de génération à écrire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marque {
    /// À qui sont les dépôts.
    pub machine: u64,
    /// Seulement à la place de celui-ci.
    pub de: Option<u64>,
    /// Le numéro.
    pub vers: u64,
}

impl Marque {
    /// S'il faut l'écrire dans un dépôt qui porte celui-ci ; rien si un autre serveur l'a
    /// repris.
    pub(super) fn ecrire(&self, ici: Lue) -> Option<bool> {
        match (ici, self.de) {
            // Personne n'a pu aller si loin : le numéro est faux, il est refait.
            (Lue::Numero(n), None) if !generation::plausible(n, self.vers) => Some(true),
            (Lue::Numero(n), de) if n > de.unwrap_or(self.vers) => None,
            (Lue::Numero(n), Some(de)) => Some(n == de),
            (Lue::Numero(n), None) => Some(n != self.vers),
            (_, de) => Some(de.is_none()),
        }
    }
}

/// Un dépôt vu sur un disque du réseau.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vu {
    /// Machine qui l'a écrit.
    pub machine: u64,
    /// Son numéro.
    pub numero: u64,
    /// Quand son `ruche.cle` a été écrit.
    pub servait: Option<u64>,
    /// Son numéro de génération.
    pub generation: Lue,
}

/// Ce qu'une machine vient faire dans le dépôt qu'une autre tient pour elle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum But {
    /// Copier.
    Copier,
    /// Jeter ses vieilles copies.
    Menage,
    /// Relire.
    Lire,
    /// Relire pour un essai de restauration : cette lecture ne retient rien.
    Essayer,
    /// Relire le dépôt tel qu'il était à cette heure, en secondes Unix.
    Avant(u64),
}

/// Le dépôt est chez une autre machine. Le canal qui y mène suit la mission.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Loin {
    /// Temps laissé à un lien coupé pour revenir.
    pub patience: Duration,
    /// Le dépôt est montré tel qu'il était : rien ne s'y écrit.
    pub fige: bool,
}

/// Règles de qui tient le dépôt d'une autre machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Tenir {
    /// Numéro de cette visite, pour ce démon.
    pub numero: u64,
    /// Part du disque qu'elle peut occuper, en centièmes.
    pub part: u64,
    /// Jours comptés par la corbeille de ce dépôt.
    pub jours: ruche_coffre::Calendrier,
    /// Vider ce qui a fait son temps dans la corbeille.
    pub vider: bool,
}

/// Première trame : de quoi préparer l'enfermement. Aucun secret.
#[derive(Debug, Serialize, Deserialize)]
pub struct Mission {
    /// Ce qu'il vient faire.
    pub usage: Usage,
    /// Cgroup à rejoindre.
    pub cgroup: Option<PathBuf>,
    /// Disque de destination.
    pub disque: Disque,
    /// Nom et dossier des volumes à montrer.
    pub volumes: Vec<(String, PathBuf)>,
    /// Dossiers de Ruche, dont la copie ne doit pas partager le disque.
    pub donnees: Vec<PathBuf>,
    /// Entre deux Avance.
    pub battement: Duration,
    /// Le dépôt est chez une autre machine.
    pub loin: Option<Loin>,
    /// Pour [`Usage::Recevoir`].
    pub tenir: Tenir,
    /// Où garder ce que chaque copie vers un stockage S3 relit.
    pub cache: Option<PathBuf>,
}

impl Mission {
    /// Celle d'une question sur un disque déjà connu, sans volume ni autre machine.
    pub(super) fn seule(
        usage: Usage,
        nom: &str,
        dossier: PathBuf,
        distant: Option<Distant>,
        depot: String,
    ) -> Mission {
        Mission {
            usage,
            cgroup: None,
            disque: Disque {
                nom: nom.to_owned(),
                dossier,
                distant,
                depot,
                connu: true,
                precedent: None,
                accepte: true,
                generation: 0,
            },
            volumes: vec![],
            donnees: vec![],
            battement: super::service::BATTEMENT,
            loin: None,
            tenir: Tenir::default(),
            cache: None,
        }
    }

    /// Tout ce dont la copie doit être séparée.
    pub fn a_part(&self) -> Vec<PathBuf> {
        let volumes = self.volumes.iter().map(|(_, p)| p);
        volumes.chain(&self.donnees).cloned().collect()
    }

    /// Ouvre le dossier du dépôt, créé au besoin si on vient y copier.
    pub fn ouvrir(&self) -> Result<OwnedFd, Echec> {
        match self.usage {
            Usage::Copier => {
                self.disque.a_nous()?;
                self.disque.ouvrir(&self.a_part())
            }
            Usage::Menage | Usage::Soigner => {
                self.disque.a_nous()?;
                self.disque.relire()
            }
            // Un dépôt de trop, déposé un jour par cette autre machine, ne la bloque pas.
            // Celui où elle va dit encore, une fois ouvert, s'il a été repris ailleurs.
            Usage::Recevoir(But::Copier) => self.disque.ouvrir(&self.a_part()),
            Usage::Lire
            | Usage::Essayer
            | Usage::Relire
            | Usage::Rendre
            | Usage::RendreAPart
            | Usage::Suivre
            | Usage::Chercher(_)
            | Usage::Sonder
            | Usage::Voir
            | Usage::Marquer(_)
            | Usage::Recevoir(_) => self.disque.relire(),
        }
    }
}

/// Où écrire, et à quoi reconnaître que c'est le bon disque.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Disque {
    /// Nom de l'objet, pour les messages.
    pub nom: String,
    /// Son dossier.
    pub dossier: PathBuf,
    /// Il est là, et pas dans un dossier d'ici.
    pub distant: Option<Distant>,
    /// Dépôt voulu, dans ce dossier.
    pub depot: String,
    /// Un dépôt y a déjà été écrit : il doit y être.
    pub connu: bool,
    /// Dépôt d'avant un changement de clé : il prouve que c'est le bon disque.
    pub precedent: Option<String>,
    /// Quelqu'un a confirmé ce dossier.
    pub accepte: bool,
    /// Génération de l'état, pour une copie : un autre dépôt de cette machine qui en a
    /// une plus grande dit qu'elle a été remplacée.
    pub generation: u64,
}

/// Ordres du démon.
#[derive(Debug, Serialize, Deserialize)]
pub enum Ordre {
    /// Ouvrir le dépôt, ou le créer.
    Ouvrir(Ouvrir),
    /// Copier un service.
    Copier(Copier),
    /// Retirer les vieilles copies.
    Menage(menage::Menager),
    /// Relire ce qui est dû, sans clé.
    Relire(relecture::ARelire),
    /// Chercher ce qui ne se lit plus, et le remettre.
    Soigner(relecture::ASoigner),
    /// Réponse à [`Nouvelle::Cherche`], par tranches ; vrai : la dernière.
    Morceau(Vec<u8>, bool),
    /// Aucune autre copie ne l'a.
    Introuvable,
    /// Chercher dans ce dépôt un morceau qui manque à un autre.
    Trouver(Box<ruche_coffre::Manque>),
    /// Récupérer une part des fichiers d'une copie, et la comparer.
    Prelever(relecture::APrelever),
    /// L'export est fini, ou les volumes sont lus ; l'erreur dit pourquoi cela ne
    /// vaut rien.
    Verdict(Result<(), String>),
    /// Dire les copies d'un service.
    Lister(String),
    /// Relire toute une copie.
    Verifier(String),
    /// Écrire l'export d'une copie dans le tube, puis sortir.
    Extraire(String),
    /// Rendre une copie dans les volumes montrés.
    Rendre {
        /// Copie.
        id: String,
        /// Début de la plage d'uid du projet.
        base_uid: u32,
    },
    /// En rendre le début, ou la suite, dans le dossier montré à [`TOUT`].
    RendreEnDeux(EnDeux),
    /// Arrêter ce qui est en cours.
    Arreter,
}

/// Seul dossier montré pour rendre une copie en deux fois : il contient les volumes, et
/// les ateliers d'où leurs fichiers partent. Montés chacun de son côté, rien ne passerait
/// de l'un à l'autre. Aucun volume ne peut s'appeler ainsi.
pub const TOUT: &str = "_tout";

/// Inode et naissance d'un volume ; `None` : celui qui est là, quel qu'il soit.
pub type Attendu = Option<(u64, Option<u64>)>;

/// Rendre une copie en deux fois : voir `Depot::rendre_debut`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnDeux {
    /// Copie.
    pub id: String,
    /// Début de la plage d'uid du projet.
    pub base_uid: u32,
    /// `demarrer_apres` du service.
    pub tot: Vec<String>,
    /// Volumes, par leur nom, avec l'inode et la naissance qu'ils doivent avoir : pendant la
    /// suite, un échange a pu en mettre un autre à leur place.
    pub volumes: Vec<(String, Attendu)>,
    /// Dossier des ateliers, sous celui des volumes.
    pub ateliers: PathBuf,
    /// Le début est déjà rendu.
    pub suite: bool,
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
    /// Signe les verrous, et reconnaît ceux de nos morts.
    pub jeton: Option<Jeton>,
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
    /// Fichiers qu'une restauration n'a pas pu rendre à ce service : les premiers, et
    /// leur nombre. La copie ne se dira pas complète.
    pub manquants: (Vec<NonCopie>, u64),
    /// Temps laissé, après la commande d'export, à ce qui tient encore sa sortie.
    pub reste: Duration,
}

/// Réponses du processus.
#[derive(Debug, Serialize, Deserialize)]
pub enum Nouvelle {
    /// Le disque est là et répond.
    Disque,
    /// Numéros des dépôts de la machine demandée, du plus récent au plus ancien.
    Depots(Vec<u64>),
    /// Le disque répond encore, ou rien ne lui est demandé.
    Avance,
    /// Tous les volumes sont lus : reste à dire s'ils valent quelque chose.
    Lu,
    /// Le dépôt est ouvert ; son identité.
    Pret(String),
    /// La copie est écrite. Octets libres ensuite, et taille du disque, s'il les dit.
    Fini(Box<Instantane>, Option<(u64, u64)>),
    /// Jours comptés par le ménage, ou par la corbeille d'une autre machine, à garder pour
    /// le suivant.
    Jours(ruche_coffre::Calendrier),
    /// Réponse à [`Usage::Voir`].
    Vus(Vec<Vu>),
    /// [`Usage::Marquer`] est fait, sauf dans ces dépôts, repris par un autre serveur.
    Marques(Vec<u64>),
    /// Ce que donne [`Usage::Sonder`].
    Mesure(Box<mesure::Mesure>),
    /// L'autre machine s'en est allée ; ce qu'elle a déposé.
    Recu(ruche_coffre::Recu),
    /// Le ménage est fait.
    Menage(Box<menage::Range>),
    /// Où en est la relecture.
    Relit(Box<ruche_coffre::Relu>),
    /// Elle s'arrête là.
    Relu(Box<ruche_coffre::Relu>),
    /// Ce morceau manque : une autre copie l'a peut-être.
    Cherche(Box<ruche_coffre::Manque>),
    /// Il est ici : une tranche ; vrai : la dernière.
    Morceau(Vec<u8>, bool),
    /// Il n'y est pas.
    Introuvable,
    /// Le dépôt est soigné.
    Soin(Box<ruche_coffre::Soin>),
    /// Paquets qu'un tirage a trouvés abîmés dans un S3 : payés, ils ne se perdent pas.
    Tires(std::collections::BTreeSet<ruche_coffre::Empreinte>),
    /// Ce que donne [`Ordre::Prelever`], et le temps passé à lire.
    Preleve(Box<ruche_coffre::Preleve>, Duration),
    /// Contenu de `ruche.cle`, vide s'il est absent ou trop long.
    Cle(Vec<u8>),
    /// Une copie de la liste.
    Copie(Box<Instantane>),
    /// Fin de la liste, et ce qui ne s'y lit pas.
    Liste(Illisibles),
    /// Octets passés, sur ce total.
    Avancement(u64, u64),
    /// La copie se relit entière.
    Verifiee,
    /// L'export qui arrive est lu sans verrou. Dit avant son premier octet : celui qui
    /// lit peut s'arrêter avant la fin.
    SansVerrou,
    /// Tout l'export est dans le tube, et c'est bien celui de la copie.
    Extrait {
        /// Lu sans verrou : il n'a pas pu être posé.
        sans_verrou: bool,
    },
    /// Fichiers et octets de la suite déjà passés.
    Passes(u64, u64),
    /// La suite est finie.
    Suivie(ruche_coffre::Progres),
    /// Les volumes sont rendus.
    Rendue(Box<Revenu>),
    /// Elle ne l'est pas.
    Echec(Echec),
}

/// Copies dont même la date et le service ne se lisent pas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Illisibles {
    /// Leur nombre, tous services confondus.
    pub nombre: u64,
    /// Quand la dernière a été écrite, d'après le disque.
    pub date: u64,
}

impl Illisibles {
    /// Vrai si l'une d'elles est peut-être plus récente qu'une copie de cette heure.
    pub fn apres(&self, prise: u64) -> bool {
        self.nombre > 0 && self.date >= prise
    }
}

/// Ce qu'une restauration a rendu, tous volumes ensemble.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revenu {
    /// Fichiers rendus.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
    /// Ce qui manque, et ce qui est revenu sans un de ses attributs. Les
    /// premiers seulement s'il y en a trop.
    pub manquants: Vec<NonCopie>,
    /// Leur vrai nombre.
    pub manquants_total: u64,
    /// Lue sans verrou : il n'a pas pu être posé.
    pub sans_verrou: bool,
    /// Ce qui viendra une fois le service reparti, par volume.
    pub restes: Vec<Restant>,
    /// Pourquoi un volume est revenu d'un coup, alors que `demarrer_apres` en demandait
    /// moins.
    pub entiers: Vec<String>,
}

/// Ce qui n'est pas encore revenu dans un volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restant {
    /// Nom du volume.
    pub volume: String,
    /// Fichiers.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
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

pub(super) fn lire<T: DeserializeOwned>(mut canal: &UnixStream) -> io::Result<T> {
    let mut t = [0u8; 4];
    canal.read_exact(&mut t)?;
    let mut corps = Zeroizing::new(vec![0u8; longueur(t)?]);
    canal.read_exact(&mut corps)?;
    decoder(&corps)
}

/// Écriture partagée avec le fil des Avance : une trame à la fois.
pub(super) struct Voix(Mutex<UnixStream>);

impl Voix {
    pub(super) fn dire(&self, n: &Nouvelle) -> Result<(), Echec> {
        dire(&self.0.lock().unwrap_or_else(|e| e.into_inner()), n)
    }
}

pub(super) fn dire(mut canal: &UnixStream, n: &Nouvelle) -> Result<(), Echec> {
    let t = trame(n).and_then(|t| canal.write_all(&t));
    t.map_err(interne)
}

pub(super) fn interne(e: impl std::fmt::Display) -> Echec {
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
    let mut m: Mission = lire(canal).map_err(interne)?;
    preparer(m.cgroup.as_deref()).map_err(interne)?;
    let s3 = m.disque.distant.as_ref().and_then(Distant::s3).cloned();
    let monte = matches!(m.disque.distant, Some(Distant::Nfs(_)));
    if let Some(Distant::Nfs(c)) = &m.disque.distant {
        m.disque.dossier = nfs::monter(&m.disque.nom, c)?;
        let question = matches!(
            m.usage,
            Usage::Sonder | Usage::Voir | Usage::Marquer(_) | Usage::Chercher(_)
        );
        if question {
            filtrer().map_err(interne)?;
        }
        if nfs::repondre(canal, &m)? {
            return Ok(());
        }
    }
    if let (Usage::Chercher(machine), None) = (m.usage, &s3) {
        return chercher(canal, &m, machine);
    }
    let avec = m.loin.is_some() || s3.is_some() || matches!(m.usage, Usage::Recevoir(_));
    let prise = match avec {
        true => Some(recevoir_prise(canal).map_err(interne)?),
        false => None,
    };
    let (prise, lieu) = match (s3, prise) {
        (Some(c), Some(p)) => {
            let cache = m.cache.as_ref().map(|_| CACHE.into());
            (
                None,
                Lieu::Attendu(Box::new(Attente::preparer(&m, c, p, cache)?)),
            )
        }
        (_, prise) => (prise, Lieu::Dossier),
    };
    let depot = match (&lieu, m.loin) {
        (Lieu::Dossier, None) => Some(m.ouvrir()?),
        _ => None,
    };
    let tenu = match m.usage {
        Usage::Recevoir(but) => Some(recevoir::avant(canal, &m, but)?),
        _ => None,
    };
    let noms = m.volumes.iter();
    let place = Place {
        usage: m.usage,
        nom: m.disque.nom.clone(),
        distant: m.disque.distant.is_some(),
        depot: DEPOT.into(),
        volumes: noms
            .map(|(n, _)| (n.clone(), Path::new(VOLUMES).join(n)))
            .collect(),
        tube: tube().ok(),
        battement: m.battement,
        coupe: || std::process::exit(1),
        loin: prise.map(|p| (p, m.loin.unwrap_or_default())),
        tenu,
        lieu,
    };
    let vue = Vue {
        depot,
        distant: monte,
        cache: m.cache,
        volumes: m.volumes,
        rendre: matches!(m.usage, Usage::Rendre | Usage::RendreAPart | Usage::Suivre),
    };
    enfermer(vue).map_err(interne)?;
    servir(canal, place)
}

/// Donne un canal à l'autre bout de `canal`.
pub(super) fn passer_prise(canal: impl AsFd, prise: impl AsFd) -> io::Result<()> {
    let mut place = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut avec = SendAncillaryBuffer::new(&mut place);
    let fds = [prise.as_fd()];
    avec.push(SendAncillaryMessage::ScmRights(&fds));
    // Un octet au moins doit partir avec.
    let n = sendmsg(canal, &[IoSlice::new(&[0])], &mut avec, SendFlags::NOSIGNAL)?;
    match n {
        1 => Ok(()),
        _ => Err(io::ErrorKind::WriteZero.into()),
    }
}

/// Le canal que [`passer_prise`] a donné.
pub(super) fn recevoir_prise(canal: &UnixStream) -> io::Result<UnixStream> {
    let recu = recevoir_fd(canal)?.1;
    recu.map(UnixStream::from)
        .ok_or_else(|| io::Error::other("canal absent"))
}

/// Un octet, et le fichier ouvert qui vient peut-être avec.
pub(super) fn recevoir_fd(canal: &UnixStream) -> io::Result<(u8, Option<OwnedFd>)> {
    let mut place = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut avec = RecvAncillaryBuffer::new(&mut place);
    let mut octet = [0];
    let lu = recvmsg(
        canal,
        &mut [IoSliceMut::new(&mut octet)],
        &mut avec,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if lu.bytes == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let recu = avec.drain().find_map(|m| match m {
        RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
        _ => None,
    });
    Ok((octet[0], recu))
}

/// Répond à [`Usage::Chercher`] : seuls des noms de dossiers sont lus.
pub fn chercher(canal: &UnixStream, m: &Mission, machine: u64) -> Result<(), Echec> {
    let siens = m.disque.racine().and_then(|r| presents(&r, machine));
    let siens = siens.map_err(|e| m.disque.injoignable(e))?;
    dire(canal, &Nouvelle::Depots(siens))
}

/// Numéros des dépôts d'une machine sur ce disque, du plus récent au plus ancien.
pub(super) fn presents(racine: &OwnedFd, machine: u64) -> rustix::io::Result<Vec<u64>> {
    let mut noms = vec![];
    for e in rustix::fs::Dir::read_from(racine)? {
        noms.push(e?.file_name().to_string_lossy().into_owned());
    }
    let mut siens = vec![];
    for n in numeros(noms.iter().map(String::as_str), machine) {
        if disque_present(racine, &nom_depot(machine, n))? {
            siens.push(n);
        }
    }
    Ok(siens)
}

/// Numéros des dossiers d'une machine, du plus récent au plus ancien.
pub(super) fn numeros<'a>(noms: impl Iterator<Item = &'a str>, machine: u64) -> Vec<u64> {
    let siens = noms.filter_map(|nom| {
        let n = nom.rsplit_once('-')?.1.parse().ok()?;
        // Un nombre énorme n'est pas de nous, et ne laisserait plus de place au suivant.
        (n <= NUMERO_MAX && nom == nom_depot(machine, n)).then_some(n)
    });
    let mut siens: Vec<u64> = siens.collect();
    siens.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
    siens.truncate(PRESENTS);
    siens
}

/// Ces copies ont été reprises par un autre serveur.
fn remplacee(disque: &str, n: u64, ici: u64) -> Echec {
    Echec::new(
        "R1713",
        format!(
            "les copies du disque « {disque} » sont à la génération {n}, cette machine à la {ici} : elles ont été restaurées ailleurs, ou quelqu'un a changé ce numéro"
        ),
    )
}

impl Disque {
    pub(super) fn racine(&self) -> rustix::io::Result<OwnedFd> {
        let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
        rustix::fs::open(&self.dossier, flags, Mode::empty())
    }

    pub(super) fn injoignable(&self, e: rustix::io::Errno) -> Echec {
        Echec::new(
            "R1720",
            format!("disque « {} » introuvable : {} : {e}", self.nom, self.ou()),
        )
        .fixe(refuse(e))
    }

    /// Son endroit, tel qu'il se montre.
    pub(super) fn ou(&self) -> String {
        match &self.distant {
            Some(d) => d.to_string(),
            None => self.dossier.display().to_string(),
        }
    }

    /// Machine à qui est le dépôt voulu.
    pub(super) fn machine(&self) -> Option<u64> {
        let d = self.depot.strip_prefix("machine-")?;
        d.split_once('-')?.0.parse().ok()
    }

    pub(super) fn remplacee(&self, n: u64) -> Echec {
        remplacee(&self.nom, n, self.generation)
    }

    /// Refuse si un autre dépôt de cette machine, ici, a été repris ailleurs : celui où
    /// l'on va écrire est peut-être neuf, et n'en sait rien. Un ménage aussi : ces copies
    /// ne sont plus à lui.
    fn a_nous(&self) -> Result<(), Echec> {
        let Some(machine) = self.machine() else {
            return Ok(());
        };
        let siens = self.racine().and_then(|r| presents(&r, machine));
        let siens = siens.map_err(|e| self.injoignable(e))?;
        for n in siens {
            // Celui-ci est contrôlé une fois ouvert.
            let nom = nom_depot(machine, n);
            if nom != self.depot
                && let Ok(Lue::Numero(n)) = generation::lire_dans(&self.dossier, &nom)
                && n > self.generation
            {
                return Err(self.remplacee(n));
            }
        }
        Ok(())
    }

    /// Avant de créer un dépôt sur un disque du réseau où ce serveur n'a jamais copié :
    /// refuse si un dépôt de sa machine y est déjà. Il est d'un autre Ruche, et leurs
    /// copies se mêleraient.
    pub(super) fn sans_voisin(&self, autre: Option<&u64>) -> Result<(), Echec> {
        let (Some(n), Some(machine)) = (autre, self.machine()) else {
            return Ok(());
        };
        if self.precedent.is_some() || self.accepte {
            return Ok(());
        }
        Err(Echec::new(
            "R1744",
            format!(
                "disque « {0} » : `{1}` y est déjà, et ce serveur n'y a jamais copié ; si ces copies sont bien les siennes : `ruche disque accepter {0}`",
                self.nom,
                nom_depot(machine, *n)
            ),
        ))
    }

    /// Vérifie que c'est le bon disque et ouvre le dossier du dépôt, créé au
    /// besoin. N'écrit rien avant d'en être sûr. `donnees` : ce qu'on copie, qui
    /// ne doit pas être sur le même disque sans accord.
    pub fn ouvrir(&self, donnees: &[PathBuf]) -> Result<OwnedFd, Echec> {
        let injoignable = |e| self.injoignable(e);
        let racine = self.racine().map_err(injoignable)?;
        if disque_present(&racine, &self.depot).map_err(injoignable)? {
            return self.dans(&racine);
        }
        let precedent = match &self.precedent {
            Some(p) => disque_present(&racine, p).map_err(injoignable)?,
            None => false,
        };
        if !self.connu && self.distant.is_some() {
            let autres = presents(&racine, self.machine().unwrap_or_default());
            self.sans_voisin(autres.map_err(injoignable)?.first())?;
        }
        if self.connu || (self.precedent.is_some() && !precedent) {
            return Err(self.mauvais());
        }
        if !precedent
            && !self.accepte
            && sur_le_systeme(&self.dossier, donnees).map_err(injoignable)?
        {
            return Err(Echec::new(
                "R1721",
                format!(
                    "{} est sur le même système de fichiers que le système ou les données : le disque « {} » n'est sans doute pas monté",
                    self.ou(),
                    self.nom
                ),
            ));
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

    /// Ouvre le dossier d'un dépôt déjà écrit, sans rien créer : le disque a pu
    /// être monté en lecture seule.
    fn relire(&self) -> Result<OwnedFd, Echec> {
        let la = self
            .racine()
            .and_then(|r| disque_present(&r, &self.depot).map(|oui| (r, oui)));
        match la {
            Ok((racine, true)) => self.dans(&racine),
            Ok((_, false)) => Err(self.mauvais()),
            Err(e) => Err(self.injoignable(e)),
        }
    }

    fn dans(&self, racine: &OwnedFd) -> Result<OwnedFd, Echec> {
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC;
        rustix::fs::openat(racine, &self.depot, flags, Mode::empty())
            .map_err(|e| Echec::new("R1720", format!("{} : {e}", self.ou())).fixe(refuse(e)))
    }

    pub(super) fn mauvais(&self) -> Echec {
        mauvais_disque(&self.nom)
    }
}

/// Un droit qui manque : attendre ne le donnera pas.
pub(super) fn refuse(e: rustix::io::Errno) -> bool {
    use rustix::io::Errno;
    [Errno::ACCESS, Errno::PERM, Errno::ROFS].contains(&e)
}

/// Vrai si ce dossier est sur le même système de fichiers que le système ou `donnees`.
pub(super) fn sur_le_systeme(dossier: &Path, donnees: &[PathBuf]) -> rustix::io::Result<bool> {
    let ici = rustix::fs::stat(dossier)?.st_dev;
    let autres = donnees.iter().map(PathBuf::as_path);
    let mut tous = std::iter::once(Path::new("/")).chain(autres);
    Ok(tous.any(|p| rustix::fs::stat(p).is_ok_and(|s| s.st_dev == ici)))
}

pub(super) fn mauvais_disque(nom: &str) -> Echec {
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
    /// Ce que le processus vient faire.
    pub usage: Usage,
    /// Nom du disque, pour les messages.
    pub nom: String,
    /// Il se joint par le réseau.
    pub distant: bool,
    /// Dossier du dépôt.
    pub depot: PathBuf,
    /// Volumes.
    pub volumes: Vec<(String, PathBuf)>,
    /// Bout de lecture du tube de l'export.
    pub tube: Option<OwnedFd>,
    /// Entre deux Avance.
    pub battement: Duration,
    /// Le démon ne répond plus.
    pub coupe: fn(),
    /// Canal vers l'autre machine : celle qui tient le dépôt, ou celle qui y écrit.
    pub loin: Option<(UnixStream, Loin)>,
    /// Pour [`Usage::Recevoir`].
    pub tenu: Option<recevoir::Tenu>,
    /// Comment le dépôt se joint.
    pub lieu: Lieu,
}

/// Comment le dépôt se joint, s'il n'est pas chez une autre machine.
pub enum Lieu {
    /// Il est dans un dossier.
    Dossier,
    /// Dans un stockage S3 qui n'est pas encore joint.
    Attendu(Box<Attente>),
    /// Dans celui-ci.
    S3(Arc<ruche_coffre::s3::S3>),
}

/// Ouvre le dépôt, copie ou relit, et rend compte.
pub fn servir(canal: &UnixStream, mut place: Place) -> Result<(), Echec> {
    let voix = Arc::new(Voix(Mutex::new(canal.try_clone().map_err(interne)?)));
    let pouls = voix.clone();
    let battement = Battement::lancer(place.battement, move || {
        pouls.dire(&Nouvelle::Avance).is_ok()
    });
    place.lieu = match place.lieu {
        Lieu::Attendu(a) => match a.ouvrir(canal, place.usage, &battement)? {
            Ouvert::Depot(d) => Lieu::S3(Arc::new(*d)),
            Ouvert::Reponse(n) => return voix.dire(&n),
        },
        l => l,
    };
    voix.dire(&Nouvelle::Disque)?;
    match place.usage {
        Usage::Copier => servir_copie(canal, place, &voix, &battement),
        Usage::Menage => menage::servir(canal, place, &voix, &battement),
        Usage::Relire => relecture::relire(canal, &place, &voix, &battement),
        Usage::Soigner => relecture::soigner(canal, &place, &voix, &battement),
        Usage::Recevoir(_) => recevoir::servir(canal, place, &voix, &battement),
        _ => lecture::servir(canal, place, &voix, &battement),
    }
}

fn servir_copie(
    canal: &UnixStream,
    mut place: Place,
    voix: &Voix,
    battement: &Battement,
) -> Result<(), Echec> {
    let Ordre::Ouvrir(ouvrir) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let (mut depot, support) = ouvrir_depot(&place, &ouvrir, battement)?;
    drop(ouvrir);
    voix.dire(&Nouvelle::Pret(depot.id().to_owned()))?;
    let Ordre::Copier(c) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let ecoute = canal.try_clone().map_err(interne)?;
    let coupe = place.coupe;
    let (tx, verdict) = channel();
    std::thread::spawn(move || {
        while let Ok(Ordre::Verdict(v)) = lire(&ecoute) {
            let _ = tx.send((v, Instant::now()));
        }
        coupe();
    });
    let fini = copier(&mut depot, &mut place, &c, verdict, voix)?;
    voix.dire(&Nouvelle::Fini(Box::new(fini), support.libre().ok()))
}

/// Un verdict, et l'heure où il est arrivé.
type Verdicts = Receiver<(Result<(), String>, Instant)>;

/// Ouvre le dépôt ou le crée, puis met à jour nos deux fichiers. Rien n'est
/// écrit dans un dépôt qui n'est pas le nôtre.
pub(super) fn ouvrir_depot(
    place: &Place,
    o: &Ouvrir,
    b: &Battement,
) -> Result<(Depot, Arc<Surveille>), Echec> {
    let rate = |e| rate(&place.nom, e);
    let support = Arc::new(Surveille::ouvrir(place, b).map_err(rate)?);
    let ouvert = match Depot::ouvrir(support.clone(), &o.mot_de_passe) {
        Err(CoffreError::Absent) if o.attendu.is_none() => {
            Depot::creer(support.clone(), &o.mot_de_passe)
        }
        r => r,
    };
    let mut depot = match ouvert {
        Ok(d) => d,
        Err(CoffreError::MotDePasse) if place.distant => {
            return Err(Echec::new(
                "R1744",
                format!(
                    "disque « {} » : les copies qui y sont ne s'ouvrent pas avec la clé de ce serveur, un autre Ruche y copie sans doute déjà",
                    place.nom
                ),
            ));
        }
        Err(CoffreError::Absent | CoffreError::MotDePasse) => {
            return Err(mauvais_disque(&place.nom));
        }
        Err(e) => return Err(echec_depot(&e)),
    };
    if o.attendu.as_ref().is_some_and(|id| id != depot.id()) {
        return Err(mauvais_disque(&place.nom));
    }
    o.jeton.iter().for_each(|j| depot.signer(j.clone()));
    let lue = match support.lire_tout(GENERATION, 4 << 10) {
        Ok(b) => generation::comprendre(&b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Lue::Absente,
        // Trop long, ou pas un fichier ordinaire : il n'est pas de nous.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::FileTooLarge | io::ErrorKind::InvalidData
            ) =>
        {
            Lue::Illisible
        }
        Err(e) => return Err(rate(e)),
    };
    match lue {
        Lue::Numero(n) if n == o.generation => {}
        Lue::Numero(n) if n > o.generation => {
            return Err(remplacee(&place.nom, n, o.generation));
        }
        // Ni l'un ni l'autre ne dit qu'un autre serveur a repris ces copies.
        Lue::Illisible | Lue::Absurde => return Err(illisible(&place.nom)),
        Lue::Numero(_) | Lue::Absente => {
            let n = format!("{}\n", o.generation);
            support.ecrire(GENERATION, n.as_bytes()).map_err(rate)?;
        }
    }
    if lire_petit(&support, cle::FICHIER).map_err(rate)?.as_deref() != Some(&o.cle[..]) {
        support.ecrire(cle::FICHIER, &o.cle).map_err(rate)?;
    }
    Ok((depot, support))
}

/// Un de nos fichiers ne se lit ou ne s'écrit pas.
pub(super) fn rate(disque: &str, e: io::Error) -> Echec {
    match coupe(&e) {
        Some(c) => c,
        None => Echec::new("R1723", format!("disque « {disque} » : {e}")),
    }
}

/// Le lien avec la machine qui tient le dépôt n'est pas revenu à temps, ou un disque du
/// réseau ne répond plus.
fn coupe(e: &io::Error) -> Option<Echec> {
    match e.kind() {
        io::ErrorKind::NotConnected => Some(Echec::new("R1742", e.to_string())),
        io::ErrorKind::TimedOut
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::StaleNetworkFileHandle => Some(Echec::new(
            "R1720",
            format!("le disque ne répond plus ({e})"),
        )),
        _ => None,
    }
}

/// De même, si c'est la cause de cette erreur.
pub(super) fn coupure(e: &CoffreError) -> Option<Echec> {
    match e {
        CoffreError::Support { cause, .. } => coupe(cause),
        CoffreError::Contenu { cause, .. } => coupure(cause),
        _ => None,
    }
}

/// `ruche.generation` n'est pas un numéro de Ruche.
pub(super) fn illisible(disque: &str) -> Echec {
    Echec::new(
        "R1737",
        format!("`{GENERATION}` du disque « {disque} » n'est pas un numéro de Ruche"),
    )
}

/// Un de nos fichiers ; trop long, il n'est pas de nous.
pub(super) fn lire_petit(s: &Surveille, nom: &str) -> io::Result<Option<Vec<u8>>> {
    match s.lire_tout(nom, 4 << 10) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => Ok(Some(vec![0xff])),
        Err(e) => Err(e),
    }
}

fn echec_depot(e: &CoffreError) -> Echec {
    if let Some(c) = coupure(e) {
        return c;
    }
    let texte = match e {
        CoffreError::Lecture { cause, .. } => format!("un volume ne se lit pas ({cause})"),
        CoffreError::DossierAbsent(_)
        | CoffreError::Chemin { .. }
        | CoffreError::Contenu { .. } => "un dossier à copier manque, ou est refusé".into(),
        CoffreError::Occupe { .. }
        | CoffreError::Verrouille { .. }
        | CoffreError::VerrouAbime(_) => return Echec::new("R1740", e.to_string()),
        // Rien d'autre ne nomme un fichier d'un volume.
        _ => {
            let mut echec = Echec::new("R1723", e.to_string());
            echec.plein = matches!(e, CoffreError::Support { cause, .. }
                if matches!(cause.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded));
            return echec;
        }
    };
    Echec::new("R1723", texte).avec(e.to_string())
}

fn copier(
    depot: &mut Depot,
    place: &mut Place,
    c: &Copier,
    verdict: Verdicts,
    voix: &Voix,
) -> Result<Instantane, Echec> {
    let rate = |e: CoffreError| echec_depot(&e);
    let origine = Origine {
        machine: c.machine.clone(),
        service: c.service.clone(),
        date: SystemTime::now(),
    };
    let mut copie = Copie::commencer(depot, origine).map_err(rate)?;
    copie.manquaient(&c.manquants.0, c.manquants.1);
    let fait = if c.export {
        match place.tube.take() {
            Some(t) => {
                let mut flux = Flux::new(t, verdict, c.reste);
                let lu = copie.flux(EXPORT, &mut flux).map(drop);
                lu.map_err(|e| match flux.faute {
                    Some(f) => Echec::new("R1722", format!("l'export a échoué : {f}")),
                    None => rate(e),
                })
            }
            None => return Err(interne("tube de l'export absent")),
        }
    } else {
        copier_volumes(&mut copie, place, c)
            .map_err(rate)
            .and_then(|()| {
                voix.dire(&Nouvelle::Lu)?;
                match verdict.recv() {
                    Ok((v, _)) => v.map_err(|e| Echec::new("R1723", e)),
                    Err(_) => Err(interne("copie interrompue")),
                }
            })
    };
    match fait {
        Ok(()) => copie.finir().map_err(rate),
        Err(e) => {
            copie.abandonner();
            Err(e)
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
        #[cfg(test)]
        super::tests::attendre_la_source(chemin);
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
    verdict: Verdicts,
    /// Temps laissé, après la commande, à ce qui tient encore le tube.
    reste: Duration,
    /// La commande a réussi : le tube doit se fermer avant cette heure, même si
    /// quelqu'un y écrit encore.
    jusqua: Option<Instant>,
    /// Rien n'est encore arrivé.
    vide: bool,
    /// Ce que l'export a fait de travers.
    faute: Option<String>,
}

impl Flux {
    fn new(tube: OwnedFd, verdict: Verdicts, reste: Duration) -> Self {
        Flux {
            tube: tube.into(),
            verdict,
            reste,
            jusqua: None,
            vide: true,
            faute: None,
        }
    }

    fn juger(&mut self, (v, recu): (Result<(), String>, Instant)) -> io::Result<()> {
        self.jusqua = Some(recu + self.reste);
        v.map_err(io::Error::other)
    }

    fn fauter<T>(&mut self, quoi: &str) -> io::Result<T> {
        self.faute = Some(quoi.to_owned());
        Err(io::Error::other(quoi.to_owned()))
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
            let prets = match poll(&mut fds, Some(&veille)) {
                Ok(n) => n,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            };
            // Rendu par tous : ce qui reste dedans est à lire, sans se presser.
            let rendu = fds[0].revents().contains(PollFlags::HUP);
            if !rendu && self.jusqua.is_some_and(|t| Instant::now() >= t) {
                return self.fauter(
                    "la commande a fini, mais un programme qu'elle a lancé tient encore sa sortie",
                );
            }
            if prets == 0 {
                continue;
            }
            let n = self.tube.read(buf)?;
            if n > 0 {
                self.vide = false;
                return Ok(n);
            }
            // Le tube est fermé ; reste à savoir comment la commande a fini.
            if self.jusqua.is_none() {
                let v = self.verdict.recv().map_err(|_| coupe())?;
                self.juger(v)?;
            }
            if self.vide {
                return self.fauter("la commande a réussi, mais n'a rien écrit");
            }
            return Ok(0);
        }
    }
}
