//! `ruche load` (`POST /v1/load/<namespace>/<service>`) : donne des données à
//! la commande que le service déclare dans `[load]`.
//!
//! La commande vient du service, jamais de la requête : elle est relue avec
//! le fichier et change avec lui. L'audit garde qui, quelle instance, quelle
//! commande, la taille et l'empreinte SHA-256 de ce qui est arrivé ; ni les
//! données ni ce que la commande affiche ne sont écrits nulle part.

use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::header::{CONNECTION, HeaderValue, UPGRADE};
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ring::digest::{Context, SHA256};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Verb};
use ruche_config::{Object, ObjectKey};
use ruche_core::{Name, NamespacePath, declared_secret};
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::audit::unavailable;
use crate::server::{ApiContext, Body, Who, coded, commit, stored, verb_check};
use crate::services::{ailleurs, allowed, key};
use crate::session::{Live, OpenError, PROTOCOL};

/// Rythme des contrôles : poste toujours là, droit toujours accordé.
const CHECK: Duration = Duration::from_secs(5);
const GONE: &str = "poste déconnecté avant la fin";

/// Ce qui est arrivé du poste.
struct Received {
    bytes: u64,
    sha: Context,
    whole: bool,
}

/// `POST /v1/load/<namespace>/<service>`
pub(crate) async fn open(
    ctx: &ApiContext,
    who: Who,
    ns: &NamespacePath,
    name: &Name,
    mut req: Request<Incoming>,
) -> Response<Body> {
    let id = who();
    let key = key(ns, name);
    if let Err(r) = allowed(ctx, &id, Verb::Write, "load", &key).await {
        return r;
    }
    if req.headers().get(UPGRADE).map(HeaderValue::as_bytes) != Some(PROTOCOL.as_bytes()) {
        return coded(
            StatusCode::UPGRADE_REQUIRED,
            "R1309",
            format!("cette route demande `Upgrade: {PROTOCOL}`"),
            Some("envoyez les données avec `ruche load`"),
        );
    }
    if let Some(r) = ailleurs(ctx, &key, "ruche load") {
        return r;
    }
    let command = match stored(ctx, &key) {
        Some(Object::Service(s)) => s.load,
        _ => None,
    };
    let Some(command) = command else {
        return coded(
            StatusCode::CONFLICT,
            "R1306",
            format!("`{key}` ne dit pas comment recevoir des données"),
            Some(
                "ajoutez au fichier du service `[load]` avec `command = [\"psql\", \"-U\", \"postgres\"]`, puis `ruche apply` : l'instance n'est pas relancée",
            ),
        );
    };
    let ready = ctx.operator.ready(ns, name);
    let [instance] = &ready[..] else {
        let (msg, help) = match ready.len() {
            0 => ("aucune instance prête", "`ruche status` dit ce qui bloque"),
            _ => (
                "deux instances en marche, le temps d'un remplacement",
                "réessayez dans un instant",
            ),
        };
        let msg = format!("`{key}` : {msg}");
        return coded(StatusCode::CONFLICT, "R1307", msg, Some(help));
    };
    let upgrade = hyper::upgrade::on(&mut req);
    let (reply, answer) = oneshot::channel();
    // Hors de cette requête : même si le poste part, la fin est inscrite.
    let life = run(
        ctx.clone(),
        who,
        id,
        key,
        instance.clone(),
        command,
        upgrade,
        reply,
    );
    tokio::spawn(life);
    answer.await.unwrap_or_else(|_| {
        crate::server::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "chargement interrompu",
            None,
        )
    })
}

/// Trace d'ouverture, lancement, relais, trace de fin.
#[allow(clippy::too_many_arguments)]
async fn run(
    ctx: ApiContext,
    who: Who,
    id: Identity,
    key: ObjectKey,
    instance: String,
    command: Vec<String>,
    upgrade: OnUpgrade,
    reply: oneshot::Sender<Response<Body>>,
) {
    let target = key.to_string();
    // L'audit ne s'efface pas : un mot de passe n'a rien à y faire.
    let shown: Vec<&str> = command
        .iter()
        .map(|w| match declared_secret("", w) {
            true => "***",
            false => w,
        })
        .collect();
    let details = json!({ "instance": instance, "commande": shown });
    if let Err(e) = commit(&ctx, &id, "load", &target, Outcome::Ok, Some(details)).await {
        let _ = reply.send(unavailable(&e));
        return;
    }
    let start = Instant::now();
    let mut got = Received {
        bytes: 0,
        sha: Context::new(&SHA256),
        whole: false,
    };
    let (raison, code) = match ctx.operator.load(&instance, &command) {
        Ok(live) => {
            let _ = reply.send(switch());
            match upgrade.await {
                Ok(io) => relay(TokioIo::new(io), live, &mut got, who, &id, &key).await,
                Err(_) => (GONE.to_owned(), 1),
            }
        }
        Err(OpenError(e)) => {
            let msg = format!("chargement impossible : {e}");
            let _ = reply.send(coded(StatusCode::BAD_GATEWAY, "R1308", msg, None));
            (e, 1)
        }
    };
    let outcome = match code {
        0 => Outcome::Ok,
        _ => Outcome::Erreur,
    };
    let sha: String = got
        .sha
        .finish()
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |s, b| s + &format!("{b:02x}"));
    let details = json!({
        "instance": instance,
        "octets": got.bytes,
        "sha256": sha,
        "complet": got.whole,
        "code": code,
        "raison": raison,
        "duree": start.elapsed().as_secs(),
    });
    if let Err(e) = commit(&ctx, &id, "load-fin", &target, outcome, Some(details)).await {
        ruche_journal::error!("{e} (load-fin {target}, {})", id.name);
    }
}

pub(crate) fn switch() -> Response<Body> {
    let mut r = Response::new(Body::default());
    *r.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let h = r.headers_mut();
    h.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    h.insert(UPGRADE, HeaderValue::from_static(PROTOCOL));
    r
}

/// Relaie jusqu'à la sortie de la commande. Rendre la main plus tôt détruit
/// `live`, donc tue la commande.
async fn relay(
    io: impl AsyncRead + AsyncWrite,
    live: Live,
    got: &mut Received,
    who: Who,
    id: &Identity,
    key: &ObjectKey,
) -> (String, i32) {
    let Live { input, mut output } = live;
    let (mut rx, mut tx) = tokio::io::split(io);
    let down = async {
        let mut check = tokio::time::interval(CHECK);
        loop {
            // Une trame vide ne s'affiche pas. Elle échoue si le poste est
            // parti, même quand la commande ne lit plus.
            let t = tokio::select! {
                t = output.recv() => t,
                _ = check.tick() => Some(Trame::Avis(String::new())),
            };
            let Some(t) = t else {
                return ("chargement interrompu".to_owned(), 1);
            };
            let sent = async {
                tx.write_all(&encode(&t)).await?;
                tx.flush().await
            };
            let sent = sent.await;
            if let Trame::Cloture { raison, code } = t {
                let _ = tx.shutdown().await;
                return (raison, code);
            }
            if sent.is_err() {
                return (GONE.to_owned(), 1);
            }
        }
    };
    let revoked = async {
        loop {
            tokio::time::sleep(CHECK).await;
            let now = who();
            if now.name != id.name || verb_check(&now, Verb::Write, key).is_err() {
                return ("droit retiré : chargement coupé".to_owned(), 1);
            }
        }
    };
    tokio::select! {
        biased;
        end = down => end,
        end = revoked => end,
        why = up(&mut rx, input, got) => (why.to_owned(), 1),
    }
}

/// Du poste vers la commande ; ne rend la main que si le poste part.
async fn up(
    rx: &mut (impl AsyncRead + Unpin),
    input: mpsc::Sender<Trame>,
    got: &mut Received,
) -> &'static str {
    let mut d = Decodeur::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match d.suivante() {
            Ok(Some(t @ (Trame::Donnees(_) | Trame::Fin))) if !got.whole => {
                // Compté seulement une fois remis : la commande a pu finir.
                let Ok(place) = input.reserve().await else {
                    return std::future::pending().await;
                };
                match &t {
                    Trame::Donnees(b) => {
                        got.bytes += b.len() as u64;
                        got.sha.update(b);
                    }
                    _ => got.whole = true,
                }
                place.send(t);
            }
            Ok(Some(_)) => return "échange illisible",
            Ok(None) => match rx.read(&mut buf).await {
                Ok(0) | Err(_) => return GONE,
                Ok(n) => d.push(&buf[..n]),
            },
            Err(_) => return "échange illisible",
        }
    }
}
