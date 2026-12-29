//! Lien permanent entre les machines : une connexion de contrôle par paire,
//! rappelée quand elle tombe, plus un flux par copie de données.
//!
//! Une seule machine de chaque paire a besoin d'être joignable : l'autre
//! appelle, et rappelle quand on lui demande un flux.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsAcceptor;

use crate::appel::{Flux, Service, TlsMachine, joindre, prioriser};
use crate::fil::Fil;
use crate::trame::{self, Accueil, Genre, MAX_CORPS, MAX_OUVERTURE, Ouverture, PROTOCOLE, Trame};
use crate::{Annuaire, ClePublique, Identite, LienError, Machine, tls};

/// Rythme des battements.
const BATTEMENT: Duration = Duration::from_secs(1);
/// Sans un octet reçu pendant ce temps, la connexion est tenue pour morte.
const SILENCE: Duration = Duration::from_secs(10);
/// Attente du premier message d'une connexion.
const ACCUEIL: Duration = Duration::from_secs(10);
/// Temps laissé à une connexion déjà là pour prouver qu'elle vit encore.
const PREUVE: Duration = Duration::from_secs(3);
/// Validité d'une demande de rappel.
const RAPPEL: Duration = Duration::from_secs(4);
/// Ouverture d'un flux en appelant l'autre machine, toutes adresses comprises.
const DIRECT: Duration = Duration::from_secs(4);
/// Au-delà, une connexion est tenue pour stable : les délais repartent de 1 s.
const STABLE: Duration = Duration::from_secs(30);
/// Appels d'une même machine servis en même temps. Au-delà, ses messages
/// attendent : une machine piratée ne remplit pas la mémoire de l'autre.
const APPELS: usize = 256;
/// Octets de ces appels gardés en mémoire.
const OCTETS: u32 = 4 * MAX_CORPS as u32;
/// Rappels en cours vers une même machine.
const RAPPELS: usize = 32;
/// Poignées de main en cours : pour une même adresse, puis en tout. Un inconnu
/// peut se dire machine, mais pas prendre la place des vraies.
const POIGNEES_PAR_ADRESSE: usize = 32;
const POIGNEES: usize = 1024;
/// Flux ouverts en même temps par une même machine ; les suivants sont coupés.
/// Chaque visiteur transmis en est un.
const FLUX: usize = 8192;

/// Délai avant le nouvel essai qui suit `echecs` échecs : 1, 2, 4… 60 s.
fn delai_rappel(echecs: u32) -> Duration {
    Duration::from_secs(1u64.checked_shl(echecs).map_or(60, |s| s.min(60)))
}

/// Connexion d'une autre machine arrivée par le 443 : la socket, ce qui en a déjà
/// été lu, et d'où elle vient. La poignée de main TLS reste à faire.
pub type Arrivee = (TcpStream, Vec<u8>, SocketAddr);

/// Ce qu'on sait d'une autre machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Presence {
    /// Reliée en ce moment.
    pub reliee: bool,
    /// Début du lien ouvert, ou du dernier.
    pub depuis: Option<Instant>,
    /// Dernier signe de vie.
    pub vu: Option<Instant>,
    /// Dernier aller-retour mesuré.
    pub aller_retour: Option<Duration>,
    /// Version de Ruche annoncée.
    pub version: String,
    /// Raison donnée par cette machine pour refuser le lien.
    pub refus: Option<String>,
}

type Reponse = Result<Vec<u8>, LienError>;
type Rendezvous = (u64, oneshot::Sender<Flux>);

/// Connexion de contrôle ouverte.
#[derive(Debug)]
struct Connexion {
    /// À qui elle mène : un numéro peut changer de clé.
    cle: ClePublique,
    /// Qui l'a appelée.
    par: u64,
    envoi: mpsc::Sender<Trame>,
    attentes: Mutex<HashMap<u64, oneshot::Sender<Reponse>>>,
    numero: AtomicU64,
    debut: Instant,
    /// Dernier octet reçu, en microsecondes depuis `debut`.
    vu: AtomicU64,
    /// Plus récent battement revenu, même unité.
    echo: watch::Sender<u64>,
    fin: watch::Sender<bool>,
}

impl Connexion {
    fn maintenant(&self) -> u64 {
        u64::try_from(self.debut.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn fermer(&self) {
        self.fin.send_replace(true);
    }

    async fn appeler(&self, genre: u8, corps: Vec<u8>, delai: Duration) -> Reponse {
        let numero = self.numero.fetch_add(1, Relaxed);
        let (tx, rx) = oneshot::channel();
        verrou(&self.attentes).insert(numero, tx);
        // Coupée entre-temps : personne ne répondrait.
        if *self.fin.borrow() {
            verrou(&self.attentes).remove(&numero);
            return Err(LienError::Absente);
        }
        let t = Trame {
            numero,
            genre: Genre::Appel,
            appel: genre,
            corps,
        };
        let echange = async {
            self.envoi.send(t).await.map_err(|_| LienError::Absente)?;
            rx.await.map_err(|_| LienError::SansReponse)?
        };
        let r = timeout(delai, echange).await;
        verrou(&self.attentes).remove(&numero);
        r.unwrap_or(Err(LienError::SansReponse))
    }

    /// Vrai si l'autre bout répond encore.
    async fn vivante(&self) -> bool {
        let depart = self.maintenant();
        let battement = Trame::vide(depart, Genre::Battement);
        let mut echo = self.echo.subscribe();
        let mut fin = self.fin.subscribe();
        let preuve = async {
            if self.envoi.send(battement).await.is_err() {
                return false;
            }
            tokio::select! {
                r = echo.wait_for(|e| *e >= depart) => r.is_ok(),
                _ = fin.wait_for(|f| *f) => false,
            }
        };
        timeout(PREUVE, preuve).await.unwrap_or(false)
    }
}

/// Connexion gardée le temps d'un dernier appel, coupée ensuite si la machine
/// a bien quitté le registre.
struct Adieu(Arc<Interieur>, Arc<Connexion>);

impl Drop for Adieu {
    fn drop(&mut self) {
        verrou(&self.0.adieux).remove(&self.1.cle);
        self.0.trier();
    }
}

/// Ce qu'une connexion peut occuper ici.
struct Places {
    appels: Arc<Semaphore>,
    octets: Arc<Semaphore>,
    rappels: Arc<Semaphore>,
}

impl Default for Places {
    fn default() -> Self {
        Places {
            appels: Arc::new(Semaphore::new(APPELS)),
            octets: Arc::new(Semaphore::new(OCTETS as usize)),
            rappels: Arc::new(Semaphore::new(RAPPELS)),
        }
    }
}

/// Machine du registre qui a, ou a eu, des flux.
#[derive(Debug)]
struct Admise {
    /// Faux dès qu'elle quitte le registre : coupe tous ses flux.
    encore: watch::Sender<bool>,
    places: Arc<Semaphore>,
}

#[derive(Debug)]
struct Interieur {
    moi: Identite,
    annuaire: Arc<dyn Annuaire>,
    service: Arc<dyn Service>,
    version: String,
    actives: Mutex<BTreeMap<u64, Arc<Connexion>>>,
    admises: Mutex<HashMap<ClePublique, Admise>>,
    /// Pour les connexions reçues.
    tls: Arc<rustls::ServerConfig>,
    poignees: Mutex<HashMap<IpAddr, usize>>,
    /// Machines retirées à qui on parle une dernière fois.
    adieux: Mutex<HashSet<ClePublique>>,
    rappels: Mutex<HashMap<[u8; 32], Rendezvous>>,
    /// Adresse qui a répondu la dernière fois, essayée en premier.
    bonnes: Mutex<HashMap<ClePublique, String>>,
    presences: watch::Sender<BTreeMap<u64, Presence>>,
    /// Vrai si le dernier flux s'est ouvert en appelant cette machine.
    directes: Mutex<HashMap<ClePublique, bool>>,
    /// Le registre ou les connexions ont changé.
    reveil: Notify,
    arret: watch::Sender<bool>,
}

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lien de cette machine avec les autres. S'arrête quand il est lâché.
#[derive(Debug)]
pub struct Lien(Arc<Interieur>);

impl Drop for Lien {
    fn drop(&mut self) {
        self.arreter();
    }
}

impl Lien {
    /// Coupe tout et n'accepte plus rien.
    pub fn arreter(&self) {
        self.0.arret.send_replace(true);
        for c in verrou(&self.0.actives).values() {
            c.fermer();
        }
        for a in verrou(&self.0.admises).values() {
            a.encore.send_replace(false);
        }
    }

    /// Démarre le lien. `entrees` : connexions de machines reçues sur le 443, et
    /// ce qui en a déjà été lu.
    pub fn demarrer(
        moi: Identite,
        annuaire: Arc<dyn Annuaire>,
        mut entrees: mpsc::Receiver<Arrivee>,
        service: Arc<dyn Service>,
        version: &str,
    ) -> Result<Arc<Lien>, LienError> {
        let i = Arc::new(Interieur {
            service,
            version: version.to_string(),
            actives: Mutex::default(),
            admises: Mutex::default(),
            tls: tls::serveur(&moi, annuaire.clone())?,
            poignees: Mutex::default(),
            moi,
            annuaire,
            adieux: Mutex::default(),
            rappels: Mutex::default(),
            bonnes: Mutex::default(),
            directes: Mutex::default(),
            presences: watch::Sender::default(),
            reveil: Notify::new(),
            arret: watch::Sender::new(false),
        });
        let (r, mut arret) = (i.clone(), i.arret.subscribe());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(a) = entrees.recv() => r.saluer(a),
                    _ = arret.wait_for(|a| *a) => return,
                }
            }
        });
        tokio::spawn(i.clone().veiller());
        Ok(Arc::new(Lien(i)))
    }

    /// À appeler quand le registre a changé : les machines retirées sont
    /// coupées aussitôt, les nouvelles appelées.
    pub fn revoir(&self) {
        self.0.trier();
        self.0.reveil.notify_waiters();
    }

    /// Ce qu'on sait des autres machines, mis à jour chaque seconde.
    pub fn presences(&self) -> watch::Receiver<BTreeMap<u64, Presence>> {
        self.0.presences.subscribe()
    }

    /// Appelle la machine `id` et attend sa réponse, `delai` au plus.
    pub async fn appeler(
        &self,
        id: u64,
        genre: u8,
        corps: Vec<u8>,
        delai: Duration,
    ) -> Result<Vec<u8>, LienError> {
        if corps.len() > MAX_CORPS {
            return Err(LienError::TropGros(corps.len()));
        }
        let c = self.0.active(id).ok_or(LienError::Absente)?;
        // Retirée du registre, elle n'a plus que son dernier appel.
        self.0.admise_par(id, &c).ok_or(LienError::Absente)?;
        c.appeler(genre, corps, delai).await
    }

    /// Dernier appel à une machine qu'on retire. À demander avant de la
    /// retirer du registre, à attendre après : sa clé n'ouvre déjà plus rien,
    /// seule sa connexion vit encore, `delai` au plus. Vrai si elle a répondu.
    pub fn congedier(
        &self,
        id: u64,
        genre: u8,
        corps: Vec<u8>,
        delai: Duration,
    ) -> impl Future<Output = bool> + Send + use<> {
        let adieu = self.0.active(id).map(|c| {
            verrou(&self.0.adieux).insert(c.cle);
            Adieu(self.0.clone(), c)
        });
        async move {
            let Some(a) = adieu else { return false };
            let r = a.1.appeler(genre, corps, delai).await;
            r.is_ok()
        }
    }

    /// Ouvre un flux vers la machine `id`, en l'appelant ou, si elle n'est pas
    /// joignable, en lui demandant de rappeler.
    pub async fn flux(&self, id: u64, ouverture: Vec<u8>) -> Result<Flux, LienError> {
        if ouverture.len() > MAX_OUVERTURE / 2 {
            return Err(LienError::TropGros(ouverture.len()));
        }
        let i = &self.0;
        let m = i.machine(id).ok_or(LienError::Absente)?;
        let c = i.active(id);
        // Reliée par son appel, elle n'est peut-être pas joignable : lui
        // demander de rappeler, sauf si l'appeler a marché la dernière fois.
        let appelle = c.as_ref().is_some_and(|c| c.par == id);
        let direct = verrou(&i.directes).get(&m.cle).copied().unwrap_or(!appelle);
        for direct in [direct, !direct] {
            let essai = async {
                match (direct, &c) {
                    (true, _) if m.adresses.is_empty() => Err(LienError::Absente),
                    (true, _) => {
                        let r = timeout(DIRECT, i.ouvrir(&m, &ouverture)).await;
                        r.unwrap_or(Err(LienError::SansReponse))
                    }
                    (false, Some(c)) => self.rappel(id, c, &ouverture).await,
                    (false, None) => Err(LienError::Absente),
                }
            };
            // Un visiteur attend : l'autre voie a aussi son tour.
            if let Ok(f) = essai.await {
                verrou(&i.directes).insert(m.cle, direct);
                return Ok(f);
            }
        }
        Err(if c.is_some() {
            LienError::SansReponse
        } else {
            LienError::Absente
        })
    }

    /// Demande à la machine `id` d'ouvrir elle-même le flux.
    async fn rappel(&self, id: u64, c: &Connexion, ouverture: &[u8]) -> Result<Flux, LienError> {
        let i = &self.0;
        let mut jeton = [0u8; 32];
        SystemRandom::new()
            .fill(&mut jeton)
            .map_err(|_| LienError::Tls("tirage impossible".into()))?;
        let (tx, rx) = oneshot::channel();
        verrou(&i.rappels).insert(jeton, (id, tx));
        // Retiré aussi quand le visiteur part avant la réponse.
        let _attendu = Attendu(i, jeton);
        let demande = Trame {
            corps: [&jeton[..], ouverture].concat(),
            ..Trame::vide(0, Genre::DemandeFlux)
        };
        let r = timeout(RAPPEL, async {
            c.envoi.send(demande).await.ok()?;
            rx.await.ok()
        })
        .await;
        r.ok().flatten().ok_or(LienError::SansReponse)
    }
}

/// Rappel demandé, oublié quand plus personne ne l'attend.
struct Attendu<'a>(&'a Interieur, [u8; 32]);

impl Drop for Attendu<'_> {
    fn drop(&mut self) {
        verrou(&self.0.rappels).remove(&self.1);
    }
}

impl Interieur {
    fn mon_id(&self) -> Option<u64> {
        self.annuaire.par_cle(&self.moi.cle()).map(|m| m.id)
    }

    fn machine(&self, id: u64) -> Option<Machine> {
        self.annuaire.toutes().into_iter().find(|m| m.id == id)
    }

    /// La machine `id`, si c'est encore elle au bout de cette connexion.
    fn admise_par(&self, id: u64, c: &Connexion) -> Option<Machine> {
        self.machine(id).filter(|m| m.cle == c.cle)
    }

    /// Ouvre un flux en appelant cette machine.
    async fn ouvrir(&self, m: &Machine, ouverture: &[u8]) -> Result<Flux, LienError> {
        let mut s = self.joindre(m, false).await?;
        let o = Ouverture::Flux {
            corps: ouverture.to_vec(),
        };
        let envoi = trame::envoyer(&mut s, &o).await;
        envoi.map_err(|_| LienError::Absente)?;
        Ok(Flux::nouveau(s, self.encore(m.cle)))
    }

    /// Appelle cette machine, à l'adresse qui a déjà répondu d'abord.
    async fn joindre(&self, m: &Machine, prioritaire: bool) -> Result<TlsMachine, LienError> {
        let bonne = verrou(&self.bonnes).get(&m.cle).cloned();
        let bonne = bonne.filter(|b| m.adresses.contains(b));
        let r = joindre(&self.moi, m.cle, bonne.as_ref(), &m.adresses, prioritaire).await;
        let mut bonnes = verrou(&self.bonnes);
        match r {
            Ok((s, adresse)) => {
                bonnes.insert(m.cle, adresse);
                Ok(s)
            }
            Err(e) => {
                bonnes.remove(&m.cle);
                Err(e)
            }
        }
    }

    fn active(&self, id: u64) -> Option<Arc<Connexion>> {
        verrou(&self.actives).get(&id).cloned()
    }

    fn admise<T>(&self, cle: ClePublique, f: impl FnOnce(&Admise) -> T) -> T {
        f(verrou(&self.admises).entry(cle).or_insert_with(|| Admise {
            encore: watch::Sender::new(true),
            places: Arc::new(Semaphore::new(FLUX)),
        }))
    }

    /// Suit la présence de cette clé dans le registre.
    fn encore(&self, cle: ClePublique) -> watch::Receiver<bool> {
        self.admise(cle, |a| a.encore.subscribe())
    }

    /// Place pour un flux ouvert par cette machine, s'il en reste.
    fn place(&self, cle: ClePublique) -> Option<OwnedSemaphorePermit> {
        self.admise(cle, |a| a.places.clone().try_acquire_owned().ok())
    }

    fn noter(&self, id: u64, f: impl FnOnce(&mut Presence)) {
        self.presences.send_modify(|p| f(p.entry(id).or_default()));
    }

    /// Coupe ce qui vient de machines absentes du registre.
    fn trier(&self) {
        let connues = self.annuaire.toutes();
        let connue = |id: &u64| connues.iter().any(|m| m.id == *id);
        let admise = |cle: &ClePublique| connues.iter().any(|m| m.cle == *cle);
        verrou(&self.admises).retain(|cle, a| {
            admise(cle) || {
                a.encore.send_replace(false);
                false
            }
        });
        let adieux = verrou(&self.adieux).clone();
        for (id, c) in verrou(&self.actives).iter() {
            let encore = connues.iter().any(|m| m.id == *id && m.cle == c.cle);
            if !encore && !adieux.contains(&c.cle) {
                c.fermer();
            }
        }
        self.presences.send_if_modified(|p| {
            p.len() != {
                p.retain(|id, _| connue(id));
                p.len()
            }
        });
    }

    /// Garde un appelant par machine du registre.
    async fn veiller(self: Arc<Self>) {
        let mut arret = self.arret.subscribe();
        let mut appelants: HashMap<u64, tokio::task::JoinHandle<()>> = HashMap::new();
        let mut tic = tokio::time::interval(BATTEMENT);
        loop {
            self.trier();
            let connues = self.annuaire.toutes();
            appelants.retain(|id, t| {
                let garder = connues.iter().any(|m| m.id == *id) && !t.is_finished();
                if !garder {
                    t.abort();
                }
                garder
            });
            if let Some(moi) = self.mon_id() {
                for m in connues.iter().filter(|m| m.id != moi) {
                    appelants
                        .entry(m.id)
                        .or_insert_with(|| tokio::spawn(self.clone().relier(moi, m.id)));
                }
            }
            tokio::select! {
                _ = tic.tick() => {}
                _ = arret.wait_for(|a| *a) => break,
            }
        }
        for t in appelants.into_values() {
            t.abort();
        }
    }

    /// Appelle la machine `id` tant qu'elle n'est pas reliée.
    async fn relier(self: Arc<Self>, moi: u64, id: u64) {
        let mut echecs = 0;
        loop {
            if let Some(c) = self.active(id) {
                let _ = c.fin.subscribe().wait_for(|f| *f).await;
                if c.debut.elapsed() >= STABLE {
                    echecs = 0;
                }
                // Laisse le temps de retirer la connexion finie.
                tokio::time::sleep(Duration::from_millis(50)).await;
                if self.active(id).is_some() {
                    continue;
                }
            } else {
                let Some(m) = self.machine(id) else { return };
                if !m.adresses.is_empty() && self.clone().appeler_machine(moi, &m).await.is_ok() {
                    continue;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(delai_rappel(echecs)) => echecs = echecs.saturating_add(1),
                _ = self.reveil.notified() => echecs = 0,
            }
        }
    }

    async fn appeler_machine(self: Arc<Self>, moi: u64, m: &Machine) -> Result<(), LienError> {
        let mut s = self.joindre(m, true).await?;
        let o = Ouverture::Controle {
            protocole: PROTOCOLE,
            version: self.version.clone(),
        };
        let accueil = async {
            trame::envoyer(&mut s, &o).await?;
            trame::recevoir(&mut s, MAX_OUVERTURE).await
        };
        match timeout(ACCUEIL, accueil).await {
            Ok(Ok(Accueil::Bienvenue { version, .. })) => {
                self.installer(m, moi, version, s);
                Ok(())
            }
            Ok(Ok(Accueil::Refus { raison })) => {
                // Appels croisés : l'autre connexion est déjà là, ce refus est normal.
                if self.active(m.id).is_none() {
                    ruche_journal::warn!("{} refuse le lien : {raison}", m.nom);
                    self.noter(m.id, |p| p.refus = Some(raison.clone()));
                }
                Err(LienError::Refus(raison))
            }
            _ => Err(LienError::SansReponse),
        }
    }

    /// Poignée de main d'une connexion reçue, si elle a sa place.
    fn saluer(self: &Arc<Self>, (tcp, lu, adresse): Arrivee) {
        let ip = adresse.ip();
        {
            let mut p = verrou(&self.poignees);
            let ici = p.get(&ip).copied().unwrap_or(0);
            if ici >= POIGNEES_PAR_ADRESSE || p.values().sum::<usize>() >= POIGNEES {
                return;
            }
            p.insert(ip, ici + 1);
        }
        let i = self.clone();
        tokio::spawn(async move {
            let poignee = async {
                let fil = Fil::nouveau(tcp, lu).ok()?;
                TlsAcceptor::from(i.tls.clone()).accept(fil).await.ok()
            };
            let s = timeout(ACCUEIL, poignee).await;
            i.rendre_place(ip);
            if let Ok(Some(s)) = s {
                i.recevoir(s.into()).await;
            }
        });
    }

    fn rendre_place(&self, ip: IpAddr) {
        let mut p = verrou(&self.poignees);
        if let Some(n) = p.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                p.remove(&ip);
            }
        }
    }

    /// Première demande d'une connexion reçue.
    async fn recevoir(self: Arc<Self>, mut s: TlsMachine) {
        let Some(cle) = tls::cle_du_pair(s.get_ref().1.peer_certificates()) else {
            return;
        };
        let Ok(Ok(o)) = timeout(ACCUEIL, trame::recevoir(&mut s, MAX_OUVERTURE)).await else {
            return;
        };
        let de = self.annuaire.par_cle(&cle);
        match (o, de) {
            (Ouverture::Controle { protocole, version }, Some(m)) => {
                self.accueillir(m, protocole, version, s).await;
            }
            (Ouverture::Flux { corps }, Some(m)) => {
                let Some(_place) = self.place(m.cle) else {
                    return;
                };
                let f = Flux::nouveau(s, self.encore(m.cle));
                self.service.flux(m, corps, f).await;
            }
            (Ouverture::Rappel { jeton }, Some(m)) => {
                let mut r = verrou(&self.rappels);
                if r.get(&jeton).is_some_and(|(id, _)| *id == m.id)
                    && let Some((_, tx)) = r.remove(&jeton)
                {
                    let _ = tx.send(Flux::nouveau(s, self.encore(m.cle)));
                }
            }
            // Retirée depuis la poignée de main : rien à répondre.
            _ => {}
        }
    }

    /// Accepte ou refuse la connexion de contrôle d'une machine du registre.
    async fn accueillir(
        self: Arc<Self>,
        m: Machine,
        protocole: u16,
        version: String,
        mut s: TlsMachine,
    ) {
        let raison = if protocole != PROTOCOLE {
            Some("error[R1506]: versions de Ruche trop éloignées : mettez à jour".to_string())
        } else {
            match self.active(m.id) {
                None => None,
                // Appels croisés : celle du plus petit numéro reste, des deux côtés.
                Some(c) if m.id < c.par => None,
                Some(c) if !c.vivante().await => None,
                Some(c) if c.par != m.id => Some("déjà reliée".to_string()),
                Some(_) => {
                    let e = format!(
                        "error[R1504]: une autre machine utilise déjà l'identité de « {} » : \
                         disque copié ? Arrêtez l'une des deux",
                        m.nom
                    );
                    ruche_journal::error!("{e}");
                    Some(e)
                }
            }
        };
        prioriser(s.get_ref().0);
        let a = match &raison {
            Some(r) => Accueil::Refus { raison: r.clone() },
            None => Accueil::Bienvenue {
                version: self.version.clone(),
                corps: Vec::new(),
            },
        };
        let ecrit = matches!(
            timeout(ACCUEIL, trame::envoyer(&mut s, &a)).await,
            Ok(Ok(()))
        );
        if raison.is_some() || !ecrit {
            let _ = timeout(PREUVE, s.shutdown()).await;
            return;
        }
        self.installer(&m, m.id, version, s);
    }

    /// Fait de `s` la connexion de contrôle avec `m`, appelée par `par`.
    fn installer(self: Arc<Self>, m: &Machine, par: u64, version: String, s: TlsMachine) {
        let id = m.id;
        let (envoi, file) = mpsc::channel(256);
        let c = Arc::new(Connexion {
            cle: m.cle,
            par,
            envoi,
            attentes: Mutex::default(),
            numero: AtomicU64::new(1),
            debut: Instant::now(),
            vu: AtomicU64::new(0),
            echo: watch::Sender::new(0),
            fin: watch::Sender::new(false),
        });
        {
            let mut actives = verrou(&self.actives);
            // Retirée ou arrêté pendant la poignée de main.
            if *self.arret.borrow() || self.machine(id).map(|m| m.cle) != Some(c.cle) {
                return;
            }
            match actives.get(&id) {
                // Notre appel a croisé le sien, qui gagne.
                Some(a) if a.par < par && !*a.fin.borrow() => return,
                Some(a) => a.fermer(),
                None => {}
            }
            actives.insert(id, c.clone());
        }
        self.noter(id, |p| {
            *p = Presence {
                reliee: true,
                depuis: Some(Instant::now()),
                vu: Some(Instant::now()),
                aller_retour: None,
                version,
                refus: None,
            }
        });
        self.reveil.notify_waiters();
        tokio::spawn(self.tenir(id, c, file, s));
    }

    /// Fait vivre une connexion jusqu'à sa coupure.
    async fn tenir(
        self: Arc<Self>,
        id: u64,
        c: Arc<Connexion>,
        mut file: mpsc::Receiver<Trame>,
        s: TlsMachine,
    ) {
        let (mut r, mut w) = tokio::io::split(s);
        let ecrire = async {
            while let Some(t) = file.recv().await {
                t.ecrire(&mut w).await?;
                while let Ok(t) = file.try_recv() {
                    t.ecrire(&mut w).await?;
                }
                w.flush().await?;
            }
            std::io::Result::Ok(())
        };
        let lire = async {
            let places = Places::default();
            loop {
                let t = Trame::lire(&mut r, || c.vu.store(c.maintenant(), Relaxed)).await?;
                self.traiter(id, &c, &places, t).await?;
            }
            #[allow(unreachable_code)]
            std::io::Result::Ok(())
        };
        let battre = async {
            let mut tic = tokio::time::interval(BATTEMENT);
            loop {
                tic.tick().await;
                // File pleine : ce qui y attend prouvera aussi la vie du lien.
                let _ = c
                    .envoi
                    .try_send(Trame::vide(c.maintenant(), Genre::Battement));
                let vu = Duration::from_micros(c.vu.load(Relaxed));
                if c.debut.elapsed().saturating_sub(vu) > SILENCE {
                    return;
                }
                self.noter(id, |p| {
                    p.vu = Some(c.debut + vu);
                });
            }
        };
        let mut fin = c.fin.subscribe();
        tokio::select! {
            _ = ecrire => {}
            _ = lire => {}
            _ = battre => {}
            _ = fin.wait_for(|f| *f) => {}
        }
        c.fermer();
        // Les appels en attente apprennent la coupure tout de suite.
        verrou(&c.attentes).clear();
        let mut actives = verrou(&self.actives);
        if actives.get(&id).is_some_and(|a| Arc::ptr_eq(a, &c)) {
            actives.remove(&id);
            drop(actives);
            if self.machine(id).is_some() {
                self.noter(id, |p| p.reliee = false);
            }
        }
    }

    async fn traiter(
        self: &Arc<Self>,
        id: u64,
        c: &Arc<Connexion>,
        places: &Places,
        t: Trame,
    ) -> std::io::Result<()> {
        let ferme = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        match t.genre {
            Genre::Battement => {
                let _ = c.envoi.try_send(Trame::vide(t.numero, Genre::Echo));
            }
            Genre::Echo => {
                let ar = Duration::from_micros(c.maintenant().saturating_sub(t.numero));
                c.echo.send_if_modified(|e| {
                    let neuf = t.numero > *e;
                    *e = t.numero.max(*e);
                    neuf
                });
                self.noter(id, |p| p.aller_retour = Some(ar));
            }
            Genre::Reponse | Genre::Echec => {
                if let Some(tx) = verrou(&c.attentes).remove(&t.numero) {
                    let _ = tx.send(match t.genre {
                        Genre::Reponse => Ok(t.corps),
                        _ => Err(LienError::Refus(
                            String::from_utf8_lossy(&t.corps).into_owned(),
                        )),
                    });
                }
            }
            Genre::Appel => {
                let Some(m) = self.admise_par(id, c) else {
                    // Couper ici perdrait la réponse à son dernier appel ;
                    // `trier` coupe quand ce n'en est pas un.
                    let refus = Trame {
                        corps: b"machine absente du registre".to_vec(),
                        ..Trame::vide(t.numero, Genre::Echec)
                    };
                    let _ = c.envoi.try_send(refus);
                    return Ok(());
                };
                // Rien d'autre n'est lu tant qu'il n'y a pas de place ; si cela
                // dure, la connexion passe pour muette et tombe.
                let taille = u32::try_from(t.corps.len()).unwrap_or(OCTETS);
                let place = (
                    places.appels.clone().acquire_owned().await,
                    places.octets.clone().acquire_many_owned(taille).await,
                );
                let (moi, c) = (self.clone(), c.clone());
                tokio::spawn(async move {
                    let _place = place;
                    let r = moi.service.appel(m, t.appel, t.corps).await;
                    let (genre, corps) = match r {
                        Ok(b) if b.len() <= MAX_CORPS => (Genre::Reponse, b),
                        Ok(b) => (
                            Genre::Echec,
                            LienError::TropGros(b.len()).to_string().into(),
                        ),
                        Err(e) => (Genre::Echec, e.into_bytes()),
                    };
                    let rep = Trame {
                        corps,
                        ..Trame::vide(t.numero, genre)
                    };
                    let mut fin = c.fin.subscribe();
                    tokio::select! {
                        _ = c.envoi.send(rep) => {}
                        _ = fin.wait_for(|f| *f) => {}
                    }
                });
            }
            Genre::DemandeFlux => {
                let m = self.admise_par(id, c).ok_or_else(ferme)?;
                let Some((jeton, ouverture)) = t.corps.split_first_chunk::<32>() else {
                    return Err(ferme());
                };
                let (moi, jeton, ouverture) = (self.clone(), *jeton, ouverture.to_vec());
                let rappel = places.rappels.clone().acquire_owned().await;
                let Some(place) = self.place(m.cle) else {
                    return Ok(());
                };
                tokio::spawn(async move {
                    let _place = place;
                    let Ok(mut s) = moi.joindre(&m, false).await else {
                        return;
                    };
                    if trame::envoyer(&mut s, &Ouverture::Rappel { jeton })
                        .await
                        .is_ok()
                    {
                        drop(rappel);
                        let f = Flux::nouveau(s, moi.encore(m.cle));
                        moi.service.flux(m, ouverture, f).await;
                    }
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redial_delays_double_up_to_a_minute() {
        let d: Vec<u64> = (0..8).map(|n| delai_rappel(n).as_secs()).collect();
        assert_eq!(d, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(delai_rappel(500).as_secs(), 60);
    }
}
