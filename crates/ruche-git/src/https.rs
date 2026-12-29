//! HTTPS de Ruche pour `gix`, à la place de ses propres modules réseau.
//!
//! Les redirections ne sont pas suivies : le jeton ne part que vers l'hôte
//! déclaré.

use std::io::{BufRead, BufReader, Cursor, Error, Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::{Buf, Bytes};
use data_encoding::BASE64;
use gix_transport::client::blocking_io::http::{GetResponse, Http, PostBodyDataKind, PostResponse};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Method, Request, StatusCode, header};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use tokio::runtime::Runtime;

/// Délai pour une réponse, puis entre deux morceaux.
const DELAI: Duration = Duration::from_secs(30);
/// Ce qu'un dépôt peut envoyer en une lecture.
const TAILLE: u64 = 256 << 20;

struct Commun {
    rt: Runtime,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    acces: Option<String>,
    /// Pourquoi le serveur n'a pas répondu, en clair : `gix` l'enrobe.
    raison: Mutex<Option<String>>,
    recu: Mutex<u64>,
}

/// Client HTTPS d'une lecture.
#[derive(Clone)]
pub(crate) struct Https(Arc<Commun>);

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Https {
    /// `acces` : `jeton` ou `utilisateur:jeton`. Lit les autorités du système.
    pub(crate) fn new(acces: Option<&str>) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        // Même choix que pour les images : voir ruche-image/src/pull.rs.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(provider)
            .map_err(|e| {
                format!(
                    "aucune autorité de certification système ({e}) : installez ca-certificates"
                )
            })?
            .https_only()
            .enable_http1()
            .build();
        let acces = acces.map(|a| {
            let a = a.trim();
            let paire = match a.contains(':') {
                true => a.to_owned(),
                false => format!("ruche:{a}"),
            };
            format!("Basic {}", BASE64.encode(paire.as_bytes()))
        });
        Ok(Https(Arc::new(Commun {
            rt,
            client: Client::builder(TokioExecutor::new()).build(https),
            acces,
            raison: Mutex::default(),
            recu: Mutex::default(),
        })))
    }

    /// Dernière erreur du serveur.
    pub(crate) fn raison(&self) -> Option<String> {
        verrou(&self.0.raison).take()
    }

    fn echec(&self, m: String) -> Error {
        *verrou(&self.0.raison) = Some(m.clone());
        Error::other(m)
    }

    fn envoyer(&self, d: Prete, corps: Vec<u8>) -> Result<(Vec<u8>, Incoming), Error> {
        let mut r = Request::builder().method(d.methode).uri(&d.url);
        for e in &d.entetes {
            if let Some((nom, valeur)) = e.split_once(':') {
                r = r.header(nom.trim(), valeur.trim());
            }
        }
        if let Some(a) = &self.0.acces {
            r = r.header(header::AUTHORIZATION, a);
        }
        let r = r.body(Full::new(corps.into()));
        let r = r.map_err(|e| self.echec(e.to_string()))?;
        let reponse = async { tokio::time::timeout(DELAI, self.0.client.request(r)).await };
        let reponse = match self.0.rt.block_on(reponse) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(self.echec(format!("connexion impossible : {}", tout(&e)))),
            Err(_) => return Err(self.echec("le serveur ne répond pas".into())),
        };
        let statut = reponse.status();
        if statut != StatusCode::OK {
            let vers = reponse.headers().get(header::LOCATION);
            let vers = vers.and_then(|v| v.to_str().ok()).unwrap_or("?");
            return Err(self.echec(self.refus(statut, vers)));
        }
        let mut entetes = vec![];
        for (n, v) in reponse.headers() {
            entetes.extend([n.as_str().as_bytes(), b": ", v.as_bytes(), b"\n"].concat());
        }
        Ok((entetes, reponse.into_body()))
    }

    fn refus(&self, statut: StatusCode, vers: &str) -> String {
        match statut {
            s if s.is_redirection() => {
                let vers = vers.split("/info/refs").next().unwrap_or(vers);
                format!("le dépôt a une autre adresse : mettez `url = \"{vers}\"`")
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => {
                let quoi = match self.0.acces {
                    Some(_) => "le jeton de `acces` est refusé, expiré, ou n'ouvre pas ce dépôt",
                    None => "le dépôt n'existe pas, ou il est privé et il faut `acces`",
                };
                format!("{quoi} (réponse {})", statut.as_u16())
            }
            s => format!("le serveur a répondu {}", s.as_u16()),
        }
    }
}

/// Une erreur et ses causes.
fn tout(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        let c1 = c.to_string();
        if !out.contains(&c1) {
            out += &format!(" : {c1}");
        }
        cause = c.source();
    }
    out
}

struct Prete {
    methode: Method,
    url: String,
    entetes: Vec<String>,
}

/// Une demande et sa réponse. Elle part quand `gix` commence à lire la réponse :
/// il a alors fini d'écrire.
struct Echange {
    https: Https,
    prete: Option<Prete>,
    envoi: Vec<u8>,
    entetes: Vec<u8>,
    corps: Option<Incoming>,
}

impl Echange {
    fn faire(&mut self) -> Result<(), Error> {
        if let Some(p) = self.prete.take() {
            let envoi = std::mem::take(&mut self.envoi);
            let (entetes, corps) = self.https.envoyer(p, envoi)?;
            (self.entetes, self.corps) = (entetes, Some(corps));
        }
        Ok(())
    }

    /// Morceau suivant ; vide à la fin.
    fn suivant(&mut self) -> Result<Bytes, Error> {
        self.faire()?;
        let c = &self.https.0;
        while let Some(corps) = &mut self.corps {
            let t = async { tokio::time::timeout(DELAI, corps.frame()).await };
            match c.rt.block_on(t) {
                Ok(Some(Ok(t))) => {
                    let Ok(b) = t.into_data() else { continue };
                    let total = {
                        let mut recu = verrou(&c.recu);
                        *recu += b.len() as u64;
                        *recu
                    };
                    if total > TAILLE {
                        let m = format!("dépôt trop gros : plus de {} Mio", TAILLE >> 20);
                        return Err(self.https.echec(m));
                    }
                    if !b.is_empty() {
                        return Ok(b);
                    }
                }
                Ok(None) => self.corps = None,
                Ok(Some(Err(e))) => return Err(self.https.echec(tout(&e))),
                Err(_) => return Err(self.https.echec("le serveur ne répond plus".into())),
            }
        }
        Ok(Bytes::new())
    }
}

type Partage = Arc<Mutex<Echange>>;

/// Ce que `gix` écrit.
pub(crate) struct Envoi(Partage);

impl Write for Envoi {
    fn write(&mut self, b: &[u8]) -> Result<usize, Error> {
        verrou(&self.0).envoi.extend(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// En-têtes de la réponse, un par ligne.
pub(crate) struct Entetes {
    echange: Partage,
    lus: Option<Cursor<Vec<u8>>>,
}

impl Entetes {
    fn ouvrir(&mut self) -> Result<&mut Cursor<Vec<u8>>, Error> {
        if self.lus.is_none() {
            let mut e = verrou(&self.echange);
            e.faire()?;
            self.lus = Some(Cursor::new(std::mem::take(&mut e.entetes)));
        }
        Ok(self.lus.get_or_insert_default())
    }
}

impl Read for Entetes {
    fn read(&mut self, b: &mut [u8]) -> Result<usize, Error> {
        self.ouvrir()?.read(b)
    }
}

impl BufRead for Entetes {
    fn fill_buf(&mut self) -> Result<&[u8], Error> {
        self.ouvrir()?.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        if let Some(l) = &mut self.lus {
            l.consume(n);
        }
    }
}

/// Corps de la réponse.
pub(crate) struct Corps {
    echange: Partage,
    reste: Bytes,
}

impl Read for Corps {
    fn read(&mut self, b: &mut [u8]) -> Result<usize, Error> {
        if self.reste.is_empty() {
            self.reste = verrou(&self.echange).suivant()?;
        }
        let n = b.len().min(self.reste.len());
        self.reste.copy_to_slice(&mut b[..n]);
        Ok(n)
    }
}

impl Https {
    fn preparer(
        &self,
        methode: Method,
        url: &str,
        entetes: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> (Envoi, Entetes, BufReader<Corps>) {
        let echange = Arc::new(Mutex::new(Echange {
            https: self.clone(),
            prete: Some(Prete {
                methode,
                url: url.into(),
                entetes: entetes.into_iter().map(|e| e.as_ref().into()).collect(),
            }),
            envoi: vec![],
            entetes: vec![],
            corps: None,
        }));
        let corps = Corps {
            echange: echange.clone(),
            reste: Bytes::new(),
        };
        let entetes = Entetes {
            echange: echange.clone(),
            lus: None,
        };
        (Envoi(echange), entetes, BufReader::new(corps))
    }
}

impl Http for Https {
    type Headers = Entetes;
    type ResponseBody = BufReader<Corps>;
    type PostBody = Envoi;

    fn get(
        &mut self,
        url: &str,
        _base: &str,
        entetes: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> gix::error::Result<GetResponse<Entetes, BufReader<Corps>>> {
        let (_, headers, body) = self.preparer(Method::GET, url, entetes);
        Ok(GetResponse { headers, body })
    }

    fn post(
        &mut self,
        url: &str,
        _base: &str,
        entetes: impl IntoIterator<Item = impl AsRef<str>>,
        _: PostBodyDataKind,
    ) -> gix::error::Result<PostResponse<Entetes, BufReader<Corps>, Envoi>> {
        let (post_body, headers, body) = self.preparer(Method::POST, url, entetes);
        Ok(PostResponse {
            post_body,
            headers,
            body,
        })
    }

    fn configure(&mut self, _: &dyn std::any::Any) -> gix::error::Result {
        Ok(())
    }
}
