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
    state: Arc<StateNode>,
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
    let state = rt.block_on(async move {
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
            refusals: Arc::default(),
            state: state.clone(),
            audit,
            sealer: Arc::new(Open),
            resolve: Arc::new(move |_, _| admin.clone()),
            validate: Arc::new(|_, _| vec![]),
        };
        tokio::spawn(serve(listener, ctx));
        state
    });
    Server {
        dir,
        socket,
        state,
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

fn stdout(c: &mut Command) -> String {
    let out = c.assert().success();
    String::from_utf8_lossy(&out.get_output().stdout).to_string()
}

#[test]
fn rotate_service_lists_and_changes_nothing() {
    use ruche_config::{Kind, Object};
    let s = server();
    let set = |name: &str, value: &str| {
        let mut c = ruche(&s.socket);
        c.args(["secret", "set", name, "-n", "a/x"])
            .write_stdin(value);
        stdout(&mut c)
    };
    assert!(set("cle-api", "valeur\n").contains("✓ secret/a/x/cle-api"));
    let sealed = |name: &str| {
        let st = s.state.read();
        st.list(Kind::Secret, None)
            .into_iter()
            .find_map(|v| match &v.value {
                Object::Secret(o) if o.name.as_str() == name => {
                    Some((v.revision, o.source.clone()))
                }
                _ => None,
            })
            .unwrap()
    };
    let SecretSource::Sealed { ciphertext, .. } = sealed("cle-api").1 else {
        panic!("secret en clair dans l'état");
    };
    assert_eq!(ciphertext, b"valeur", "sans la fin de ligne du tube");

    let f = s.dir.path().join("o.toml");
    for body in [
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"a/x\"\ngenerer = 32\n".to_owned(),
        service("a/x", "web") + "[env]\nA = { secret = \"jeton\" }\nB = { secret = \"cle-api\" }\n",
        service("a/x", "autre"),
    ] {
        std::fs::write(&f, body).unwrap();
        ruche(&s.socket).args(["apply", "-f"]).arg(&f).assert().success();
    }
    for name in ["jeton", "cle-api"] {
        let blob = ruche_state::Command::PutBlob {
            key: format!("expose/a/x/{name}"),
            value: sealed(name).0.to_string().into_bytes(),
        };
        s._rt.block_on(s.state.write(blob)).unwrap();
    }
    let before = s.state.read().revision();
    let list = |service: &str| {
        let args = ["secret", "rotate", "-n", "a/x", "--service", service];
        stdout(ruche(&s.socket).args(args))
    };
    let out = list("web");
    assert!(out.contains("ruche secret rotate jeton -n a/x"), "{out}");
    assert!(out.contains("ruche secret set cle-api -n a/x"), "{out}");
    assert!(list("autre").contains("Aucun secret"));
    assert_eq!(s.state.read().revision(), before, "rien n'a changé");

    let status = || stdout(ruche(&s.socket).arg("status"));
    assert!(status().contains("secret a/x/jeton"));
    let args = ["secret", "rotate", "jeton", "-n", "a/x"];
    stdout(ruche(&s.socket).args(args));
    assert!(!status().contains("secret a/x/jeton"));
    // Un nom ou un service, pas les deux ni aucun.
    ruche(&s.socket)
        .args(["secret", "rotate", "-n", "a/x"])
        .assert()
        .failure();
}

#[test]
fn debug_sessions_and_revoke() {
    let s = server();
    assert!(stdout(ruche(&s.socket).args(["debug", "sessions"])).contains("SESSION"));
    let args = ["debug", "revoke", "web", "-n", "a/x"];
    let out = stdout(ruche(&s.socket).args(args));
    assert!(out.contains("0 session(s) coupée(s), 0 clé(s)"), "{out}");
}

#[test]
fn check_reports_erasable_trace() {
    let s = server();
    let check = || {
        let out = ruche(&s.socket)
            .args(["check", "--allow-unencrypted-disk", "--data"])
            .arg(s.dir.path())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stderr).to_string()
    };
    let f = s.dir.path().join("web.toml");
    let web = service("a/x", "web");
    let apply = |body: &str| {
        std::fs::write(&f, body).unwrap();
        ruche(&s.socket)
            .args(["apply", "-f"])
            .arg(&f)
            .assert()
            .success();
    };
    apply(&web);
    assert!(!check().contains("W0008"), "rien à tracer");
    apply(&web.replace("[image]", "trace = \"autorise\"\n[image]"));
    let out = check();
    assert!(out.contains("W0008") && out.contains("a/x/web"), "{out}");
    // Sans démon, `check` ne parle que de l'hôte.
    let out = ruche(&s.dir.path().join("absent.sock"))
        .args(["check", "--allow-unencrypted-disk", "--data"])
        .arg(s.dir.path())
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&out.stderr).contains("W0008"));
}
