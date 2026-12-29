//! Un aller et retour HTTP. Le délai se compte depuis que quelques Kio sont passés dans
//! un sens ou dans l'autre, jamais sur la requête entière : un lien lent n'est pas muet.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::runtime::{Builder, Handle};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::Avance;

/// Ce qui est recopié à la fois d'un corps à envoyer : un paquet n'est donc pas deux
/// fois en mémoire.
const TRANCHE: usize = 256 << 10;
/// Réponse d'erreur lue au plus.
const ERREUR_MAX: usize = 64 << 10;
/// Pour joindre une adresse. Au-delà, la suivante.
const JOINDRE: Duration = Duration::from_secs(10);
/// Ce qui doit passer pendant chaque délai de silence. Moins que cela n'est pas un lien
/// lent : un octet de temps en temps tiendrait une copie sans fin.
const SOUFFLE: u64 = 16 << 10;
/// Une connexion inoccupée plus longtemps ne sert plus : le serveur l'a peut-être
/// fermée.
const REPOS: Duration = Duration::from_secs(10);

/// Réponse complète, sauf si `trop_long`.
#[derive(Debug)]
pub(super) struct Reponse {
    pub(super) statut: StatusCode,
    pub(super) entetes: HeaderMap,
    pub(super) corps: Vec<u8>,
    /// Succès dont le corps dépasse ce qui était permis : il n'est pas rendu.
    pub(super) trop_long: bool,
}

/// Pas de réponse complète.
#[derive(Debug)]
pub(super) struct Rate {
    pub(super) cause: io::Error,
    /// Recommencer peut suffire.
    pub(super) passager: bool,
}

/// Ce qu'il faut savoir du serveur pour le joindre.
pub(super) struct Serveur {
    pub(super) hote: Hote,
    /// Rien pour du HTTP en clair.
    pub(super) tls: Option<(TlsConnector, ServerName<'static>)>,
    pub(super) reseau: Reseau,
    pub(super) silence: Duration,
}

/// Qui ouvre les connexions vers le stockage.
#[derive(Clone)]
pub enum Reseau {
    /// Ce programme, vers ces seules adresses : un nom public peut mener au réseau interne.
    Ici(fn(IpAddr) -> bool),
    /// Un autre, qui donne une connexion à chaque appel. `PermissionDenied` : inutile de
    /// redemander.
    Donne(Arc<dyn Fn() -> io::Result<std::net::TcpStream> + Send + Sync>),
}

impl std::fmt::Debug for Reseau {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Reseau::Ici(_) => "Ici",
            Reseau::Donne(_) => "Donne",
        })
    }
}

/// Le serveur d'une adresse comme `https://hôte[:port]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hote {
    /// Nom, ou adresse IP sans crochets.
    pub nom: String,
    /// Port.
    pub port: u16,
    /// Vrai pour `http://`.
    pub en_clair: bool,
    /// Valeur de l'en-tête `host`.
    pub(super) entete: String,
}

impl Hote {
    /// Le lit. L'erreur ne répète pas l'adresse : une clé a pu y être collée.
    pub fn lire(adresse: &str) -> io::Result<Hote> {
        let mauvaise = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "S3 : adresse impossible, attendu `https://hôte[:port]`",
            )
        };
        let uri: Uri = adresse.parse().map_err(|_| mauvaise())?;
        let autorite = uri.authority().ok_or_else(mauvaise)?;
        let en_clair = match uri.scheme_str() {
            Some("https") => false,
            Some("http") => true,
            _ => return Err(mauvaise()),
        };
        let nu = matches!(uri.path(), "" | "/") && uri.query().is_none();
        if autorite.as_str().contains('@') || autorite.host().is_empty() || !nu {
            return Err(mauvaise());
        }
        Ok(Hote {
            nom: autorite.host().trim_matches(['[', ']']).to_owned(),
            port: uri.port_u16().unwrap_or(if en_clair { 80 } else { 443 }),
            en_clair,
            entete: autorite.to_string(),
        })
    }

    /// Se connecte à la première adresse de ce nom que `joignable` accepte et qui répond.
    /// `PermissionDenied` : il n'en a aucune. En clair, elle doit être locale.
    pub async fn joindre(&self, joignable: fn(IpAddr) -> bool) -> io::Result<TcpStream> {
        let noms = tokio::net::lookup_host((self.nom.as_str(), self.port));
        let noms = tokio::time::timeout(JOINDRE, noms).await;
        let adresses = noms
            .map_err(|_| muet())?
            .map_err(|e| coupure(&format!("nom introuvable ({e})")))?;
        let adresses: Vec<SocketAddr> = adresses.collect();
        let permises = adresses
            .iter()
            .filter(|a| joignable(a.ip()) && !lien_local(a.ip()));
        let permises: Vec<_> = permises
            .filter(|a| !self.en_clair || locale(a.ip()))
            .collect();
        if permises.is_empty() && !adresses.is_empty() {
            return Err(match self.en_clair {
                true => pas_en_clair(),
                false => interdite("ce nom ne mène qu'à des adresses interdites"),
            });
        }
        let mut echec = coupure("ce nom n'a pas d'adresse");
        // Adresses déjà résolues et jugées : pas de second passage par le DNS.
        for a in permises {
            match tokio::time::timeout(JOINDRE, TcpStream::connect(a)).await {
                Ok(Ok(tcp)) => return Ok(tcp),
                Ok(Err(e)) => echec = coupure(&e.to_string()),
                Err(_) => echec = muet(),
            }
        }
        Err(echec)
    }
}

fn interdite(raison: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("S3 : {raison}"))
}

fn pas_en_clair() -> io::Error {
    interdite("http:// n'est accepté que vers une adresse locale")
}

fn coupure(raison: &str) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, format!("S3 : {raison}"))
}

fn muet() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "S3 : le stockage ne répond plus")
}

/// Connexions au serveur, gardées d'une requête à l'autre. Un fil à part les tient :
/// chaque requête, elle, se fait dans le fil qui la demande.
pub(super) struct Echange {
    serveur: Serveur,
    avance: Avance,
    libres: Mutex<Vec<(Lien, Instant)>>,
    poignee: Handle,
    /// Le fermer arrête le fil.
    arret: Option<oneshot::Sender<()>>,
    fil: Option<JoinHandle<()>>,
}

impl Echange {
    pub(super) fn new(serveur: Serveur, avance: Avance) -> io::Result<Self> {
        let rt = Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let poignee = rt.handle().clone();
        let (arret, fin) = oneshot::channel::<()>();
        let fil = std::thread::Builder::new()
            .name("s3".into())
            .spawn(move || {
                let _ = rt.block_on(fin);
                // Sans attendre une résolution de nom qui ne finit pas.
                rt.shutdown_background();
            })?;
        Ok(Echange {
            serveur,
            avance,
            libres: Mutex::default(),
            poignee,
            arret: Some(arret),
            fil: Some(fil),
        })
    }

    /// Envoie une requête et attend sa réponse, dont le corps fait `max` octets au plus.
    pub(super) fn envoyer(
        &self,
        requete: Request<()>,
        octets: &[u8],
        max: usize,
    ) -> Result<Reponse, Rate> {
        self.poignee.block_on(async {
            let mut lien = self.lien().await?;
            lien.vie.toucher();
            let vie = lien.vie.clone();
            let (r, reste_bonne) = tokio::select! {
                r = lien.echanger(requete, octets, max) => r?,
                () = vie.muette(self.serveur.silence) => return Err(muet().into()),
            };
            if reste_bonne {
                self.libres().push((lien, Instant::now()));
            }
            Ok(r)
        })
    }

    fn libres(&self) -> MutexGuard<'_, Vec<(Lien, Instant)>> {
        self.libres.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Une connexion gardée, ou une neuve.
    async fn lien(&self) -> Result<Lien, Rate> {
        loop {
            let garde = {
                let mut libres = self.libres();
                libres.retain(|(_, depuis)| depuis.elapsed() < REPOS);
                libres.pop()
            };
            let Some((mut lien, _)) = garde else {
                return self.serveur.joindre(&self.avance).await;
            };
            if lien.tx.ready().await.is_ok() {
                return Ok(lien);
            }
        }
    }
}

impl Drop for Echange {
    fn drop(&mut self) {
        self.libres().clear();
        self.arret = None;
        if let Some(fil) = self.fil.take() {
            let _ = fil.join();
        }
    }
}

fn passager(e: impl std::fmt::Display) -> Rate {
    coupure(&e.to_string()).into()
}

impl From<io::Error> for Rate {
    fn from(cause: io::Error) -> Self {
        Rate {
            passager: cause.kind() != io::ErrorKind::PermissionDenied,
            cause,
        }
    }
}

impl Serveur {
    async fn joindre(&self, avance: &Avance) -> Result<Lien, Rate> {
        let tcp = match &self.reseau {
            Reseau::Ici(joignable) => self.hote.joindre(*joignable).await?,
            Reseau::Donne(donner) => {
                let donner = donner.clone();
                let tcp = tokio::task::spawn_blocking(move || donner()).await;
                let tcp = tcp.map_err(passager)??;
                tcp.set_nonblocking(true).map_err(passager)?;
                let tcp = TcpStream::from_std(tcp).map_err(passager)?;
                // Jugée par un autre, mais ceci ne coûte rien à revoir.
                if self.tls.is_none() && !tcp.peer_addr().is_ok_and(|a| locale(a.ip())) {
                    return Err(pas_en_clair().into());
                }
                tcp
            }
        };
        self.saluer(tcp, avance).await
    }

    async fn saluer(&self, tcp: TcpStream, avance: &Avance) -> Result<Lien, Rate> {
        // Un corps suit ses en-têtes : ne pas attendre leur accusé de réception.
        tcp.set_nodelay(true).map_err(passager)?;
        let vie = Arc::new(Vie::new(avance.clone()));
        let io = Suivi {
            io: tcp,
            vie: vie.clone(),
        };
        let Some((tls, nom)) = &self.tls else {
            return Lien::new(io, vie).await;
        };
        let io = tokio::select! {
            io = tls.connect(nom.clone(), io) => io,
            () = vie.muette(self.silence) => return Err(muet().into()),
        };
        let io = io.map_err(|e| Rate {
            // Un certificat refusé le sera encore.
            passager: e.kind() != io::ErrorKind::InvalidData,
            cause: io::Error::new(e.kind(), format!("S3 : TLS : {e}")),
        })?;
        Lien::new(io, vie).await
    }
}

/// Vrai pour cette machine et son réseau : les seules adresses où parler en clair.
fn locale(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

/// Une adresse du seul câble. Chez un hébergeur, 169.254.169.254 donne les droits de la
/// machine à qui la joint : aucun stockage n'est là.
fn lien_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

/// Une connexion ouverte. La détruire la ferme, même au milieu d'une requête.
struct Lien {
    tx: SendRequest<Corps>,
    tache: AbortHandle,
    vie: Arc<Vie>,
}

impl Drop for Lien {
    fn drop(&mut self) {
        self.tache.abort();
    }
}

impl Lien {
    async fn new<T>(io: T, vie: Arc<Vie>) -> Result<Lien, Rate>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (tx, connexion) = handshake(TokioIo::new(io)).await.map_err(passager)?;
        let tache = tokio::spawn(connexion).abort_handle();
        Ok(Lien { tx, tache, vie })
    }

    /// Rend la réponse, et vrai si la connexion peut resservir. Un succès dit avant la
    /// fin de l'envoi n'en est pas un : le serveur n'a pas pu tout garder.
    async fn echanger(
        &mut self,
        requete: Request<()>,
        octets: &[u8],
        max: usize,
    ) -> Result<(Reponse, bool), Rate> {
        let (donner, recevoir) = mpsc::channel(1);
        let corps = Corps {
            tranches: recevoir,
            reste: octets.len() as u64,
        };
        let mut tranches = octets.chunks(TRANCHE);
        let avant = self.vie.ecrits.load(Ordering::Relaxed);
        let nourrir = async {
            for t in tranches.by_ref() {
                if donner.send(Bytes::copy_from_slice(t)).await.is_err() {
                    break;
                }
            }
            // La réponse décide de la fin.
            std::future::pending::<()>().await;
        };
        let reponse = self.tx.send_request(requete.map(|()| corps));
        let (r, entiere) = tokio::select! {
            r = lire(reponse, max) => r?,
            () = nourrir => unreachable!("n'en finit jamais"),
        };
        let partis = self.vie.ecrits.load(Ordering::Relaxed) - avant;
        let tout = tranches.len() == 0 && partis >= octets.len() as u64;
        if r.statut.is_success() && !tout {
            return Err(passager("succès annoncé avant la fin de l'envoi"));
        }
        Ok((r, entiere && tout))
    }
}

/// Lit une réponse, et dit si elle l'a été jusqu'au bout.
async fn lire(
    reponse: impl Future<Output = hyper::Result<http::Response<hyper::body::Incoming>>>,
    max: usize,
) -> Result<(Reponse, bool), Rate> {
    let (p, mut corps) = reponse.await.map_err(passager)?.into_parts();
    let bonne = p.status.is_success();
    let max = if bonne { max } else { ERREUR_MAX };
    let mut r = Reponse {
        statut: p.status,
        entetes: p.headers,
        corps: Vec::new(),
        trop_long: false,
    };
    let annonce = corps.size_hint().lower();
    if annonce > max as u64 {
        r.trop_long = bonne;
        return Ok((r, false));
    }
    r.corps.reserve_exact(annonce as usize);
    while let Some(t) = corps.frame().await {
        let Ok(t) = t.map_err(passager)?.into_data() else {
            continue;
        };
        if r.corps.len() + t.len() > max {
            r.trop_long = bonne;
            return Ok((r, false));
        }
        r.corps.extend_from_slice(&t);
    }
    Ok((r, true))
}

/// Corps d'une requête, donné tranche par tranche.
struct Corps {
    tranches: mpsc::Receiver<Bytes>,
    reste: u64,
}

impl Body for Corps {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        if self.reste == 0 {
            return Poll::Ready(None);
        }
        let t = ready!(self.tranches.poll_recv(cx)).ok_or(io::ErrorKind::UnexpectedEof);
        Poll::Ready(Some(match t {
            Ok(t) => {
                self.reste = self.reste.saturating_sub(t.len() as u64);
                Ok(Frame::data(t))
            }
            Err(e) => Err(e.into()),
        }))
    }

    fn is_end_stream(&self) -> bool {
        self.reste == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.reste)
    }
}

/// Ce qui passe par une connexion.
struct Vie {
    /// Début du délai de silence en cours, et octets passés depuis.
    souffle: Mutex<(Instant, u64)>,
    /// Octets envoyés depuis l'ouverture.
    ecrits: AtomicU64,
    avance: Avance,
}

impl Vie {
    fn new(avance: Avance) -> Self {
        Vie {
            souffle: Mutex::new((Instant::now(), 0)),
            ecrits: AtomicU64::new(0),
            avance,
        }
    }

    fn souffle(&self) -> MutexGuard<'_, (Instant, u64)> {
        self.souffle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn toucher(&self) {
        *self.souffle() = (Instant::now(), 0);
    }

    fn pas(&self, octets: usize) {
        let mut s = self.souffle();
        s.1 += octets as u64;
        if s.1 >= SOUFFLE {
            *s = (Instant::now(), 0);
        }
        drop(s);
        self.avance.pas();
    }

    /// Finit quand il n'est passé presque rien pendant `silence`.
    async fn muette(&self, silence: Duration) {
        loop {
            let dernier = self.souffle().0;
            if dernier.elapsed() >= silence {
                return;
            }
            tokio::time::sleep_until(dernier + silence).await;
        }
    }
}

/// Connexion dont chaque octet compte.
struct Suivi {
    io: TcpStream,
    vie: Arc<Vie>,
}

impl AsyncRead for Suivi {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        tampon: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let avant = tampon.filled().len();
        let r = ready!(Pin::new(&mut self.io).poll_read(cx, tampon));
        let lus = tampon.filled().len() - avant;
        if lus > 0 {
            self.vie.pas(lus);
        }
        Poll::Ready(r)
    }
}

impl AsyncWrite for Suivi {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        octets: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = ready!(Pin::new(&mut self.io).poll_write(cx, octets));
        if let Some(n) = r.as_ref().ok().filter(|n| **n > 0) {
            self.vie.ecrits.fetch_add(*n as u64, Ordering::Relaxed);
            self.vie.pas(*n);
        }
        Poll::Ready(r)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_addresses_are_local() {
        for ip in [
            "127.0.0.1",
            "192.168.1.9",
            "10.0.0.1",
            "::1",
            "fd00::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(locale(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "0.0.0.0",
            "2001:db8::1",
            "::ffff:8.8.8.8",
            "172.32.0.1",
            "169.254.169.254",
            "fe80::1",
        ] {
            assert!(!locale(ip.parse().unwrap()), "{ip}");
        }
    }

    /// Même en `https://`, et même si celui qui demande accepte tout.
    #[tokio::test]
    async fn link_local_is_never_joined() {
        for h in ["169.254.169.254", "[fe80::1]", "[::ffff:169.254.169.254]"] {
            for sorte in ["https", "http"] {
                let hote = Hote::lire(&format!("{sorte}://{h}:9")).unwrap();
                let e = hote.joindre(|_| true).await.unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{h} : {e}");
            }
        }
    }
}
