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
