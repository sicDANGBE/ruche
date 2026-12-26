//! Journal du démon : `GET /v1/journal?lignes=&suivre&niveau=`.

use std::convert::Infallible;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use hyper::{Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use ruche_journal::{Entry, Level, Reader};

use crate::server::{ApiContext, Body, Who, coded, note, platform};
use crate::services::{LINES, NDJSON, query};

/// Rythme du suivi.
const POLL: Duration = Duration::from_millis(500);

/// Il nomme tous les services et cite leurs dernières lignes : réservé à
/// l'administrateur de la plateforme.
fn check(id: &Identity) -> Result<(), String> {
    match authorize(id, Verb::Write, Kind::Policy, &platform()) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => Err(r),
    }
}

fn bytes(entries: &[Entry]) -> Bytes {
    let mut out = Vec::new();
    for e in entries {
        if serde_json::to_writer(&mut out, e).is_ok() {
            out.push(b'\n');
        }
    }
    out.into()
}

pub(crate) async fn read(ctx: &ApiContext, who: Who, q: &str) -> Response<Body> {
    let id = who();
    if check(&id).is_err() {
        note(ctx, &id, "journal", "plateforme", Outcome::Refus).await;
        return coded(
            StatusCode::FORBIDDEN,
            "R1305",
            "le journal de Ruche est réservé à l'administrateur de la plateforme",
            Some("journal d'un service : `ruche logs <service> -n <namespace>`"),
        );
    }
    let q = match query(q) {
        Ok(q) if q.previous || q.instance.is_some() => {
            let msg = "`precedente` et `instance` ne valent que pour un service";
            return coded(StatusCode::BAD_REQUEST, "R1304", msg, None);
        }
        Ok(q) => q,
        Err(e) => return coded(StatusCode::BAD_REQUEST, "R1304", e, None),
    };
    let dir = ctx.journal.clone();
    let (level, n) = (q.level.unwrap_or(Level::Info), q.lines.unwrap_or(LINES));
    let first = tokio::task::spawn_blocking(move || Reader::open(&dir, level, n)).await;
    let (last, reader) = match first.map_err(std::io::Error::other).and_then(|r| r) {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("journal de Ruche illisible : {e}");
            return coded(StatusCode::INTERNAL_SERVER_ERROR, "R1303", msg, None);
        }
    };
    let head = futures::stream::iter((!last.is_empty()).then(|| bytes(&last)));
    let more = q.follow.then(|| {
        futures::stream::unfold(reader, move |mut r| {
            let who = who.clone();
            async move {
                loop {
                    tokio::time::sleep(POLL).await;
                    // Droit retiré : le suivi s'arrête.
                    check(&who()).ok()?;
                    let (new, next) = tokio::task::spawn_blocking(move || (r.more(), r))
                        .await
                        .ok()?;
                    r = next;
                    if !new.is_empty() {
                        return Some((bytes(&new), r));
                    }
                }
            }
        })
    });
    let body = head
        .chain(futures::stream::iter(more).flatten())
        .map(|b| Ok::<_, Infallible>(Frame::data(b)));
    let mut r = Response::new(BodyExt::boxed_unsync(StreamBody::new(body.boxed())));
    r.headers_mut().insert("content-type", NDJSON);
    r
}
