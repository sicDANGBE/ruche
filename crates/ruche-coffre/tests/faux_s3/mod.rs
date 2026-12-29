//! Faux stockage S3, en mémoire et sévère : il vérifie la signature, l'empreinte du
//! corps et la date, rend des pages de 2 clés, et tombe en panne sur demande.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use hyper::{HeaderMap, Method, Request, Response};
use hyper_util::rt::TokioIo;
use ruche_coffre::Avance;
use ruche_coffre::s3::{Acces, Delais, Reseau, S3, Seau};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore, ServerConfig};

pub const CLE: &str = "CLEDESSAI123";
pub const SECRET: &str = "secret/tres+secret";
const REGION: &str = "eu-west-3";
/// Clés par page de liste.
const PAGE: usize = 2;

/// Une version d'un objet. Sans contenu : une marque d'effacement.
#[derive(Clone)]
pub struct Version {
    pub octets: Option<Vec<u8>>,
    pub date: SystemTime,
    meta: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Panne {
    /// Refuse, sans rien faire.
    Statut(u16),
    /// Fait ce qui est demandé, puis répond ceci.
    FaitPuis(u16),
    /// Ferme sans rien faire.
    Coupe,
    /// Fait ce qui est demandé, puis ferme sans répondre.
    FaitPuisCoupe,
    /// Coupe la réponse après la moitié du corps.
    MiCorps,
    /// Ne répond jamais.
    Muet,
    /// Répond 200, avec une erreur dans le corps.
    ErreurDansLeCorps,
    /// 404 d'un intermédiaire, qui ne connaît pas S3 : autant d'octets sans rapport.
    Egare(usize),
    /// Rend la moitié de la plage, et le dit.
    PlageCourte,
    /// Répond 200 dès les premiers octets reçus, et n'en garde rien.
    TropTot,
}

/// Ce que le serveur fait de `If-None-Match: *`.
#[derive(Clone, Copy, PartialEq)]
pub enum Condition {
    Connue,
    Ignoree,
    Refusee,
}

pub type Retouche = fn(&str) -> String;

/// Une requête reçue.
#[derive(Clone, Debug)]
pub struct Recue {
    pub methode: String,
    pub cle: String,
    pub recherche: BTreeMap<String, String>,
    pub plage: Option<String>,
}

impl std::fmt::Display for Recue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let prefixe = self.recherche.get("prefix").map_or("", String::as_str);
        write!(f, "{} {}{prefixe}", self.methode, self.cle)
    }
}

pub struct Etat {
    pub objets: BTreeMap<String, Vec<Version>>,
    /// Contenu de `<Status>` ; rien si le seau n'a jamais eu de versions.
    pub versions: Option<&'static str>,
    /// Statut de la réponse sur les versions, s'il n'est pas 200.
    pub versions_refusees: Option<u16>,
    /// La clé a le droit d'effacer une version.
    pub efface_versions: bool,
    pub condition: Condition,
    pub plages: bool,
    /// Pannes à venir : méthode, morceau de clé, panne, et combien de fois.
    pub pannes: Vec<(&'static str, &'static str, Panne, usize)>,
    pub recues: Vec<Recue>,
    pub connexions: usize,
    /// Octets par seconde, dans les deux sens.
    pub debit: Option<usize>,
    pub page: usize,
    /// Cle en trop dans chaque liste.
    pub intrus: Vec<String>,
    /// Change le texte des listes dont le préfixe contient ceci.
    pub retouche: Option<(&'static str, Retouche)>,
    /// Listes sans fin : deux jetons à tour de rôle.
    pub boucle: bool,
    /// Un autre écrit cette clé juste avant la prochaine écriture conditionnelle.
    pub devance: bool,
    /// Ce que la signature a de faux. Doit rester vide.
    pub fautes: Vec<String>,
}

impl Etat {
    /// Contenu actuel d'une clé.
    pub fn actuel(&self, cle: &str) -> Option<&Version> {
        let v = self.objets.get(cle)?.last()?;
        v.octets.is_some().then_some(v)
    }

    fn poser(&mut self, cle: &str, v: Version) {
        let toutes = self.objets.entry(cle.to_owned()).or_default();
        if self.versions != Some("Enabled") {
            toutes.clear();
        }
        toutes.push(v);
    }
}

#[derive(Clone)]
pub struct Faux {
    etat: Arc<Mutex<Etat>>,
    pub port: u16,
    cert: Option<CertificateDer<'static>>,
    _fin: Arc<tokio::sync::mpsc::Sender<()>>,
}

#[allow(deprecated)]
fn fournisseur() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Ne connaît que ce certificat.
pub fn client(cert: Option<&CertificateDer<'static>>) -> Arc<ClientConfig> {
    let mut racines = RootCertStore::empty();
    if let Some(c) = cert {
        racines.add(c.clone()).unwrap();
    }
    let c = ClientConfig::builder_with_provider(fournisseur());
    let c = c.with_safe_default_protocol_versions().unwrap();
    Arc::new(c.with_root_certificates(racines).with_no_client_auth())
}

impl Faux {
    pub fn lancer() -> Faux {
        Self::avec(true)
    }

    /// Sans TLS si `tls` est faux.
    pub fn avec(tls: bool) -> Faux {
        let (cert, accepteur) = if tls {
            let c = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let cert = c.cert.der().clone();
            let cle = PrivatePkcs8KeyDer::from(c.signing_key.serialize_der());
            let s = ServerConfig::builder_with_provider(fournisseur());
            let s = s.with_safe_default_protocol_versions().unwrap();
            let s = s.with_no_client_auth();
            let s = s.with_single_cert(vec![cert.clone()], PrivateKeyDer::Pkcs8(cle));
            (Some(cert), Some(TlsAcceptor::from(Arc::new(s.unwrap()))))
        } else {
            (None, None)
        };
        let etat = Arc::new(Mutex::new(Etat {
            objets: BTreeMap::new(),
            versions: Some("Enabled"),
            versions_refusees: None,
            efface_versions: false,
            condition: Condition::Connue,
            plages: true,
            pannes: Vec::new(),
            recues: Vec::new(),
            connexions: 0,
            debit: None,
            page: PAGE,
            intrus: Vec::new(),
            retouche: None,
            boucle: false,
            devance: false,
            fautes: Vec::new(),
        }));
        let (dire, port) = std::sync::mpsc::channel();
        let (fin, mut arret) = tokio::sync::mpsc::channel::<()>(1);
        let ici = etat.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread();
            let rt = { rt }.enable_all().build().unwrap();
            rt.block_on(async {
                let s = TcpSocket::new_v4().unwrap();
                // Peu de place : un débit lent se sent dès les premiers octets.
                s.set_recv_buffer_size(64 << 10).unwrap();
                s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let l = s.listen(64).unwrap();
                dire.send(l.local_addr().unwrap().port()).unwrap();
                loop {
                    let tcp = tokio::select! {
                        r = l.accept() => r.unwrap().0,
                        _ = arret.recv() => return,
                    };
                    ici.lock().unwrap().connexions += 1;
                    tokio::spawn(connexion(tcp, accepteur.clone(), ici.clone()));
                }
            });
        });
        Faux {
            etat,
            port: port.recv().unwrap(),
            cert,
            _fin: Arc::new(fin),
        }
    }

    pub fn etat(&self) -> MutexGuard<'_, Etat> {
        self.etat.lock().unwrap()
    }

    pub fn panne(&self, methode: &'static str, cle: &'static str, p: Panne, fois: usize) {
        self.etat().pannes.push((methode, cle, p, fois));
    }

    /// Requêtes reçues depuis le dernier appel.
    pub fn recues(&self) -> Vec<Recue> {
        std::mem::take(&mut self.etat().recues)
    }

    pub fn seau(&self) -> Seau {
        let schema = if self.cert.is_some() { "https" } else { "http" };
        Seau {
            adresse: format!("{schema}://localhost:{}", self.port),
            region: REGION.into(),
            nom: "seau".into(),
            prefixe: "ruche/dsm 01+é".into(),
            cle: CLE.into(),
            secret: SECRET.to_owned().into(),
        }
    }

    pub fn acces(&self) -> Acces {
        Acces {
            tls: client(self.cert.as_ref()),
            reseau: Reseau::Ici(|_| true),
            en_clair: self.cert.is_none(),
            delais: Delais {
                silence: Duration::from_secs(5),
                pause: Duration::from_millis(2),
            },
        }
    }

    pub fn support(&self) -> S3 {
        S3::ouvrir(self.seau(), self.acces(), Avance::default()).unwrap()
    }

    /// Recopie le dépôt dans un dossier, pour le vrai `restic`.
    pub fn verser(&self, dossier: &Path) {
        self.verser_de("ruche/dsm 01+é", dossier);
    }

    /// De même, pour le dépôt de ce préfixe.
    pub fn verser_de(&self, prefixe: &str, dossier: &Path) {
        for d in ["data", "index", "keys", "locks", "snapshots"] {
            fs::create_dir_all(dossier.join(d)).unwrap();
        }
        let etat = self.etat();
        for cle in etat.objets.keys() {
            let Some(v) = etat.actuel(cle) else { continue };
            let nom = cle.strip_prefix(prefixe).and_then(|c| c.strip_prefix('/'));
            let Some(nom) = nom else { continue };
            let ici = dossier.join(nom);
            fs::create_dir_all(ici.parent().unwrap()).unwrap();
            fs::write(ici, v.octets.as_ref().unwrap()).unwrap();
        }
    }
}

impl Drop for Faux {
    fn drop(&mut self) {
        if !std::thread::panicking() && Arc::strong_count(&self._fin) == 1 {
            assert_eq!(self.etat().fautes, Vec::<String>::new());
        }
    }
}

async fn connexion(tcp: TcpStream, tls: Option<TlsAcceptor>, etat: Arc<Mutex<Etat>>) {
    let service = hyper::service::service_fn(move |r| {
        let etat = etat.clone();
        async move { repondre(r, &etat).await }
    });
    let http = hyper::server::conn::http1::Builder::new();
    match tls {
        None => drop(http.serve_connection(TokioIo::new(tcp), service).await),
        Some(tls) => {
            if let Ok(io) = tls.accept(tcp).await {
                let _ = http.serve_connection(TokioIo::new(io), service).await;
            }
        }
    }
}

/// Corps de réponse : lent ou coupé sur demande.
struct Corps {
    reste: Bytes,
    annonce: u64,
    coupe: bool,
    debit: Option<usize>,
    attente: Pin<Box<tokio::time::Sleep>>,
}

impl Body for Corps {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        if self.reste.is_empty() {
            let coupe = std::mem::take(&mut self.coupe);
            return Poll::Ready(coupe.then(|| Err(io::ErrorKind::BrokenPipe.into())));
        }
        let mut n = self.reste.len();
        if let Some(debit) = self.debit {
            std::task::ready!(self.attente.as_mut().poll(cx));
            n = n.min(debit / 20);
            let suite = tokio::time::Instant::now() + Duration::from_millis(50);
            self.attente.as_mut().reset(suite);
        }
        Poll::Ready(Some(Ok(Frame::data(self.reste.split_to(n)))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.annonce)
    }
}

fn reponse(statut: u16, corps: Vec<u8>) -> Response<Corps> {
    let corps = Corps {
        annonce: corps.len() as u64,
        reste: corps.into(),
        coupe: false,
        debit: None,
        attente: Box::pin(tokio::time::sleep(Duration::ZERO)),
    };
    Response::builder().status(statut).body(corps).unwrap()
}

/// Comme S3, l'erreur parle de la clé : rien de cela ne doit ressortir.
fn erreur(statut: u16, code: &str) -> Response<Corps> {
    let corps = format!(
        "<?xml version=\"1.0\"?>\n<Error><Code>{code}</Code><Message>{SECRET}</Message>\
         <AWSAccessKeyId>{CLE}</AWSAccessKeyId><StringToSign>AWS4 {SECRET}</StringToSign></Error>"
    );
    reponse(statut, corps.into())
}

fn code(statut: u16) -> &'static str {
    match statut {
        403 => "AccessDenied",
        404 => "NoSuchBucket",
        429 => "TooManyRequests",
        500 => "InternalError",
        503 => "SlowDown",
        507 => "XMinioStorageFull",
        _ => "Autre",
    }
}

fn decoder(texte: &str) -> String {
    let (mut octets, t) = (Vec::new(), texte.as_bytes());
    let mut i = 0;
    while i < t.len() {
        if t[i] == b'%' {
            octets.push(u8::from_str_radix(&texte[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            octets.push(t[i]);
            i += 1;
        }
    }
    String::from_utf8(octets).unwrap()
}

fn encoder(texte: &str) -> String {
    let sur = |b: u8| b.is_ascii_alphanumeric() || b"-._~/".contains(&b);
    let un = |b: u8| match sur(b) {
        true => char::from(b).to_string(),
        false => format!("%{b:02X}"),
    };
    texte.bytes().map(un).collect()
}

/// Ce que la requête a de faux.
fn juger(p: &hyper::http::request::Parts, corps: &[u8]) -> Result<(), String> {
    let lire = |n: &str| p.headers.get(n).map_or("", |v| v.to_str().unwrap());
    let empreinte = ruche_coffre::Empreinte::de(corps).to_string();
    if lire("x-amz-content-sha256") != empreinte {
        return Err("empreinte du corps".into());
    }
    let recu = lire("authorization");
    let signes = recu.split("SignedHeaders=").nth(1).unwrap_or("");
    let signes: Vec<&str> = signes.split(',').next().unwrap().split(';').collect();
    for nom in p.headers.keys().map(|n| n.as_str()) {
        let doit = nom == "host" || nom.starts_with("x-amz-") || nom == "if-none-match";
        if doit && !signes.contains(&nom) {
            return Err(format!("{nom} pas signé"));
        }
    }
    // La forme que S3 recalcule : triée, et tout sauf les lettres, les chiffres et -._~ en %XX.
    let recherche = p.uri.query().unwrap_or("");
    let mut trie: Vec<_> = recherche.split('&').collect();
    trie.sort_unstable();
    let sur = |b: u8| b.is_ascii_alphanumeric() || b"-._~%=&".contains(&b);
    if trie.join("&") != recherche || !recherche.bytes().all(sur) {
        return Err(format!("recherche {recherche}"));
    }
    if p.uri.path() != encoder(&decoder(p.uri.path())) {
        return Err(format!("chemin {}", p.uri.path()));
    }
    let date = lire("x-amz-date");
    let quand = jiff::fmt::strtime::parse("%Y%m%dT%H%M%S%z", date.replace('Z', "+0000"));
    let quand = SystemTime::from(quand.unwrap().to_timestamp().unwrap());
    let ecart = SystemTime::now().duration_since(quand).unwrap_or_default();
    if ecart > Duration::from_secs(900) {
        return Err("date".into());
    }
    let mut r = Request::new(());
    *r.method_mut() = p.method.clone();
    *r.uri_mut() = p.uri.clone();
    for nom in &signes {
        let nom = hyper::http::HeaderName::try_from(*nom).unwrap();
        let v = p.headers.get(&nom).ok_or("en-tête signé absent")?;
        r.headers_mut().insert(nom, v.clone());
    }
    let voulu = ruche_sigv4::sign_v4(&r, CLE, SECRET, REGION, quand);
    (voulu == recu).then_some(()).ok_or("signature".into())
}

async fn repondre(
    r: Request<hyper::body::Incoming>,
    etat: &Mutex<Etat>,
) -> Result<Response<Corps>, io::Error> {
    let (p, mut entrant) = r.into_parts();
    let debit = etat.lock().unwrap().debit;
    let mut corps = Vec::new();
    if p.method == Method::PUT {
        let mut e = etat.lock().unwrap();
        let cle = lue(&p).cle;
        let tot = |q: &&mut (_, &str, Panne, usize)| {
            q.2 == Panne::TropTot && q.3 > 0 && cle.contains(q.1)
        };
        if let Some(panne) = e.pannes.iter_mut().find(tot) {
            panne.3 -= 1;
            return Ok(reponse(200, Vec::new()));
        }
    }
    while let Some(t) = entrant.frame().await {
        let t = t.map_err(io::Error::other)?.into_data().unwrap();
        if let Some(debit) = debit {
            tokio::time::sleep(Duration::from_secs_f64(t.len() as f64 / debit as f64)).await;
        }
        corps.extend_from_slice(&t);
    }
    let panne = {
        let mut e = etat.lock().unwrap();
        if let Err(faute) = juger(&p, &corps) {
            e.fautes.push(faute);
            return Ok(erreur(403, "SignatureDoesNotMatch"));
        }
        let recue = lue(&p);
        e.recues.push(recue.clone());
        let (methode, texte) = (recue.methode.clone(), recue.to_string());
        let panne = e
            .pannes
            .iter_mut()
            .find(|(m, c, _, n)| *n > 0 && *m == methode && texte.contains(c));
        panne.map(|p| {
            p.3 -= 1;
            p.2
        })
    };
    match panne {
        Some(Panne::Statut(s)) => return Ok(erreur(s, code(s))),
        Some(Panne::Coupe) => return Err(io::ErrorKind::BrokenPipe.into()),
        Some(Panne::Muet) => std::future::pending().await,
        Some(Panne::Egare(n)) => return Ok(reponse(404, vec![b' '; n])),
        Some(Panne::ErreurDansLeCorps) => return Ok(erreur(200, "InternalError")),
        _ => {}
    }
    let mut r = servir(&p, corps, &mut etat.lock().unwrap());
    r.body_mut().debit = debit;
    match panne {
        Some(Panne::FaitPuis(s)) => return Ok(erreur(s, code(s))),
        Some(Panne::FaitPuisCoupe) => return Err(io::ErrorKind::BrokenPipe.into()),
        Some(Panne::MiCorps) => {
            let c = r.body_mut();
            c.reste.truncate(c.reste.len() / 2);
            c.coupe = true;
        }
        Some(Panne::PlageCourte) => {
            let plage = r.headers()["content-range"].to_str().unwrap().to_owned();
            let c = r.body_mut();
            c.reste.truncate(c.reste.len() / 2);
            c.annonce = c.reste.len() as u64;
            let (debut, reste) = plage[6..].split_once('-').unwrap();
            let fin = debut.parse::<u64>().unwrap() + c.annonce - 1;
            let total = reste.split_once('/').unwrap().1;
            let plage = format!("bytes {debut}-{fin}/{total}").parse().unwrap();
            r.headers_mut().insert("content-range", plage);
        }
        _ => {}
    }
    Ok(r)
}

fn lue(p: &hyper::http::request::Parts) -> Recue {
    let chemin = decoder(p.uri.path());
    let cle = chemin.strip_prefix("/seau").expect("autre seau");
    let recherche = p.uri.query().unwrap_or("").split('&');
    let recherche = recherche.filter_map(|c| c.split_once('='));
    Recue {
        methode: p.method.to_string(),
        cle: cle.trim_start_matches('/').to_owned(),
        recherche: recherche.map(|(n, v)| (n.into(), decoder(v))).collect(),
        plage: p
            .headers
            .get("range")
            .map(|v| v.to_str().unwrap().to_owned()),
    }
}

fn metas(h: &HeaderMap) -> BTreeMap<String, String> {
    let metas = h
        .iter()
        .filter(|(n, _)| n.as_str().starts_with("x-amz-meta-"));
    metas
        .map(|(n, v)| (n.to_string(), v.to_str().unwrap().to_owned()))
        .collect()
}

fn servir(p: &hyper::http::request::Parts, corps: Vec<u8>, e: &mut Etat) -> Response<Corps> {
    let r = lue(p);
    let cle = r.cle.as_str();
    let maintenant = SystemTime::now();
    match (&p.method, cle) {
        (&Method::GET, "") if r.recherche.contains_key("versioning") => {
            if let Some(s) = e.versions_refusees {
                return erreur(s, code(s));
            }
            let statut = e.versions.map(|s| format!("<Status>{s}</Status>"));
            let statut = statut.unwrap_or_default();
            reponse(
                200,
                format!("<VersioningConfiguration>{statut}</VersioningConfiguration>").into(),
            )
        }
        (&Method::GET, "") if e.boucle => {
            let n = e.recues.len() % 2;
            let page = format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>{n}</NextContinuationToken></ListBucketResult>"
            );
            reponse(200, page.into())
        }
        (&Method::GET, "") => lister(&r, e),
        (&Method::PUT, _) if p.headers.contains_key("x-amz-copy-source") => {
            let source = p.headers["x-amz-copy-source"].to_str().unwrap();
            assert_eq!(source, encoder(&decoder(source)), "source mal écrite");
            let source = decoder(source);
            let source = source.strip_prefix("/seau/").expect("autre seau");
            if source == cle {
                return erreur(400, "InvalidRequest");
            }
            let Some(v) = e.actuel(source).cloned() else {
                return erreur(404, "NoSuchKey");
            };
            let date = maintenant;
            e.poser(cle, Version { date, ..v });
            reponse(
                200,
                b"<CopyObjectResult><ETag>&quot;x&quot;</ETag></CopyObjectResult>".into(),
            )
        }
        (&Method::PUT, _) => {
            if p.headers.contains_key("if-none-match") {
                if std::mem::take(&mut e.devance) {
                    let autre = Version {
                        octets: Some(b"autre".into()),
                        date: maintenant,
                        meta: BTreeMap::new(),
                    };
                    e.poser(cle, autre);
                }
                match e.condition {
                    Condition::Refusee => return erreur(501, "NotImplemented"),
                    Condition::Connue if e.actuel(cle).is_some() => {
                        return erreur(412, "PreconditionFailed");
                    }
                    _ => {}
                }
            }
            let v = Version {
                octets: Some(corps),
                date: maintenant,
                meta: metas(&p.headers),
            };
            e.poser(cle, v);
            reponse(200, Vec::new())
        }
        (&Method::DELETE, _) if r.recherche.contains_key("versionId") => match e.efface_versions {
            true => reponse(204, Vec::new()),
            false => erreur(403, "AccessDenied"),
        },
        (&Method::DELETE, _) => {
            let marque = Version {
                octets: None,
                date: maintenant,
                meta: BTreeMap::new(),
            };
            e.poser(cle, marque);
            reponse(204, Vec::new())
        }
        (&Method::GET | &Method::HEAD, _) => {
            let Some(v) = e.actuel(cle) else {
                return erreur(404, "NoSuchKey");
            };
            let octets = v.octets.as_ref().unwrap();
            let total = octets.len();
            let plage = r.plage.filter(|_| e.plages).map(|p| {
                let (d, f) = p.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                (d.parse::<usize>().unwrap(), f.parse::<usize>().unwrap())
            });
            let mut rep = match plage {
                Some((d, _)) if d >= total => return erreur(416, "InvalidRange"),
                Some((d, f)) => {
                    let f = f.min(total - 1);
                    let mut rep = reponse(206, octets[d..=f].to_vec());
                    let ici = format!("bytes {d}-{f}/{total}").parse().unwrap();
                    rep.headers_mut().insert("content-range", ici);
                    rep
                }
                None => reponse(200, octets.clone()),
            };
            let date = jiff::Timestamp::try_from(v.date).unwrap();
            let date = date.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string();
            let h = rep.headers_mut();
            h.insert("last-modified", date.parse().unwrap());
            for (n, v) in &v.meta {
                let n = hyper::http::HeaderName::try_from(n.as_str()).unwrap();
                h.insert(n, v.parse().unwrap());
            }
            rep
        }
        _ => erreur(405, "MethodNotAllowed"),
    }
}

fn lister(r: &Recue, e: &Etat) -> Response<Corps> {
    assert_eq!(r.recherche["list-type"], "2");
    let prefixe = &r.recherche["prefix"];
    // Comme S3, le jeton n'est pas une clé : il ne vaut que rendu tel quel.
    let apres = r.recherche.get("continuation-token").map(|j| {
        let cle = j.strip_prefix("jeton/+=").expect("jeton abîmé");
        cle.to_owned()
    });
    let mut cles: Vec<(String, usize)> = e
        .objets
        .keys()
        .filter_map(|c| Some((c.clone(), e.actuel(c)?.octets.as_ref()?.len())))
        .collect();
    cles.extend(e.intrus.iter().map(|c| (c.clone(), 1)));
    if r.recherche.contains_key("delimiter") {
        cles.retain(|(c, _)| c.starts_with(prefixe));
        for (c, _) in &mut cles {
            if let Some((debut, _)) = c[prefixe.len()..].split_once('/') {
                *c = format!("{prefixe}{debut}/");
            }
        }
    }
    cles.sort();
    cles.dedup_by(|a, b| a.0 == b.0);
    cles.retain(|(c, _)| c.starts_with(prefixe) && apres.as_ref().is_none_or(|a| c > a));
    let suite = cles.len() > e.page;
    cles.truncate(e.page);
    let xml = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;");
    let mut corps = format!(
        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <Prefix>{}</Prefix><KeyCount>{}</KeyCount><IsTruncated>{suite}</IsTruncated>",
        encoder(prefixe),
        cles.len()
    );
    if suite {
        let jeton = xml(&format!("jeton/+={}", cles.last().unwrap().0));
        corps += &format!("<NextContinuationToken>{jeton}</NextContinuationToken>");
    }
    for (cle, taille) in cles {
        let cle = xml(&cle);
        if cle.ends_with('/') && r.recherche.contains_key("delimiter") {
            corps += &format!("<CommonPrefixes><Prefix>{cle}</Prefix></CommonPrefixes>");
            continue;
        }
        corps += &format!(
            "<Contents><Key>{cle}</Key><ETag>&quot;x&quot;</ETag><Size>{taille}</Size></Contents>"
        );
    }
    corps += "</ListBucketResult>";
    if let Some((_, f)) = e.retouche.filter(|(p, _)| prefixe.contains(p)) {
        corps = f(&corps);
    }
    reponse(200, corps.into())
}
