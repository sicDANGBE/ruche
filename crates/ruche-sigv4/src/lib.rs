//! ruche-sigv4 : signature des requêtes vers un stockage compatible S3 (AWS
//! Signature Version 4). Commune à la copie des traces et aux dépôts de sauvegarde.
#![forbid(unsafe_code)]

use std::time::{SystemTime, UNIX_EPOCH};

use http::Request;
use ring::{digest, hmac};
use ruche_core::utc;
use zeroize::Zeroizing;

/// Date d'une requête : `20130524T000000Z`, et `2013-05-24T00:00:00Z` si `long`.
pub fn stamp(at: SystemTime, long: bool) -> String {
    let ms = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let mut s = utc(u64::try_from(ms).unwrap_or(0)).replace(' ', "T");
    if !long {
        s.retain(|c| c != '-' && c != ':');
    }
    s + "Z"
}

/// En-tête `Authorization` (AWS Signature Version 4) de `req`. Signe tous ses
/// en-têtes, dont `x-amz-content-sha256` et `x-amz-date`, déjà présents ; son
/// chemin est écrit comme il part, et sa recherche est triée, chaque nom avec
/// son `=`.
pub fn sign_v4<B>(
    req: &Request<B>,
    key_id: &str,
    secret: &str,
    region: &str,
    at: SystemTime,
) -> String {
    let mut headers: Vec<(&str, &str)> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str(), v.to_str().unwrap_or("").trim()))
        .collect();
    headers.sort_unstable();
    let names: Vec<&str> = headers.iter().map(|(k, _)| *k).collect();
    let names = names.join(";");
    let lines: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let payload = req.headers().get("x-amz-content-sha256");
    let canonical = format!(
        "{}\n{}\n{}\n{lines}\n{names}\n{}",
        req.method(),
        req.uri().path(),
        req.uri().query().unwrap_or(""),
        payload.and_then(|v| v.to_str().ok()).unwrap_or(""),
    );
    let now = stamp(at, false);
    let day = &now[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let hash = hex::encode(digest::digest(&digest::SHA256, canonical.as_bytes()));
    let text = format!("AWS4-HMAC-SHA256\n{now}\n{scope}\n{hash}");
    let mac = |key: &[u8], data: &str| {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
    };
    let first = Zeroizing::new(format!("AWS4{secret}"));
    let mut key = mac(first.as_bytes(), day);
    for part in [region, "s3", "aws4_request"] {
        key = mac(key.as_ref(), part);
    }
    let signature = hex::encode(mac(key.as_ref(), &text));
    format!(
        "AWS4-HMAC-SHA256 Credential={key_id}/{scope},SignedHeaders={names},Signature={signature}"
    )
}
