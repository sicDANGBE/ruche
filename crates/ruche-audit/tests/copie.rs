//! Copie des traces vers un stockage objet : faux serveur S3 en TLS.
#[path = "../../ruche/tests/common/s3.rs"]
mod s3;

use std::time::{Duration, UNIX_EPOCH};

use ruche_audit::copie::{CopyError, Destination, Lock, S3, sign_v4};
use s3::FakeS3;

const DAY: u64 = 86_400;

fn target(s: &FakeS3) -> S3 {
    let dest = Destination {
        url: s.url("seau/ruche"),
        region: "eu-west-3".into(),
        key_id: "AKID".into(),
        secret: "secret-s3".to_owned().into(),
        retention: Duration::from_secs(365 * DAY),
    };
    S3::new(dest, s.tls(), |_| true).unwrap()
}

/// Exemple « GET Object » de la documentation d'AWS (Signature Version 4,
/// en-tête Authorization).
#[test]
fn sigv4_matches_aws_example() {
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let req = http::Request::get("https://examplebucket.s3.amazonaws.com/test.txt")
        .header("host", "examplebucket.s3.amazonaws.com")
        .header("range", "bytes=0-9")
        .header("x-amz-content-sha256", empty)
        .header("x-amz-date", "20130524T000000Z")
        .body(())
        .unwrap();
    let at = UNIX_EPOCH + Duration::from_secs(1_369_353_600);
    let got = sign_v4(
        &req,
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "us-east-1",
        at,
    );
    assert_eq!(
        got,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,\
         SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,\
         Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );
}

#[tokio::test]
async fn entry_is_put_with_a_compliance_lock() {
    let s = FakeS3::start().await;
    let ns = "a/x".parse().unwrap();
    let lock = target(&s).put_locked(&ns, 42, b"{}\n").await.unwrap();
    let Lock::Conformite { jusqua } = lock else {
        panic!("{lock:?}")
    };
    let days = jusqua.duration_since(std::time::SystemTime::now()).unwrap();
    assert!((364 * DAY..=365 * DAY).contains(&days.as_secs()));
    let r = &s.seen()[0];
    assert_eq!(r.method, "PUT");
    assert_eq!(r.path, "/seau/ruche/a/x/00000000000000000042.json");
    assert_eq!(r.body, b"{}\n");
    assert_eq!(r.header("x-amz-object-lock-mode"), "COMPLIANCE");
    let until = r.header("x-amz-object-lock-retain-until-date");
    assert!(until.ends_with('Z') && until.contains('T'), "{until}");
    // SHA-256 de `{}\n`, en base64 puis en hexadécimal.
    assert_eq!(
        r.header("x-amz-checksum-sha256"),
        "yj0WO6sFU4GCciYUBWjzvvfqrBh869doeOC2Pp5EI1Y="
    );
    let auth = r.header("authorization");
    assert!(auth.contains("Credential=AKID/"), "{auth}");
    assert!(auth.contains("x-amz-object-lock-mode;"), "verrou signé");
    assert!(!format!("{r:?}").contains("secret-s3"));
}

#[tokio::test]
async fn bucket_without_lock_reported() {
    let s = FakeS3::start().await;
    let ns = "a/x".parse().unwrap();
    // Le seau refuse le verrou : l'entrée part sans, et on le sait.
    s.set(|m| m.lock = s3::LockMode::Refuse);
    let lock = target(&s).put_locked(&ns, 1, b"{}").await.unwrap();
    assert_eq!(lock, Lock::Aucun);
    assert_eq!(s.objects().len(), 1);
    // Un service qui l'ignore en silence est démasqué en relisant l'objet.
    s.set(|m| m.lock = s3::LockMode::Ignore);
    let t = target(&s);
    t.put_locked(&ns, 2, b"{}").await.unwrap();
    assert!(!t.confirmed(&ns, 2).await);
    s.set(|m| m.lock = s3::LockMode::Honour);
    t.put_locked(&ns, 3, b"{}").await.unwrap();
    assert!(t.confirmed(&ns, 3).await);
    // Identifiant en écriture seule : la relecture est interdite, c'est voulu.
    s.set(|m| m.read = false);
    assert!(t.confirmed(&ns, 3).await);
}

#[tokio::test]
async fn refusal_and_silence_are_errors() {
    let s = FakeS3::start().await;
    let ns = "a/x".parse().unwrap();
    s.set(|m| m.status = 403);
    let e = target(&s).put_locked(&ns, 1, b"{}").await.unwrap_err();
    assert!(matches!(e, CopyError::Refused { status: 403, .. }), "{e}");
    assert!(e.to_string().contains("AccessDenied"), "{e}");
    s.set(|m| m.status = 0);
    let start = std::time::Instant::now();
    let e = target(&s).put_locked(&ns, 1, b"{}").await.unwrap_err();
    assert!(matches!(e, CopyError::Unreachable(_)), "{e}");
    let took = start.elapsed().as_secs();
    assert!((4..8).contains(&took), "délai de 5 s : {took}");
}

#[tokio::test]
async fn private_address_refused() {
    let s = FakeS3::start().await;
    let dest = Destination {
        url: s.url("seau"),
        region: "r".into(),
        key_id: "k".into(),
        secret: "s".to_owned().into(),
        retention: Duration::from_secs(DAY),
    };
    let t = S3::new(dest, s.tls(), |ip| !ip.is_loopback()).unwrap();
    let e = t
        .put_locked(&"a".parse().unwrap(), 1, b"{}")
        .await
        .unwrap_err();
    assert!(matches!(e, CopyError::Private(_)), "{e}");
    assert!(s.seen().is_empty());
}
