//! Copier sur le disque d'une autre machine du cluster, et y relire.
//!
//! `ruche __coffre` reste sans réseau : il parle à ce démon par un canal, comme à un
//! disque. Le démon porte les octets par le lien, chiffrés des deux bouts. Coupé, il le dit
//! au processus, qui refait sa demande ; il ouvre alors un autre flux. L'autre bout est
//! dans [`super::recevoir`].

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use ruche_api::Tuyau;
pub(super) use ruche_coffre::distant::entete;
use ruche_coffre::distant::{MORCEAU, Reponse, Requete, comprendre, taille_entete};
use ruche_config::DisqueSpec;
use ruche_core::Name;
use ruche_lien::Machine;
use ruche_state::{Registre, Store};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::UnixStream;
use tokio::task::AbortHandle;

use super::Echec;
use super::debit::Debit;
use super::processus::{But, Loin};
use super::service::{Coffre, duree, nom_machine};

/// Entre deux regards à une machine qui se tait.
const REGARD: Duration = Duration::from_secs(5);
/// Temps laissé à un flux pour s'ouvrir de nouveau, ou se fermer.
const FLUX: Duration = Duration::from_secs(20);
/// Plus long texte d'une autre machine montré ici.
const TEXTE: usize = 500;

/// Les autres machines, vues d'ici.
pub trait Route: Send + Sync {
    /// Ouvre un flux vers le dépôt décrit par `demande`.
    fn ouvrir(
        &self,
        machine: u64,
        demande: Vec<u8>,
    ) -> BoxFuture<'_, Result<Box<dyn Tuyau>, String>>;
    /// Demande les dépôts d'ici qui sont sur un de ses disques.
    fn presents(&self, machine: u64, disque: Vec<u8>) -> BoxFuture<'_, Result<Vec<u8>, String>>;
    /// Vrai si elle ne donne plus signe de vie.
    fn partie(&self, machine: u64) -> bool;
}

/// Ce que cette machine tient pour les autres. `de` vient du lien, jamais de la demande.
pub trait Receveur: Send + Sync {
    /// Sert une machine qui vient dans son dépôt.
    fn tenir(
        self: Arc<Self>,
        de: Machine,
        demande: Vec<u8>,
        flux: Box<dyn Tuyau>,
    ) -> BoxFuture<'static, ()>;
    /// Numéros de ses dépôts sur ce disque.
    fn presents(
        self: Arc<Self>,
        de: Machine,
        disque: Vec<u8>,
    ) -> BoxFuture<'static, Result<Vec<u8>, String>>;
    /// Ce qu'un arrêt de Ruche couperait ici en ce moment : `copie` ou `restauration`.
    fn occupation(&self) -> Option<&'static str>;
}

/// Le dépôt où cette machine veut aller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Demande {
    pub(super) disque: Name,
    pub(super) numero: u64,
    pub(super) but: But,
}

/// Première réponse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Accueil {
    Ouvert,
    /// Le disque travaille. La vraie réponse suit.
    Attends,
    /// Un code et une raison.
    Refus(String, String),
}

/// Une autre machine du cluster, qui a le disque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Voisine {
    pub(super) id: u64,
    pub(super) nom: Name,
}

/// Ce qu'une autre machine a dit, sans rien qui fausse un écran ou un journal.
fn propre(texte: &str) -> String {
    let mots = texte.chars().filter(|c| !c.is_control());
    mots.take(TEXTE).collect()
}

fn refusee(m: &Voisine, code: &str, texte: &str) -> Echec {
    let connu = code.len() == 5 && code.starts_with("R17");
    let code = if connu && code.is_ascii() {
        code
    } else {
        "R1723"
    };
    Echec::new(code, format!("« {} » répond : {}", m.nom, propre(texte)))
}

fn injoignable(m: &Voisine, raison: &str) -> Echec {
    let raison = propre(raison);
    Echec::new("R1742", format!("« {} » ne répond pas : {raison}", m.nom))
}

/// Lit un en-tête, et le rend aussi tel quel.
async fn tete<T: DeserializeOwned>(
    canal: &mut (impl AsyncRead + Unpin + ?Sized),
) -> io::Result<(Vec<u8>, T)> {
    let mut t = [0; 4];
    canal.read_exact(&mut t).await?;
    let mut tout = t.to_vec();
    tout.resize(4 + taille_entete(t)?, 0);
    canal.read_exact(&mut tout[4..]).await?;
    let compris = comprendre(&tout[4..])?;
    Ok((tout, compris))
}

/// Chemin vers un dépôt tenu par une autre machine.
pub(super) struct Voie {
    route: Arc<dyn Route>,
    voisine: Voisine,
    demande: Vec<u8>,
    reponse: Duration,
    /// Temps donné en tout à une machine qui dit d'attendre.
    accueil: Duration,
    debit: Arc<Debit>,
    /// Écrit dans le disque.
    debit_max: Option<u64>,
}

/// Pourquoi une demande n'a pas eu toute sa réponse.
enum Rate {
    /// Rien n'en est encore arrivé au processus.
    Coupe(String),
    /// Le processus en a déjà reçu une partie.
    AuMilieu,
    /// Le processus n'est plus là.
    Fini,
}

impl Voie {
    /// Ouvre le dépôt là-bas. L'erreur est celle de l'autre machine, si elle en dit une.
    /// `enfant` : le processus qui attend, à prévenir si c'est long.
    async fn ouvrir(&self, mut enfant: Option<&mut UnixStream>) -> Result<Box<dyn Tuyau>, Echec> {
        let non = |r: &str| injoignable(&self.voisine, r);
        let flux = self.route.ouvrir(self.voisine.id, self.demande.clone());
        let flux = tokio::time::timeout(FLUX, flux).await;
        let mut flux = flux
            .map_err(|_| non("délai dépassé"))?
            .map_err(|e| non(&e))?;
        let debut = Instant::now();
        while debut.elapsed() < self.accueil {
            let accueil = self.garder(tete::<Accueil>(&mut flux));
            // Son disque a le temps de se réveiller, et une visite d'avant, de finir.
            match tokio::time::timeout(self.reponse * 2, accueil).await {
                Ok(Ok((_, Accueil::Ouvert))) => return Ok(flux),
                Ok(Ok((_, Accueil::Attends))) => {
                    if let Some(e) = &mut enfant {
                        let dit = entete(&Reponse::Attends).unwrap_or_default();
                        // Parti, cela se verra à la prochaine réponse.
                        let _ = e.write_all(&dit).await;
                    }
                }
                Ok(Ok((_, Accueil::Refus(code, texte)))) => {
                    return Err(refusee(&self.voisine, &code, &texte));
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Err(non(
                        "elle a coupé sans rien dire ; sa version de Ruche est peut-être trop ancienne",
                    ));
                }
                Ok(Err(e)) => return Err(non(&e.to_string())),
                Err(_) => break,
            }
        }
        Err(non("son disque ne répond pas"))
    }

    /// Attend l'autre machine tant qu'elle donne signe de vie.
    async fn garder<T>(&self, f: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let partie = async {
            loop {
                tokio::time::sleep(REGARD).await;
                if self.route.partie(self.voisine.id) {
                    return;
                }
            }
        };
        tokio::select! {
            r = f => r,
            () = partie => Err(io::Error::other("elle ne donne plus signe de vie")),
        }
    }

    /// Porte les demandes du processus jusqu'à ce qu'il parte.
    async fn porter(self, flux: Box<dyn Tuyau>, mut enfant: UnixStream) {
        let mut flux = Some(flux);
        while let Ok((debut, q)) = tete::<Requete>(&mut enfant).await {
            let mut reste = q.suite();
            let fait = self.relayer(&mut flux, &mut enfant, &debut, &mut reste);
            let dit = match fait.await {
                Ok(()) => continue,
                Err(Rate::Fini) => break,
                Err(Rate::AuMilieu) => vec![0; 4],
                Err(Rate::Coupe(raison)) => {
                    // Le reste de l'envoi n'ira nulle part.
                    let mut suite = (&mut enfant).take(reste);
                    let passe = tokio::io::copy(&mut suite, &mut tokio::io::sink()).await;
                    if passe.is_ok_and(|n| n != reste) {
                        break;
                    }
                    entete(&Reponse::Coupe(raison)).unwrap_or_default()
                }
            };
            flux = None;
            if enfant.write_all(&dit).await.is_err() {
                break;
            }
        }
        if let Some(mut f) = flux {
            let _ = tokio::time::timeout(FLUX, f.shutdown()).await;
        }
    }

    async fn relayer(
        &self,
        flux: &mut Option<Box<dyn Tuyau>>,
        enfant: &mut UnixStream,
        debut: &[u8],
        reste: &mut u64,
    ) -> Result<(), Rate> {
        let coupe = |e: io::Error| Rate::Coupe(injoignable(&self.voisine, &e.to_string()).texte);
        let flux = match flux {
            Some(f) => f,
            None => {
                let ouvert = self.ouvrir(Some(&mut *enfant)).await;
                flux.insert(ouvert.map_err(|e| Rate::Coupe(e.texte))?)
            }
        };
        let mut bloc = vec![0; MORCEAU];
        // Seul un envoi a une suite.
        let (envoi, depart) = (*reste, Instant::now());
        let mesurer = self.debit.a_mesurer(envoi, self.debit_max);
        self.garder(flux.write_all(debut)).await.map_err(coupe)?;
        while *reste > 0 {
            let place = (*reste).min(MORCEAU as u64) as usize;
            let n = enfant.read(&mut bloc[..place]).await.unwrap_or(0);
            if n == 0 {
                return Err(Rate::Fini);
            }
            *reste -= n as u64;
            if !mesurer {
                self.debit.passer(n as u64, self.debit_max).await;
            }
            self.garder(flux.write_all(&bloc[..n]))
                .await
                .map_err(coupe)?;
        }
        self.garder(flux.flush()).await.map_err(coupe)?;
        let ecrire = async |enfant: &mut UnixStream, b: &[u8]| {
            enfant.write_all(b).await.map_err(|_| Rate::Fini)
        };
        let debut = Instant::now();
        let (dit, r) = loop {
            let (dit, r) = self.garder(tete::<Reponse>(flux)).await.map_err(coupe)?;
            if r != Reponse::Attends {
                break (dit, r);
            }
            // Sans fin, elle bloquerait toutes les autres copies.
            if debut.elapsed() >= self.accueil {
                let trop = duree(self.accueil);
                let trop = format!("elle dit d'attendre depuis plus de {trop}");
                return Err(Rate::Coupe(injoignable(&self.voisine, &trop).texte));
            }
            ecrire(enfant, &dit).await?;
        };
        if mesurer {
            self.debit.mesure(envoi, depart.elapsed());
        }
        ecrire(enfant, &dit).await?;
        let mut attendu = r.suite();
        while attendu > 0 {
            let morceau = self.garder(async {
                let n = flux.read_u32().await?;
                if n == 0 || u64::from(n) > attendu.min(MORCEAU as u64) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                flux.read_exact(&mut bloc[..n as usize]).await
            });
            let n = morceau.await.map_err(|_| Rate::AuMilieu)?;
            ecrire(enfant, &(n as u32).to_be_bytes()).await?;
            ecrire(enfant, &bloc[..n]).await?;
            attendu -= n as u64;
        }
        Ok(())
    }
}

/// Un dépôt ouvert chez une autre machine : le canal du processus, et qui le porte.
pub(super) struct Porte {
    pub(super) prise: std::os::unix::net::UnixStream,
    /// Rien si ce n'est pas une autre machine.
    pub(super) loin: Option<Loin>,
    pub(super) porteur: Porteur,
    /// Clé d'accès du stockage.
    pub(super) cle: Option<super::s3::CleS3>,
}

/// Porte les octets tant qu'on le garde.
#[derive(Debug)]
pub(super) struct Porteur(AbortHandle);

impl Drop for Porteur {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Porteur {
    pub(super) fn de(tache: &tokio::task::JoinHandle<()>) -> Self {
        Porteur(tache.abort_handle())
    }

    /// Laisse la fin arriver à l'autre machine, une fois le processus sorti.
    pub(super) async fn finir(&self) {
        let fin = async {
            while !self.0.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = tokio::time::timeout(FLUX, fin).await;
    }
}

impl Coffre {
    /// La machine de ce disque, si ce n'est pas celle-ci. Rien non plus si toutes le
    /// joignent.
    pub(super) fn voisine(&self, state: &Store, d: &DisqueSpec) -> Result<Option<Voisine>, Echec> {
        let Some(machine) = d.lieu.machine() else {
            return Ok(None);
        };
        // Seule, la machine peut avoir changé de nom : le disque est ici.
        if !self.state.en_cluster() || machine.as_str() == nom_machine(state, self.ici_id()?) {
            return Ok(None);
        }
        match Registre::lire(state)
            .as_ref()
            .and_then(|r| r.nommee(machine.as_str()))
        {
            Some(m) => Ok(Some(Voisine {
                id: m.id,
                nom: m.nom.clone(),
            })),
            None => Err(Echec::new(
                "R1720",
                format!(
                    "le disque « {} » est sur « {machine} », qui n'est pas dans le cluster",
                    d.name
                ),
            )),
        }
    }

    /// Relie ce coffre aux autres machines.
    pub fn relier(&self, route: Weak<dyn Route>) {
        let _ = self.route.set(route);
    }

    fn route(&self) -> Result<Arc<dyn Route>, Echec> {
        let r = self.route.get().and_then(Weak::upgrade);
        r.ok_or_else(|| Echec::new("R1742", "cette machine n'est reliée à aucune autre"))
    }

    pub(super) fn partie(&self, machine: u64) -> bool {
        self.route().is_ok_and(|r| r.partie(machine))
    }

    /// Ouvre un dépôt de cette machine chez une autre. `muet` : silence que ce démon
    /// tolère du processus ; le lien doit revenir avant.
    pub(super) async fn ouvrir_loin(
        &self,
        voisine: &Voisine,
        d: &DisqueSpec,
        numero: u64,
        but: But,
        muet: Duration,
    ) -> Result<Porte, Echec> {
        let demande = Demande {
            disque: d.name.clone(),
            numero,
            but,
        };
        let voie = Voie {
            route: self.route()?,
            voisine: voisine.clone(),
            demande: serde_json::to_vec(&demande).map_err(super::service::interne)?,
            reponse: self.delais.reponse,
            accueil: self.delais.accueil,
            debit: self.debit(voisine.id),
            debit_max: d.debit_max.map(|m| m.0),
        };
        let flux = voie.ouvrir(None).await?;
        let (nous, prise) =
            std::os::unix::net::UnixStream::pair().map_err(super::service::interne)?;
        nous.set_nonblocking(true)
            .map_err(super::service::interne)?;
        let nous = UnixStream::from_std(nous).map_err(super::service::interne)?;
        let tache = tokio::spawn(voie.porter(flux, nous));
        Ok(Porte {
            prise,
            loin: Some(Loin {
                patience: muet * 3 / 4,
                fige: matches!(but, But::Avant(_)),
            }),
            porteur: Porteur::de(&tache),
            cle: None,
        })
    }

    /// De quoi joindre un disque qui n'est pas un dossier d'ici. Rien pour les autres.
    pub(super) async fn porte(
        &self,
        d: &DisqueSpec,
        numero: u64,
        but: But,
        muet: Duration,
    ) -> Result<Option<Porte>, Echec> {
        if let Some((chemin, secret)) = super::s3::CheminS3::de(&d.lieu) {
            let cle = self.cle_s3(&d.name, secret)?;
            return super::s3::porte(d.name.as_str(), &chemin, cle).map(Some);
        }
        let voisine = self.voisine(&self.state.read(), d)?;
        match voisine {
            Some(h) => self.ouvrir_loin(&h, d, numero, but, muet).await.map(Some),
            None => Ok(None),
        }
    }

    /// Numéros des dépôts d'ici sur ce disque d'une autre machine.
    pub(super) async fn presents_loin(
        &self,
        voisine: &Voisine,
        disque: &Name,
    ) -> Result<Vec<u64>, Echec> {
        let route = self.route()?;
        let r = route.presents(voisine.id, disque.as_str().into()).await;
        let r = r.map_err(|e| injoignable(voisine, &e))?;
        let siens: Result<Vec<u64>, (String, String)> =
            serde_json::from_slice(&r).map_err(|e| injoignable(voisine, &e.to_string()))?;
        siens.map_err(|(code, texte)| refusee(voisine, &code, &texte))
    }
}

/// Compte les octets qui passent par un flux, dans les deux sens.
pub(super) struct Compte<'a> {
    flux: &'a mut dyn Tuyau,
    passes: &'a AtomicU64,
}

impl<'a> Compte<'a> {
    pub(super) fn nouveau(flux: &'a mut dyn Tuyau, passes: &'a AtomicU64) -> Self {
        Compte { flux, passes }
    }
}

impl AsyncRead for Compte<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Un simple regard ne compte pas : une machine muette resterait sans fin.
        let avant = buf.filled().len();
        let r = Pin::new(&mut *self.flux).poll_read(cx, buf);
        let lus = buf.filled().len() - avant;
        self.passes.fetch_add(lus as u64, SeqCst);
        r
    }
}

impl AsyncWrite for Compte<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut *self.flux).poll_write(cx, b);
        if let Poll::Ready(Ok(n)) = r {
            self.passes.fetch_add(n as u64, SeqCst);
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.flux).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.flux).poll_shutdown(cx)
    }
}
