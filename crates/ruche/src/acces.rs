//! Port d'administration à distance : n'existe que sur les adresses privées
//! de la machine, et seulement si une personne a déclaré une clé.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{ApiContext, serve_remote};
use ruche_cli::{EcouteAdmin, privee};
use ruche_config::{Kind, Object};
use ruche_core::CleAdmin;
use ruche_lien::{Fil, Flux, Identite, tls};
use ruche_proxy::accueil::{Attentes, Place, accepter};
use ruche_proxy::{Arrivee, EntreeNoeuds};
use ruche_state::{Event, NamespaceFilter, StateNode, Store};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::server::Acceptor;

use crate::cluster::{Cluster, Guichet};

/// Relecture des adresses de la machine.
pub(crate) const RELECTURE: Duration = Duration::from_secs(10);
/// Temps laissé à la poignée de main.
pub(crate) const POIGNEE: Duration = Duration::from_secs(10);
/// Une annonce TLS tient dans un seul enregistrement, ou presque.
const ANNONCE_MAX: usize = 32 * 1024;
/// Connexions ouvertes en même temps, au plus, par clé et en tout.
const PAR_CLE: usize = 32;
const EN_TOUT: usize = 128;
/// Au plus un avertissement de refus par minute.
const RAPPEL: Duration = Duration::from_secs(60);
/// Envoyé dès que la clé est acceptée : sans lui, le poste ne distinguerait
/// pas un refus d'une panne.
pub(crate) const BIENVENUE: &[u8] = b"\n";

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn cles(store: &Store) -> HashSet<CleAdmin> {
    let personnes = store.list(Kind::Personne, None).into_iter();
    personnes
        .filter_map(|v| match &v.value {
            Object::Personne(p) => Some(p.cles.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Clés déclarées, relues dans l'état à chaque connexion.
struct Declarees(Arc<StateNode>);

impl std::fmt::Debug for Declarees {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Declarees")
    }
}

impl tls::Personnes for Declarees {
    fn admise(&self, cle: &CleAdmin) -> bool {
        cles(&self.0.read()).contains(cle)
    }
}

/// Une carte réseau et ce qu'il faut en savoir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Carte {
    ip: IpAddr,
    masque: Option<IpAddr>,
    conteneurs: bool,
}

/// Cartes de la machine ; `None` si le système ne les donne pas.
pub(crate) fn cartes() -> Option<Vec<Carte>> {
    let ip = |a: Option<nix::sys::socket::SockaddrStorage>| -> Option<IpAddr> {
        let a = a?;
        let v4 = a.as_sockaddr_in().map(|a| a.ip().into());
        v4.or_else(|| a.as_sockaddr_in6().map(|a| a.ip().into()))
    };
    let toutes = nix::ifaddrs::getifaddrs().ok()?.filter_map(|i| {
        Some(Carte {
            ip: ip(i.address)?,
            masque: ip(i.netmask),
            conteneurs: crate::cluster::carte::pont(&i.interface_name),
        })
    });
    Some(toutes.collect())
}

/// Adresses où écouter.
fn adresses(cartes: &[Carte], port: u16) -> HashSet<SocketAddr> {
    cartes
        .iter()
        .filter(|c| !c.conteneurs && privee(c.ip))
        .map(|c| SocketAddr::new(c.ip, port))
        .collect()
}

/// Choisir une adresse à la main, c'est se fier à son réseau.
pub(crate) fn vues(reglage: EcouteAdmin, mut cartes: Vec<Carte>) -> Vec<Carte> {
    if let EcouteAdmin::Fixe(a) = reglage {
        for c in cartes.iter_mut().filter(|c| c.ip == a.ip()) {
            c.conteneurs = false;
        }
    }
    cartes
}

/// Où écouter avec ce réglage. Sans la liste des cartes, nulle part : un
/// conteneur ne se reconnaîtrait pas.
pub(crate) fn voulues(reglage: EcouteAdmin, cartes: &[Carte]) -> HashSet<SocketAddr> {
    match reglage {
        _ if cartes.is_empty() => HashSet::new(),
        EcouteAdmin::Fixe(a) => HashSet::from([a]),
        EcouteAdmin::Privees(p) => adresses(cartes, p),
        EcouteAdmin::Non => HashSet::new(),
    }
}

fn meme_reseau(ip: IpAddr, c: &Carte) -> bool {
    match (ip, c.ip, c.masque) {
        (IpAddr::V4(a), IpAddr::V4(b), Some(IpAddr::V4(m))) => {
            u32::from(a) & u32::from(m) == u32::from(b) & u32::from(m)
        }
        (IpAddr::V6(a), IpAddr::V6(b), Some(IpAddr::V6(m))) => {
            u128::from(a) & u128::from(m) == u128::from(b) & u128::from(m)
        }
        _ => ip == c.ip,
    }
}

/// Origine acceptée : privée, et qui n'est pas un conteneur. La boucle locale
/// ne passe que si l'on écoute sur elle.
pub(crate) fn admise(ip: IpAddr, ici: IpAddr, cartes: &[Carte]) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return ici.is_loopback();
    }
    privee(ip) && !conteneur(ip, cartes)
}

fn conteneur(ip: IpAddr, cartes: &[Carte]) -> bool {
    cartes.iter().any(|c| c.conteneurs && meme_reseau(ip, c))
}

/// Connexions admises : de quoi les couper quand leur clé est retirée.
#[derive(Default)]
struct Ouvertes {
    suivant: u64,
    /// Double du descripteur : le fermer des deux côtés réveille tout ce qui
    /// attend sur la connexion, session de débogage comprise.
    toutes: HashMap<u64, Admise>,
}

struct Admise {
    cle: CleAdmin,
    /// Arrivée par le 443.
    dehors: bool,
    double: OwnedFd,
}

type Registre = Arc<Mutex<Ouvertes>>;

/// Place d'une connexion admise, rendue quand elle se ferme.
struct Siege(Registre, u64);

impl Drop for Siege {
    fn drop(&mut self) {
        verrou(&self.0).toutes.remove(&self.1);
    }
}

fn asseoir(r: &Registre, a: Admise) -> Option<Siege> {
    let mut o = verrou(r);
    let siennes = o.toutes.values().filter(|x| x.cle == a.cle).count();
    if o.toutes.len() >= EN_TOUT || siennes >= PAR_CLE {
        return None;
    }
    o.suivant += 1;
    let n = o.suivant;
    o.toutes.insert(n, a);
    Some(Siege(r.clone(), n))
}

fn couper(r: &Registre, voulue: impl Fn(&Admise) -> bool) {
    for a in verrou(r).toutes.values().filter(|a| voulue(a)) {
        let _ = rustix::net::shutdown(&a.double, rustix::net::Shutdown::Both);
    }
}

/// Connexion dont le début a déjà été lu, et rejoué ensuite.
pub(crate) struct Relue<S> {
    tcp: S,
    debut: Vec<u8>,
    lu: usize,
}

impl<S: AsyncRead + Unpin> AsyncRead for Relue<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = &mut *self;
        let reste = &me.debut[me.lu..];
        if !reste.is_empty() {
            let n = reste.len().min(buf.remaining());
            buf.put_slice(&reste[..n]);
            me.lu += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut me.tcp).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Relue<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// Connexion chiffrée qui garde sa place jusqu'à sa fermeture, y compris
/// quand elle devient une session de débogage.
struct Assise<S> {
    flux: S,
    _siege: Siege,
}

impl<S: AsyncRead + Unpin> AsyncRead for Assise<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.flux).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Assise<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.flux).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.flux).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.flux).poll_shutdown(cx)
    }
}

/// Lit l'annonce TLS ; `None` si ce n'est pas le protocole d'administration.
/// Rien n'a encore été répondu.
pub(crate) async fn trier<S: AsyncRead + Unpin>(mut tcp: S) -> Option<Relue<S>> {
    let mut debut = Vec::with_capacity(2048);
    let mut a = Acceptor::default();
    loop {
        let avant = debut.len();
        if avant >= ANNONCE_MAX || tcp.read_buf(&mut debut).await.ok()? == 0 {
            return None;
        }
        let mut neuf = &debut[avant..];
        while !neuf.is_empty() {
            a.read_tls(&mut neuf).ok()?;
            match a.accept() {
                Ok(Some(annonce)) => {
                    let voulu = annonce
                        .client_hello()
                        .alpn()
                        .is_some_and(|mut p| p.any(|p| p == tls::ALPN_ADMIN));
                    return voulu.then_some(Relue { tcp, debut, lu: 0 });
                }
                Ok(None) => {}
                Err(_) => return None,
            }
        }
    }
}

/// Coupe une connexion dont le poste a disparu sans prévenir.
pub(crate) fn garder_en_vie(tcp: impl AsFd) -> io::Result<()> {
    use rustix::net::sockopt;
    sockopt::set_socket_keepalive(&tcp, true)?;
    sockopt::set_tcp_keepidle(&tcp, Duration::from_secs(60))?;
    sockopt::set_tcp_keepintvl(&tcp, Duration::from_secs(15))?;
    sockopt::set_tcp_keepcnt(&tcp, 4)?;
    Ok(())
}

struct Port {
    ctx: ApiContext,
    tls: Arc<ServerConfig>,
    attentes: Arc<Attentes>,
    ouvertes: Registre,
    cartes: Mutex<Vec<Carte>>,
    dit: Mutex<Option<Instant>>,
}

impl Port {
    fn refuser(&self, de: &str, pourquoi: &str) {
        let mut dit = verrou(&self.dit);
        if dit.is_none_or(|t| t.elapsed() >= RAPPEL) {
            *dit = Some(Instant::now());
            ruche_journal::warn!("administration à distance refusée à {de} : {pourquoi}");
        }
    }

    /// `de` : d'où vient la connexion, tel qu'inscrit à l'audit. `dehors` : par
    /// le 443.
    async fn recevoir<S>(self: Arc<Self>, tcp: S, de: String, dehors: bool, place: Place)
    where
        S: AsyncRead + AsyncWrite + AsFd + Unpin + Send + 'static,
    {
        let debut = Instant::now() + POIGNEE;
        let Ok(Some(tcp)) = tokio::time::timeout_at(debut, trier(tcp)).await else {
            return;
        };
        let Ok(double) = rustix::io::fcntl_dupfd_cloexec(&tcp.tcp, 0) else {
            return;
        };
        let poignee = TlsAcceptor::from(self.tls.clone()).accept(tcp);
        let mut flux = match tokio::time::timeout_at(debut, poignee).await {
            Ok(Ok(f)) => f,
            Ok(Err(_)) => return self.refuser(&de, "clé inconnue, ou poignée de main ratée"),
            Err(_) => return,
        };
        let Some(cle) = tls::cle_du_pair(flux.get_ref().1.peer_certificates()) else {
            return;
        };
        let cle = CleAdmin::depuis(*cle.octets());
        let Some(siege) = asseoir(
            &self.ouvertes,
            Admise {
                cle,
                dehors,
                double,
            },
        ) else {
            return self.refuser(&de, "trop de connexions ouvertes");
        };
        // Retirée, ou 443 fermé, entre la poignée de main et l'inscription ci-dessus.
        let ferme = dehors && !*self.ctx.acces.exterieur().borrow();
        if ferme || !cles(&self.ctx.state.read()).contains(&cle) {
            return;
        }
        let accueil = async {
            flux.write_all(BIENVENUE).await?;
            flux.flush().await
        };
        if !matches!(tokio::time::timeout_at(debut, accueil).await, Ok(Ok(()))) {
            return;
        }
        drop(place);
        let state = self.ctx.state.clone();
        let who = Arc::new(move || crate::people::remote_identity(&state.read(), &cle, &de));
        let flux = Assise {
            flux,
            _siege: siege,
        };
        serve_remote(self.ctx.clone(), flux, who).await;
    }

    async fn accueillir(self: Arc<Self>, l: TcpListener, ici: IpAddr) {
        loop {
            let (tcp, de) = accepter(&l).await;
            let ip = de.ip().to_canonical();
            if !admise(ip, ici, &verrou(&self.cartes)) {
                continue;
            }
            if let Some(place) = self.attentes.entrer(ip, false) {
                let _ = garder_en_vie(&tcp);
                tokio::spawn(self.clone().recevoir(tcp, ip.to_string(), false, place));
            }
        }
    }
}

impl Port {
    /// Connexions arrivées par le 443, que l'entrée passe sans les déchiffrer.
    async fn du_443(self: Arc<Self>, mut rx: mpsc::Receiver<Arrivee>) {
        while let Some((tcp, lu, de)) = rx.recv().await {
            let ip = de.ip().to_canonical();
            if conteneur(ip, &verrou(&self.cartes)) {
                continue;
            }
            let _ = garder_en_vie(&tcp);
            let Ok(fil) = Fil::nouveau(tcp, lu) else {
                continue;
            };
            if let Some(place) = self.attentes.entrer(ip, false) {
                let de = format!("{ip} (443)");
                tokio::spawn(self.clone().recevoir(fil, de, true, place));
            }
        }
    }
}

/// Tout ce que l'entrée passe à Ruche sans le déchiffrer : les machines du
/// cluster et, si c'est permis, les personnes qui administrent. Celles-ci ne
/// passent que par le port `https`, pas par celui réservé aux machines.
pub fn reunir(
    mut noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    mut admin: watch::Receiver<Option<EntreeNoeuds>>,
    https: u16,
) -> watch::Receiver<Option<EntreeNoeuds>> {
    let (reunies, vue) = watch::channel(None);
    let (tx, mut rx) = mpsc::channel::<Arrivee>(64);
    tokio::spawn(async move {
        loop {
            let ouvertes = [noeuds.borrow().clone(), admin.borrow().clone()];
            let alpn: Vec<_> = ouvertes
                .into_iter()
                .flatten()
                .flat_map(|e| e.alpn)
                .collect();
            reunies.send_if_modified(|e: &mut Option<EntreeNoeuds>| {
                let change = e.as_ref().map_or(&[][..], |e| &e.alpn) != alpn;
                if change {
                    let tx = tx.clone();
                    *e = (!alpn.is_empty()).then_some(EntreeNoeuds { alpn, tx });
                }
                change
            });
            tokio::select! {
                Ok(()) = noeuds.changed() => {}
                Ok(()) = admin.changed() => {}
                Some(a) = rx.recv() => {
                    let vers = match trier(a.1.as_slice()).await {
                        Some(_) if a.0.local_addr().is_ok_and(|l| l.port() == https) => &admin,
                        Some(_) => continue,
                        None => &noeuds,
                    };
                    if let Some(e) = &*vers.borrow() {
                        let _ = e.tx.try_send(a);
                    }
                }
                () = reunies.closed() => return,
            }
        }
    });
    vue
}

impl Guichet for Port {
    fn servir(self: Arc<Self>, par: String, flux: Flux) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            // Tous les passages comptent pour une seule adresse.
            let Some(place) = self.attentes.entrer(Ipv6Addr::UNSPECIFIED.into(), false) else {
                return;
            };
            // Une clé retirée se coupe par un descripteur : le lien n'en montre pas.
            let Ok((ici, la_bas)) = UnixStream::pair() else {
                return;
            };
            tokio::spawn(self.recevoir(la_bas, format!("par {par}"), false, place));
            let (mut du_lien, mut au_lien) = tokio::io::split(flux);
            let (mut d_ici, mut vers_ici) = ici.into_split();
            let entrant = async {
                let _ = tokio::io::copy(&mut du_lien, &mut vers_ici).await;
                let _ = vers_ici.shutdown().await;
                std::future::pending::<()>().await;
            };
            let sortant = async {
                let _ = tokio::io::copy(&mut d_ici, &mut au_lien).await;
                let _ = au_lien.shutdown().await;
            };
            // Fini ou coupé ici : le lien n'est pas gardé pour un poste muet.
            tokio::select! {
                () = entrant => {}
                () = sortant => {}
            }
        })
    }
}

/// Écoutes en cours ; elles s'arrêtent avec elle.
#[derive(Default)]
struct Ecoutes(HashMap<SocketAddr, JoinHandle<()>>);

impl Drop for Ecoutes {
    fn drop(&mut self) {
        self.0.values().for_each(JoinHandle::abort);
    }
}

fn preparer(data: &Path, ctx: &ApiContext) -> Result<Arc<Port>, String> {
    let moi = Identite::ouvrir(data).map_err(|e| e.to_string())?;
    let tls = tls::serveur_admin(&moi, Arc::new(Declarees(ctx.state.clone())))
        .map_err(|e| e.to_string())?;
    Ok(Arc::new(Port {
        ctx: ctx.clone(),
        tls,
        attentes: Arc::default(),
        ouvertes: Arc::default(),
        cartes: Mutex::default(),
        dit: Mutex::default(),
    }))
}

/// Ce qui est ouvert en ce moment.
pub struct Ouvert {
    /// Port à laisser passer dans le pare-feu.
    pub port: watch::Sender<Option<u16>>,
    /// Entrée par le 443, si elle est permise.
    pub dehors: watch::Sender<Option<EntreeNoeuds>>,
}

/// Temps laissé à la réponse de la commande qui ferme l'accès par le 443.
const ADIEU: Duration = Duration::from_secs(1);

/// Tient le port d'administration ouvert tant qu'une clé est déclarée.
pub async fn ecouter(
    reglage: EcouteAdmin,
    data: PathBuf,
    ctx: ApiContext,
    cluster: Weak<Cluster>,
    ouvert: Ouvert,
) {
    if reglage == EcouteAdmin::Non {
        return;
    }
    let mut sub = ctx.state.bus().subscribe(NamespaceFilter::All);
    let mut port: Option<Arc<Port>> = None;
    let mut ecoutes = Ecoutes::default();
    let mut dits: HashSet<SocketAddr> = HashSet::new();
    let mut connues: Vec<Carte> = vec![];
    let mut permis = ctx.acces.exterieur();
    let mut taches = tokio::task::JoinSet::new();
    let mut entree = None;
    loop {
        let declarees = cles(&ctx.state.read());
        // Clé retirée, peut-être depuis une autre machine du cluster.
        ctx.acces.garder(&declarees);
        if let Some(p) = &port {
            couper(&p.ouvertes, |a| !declarees.contains(&a.cle));
        }
        if !declarees.is_empty()
            && let Some(c) = cartes()
        {
            connues = c;
        }
        let cartes = vues(reglage, connues.clone());
        let voulues = match declarees.is_empty() {
            true => HashSet::new(),
            false => voulues(reglage, &cartes),
        };
        // Sans adresse privée non plus : on y vient aussi par le cluster.
        if port.is_none() && !declarees.is_empty() {
            match preparer(&data, &ctx) {
                Ok(p) => {
                    if let Some(c) = cluster.upgrade() {
                        let g: Arc<dyn Guichet> = p.clone();
                        c.confier(Arc::downgrade(&g));
                    }
                    let (tx, rx) = mpsc::channel(16);
                    let alpn = vec![tls::ALPN_ADMIN.to_vec()];
                    entree = Some(EntreeNoeuds { alpn, tx });
                    taches.spawn(p.clone().du_443(rx));
                    port = Some(p);
                }
                Err(e) => ruche_journal::error!("administration à distance impossible : {e}"),
            }
        }
        ecoutes.0.retain(|a, t| {
            let garde = voulues.contains(a);
            if !garde {
                t.abort();
                ruche_journal::info!("administration à distance fermée sur {a}");
            }
            garde
        });
        if let Some(p) = &port {
            *verrou(&p.cartes) = cartes;
            for a in voulues {
                if ecoutes.0.contains_key(&a) {
                    continue;
                }
                match TcpListener::bind(a).await {
                    Ok(l) => {
                        dits.remove(&a);
                        ruche_journal::info!("administration à distance ouverte sur {a}");
                        let t = tokio::spawn(p.clone().accueillir(l, a.ip()));
                        ecoutes.0.insert(a, t);
                    }
                    // Une adresse IPv6 neuve n'est pas utilisable tout de suite.
                    Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => {}
                    Err(e) => {
                        if dits.insert(a) {
                            ruche_journal::error!(
                                "administration à distance impossible sur {a} : {e}"
                            );
                        }
                    }
                }
            }
        }
        let dehors = *permis.borrow_and_update() && !declarees.is_empty();
        if ouvert.dehors.borrow().is_some() != (dehors && entree.is_some()) {
            ouvert
                .dehors
                .send_replace(entree.clone().filter(|_| dehors));
            let dit = if dehors { "ouverte" } else { "fermée" };
            ruche_journal::info!("administration de l'extérieur, par le 443 : {dit}");
            if let Some(p) = port.clone().filter(|_| !dehors) {
                let permis = permis.clone();
                taches.spawn(async move {
                    tokio::time::sleep(ADIEU).await;
                    if !*permis.borrow() {
                        couper(&p.ouvertes, |a| a.dehors);
                    }
                });
            }
        }
        while taches.try_join_next().is_some() {}
        let n = ecoutes.0.keys().next().map(SocketAddr::port);
        ouvert
            .port
            .send_if_modified(|p| std::mem::replace(p, n) != n);
        // Une clé retirée coupe ses connexions tout de suite.
        let suite = async {
            loop {
                match sub.recv().await {
                    Event::Changed { key, .. } | Event::Deleted { key, .. }
                        if key.kind != Kind::Personne => {}
                    _ => return,
                }
            }
        };
        tokio::select! {
            () = suite => {}
            r = permis.changed() => if r.is_err() { return },
            () = tokio::time::sleep(RELECTURE) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carte(ip: &str, masque: &str, conteneurs: bool) -> Carte {
        Carte {
            ip: ip.parse().unwrap(),
            masque: Some(masque.parse().unwrap()),
            conteneurs,
        }
    }

    /// Début d'une connexion TLS qui propose ce protocole.
    fn annonce(alpn: &[u8]) -> Vec<u8> {
        let moi = tempfile::tempdir().unwrap();
        let moi = Identite::ouvrir(moi.path()).unwrap();
        let mut cfg = (*tls::client_admin(&moi, moi.cle()).unwrap()).clone();
        cfg.alpn_protocols = vec![alpn.to_vec()];
        let mut c = tokio_rustls::rustls::ClientConnection::new(Arc::new(cfg), tls::nom()).unwrap();
        let mut octets = vec![];
        c.write_tls(&mut octets).unwrap();
        octets
    }

    /// Connexion reçue sur l'écoute, comme l'entrée la passe.
    async fn arrivee(l: &TcpListener, alpn: &[u8]) -> Arrivee {
        let _c = tokio::net::TcpStream::connect(l.local_addr().unwrap())
            .await
            .unwrap();
        let (tcp, de) = l.accept().await.unwrap();
        (tcp.into_std().unwrap(), annonce(alpn), de)
    }

    #[tokio::test]
    async fn people_and_machines_share_443_but_not_the_machines_port() {
        let entree = |alpn: &[u8]| {
            let (tx, rx) = mpsc::channel(4);
            let alpn = vec![alpn.to_vec()];
            (Some(EntreeNoeuds { alpn, tx }), rx)
        };
        let (machines, mut aux_machines) = entree(b"ruche-noeud/1");
        let (personnes, mut aux_personnes) = entree(tls::ALPN_ADMIN);
        let (noeuds, admin) = (watch::Sender::new(None), watch::Sender::new(None));
        let https = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reserve = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = https.local_addr().unwrap().port();
        let mut vue = reunir(noeuds.subscribe(), admin.subscribe(), port);
        assert!(vue.borrow().is_none());

        // Fermée, l'administration n'est pas annoncée à l'entrée.
        noeuds.send_replace(machines);
        let e = vue
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(e.alpn, [b"ruche-noeud/1".to_vec()]);
        admin.send_replace(personnes);
        let deux = |e: &Option<EntreeNoeuds>| e.as_ref().is_some_and(|e| e.alpn.len() == 2);
        let e = vue.wait_for(deux).await.unwrap().clone().unwrap();

        e.tx.send(arrivee(&reserve, tls::ALPN_ADMIN).await)
            .await
            .unwrap();
        let personne = arrivee(&https, tls::ALPN_ADMIN).await;
        let de = personne.2;
        e.tx.send(personne).await.unwrap();
        for l in [&https, &reserve] {
            let m = arrivee(l, b"ruche-noeud/1").await;
            let de = m.2;
            e.tx.send(m).await.unwrap();
            assert_eq!(aux_machines.recv().await.unwrap().2, de);
        }
        assert_eq!(aux_personnes.recv().await.unwrap().2, de);
        assert!(aux_personnes.try_recv().is_err());

        admin.send_replace(None);
        let une = |e: &Option<EntreeNoeuds>| e.as_ref().is_some_and(|e| e.alpn.len() == 1);
        vue.wait_for(une).await.unwrap();
        noeuds.send_replace(None);
        vue.wait_for(Option::is_none).await.unwrap();
    }

    #[test]
    fn listens_on_private_addresses_and_refuses_other_origins() {
        let c = [
            carte("127.0.0.1", "255.0.0.0", false),
            carte("192.168.1.4", "255.255.255.0", false),
            carte("203.0.113.7", "255.255.255.0", false),
            carte("fd00::4", "ffff:ffff:ffff:ffff::", false),
            carte("2001:db8::4", "ffff:ffff:ffff:ffff::", false),
            carte("fe80::4", "ffff:ffff:ffff:ffff::", false),
            carte("10.88.3.1", "255.255.255.0", true),
            carte("fd01::1", "ffff:ffff:ffff:ffff::", true),
        ];
        let voulues = ["192.168.1.4:30000", "[fd00::4]:30000"];
        let voulues: HashSet<SocketAddr> = voulues.iter().map(|a| a.parse().unwrap()).collect();
        assert_eq!(adresses(&c, 30000), voulues);
        let ici = "192.168.1.4".parse().unwrap();
        for (ip, ok) in [
            ("192.168.1.9", true),
            ("10.0.0.3", true),
            ("::ffff:192.168.1.9", true),
            ("fd00::9", true),
            ("8.8.8.8", false),
            ("::ffff:8.8.8.8", false),
            ("2001:db8::9", false),
            ("10.88.3.200", false),
            ("::ffff:10.88.3.200", false),
            ("fd01::9", false),
            ("127.0.0.1", false),
        ] {
            assert_eq!(admise(ip.parse().unwrap(), ici, &c), ok, "{ip}");
        }
        assert!(admise(c[0].ip, c[0].ip, &c));
    }
}
