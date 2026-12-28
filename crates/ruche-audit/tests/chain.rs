use std::path::Path;
use std::time::{Duration, SystemTime};

use ruche_audit::{AuditEntry, AuditError, AuditLog, Checkpoint, Outcome, verify};

fn entry(i: u32) -> AuditEntry {
    AuditEntry {
        at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + u64::from(i)),
        actor: "uid:1000".into(),
        action: "apply".into(),
        target: format!("service/a/x/s{i}"),
        outcome: Outcome::Ok,
        details: None,
    }
}

fn write(path: &Path, n: u32) -> Vec<Checkpoint> {
    let mut log = AuditLog::open(path).unwrap();
    let mut cps = Vec::new();
    for i in 0..n {
        let out = log.append(entry(i)).unwrap();
        cps.extend(out.checkpoint);
    }
    cps
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn rewrite(path: &Path, lines: &[String]) {
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

#[test]
fn verify_ok_on_untouched_log() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 5);
    let r = verify(&p, None).unwrap();
    assert_eq!(r.entries, 5);
}

#[test]
fn reopen_continues_chain() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 3);
    write(&p, 3);
    assert_eq!(verify(&p, None).unwrap().entries, 6);
}

#[test]
fn verify_detects_edited_line() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 5);
    let mut l = lines(&p);
    l[2] = l[2].replace("s2", "s9");
    rewrite(&p, &l);
    assert!(matches!(
        verify(&p, None),
        Err(AuditError::Tampered { line: 3, .. })
    ));
}

#[test]
fn verify_detects_deleted_line() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 5);
    let mut l = lines(&p);
    l.remove(1);
    rewrite(&p, &l);
    assert!(matches!(
        verify(&p, None),
        Err(AuditError::Tampered { line: 2, .. })
    ));
}

#[test]
fn checkpoint_every_100() {
    let d = tempfile::tempdir().unwrap();
    let cps = write(&d.path().join("audit.log"), 250);
    assert_eq!(
        cps.iter().map(|c| c.seq).collect::<Vec<_>>(),
        vec![100, 200]
    );
}

#[test]
fn verify_detects_truncation_against_checkpoint() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    let cps = write(&p, 150);
    let l = lines(&p);
    rewrite(&p, &l[..90]);
    assert!(matches!(
        verify(&p, cps.last().copied()),
        Err(AuditError::Truncated { .. })
    ));
    write(&p, 0);
    rewrite(&p, &l);
    assert_eq!(verify(&p, cps.last().copied()).unwrap().entries, 150);
}

#[test]
fn entry_never_contains_secret_value() {
    let src = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pg\"\nnamespace = \"a/x\"\nvaleur = \"supersecret\"\n";
    let obj = ruche_config::load(Path::new("s.toml"), src).unwrap().object;
    let e = AuditEntry::for_object("uid:0", "apply", &obj.key(), Outcome::Ok);
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    AuditLog::open(&p).unwrap().append(e).unwrap();
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(!text.contains("supersecret"));
    assert!(text.contains("secret/a/x/pg"));
}

fn detailed(i: u32) -> AuditEntry {
    AuditEntry {
        details: Some(serde_json::json!({ "instance": format!("web-{i}"), "duree_s": 900 })),
        ..entry(i)
    }
}

/// Journal écrit par le jalon 1 : les détails n'y entrent dans aucun hachage.
#[test]
fn old_lines_still_verify() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jalon1-audit.log"),
        &p,
    )
    .unwrap();
    assert_eq!(verify(&p, None).unwrap().entries, 5);
    AuditLog::open(&p).unwrap().append(detailed(6)).unwrap();
    AuditLog::open(&p).unwrap().append(entry(7)).unwrap();
    assert_eq!(verify(&p, None).unwrap().entries, 7);
}

#[test]
fn details_are_hashed() {
    for (from, to) in [
        ("900", "901"),
        (",\"details\":{\"duree_s\":900,\"instance\":\"web-1\"}", ""),
    ] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("audit.log");
        AuditLog::open(&p).unwrap().append(detailed(1)).unwrap();
        assert_eq!(verify(&p, None).unwrap().entries, 1);
        let mut l = lines(&p);
        let edited = l[0].replace(from, to);
        assert_ne!(edited, l[0]);
        l[0] = edited;
        rewrite(&p, &l);
        assert!(matches!(
            verify(&p, None),
            Err(AuditError::Tampered { line: 1, .. })
        ));
    }
}

/// Coupure de courant pendant une écriture : la ligne sans fin n'a jamais été
/// confirmée à personne, on repart de la précédente.
#[test]
fn unfinished_last_line_is_dropped_at_open() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 3);
    let whole = std::fs::read_to_string(&p).unwrap();
    std::fs::write(&p, &whole[..whole.len() - 20]).unwrap();
    AuditLog::open(&p).unwrap().append(entry(9)).unwrap();
    assert_eq!(verify(&p, None).unwrap().entries, 3);
    assert!(lines(&p)[2].contains("s9"));
}

/// Aide de failed_append_leaves_no_partial_line : écrit jusqu'à l'échec.
#[test]
#[ignore = "lancé par failed_append_leaves_no_partial_line"]
fn full_disk_helper() {
    let Ok(p) = std::env::var("RUCHE_AUDIT_FULL") else {
        return;
    };
    let mut log = AuditLog::open(Path::new(&p)).unwrap();
    for i in 0..1000 {
        if log.append(entry(i)).is_err() {
            assert!(log.append(entry(i)).is_err(), "toujours plein");
            return;
        }
    }
    panic!("la limite de taille n'a pas joué");
}

/// Disque plein au milieu d'une ligne : le journal revient à l'ancienne taille.
#[test]
fn failed_append_leaves_no_partial_line() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    let st = std::process::Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 4; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["full_disk_helper", "--exact", "--ignored"])
        .env("RUCHE_AUDIT_FULL", &p)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    let n = verify(&p, None).unwrap().entries;
    assert!(n > 3, "{n}");
    assert!(std::fs::read_to_string(&p).unwrap().ends_with('\n'));
    AuditLog::open(&p).unwrap().append(entry(1)).unwrap();
    assert_eq!(verify(&p, None).unwrap().entries, n + 1);
}

#[test]
fn log_is_private_from_creation() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 1);
    let mode = std::fs::metadata(&p).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn tail_keeps_the_last_lines_and_proves_them() {
    use ruche_audit::{FIN_LIGNES, fin};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    write(&p, 0);
    assert_eq!(fin(&p, u64::MAX, None).unwrap(), None);
    write(&p, 3);
    let f = fin(&p, u64::MAX, None).unwrap().unwrap();
    assert_eq!((f.numero, &f.lignes), (3, &lines(&p)));
    assert!(f.verifier());

    let n = FIN_LIGNES as u32 + 5;
    write(&p, n - 3);
    let f = fin(&p, u64::MAX, None).unwrap().unwrap();
    assert_eq!(f.numero, u64::from(n));
    assert_eq!(f.lignes, lines(&p)[5..]);
    assert!(f.verifier());
    let change = |g: &dyn Fn(&mut ruche_audit::Fin)| {
        let mut f = f.clone();
        g(&mut f);
        assert!(!f.verifier());
    };
    change(&|f| f.numero += 1);
    change(&|f| f.hachage = "00".repeat(32));
    change(&|f| f.lignes[3] = f.lignes[3].replace("uid:1000", "uid:1001"));
    change(&|f| drop(f.lignes.remove(3)));
    change(&|f| drop(f.lignes.pop()));
    // La première ligne ne se dit pas début du journal.
    change(&|f| f.lignes[0] = lines(&p)[0].clone());

    // Un journal altéré ne passe pas pour une fin honnête.
    let mut l = lines(&p);
    l.remove(2);
    rewrite(&p, &l);
    assert!(matches!(
        fin(&p, u64::MAX, None),
        Err(AuditError::Tampered { .. })
    ));
}

#[test]
fn tail_is_bounded_in_bytes_too() {
    use ruche_audit::{FIN_OCTETS, fin};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("audit.log");
    let mut log = AuditLog::open(&p).unwrap();
    for i in 0..5 {
        let mut e = entry(i);
        e.target = "x".repeat(FIN_OCTETS / 3);
        log.append(e).unwrap();
    }
    let f = fin(&p, u64::MAX, None).unwrap().unwrap();
    assert_eq!((f.lignes.len(), f.numero), (2, 5));
    assert!(f.verifier());
}
