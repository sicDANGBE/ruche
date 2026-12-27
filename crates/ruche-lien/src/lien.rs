//! Lien permanent entre les machines : une connexion de contrôle par paire,
//! rappelée quand elle tombe, plus un flux par copie de données.
//!
//! Une seule machine de chaque paire a besoin d'être joignable : l'autre
//! appelle, et rappelle quand on lui demande un flux.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsStream;

use crate::appel::{Flux, Service, TlsMachine, joindre, prioriser};
use crate::trame::{self, Accueil, Genre, MAX_CORPS, MAX_OUVERTURE, Ouverture, PROTOCOLE, Trame};
use crate::{Annuaire, Identite, LienError, Machine, tls};

/// Rythme des battements.
const BATTEMENT: Duration = Duration::from_secs(1);
/// Sans un octet reçu pendant ce temps, la connexion est tenue pour morte.
const SILENCE: Duration = Duration::from_secs(10);
/// Attente du premier message d'une connexion.
const ACCUEIL: Duration = Duration::from_secs(10);
/// Temps laissé à une connexion déjà là pour prouver qu'elle vit encore.
const PREUVE: Duration = Duration::from_secs(3);
/// Validité d'une demande de rappel.
const RAPPEL: Duration = Duration::from_secs(10);
/// Au-delà, une connexion est tenue pour stable : les délais repartent de 1 s.
const STABLE: Duration = Duration::from_secs(30);
/// Appels d'une même machine servis en même temps.
const APPELS: usize = 256;

/// Délai avant le nouvel essai qui suit `echecs` échecs : 1, 2, 4… 60 s.
fn delai_rappel(echecs: u32) -> Duration {
    Duration::from_secs(1u64.checked_shl(echecs).map_or(60, |s| s.min(60)))
}

/// Ce qu'on sait d'une autre machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Presence {
    /// Reliée en ce moment.
    pub reliee: bool,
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

#[derive(Debug)]
struct Interieur {
    moi: Identite,
    annuaire: Arc<dyn Annuaire>,
    service: Arc<dyn Service>,
    version: String,
    actives: Mutex<BTreeMap<u64, Arc<Connexion>>>,
    /// Faux dès qu'une machine quitte le registre : coupe tous ses flux.
    admises: Mutex<HashMap<u64, watch::Sender<bool>>>,
    rappels: Mutex<HashMap<[u8; 32], Rendezvous>>,
    presences: watch::Sender<BTreeMap<u64, Presence>>,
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
        self.0.arret.send_replace(true);
        for c in verrou(&self.0.actives).values() {
            c.fermer();
        }
        for a in verrou(&self.0.admises).values() {
            a.send_replace(false);
        }
    }
}

impl Lien {
    /// Démarre le lien. `entrees` : connexions de machines reçues sur le 443.
    pub fn demarrer(
        moi: Identite,
        annuaire: Arc<dyn Annuaire>,
        mut entrees: mpsc::Receiver<(tokio_rustls::server::TlsStream<TcpStream>, SocketAddr)>,
        service: Arc<dyn Service>,
        version: &str,
    ) -> Arc<Lien> {
        let i = Arc::new(Interieur {
            moi,
            annuaire,
            service,
            version: version.to_string(),
            actives: Mutex::default(),
            admises: Mutex::default(),
            rappels: Mutex::default(),
            presences: watch::Sender::default(),
            reveil: Notify::new(),
            arret: watch::Sender::new(false),
        });
        let (r, mut arret) = (i.clone(), i.arret.subscribe());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some((s, _)) = entrees.recv() => {
                        tokio::spawn(r.clone().recevoir(s.into()));
                    }
                    _ = arret.wait_for(|a| *a) => return,
                }
            }
        });
        tokio::spawn(i.clone().veiller());
        Arc::new(Lien(i))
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
        let numero = c.numero.fetch_add(1, Relaxed);
        let (tx, rx) = oneshot::channel();
        verrou(&c.attentes).insert(numero, tx);
        // Coupée entre-temps : personne ne répondrait.
        if *c.fin.borrow() {
            verrou(&c.attentes).remove(&numero);
            return Err(LienError::Absente);
        }
        let t = Trame {
            numero,
            genre: Genre::Appel,
            appel: genre,
            corps,
        };
        let echange = async {
            c.envoi.send(t).await.map_err(|_| LienError::Absente)?;
            rx.await.map_err(|_| LienError::SansReponse)?
        };
        let r = timeout(delai, echange).await;
        verrou(&c.attentes).remove(&numero);
        r.unwrap_or(Err(LienError::SansReponse))
    }

    /// Ouvre un flux vers la machine `id`, en l'appelant ou, si elle n'est pas
    /// joignable, en lui demandant de rappeler.
    pub async fn flux(&self, id: u64, ouverture: Vec<u8>) -> Result<Flux, LienError> {
        if ouverture.len() > MAX_OUVERTURE / 2 {
            return Err(LienError::TropGros(ouverture.len()));
        }
        let i = &self.0;
        let m = i.machine(id).ok_or(LienError::Absente)?;
        if !m.adresses.is_empty()
            && let Ok((_, mut s)) = joindre(&i.moi, m.cle, &m.adresses, false).await
        {
            let o = Ouverture::Flux {
                corps: ouverture.clone(),
            };
            if trame::envoyer(&mut s, &o).await.is_ok() {
                return Ok(Flux::nouveau(s, i.admise(id)));
            }
        }
        let c = i.active(id).ok_or(LienError::Absente)?;
        let mut jeton = [0u8; 32];
        SystemRandom::new()
            .fill(&mut jeton)
            .map_err(|_| LienError::Tls("tirage impossible".into()))?;
        let (tx, rx) = oneshot::channel();
        verrou(&i.rappels).insert(jeton, (id, tx));
        let demande = Trame {
            corps: [&jeton[..], &ouverture].concat(),
            ..Trame::vide(0, Genre::DemandeFlux)
        };
        let r = timeout(RAPPEL, async {
            c.envoi.send(demande).await.ok()?;
            rx.await.ok()
        })
        .await;
        verrou(&i.rappels).remove(&jeton);
        r.ok().flatten().ok_or(LienError::SansReponse)
    }
}

impl Interieur {
    fn mon_id(&self) -> Option<u64> {
        self.annuaire.par_cle(&self.moi.cle()).map(|m| m.id)
    }

    fn machine(&self, id: u64) -> Option<Machine> {
        self.annuaire.toutes().into_iter().find(|m| m.id == id)
    }

    fn active(&self, id: u64) -> Option<Arc<Connexion>> {
        verrou(&self.actives).get(&id).cloned()
    }

    fn admise(&self, id: u64) -> watch::Receiver<bool> {
        verrou(&self.admises)
            .entry(id)
            .or_insert_with(|| watch::Sender::new(true))
            .subscribe()
    }

    fn noter(&self, id: u64, f: impl FnOnce(&mut Presence)) {
        self.presences.send_modify(|p| f(p.entry(id).or_default()));
    }

    /// Coupe ce qui vient de machines absentes du registre.
    fn trier(&self) {
        let connues = self.annuaire.toutes();
        let connue = |id: &u64| connues.iter().any(|m| m.id == *id);
        verrou(&self.admises).retain(|id, a| {
            connue(id) || {
                a.send_replace(false);
                false
            }
        });
        for (id, c) in verrou(&self.actives).iter() {
            if !connue(id) {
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
        let (_, mut s) = joindre(&self.moi, m.cle, &m.adresses, true).await?;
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
                self.installer(m.id, moi, version, s);
                Ok(())
            }
            Ok(Ok(Accueil::Refus { raison })) => {
                ruche_journal::warn!("{} refuse le lien : {raison}", m.nom);
                self.noter(m.id, |p| p.refus = Some(raison.clone()));
                Err(LienError::Refus(raison))
            }
            _ => Err(LienError::SansReponse),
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
                let f = Flux::nouveau(s, self.admise(m.id));
                self.service.flux(m, corps, f).await;
            }
            (Ouverture::Rappel { jeton }, Some(m)) => {
                let mut r = verrou(&self.rappels);
                if r.get(&jeton).is_some_and(|(id, _)| *id == m.id)
                    && let Some((_, tx)) = r.remove(&jeton)
                {
                    let _ = tx.send(Flux::nouveau(s, self.admise(m.id)));
                }
            }
            // Déjà membre : la réponse à sa première demande a pu se perdre.
            (Ouverture::Rejoindre { corps }, _) => {
                let a = match self.service.rejoindre(cle, corps).await {
                    Ok(corps) => Accueil::Bienvenue {
                        version: self.version.clone(),
                        corps,
                    },
                    Err(raison) => Accueil::Refus { raison },
                };
                let _ = trame::envoyer(&mut s, &a).await;
                let _ = s.shutdown().await;
            }
            // Inconnue qui veut autre chose : rien à répondre.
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
        self.installer(m.id, m.id, version, s);
    }

    /// Fait de `s` la connexion de contrôle avec `id`, appelée par `par`.
    fn installer(self: Arc<Self>, id: u64, par: u64, version: String, s: TlsMachine) {
        let (envoi, file) = mpsc::channel(256);
        let c = Arc::new(Connexion {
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
            if *self.arret.borrow() || self.machine(id).is_none() {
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
        s: TlsStream<TcpStream>,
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
            let places = Arc::new(Semaphore::new(APPELS));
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
        places: &Arc<Semaphore>,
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
                let m = self.machine(id).ok_or_else(ferme)?;
                let place = places.clone().try_acquire_owned();
                let (moi, c) = (self.clone(), c.clone());
                tokio::spawn(async move {
                    let r = match &place {
                        Ok(_) => moi.service.appel(m, t.appel, t.corps).await,
                        Err(_) => Err("machine occupée : réessayez".to_string()),
                    };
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
                let m = self.machine(id).ok_or_else(ferme)?;
                let Some((jeton, ouverture)) = t.corps.split_first_chunk::<32>() else {
                    return Err(ferme());
                };
                let (moi, jeton, ouverture) = (self.clone(), *jeton, ouverture.to_vec());
                tokio::spawn(async move {
                    let Ok((_, mut s)) = joindre(&moi.moi, m.cle, &m.adresses, false).await else {
                        return;
                    };
                    if trame::envoyer(&mut s, &Ouverture::Rappel { jeton })
                        .await
                        .is_ok()
                    {
                        let f = Flux::nouveau(s, moi.admise(id));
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
