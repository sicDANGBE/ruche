//! Latence des disques, mesurée à part.
//!
//! Chaque mesure est un petit processus, `ruche __mesure <dossier> [<dépôt>]` :
//! un disque muet le fige, lui, pas le démon. Il est abandonné après 5 s, et
//! tant qu'il vit encore, bloqué dans le noyau, ce disque n'est plus mesuré.
//! Sur un disque de sauvegarde, il n'écrit que dans un dépôt déjà là : un
//! disque débranché laisse un dossier vide, sur le disque du serveur.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use futures::future::{BoxFuture, join_all};
use ruche_api::Disques;
use ruche_config::{Kind, Lieu, Object, UsageDisque};
use ruche_core::Name;
use ruche_state::StateNode;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::processus::disque_present;
use super::{cle, service};
use crate::keyring;

/// Le disque de Ruche, toujours listé.
pub const INTERNE: &str = "interne";
/// Temps laissé à une mesure.
const ABANDON: Duration = Duration::from_secs(5);
/// Rythme des mesures, dès qu'un disque est déclaré.
const RYTHME: Duration = Duration::from_secs(300);
/// Ce qui est gardé en mémoire.
const HISTOIRE: Duration = Duration::from_secs(24 * 3600);
/// Et au plus : 24 h de mesures, plus celles demandées.
const ENTREES: usize = 400;
/// Consultations rapprochées : la dernière mesure sert encore.
const FRAICHE: Duration = Duration::from_secs(10);
/// Écritures et lectures par mesure.
const ESSAIS: usize = 5;
/// Taille écrite, et alignement voulu par `O_DIRECT`.
const BLOC: usize = 4096;
/// Au-delà, un disque de travail est lent pour une base.
const LENT: Duration = Duration::from_millis(10);

/// Une mesure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mesure {
    /// Écriture de 4 Kio confirmée par le disque : médiane des essais.
    pub ecriture: Duration,
    /// Lecture de ces 4 Kio : médiane des essais.
    pub lecture: Duration,
    /// Lue sur le disque (`O_DIRECT`), et pas peut-être en mémoire.
    pub directe: bool,
    /// Octets libres et occupés.
    pub libre: Option<u64>,
    /// Octets occupés.
    pub occupe: Option<u64>,
    /// `ruche.cle` du dépôt mesuré.
    pub cle: Option<String>,
    /// Quand.
    pub a: SystemTime,
}

/// État d'un disque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EtatDisque {
    /// Rien à signaler.
    Bon,
    /// Plus de 10 ms pour écrire, sur un disque de travail.
    Lent,
    /// Copies sur la machine qui porte les données.
    MemeMachine,
    /// La mesure ne revient plus.
    Muet {
        /// Depuis.
        depuis: SystemTime,
    },
    /// La mesure échoue : pourquoi.
    Autre(String),
}

/// Ce qu'on sait d'un disque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    /// Écriture médiane.
    pub mediane: Option<Duration>,
    /// Pire écriture.
    pub pire: Option<Duration>,
    /// Lecture médiane.
    pub lecture: Option<Duration>,
    /// Durée couverte, tant que 24 h ne sont pas passées.
    pub depuis: Option<Duration>,
    /// État.
    pub etat: EtatDisque,
}

/// Mesures d'un disque sur 24 h, en mémoire.
#[derive(Debug)]
pub struct Suivi {
    /// Début du suivi.
    debut: SystemTime,
    /// Disque de travail.
    travail: bool,
    /// Sur cette machine.
    ici: bool,
    mesures: VecDeque<Mesure>,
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
fn milieu(mut v: Vec<Duration>) -> Duration {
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

fn ouvrir_direct(dossier: BorrowedFd<'_>, nom: &str) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECT;
    rustix::fs::openat(dossier, nom, flags, Mode::empty())
}

/// Temps de lecture du fichier `nom`, et s'il vient bien du disque.
fn chronometrer_lecture(dossier: BorrowedFd<'_>, nom: &str) -> io::Result<(Duration, bool)> {
    // `O_DIRECT` veut un tampon aligné.
    let mut memoire = vec![0u8; 2 * BLOC];
    let debut_bloc = memoire.as_ptr().align_offset(BLOC);
    let tampon = &mut memoire[debut_bloc..debut_bloc + BLOC];
    if let Ok(f) = ouvrir_direct(dossier, nom) {
        let debut = Instant::now();
        if rustix::io::pread(&f, &mut *tampon, 0).is_ok() {
            return Ok((debut.elapsed(), true));
        }
    }
    // Refusé : au moins demander que la mémoire soit oubliée.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let f = rustix::fs::openat(dossier, nom, flags, Mode::empty())?;
    let _ = rustix::fs::fadvise(&f, 0, None, rustix::fs::Advice::DontNeed);
    let debut = Instant::now();
    rustix::io::pread(&f, tampon, 0)?;
    Ok((debut.elapsed(), false))
}

/// Écritures puis lectures dans un fichier d'essai déjà créé.
fn essayer(dossier: BorrowedFd<'_>, nom: &str, f: &File) -> io::Result<(Duration, Duration, bool)> {
    let mut ecritures = Vec::new();
    for _ in 0..ESSAIS {
        ecritures.push(chronometrer_ecriture(f, File::sync_data)?);
    }
    let (mut lectures, mut directe) = (Vec::new(), true);
    for _ in 0..ESSAIS {
        let (t, d) = chronometrer_lecture(dossier, nom)?;
        lectures.push(t);
        directe &= d;
    }
    Ok((milieu(ecritures), milieu(lectures), directe))
}

/// Un nom que personne n'a.
fn nom_au_hasard() -> Result<String, String> {
    let mut n = [0u8; 8];
    let hasard = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&hasard, &mut n).map_err(|_| "pas de hasard".to_owned())?;
    Ok(format!("ruche.mesure-{:016x}", u64::from_ne_bytes(n)))
}

/// Mesure le disque de `dossier`, ou celui du dépôt `depot` qui y est déjà.
pub fn mesurer(dossier: &Path, depot: Option<&str>) -> Result<Mesure, String> {
    let rate = |e: io::Error| format!("{} : {e}", dossier.display());
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
    let mut ici = rustix::fs::open(dossier, flags, Mode::empty()).map_err(|e| rate(e.into()))?;
    let mut cle = None;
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
    }
    let nom = nom_au_hasard()?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let f = rustix::fs::openat(&ici, &nom, flags, Mode::RUSR | Mode::WUSR)
        .map_err(|e| rate(e.into()))?;
    let fait = essayer(ici.as_fd(), &nom, &File::from(f));
    let _ = rustix::fs::unlinkat(&ici, &nom, rustix::fs::AtFlags::empty());
    let (ecriture, lecture, directe) = fait.map_err(rate)?;
    let place = rustix::fs::fstatvfs(&ici).ok();
    Ok(Mesure {
        ecriture,
        lecture,
        directe,
        libre: place.as_ref().map(|s| s.f_bavail * s.f_frsize),
        occupe: place
            .as_ref()
            .map(|s| s.f_blocks.saturating_sub(s.f_bfree) * s.f_frsize),
        cle,
        a: SystemTime::now(),
    })
}

/// `ruche.cle` du dépôt. Il n'a rien de secret : la clé y est chiffrée.
fn lire_cle(depot: BorrowedFd<'_>) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let f = rustix::fs::openat(depot, cle::FICHIER, flags, Mode::empty()).ok()?;
    let mut texte = String::new();
    let mut f = io::Read::take(File::from(f), BLOC as u64);
    io::Read::read_to_string(&mut f, &mut texte).ok()?;
    Some(texte)
}

/// Point d'entrée de `ruche __mesure <dossier> [<dépôt>]` : une ligne JSON.
pub fn mesure_main(args: &[String]) -> ExitCode {
    // Il ne survit pas au démon.
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    let r = match args {
        [dossier] => mesurer(Path::new(dossier), None),
        [dossier, depot] => mesurer(Path::new(dossier), Some(depot)),
        _ => Err("usage : ruche __mesure <dossier> [<dépôt>]".into()),
    };
    println!("{}", json!(r));
    match r {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

impl Suivi {
    /// Suivi neuf.
    pub fn new(debut: SystemTime, travail: bool, ici: bool) -> Self {
        Suivi {
            debut,
            travail,
            ici,
            mesures: VecDeque::new(),
            rate: None,
        }
    }

    /// Ajoute une mesure.
    pub fn reussie(&mut self, m: Mesure) {
        let maintenant = m.a;
        self.mesures.retain(|x| recente(x.a, maintenant));
        if self.mesures.len() >= ENTREES {
            self.mesures.pop_front();
        }
        self.mesures.push_back(m);
        self.rate = None;
    }

    /// Note un échec ; sa date reste celle du premier.
    pub fn ratee(&mut self, a: SystemTime, r: Rate) {
        let depuis = match &self.rate {
            Some((d, avant)) if *avant == r => *d,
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
        let pire = ecritures.iter().max().copied();
        let mediane = (!ecritures.is_empty()).then(|| milieu(ecritures));
        let etat = match &self.rate {
            Some((depuis, Rate::Muet)) => EtatDisque::Muet { depuis: *depuis },
            Some((_, Rate::Autre(e))) => EtatDisque::Autre(e.clone()),
            None if self.travail && pire.is_some_and(|p| p > LENT) => EtatDisque::Lent,
            None if !self.travail && self.ici => EtatDisque::MemeMachine,
            None => EtatDisque::Bon,
        };
        let couvert = maintenant.duration_since(self.debut).unwrap_or_default();
        Resume {
            mediane,
            pire,
            lecture: (!lectures.is_empty()).then(|| milieu(lectures)),
            depuis: (couvert < HISTOIRE).then_some(couvert),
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
}

/// Lance une mesure. Le futur ne finit qu'une fois le processus mort ; le
/// canal demande de le tuer.
pub type Sonde = Box<
    dyn Fn(Cible, oneshot::Receiver<()>) -> BoxFuture<'static, Result<Mesure, String>>
        + Send
        + Sync,
>;

/// `ruche __mesure`, par ce programme.
pub fn sonde_processus(programme: PathBuf) -> Sonde {
    Box::new(move |cible, tuer| Box::pin(lancer(programme.clone(), cible, tuer)))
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
    machine: String,
    travail: bool,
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
    debut: SystemTime,
    suivis: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<Un>>>>,
}

impl std::fmt::Debug for Mesureur {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mesureur").finish_non_exhaustive()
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
            debut: SystemTime::now(),
            suivis: Mutex::default(),
        }
    }

    /// Vrai dès qu'un disque est déclaré : sans lui, rien ne tourne au repos.
    pub fn periodique(&self) -> bool {
        !self.state.read().list(Kind::Disque, None).is_empty()
    }

    /// Mesure toutes les 5 minutes, tant qu'un disque est déclaré.
    pub async fn tourner(&self) {
        let mut rythme = tokio::time::interval(RYTHME);
        rythme.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            rythme.tick().await;
            if self.periodique() {
                join_all(self.lignes().iter().map(|l| self.sonder(l, true))).await;
            }
        }
    }

    /// Le disque de Ruche, puis les disques déclarés.
    fn lignes(&self) -> Vec<Ligne> {
        let id = self.state.vue().ok().map(|v| v.id);
        let cluster = self.state.en_cluster();
        let state = self.state.read();
        let machine = service::nom_machine(&state, id.unwrap_or_default());
        let mut lignes = vec![Ligne {
            nom: INTERNE.into(),
            machine: machine.clone(),
            travail: true,
            ici: true,
            cible: Some(Cible {
                dossier: self.donnees.clone(),
                depot: None,
            }),
        }];
        for v in state.list(Kind::Disque, None) {
            let Object::Disque(d) = &v.value else {
                continue;
            };
            let Lieu::Vm {
                machine: porteuse,
                dossier,
            } = &d.lieu;
            // Seule, la machine peut avoir changé de nom : le disque est ici.
            let ici = !cluster || porteuse.as_str() == machine;
            let depot = id
                .filter(|_| ici)
                .and_then(|id| service::depot_ecrit(&state, &d.name, id));
            lignes.push(Ligne {
                nom: d.name.to_string(),
                machine: porteuse.to_string(),
                travail: d.usage == UsageDisque::Travail,
                ici,
                cible: depot.map(|depot| Cible {
                    dossier: dossier.into(),
                    depot: Some(depot),
                }),
            });
        }
        lignes
    }

    /// Le suivi d'un disque, neuf si le disque a changé de place.
    fn suivi(&self, l: &Ligne, cible: &Cible) -> Arc<tokio::sync::Mutex<Un>> {
        let neuf = || Un {
            cible: cible.clone(),
            suivi: Suivi::new(self.debut, l.travail, l.ici),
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
            un.suivi = Suivi::new(self.debut, l.travail, l.ici);
            un.dernier = None;
        }
        if !force && un.dernier.is_some_and(|t| t.elapsed() < FRAICHE) {
            return;
        }
        let (tuer, ordre) = oneshot::channel();
        let tache = tokio::spawn((self.sonde)(cible.clone(), ordre));
        // Gardée avant d'attendre : un appel abandonné ne l'oublie pas.
        let (tache, _) = un.cours.insert((tache, Some(tuer)));
        match tokio::time::timeout(self.abandon, tache).await {
            Ok(r) => {
                un.cours = None;
                match r.unwrap_or_else(|e| Err(e.to_string())) {
                    Ok(m) => un.suivi.reussie(m),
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
        let couvert = self.debut.elapsed().unwrap_or_default();
        json!({
            "disques": disques,
            "periodique": self.periodique(),
            "depuis_s": (couvert < HISTOIRE).then_some(couvert.as_secs()),
        })
    }

    /// Une ligne et ce qu'elle a à signaler.
    async fn montrer(&self, l: &Ligne) -> Value {
        let mut v = json!({
            "nom": l.nom,
            "type": "vm",
            "machine": l.machine,
            "usage": if l.travail { "travail" } else { "sauvegarde" },
            "ecriture_ms": null,
            "pire_ms": null,
            "lecture_ms": null,
            "lecture_directe": null,
            "libre": null,
            "mesure_a": null,
        });
        let meme = !l.travail && l.ici;
        let (etat, signe, remarques) = match &l.cible {
            None if !l.ici => ("distant", "-", vec![format!("mesuré sur {}", l.machine)]),
            None => {
                let quoi = "pas encore de copie : mesuré après la première";
                ("attente", "-", vec![quoi.to_owned()])
            }
            Some(c) => {
                let un = self.suivi(l, c);
                let un = un.lock().await;
                let r = un.suivi.resume();
                let dernier = un.suivi.mesures.back();
                let repond = !matches!(r.etat, EtatDisque::Muet { .. } | EtatDisque::Autre(_));
                if let Some(m) = dernier.filter(|_| repond) {
                    v["ecriture_ms"] = en_ms(r.mediane);
                    v["pire_ms"] = en_ms(r.pire);
                    v["lecture_ms"] = en_ms(r.lecture);
                    v["lecture_directe"] = json!(m.directe);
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
        v["etat"] = json!(etat);
        v["signe"] = json!(signe);
        v["remarques"] = json!(remarques);
        v
    }

    /// Plein à plus de 90 %, ou `ruche.cle` d'avant un `ruche rekey`.
    fn alertes(&self, c: &Cible, m: &Mesure) -> Vec<String> {
        let mut alertes = Vec::new();
        if let (Some(libre), Some(occupe)) = (m.libre, m.occupe)
            && u128::from(occupe) * 10 > (u128::from(occupe) + u128::from(libre)) * 9
        {
            alertes.push("plein à plus de 90 %".to_owned());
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
        let numero = keyring::numero_copie(&self.state, vue.id);
        if *depot != format!("machine-{}-{numero}", vue.id) {
            return false;
        }
        keyring::copie_enveloppee(&self.state, vue.id)
            .is_some_and(|k| cle::fichier(&k, vue.id) != lue.as_bytes())
    }
}

fn en_ms(d: Option<Duration>) -> Value {
    json!(d.map(|d| (d.as_secs_f64() * 1e5).round() / 100.0))
}

/// L'état en mots : son code, son signe et ce qu'il faut dire.
fn dire(r: &Resume, meme: bool) -> (&'static str, &'static str, Vec<String>) {
    let (etat, signe, mut remarques) = match &r.etat {
        EtatDisque::Bon => ("bon", "✓", vec![]),
        EtatDisque::MemeMachine => ("meme-machine", "✓", vec![]),
        EtatDisque::Lent => {
            let toujours = r.mediane.is_some_and(|m| m > LENT);
            let quoi = match toujours {
                true => "lent pour une base",
                false => "lent par moments pour une base",
            };
            ("lent", "⚠", vec![quoi.to_owned()])
        }
        EtatDisque::Muet { depuis } => {
            let min = depuis.elapsed().unwrap_or_default().as_secs() / 60;
            let quoi = format!("ne répond plus depuis {min} min");
            ("muet", "✗", vec![quoi])
        }
        EtatDisque::Autre(e) => ("erreur", "✗", vec![e.clone()]),
    };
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
}

#[cfg(test)]
#[path = "mesure_tests.rs"]
mod tests;
