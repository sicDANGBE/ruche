//! Tests de la ligne de commande contre un serveur d'API lancé dans le test.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use assert_cmd::Command;
use ruche_api::{ApiContext, FileTrail, Locked, Mfa, NoDebugger, Sealer, TraceKeys, serve};
use ruche_authz::{Identity, Role, RoleBinding};
use ruche_config::{ObjectKey, SecretSource};
use ruche_core::NamespacePath;
use ruche_state::{Options, StateNode};

const PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn service(ns: &str, name: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"{ns}\"\n[image]\nref = \"docker.io/x/y@sha256:{PIN}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n"
    )
}

struct Open;
impl Sealer for Open {
    fn seal(&self, _k: &ObjectKey, p: &[u8]) -> Result<SecretSource, Locked> {
        Ok(SecretSource::Sealed {
            nonce: vec![0; 24],
            ciphertext: p.to_vec(),
        })
    }
    fn is_locked(&self) -> bool {
        false
    }
    fn seal_label(&self, _: &NamespacePath, _: &str, p: &[u8]) -> Result<Vec<u8>, Locked> {
        Ok(p.to_vec())
    }
    fn open_label(&self, _: &NamespacePath, _: &str, p: &[u8]) -> Result<Vec<u8>, Locked> {
        Ok(p.to_vec())
    }
}

struct Server {
    dir: tempfile::TempDir,
    socket: PathBuf,
    _rt: tokio::runtime::Runtime,
}

fn server() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("api.sock");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (s, d) = (socket.clone(), dir.path().to_owned());
    rt.block_on(async move {
        let state = Arc::new(
            StateNode::open(&d.join("state"), 1, Options::default())
                .await
                .unwrap(),
        );
        let audit = FileTrail::open(&d.join("audit.log"), state.clone())
            .await
            .unwrap();
        let listener = tokio::net::UnixListener::bind(&s).unwrap();
        let admin = Identity {
            name: "uid:0".into(),
            person: Some("alice".parse().unwrap()),
            roles: vec![RoleBinding {
                role: Role::PlatformAdmin,
                scope: "plateforme".parse().unwrap(),
            }],
            ..Identity::default()
        };
        let ctx = ApiContext {
            mfa: Mfa::new(state.clone(), Arc::new(Open)),
            keys: TraceKeys::new(state.clone(), Arc::new(Open)),
            debugger: Arc::new(NoDebugger),
            sessions: Arc::default(),
            state,
            audit,
            sealer: Arc::new(Open),
            resolve: Arc::new(move |_, _| admin.clone()),
            validate: Arc::new(|_, _| vec![]),
        };
        tokio::spawn(serve(listener, ctx));
    });
    Server {
        dir,
        socket,
        _rt: rt,
    }
}

fn ruche(socket: &Path) -> Command {
    let mut c = Command::cargo_bin("ruche").unwrap();
    c.arg("--socket").arg(socket);
    c
}

#[test]
fn apply_dir_reports_all_files() {
    let s = server();
    let objs = s.dir.path().join("objets");
    std::fs::create_dir(&objs).unwrap();
    std::fs::write(objs.join("a.toml"), service("a/x", "web")).unwrap();
    std::fs::write(objs.join("b.toml"), service("a/x", "api")).unwrap();
    std::fs::write(
        objs.join("c.toml"),
        service("a/x", "bad").replace("memory", "memroy"),
    )
    .unwrap();
    let out = ruche(&s.socket)
        .args(["apply", "-f"])
        .arg(&objs)
        .assert()
        .failure();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(stdout.contains("service/a/x/web"), "{stdout}");
    assert!(stdout.contains("service/a/x/api"), "{stdout}");
    assert!(stderr.contains("error[R0104]"), "{stderr}");
    assert!(stderr.contains("c.toml"), "{stderr}");
    let out = ruche(&s.socket).args(["get", "service"]).assert().success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert!(
        stdout.contains("a/x") && stdout.contains("web") && stdout.contains("api"),
        "{stdout}"
    );
}

#[test]
fn diagnostic_output_matches_snapshot() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("web.toml");
    std::fs::write(&f, service("a/x", "web").replace("memory", "memroy")).unwrap();
    let out = Command::cargo_bin("ruche")
        .unwrap()
        .current_dir(d.path())
        .args(["apply", "--dry-run", "-f", "web.toml"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    let expected = "\
error[R0104]: champ inconnu `memroy` dans [resources]
 --> web.toml:9:1
  |
9 | memroy = \"64Mi\"
  | ^^^^^^ champ inconnu
  |
  = aide : vouliez-vous dire `memory` ?

";
    assert_eq!(stderr, expected);
}

#[test]
fn delete_and_status() {
    let s = server();
    let f = s.dir.path().join("w.toml");
    std::fs::write(&f, service("a/x", "web")).unwrap();
    ruche(&s.socket)
        .args(["apply", "-f"])
        .arg(&f)
        .assert()
        .success();
    ruche(&s.socket)
        .args(["delete", "service", "web", "-n", "a/x"])
        .assert()
        .success();
    ruche(&s.socket)
        .args(["delete", "service", "web", "-n", "a/x"])
        .assert()
        .failure();
    let out = ruche(&s.socket).arg("status").assert().success();
    assert!(String::from_utf8_lossy(&out.get_output().stdout).contains("révision 2"));
}

#[test]
fn join_says_not_yet() {
    let out = Command::cargo_bin("ruche")
        .unwrap()
        .args(["join", "10.0.0.2:30001"])
        .assert()
        .failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("R0900"));
}

#[test]
fn unreachable_server_has_clear_message() {
    let out = Command::cargo_bin("ruche")
        .unwrap()
        .args(["--socket", "/nonexistent/api.sock", "status"])
        .assert()
        .failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("ruche server"));
}

#[test]
fn audit_verify_reports_entries() {
    let s = server();
    let f = s.dir.path().join("w.toml");
    std::fs::write(&f, service("a/x", "web")).unwrap();
    ruche(&s.socket)
        .args(["apply", "-f"])
        .arg(&f)
        .assert()
        .success();
    let out = Command::cargo_bin("ruche")
        .unwrap()
        .args(["audit", "verify", "--file"])
        .arg(s.dir.path().join("audit.log"))
        .assert()
        .success();
    let text = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(text.contains("1 entrée"));
    assert!(
        text.contains("fin du journal"),
        "vérification partielle, dite : {text}"
    );
}

#[test]
fn audit_verify_and_list_go_through_the_daemon() {
    let s = server();
    let f = s.dir.path().join("w.toml");
    for ns in ["a/x", "b/y"] {
        std::fs::write(&f, service(ns, "web")).unwrap();
        ruche(&s.socket)
            .args(["apply", "-f"])
            .arg(&f)
            .assert()
            .success();
    }
    let stdout = |args: &[&str]| {
        let out = ruche(&s.socket).args(args).assert().success();
        String::from_utf8_lossy(&out.get_output().stdout).into_owned()
    };
    let v = stdout(&["audit", "verify"]);
    assert!(
        v.contains("2 entrées") && !v.contains("fin du journal"),
        "{v}"
    );
    let l = stdout(&[
        "audit",
        "list",
        "-n",
        "a/x",
        "--service",
        "web",
        "--depuis",
        "1h",
    ]);
    assert!(l.contains("service/a/x/web") && l.contains("uid:0"), "{l}");
    assert!(!l.contains("b/y"), "{l}");
    std::fs::write(s.dir.path().join("audit.log"), "").unwrap();
    ruche(&s.socket)
        .args(["audit", "verify"])
        .assert()
        .failure();
}

/// Les services du propriétaire (exemple livré) se valident sans diagnostic.
#[test]
fn owner_examples_validate() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/maison");
    let out = Command::cargo_bin("ruche")
        .unwrap()
        .args(["apply", "--dry-run", "-f"])
        .arg(&dir)
        .assert()
        .success();
    let o = out.get_output();
    assert!(
        o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let stdout = String::from_utf8_lossy(&o.stdout);
    for k in [
        "service/maison/automatisation/postgres",
        "service/maison/automatisation/n8n",
        "service/maison/site/web",
        "porte/maison/automatisation/n8n",
        "porte/maison/site/web",
        "envol/maison/automatisation/api-externes",
    ] {
        assert!(stdout.contains(&format!("✓ {k} valide")), "{k} : {stdout}");
    }
}

#[test]
fn mfa_invitation_then_enrolment() {
    use std::io::{BufRead, BufReader, Write};
    let s = server();
    let f = s.dir.path().join("alice.toml");
    std::fs::write(
        &f,
        "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1001\n",
    )
    .unwrap();
    ruche(&s.socket)
        .args(["apply", "-f"])
        .arg(&f)
        .assert()
        .success();
    let out = ruche(&s.socket)
        .args(["mfa", "inviter", "alice"])
        .assert()
        .success();
    let invitation = out.get_output().stdout.clone();

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("ruche"))
        .arg("--socket")
        .arg(&s.socket)
        .args(["mfa", "enroler"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&invitation).unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let secret = lines
        .find_map(|l| Some(l.ok()?.split_once("secret  : ")?.1.to_owned()))
        .unwrap();
    let key = data_encoding::BASE32_NOPAD
        .decode(secret.as_bytes())
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    writeln!(stdin, "{:06}", ruche_debug::totp::totp(&key, now)).unwrap();
    assert!(lines.any(|l| l.unwrap().contains("second facteur enregistré")));
    assert!(child.wait().unwrap().success());
}

#[test]
fn debug_refusal_shows_code_and_help() {
    let s = server();
    let f = s.dir.path().join("web.toml");
    std::fs::write(&f, service("a/x", "web")).unwrap();
    ruche(&s.socket)
        .args(["apply", "-f"])
        .arg(&f)
        .assert()
        .success();
    let out = ruche(&s.socket)
        .args(["debug", "web", "-n", "a/x"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(stderr.contains("error[R1002]"), "{stderr}");
    assert!(stderr.contains("[debug]"), "{stderr}");
    let out = ruche(&s.socket)
        .args(["debug", "web", "-n", "a/x", "--env", "SANSVALEUR"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(stderr.contains("NOM=valeur"), "{stderr}");
}
