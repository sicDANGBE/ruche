//! Tests de la ligne de commande contre un serveur d'API lancé dans le test.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use assert_cmd::Command;
use ruche_api::{
    ApiContext, FileTrail, Live, Locked, LogFile, Mfa, NoDebugger, OpenError, Operator, Sealer,
    ServiceView, TraceKeys, serve,
};
use ruche_authz::{Identity, Role, RoleBinding};
use ruche_config::{ObjectKey, SecretSource};
use ruche_core::{Name, NamespacePath};
use ruche_debug::trame::Trame;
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

/// Un service `a/x/web` qui a une instance, dont le journal est `.0`.
struct OneInstance(PathBuf);

const INSTANCE: &str = "web-01234567-89abcdef-0";

impl Operator for OneInstance {
    fn services(&self) -> Option<BTreeMap<String, ServiceView>> {
        let v = ServiceView {
            instances: vec![(INSTANCE.into(), "démarrage".into())],
            ready: 0,
            message: Some("redémarrage dans 4 s".into()),
            warnings: vec!["volume `data` presque plein : 9 Gio sur 10 Gio".into()],
        };
        Some(BTreeMap::from([("a/x/web".to_owned(), v)]))
    }
    fn logs(&self, _: &NamespacePath, name: &Name) -> Vec<LogFile> {
        let mine = name.as_str() == "web" && self.0.exists();
        let l = LogFile {
            instance: INSTANCE.into(),
            path: self.0.clone(),
        };
        mine.then_some(l).into_iter().collect()
    }
    fn previous_log(&self, _: &NamespacePath, _: &Name) -> Option<LogFile> {
        None
    }
    fn restart(&self, _: &NamespacePath, _: &Name) {}
    fn ready(&self, _: &NamespacePath, _: &Name) -> Vec<String> {
        vec![INSTANCE.into()]
    }
    /// Une commande qui compte ce qu'elle reçoit, et échoue sur « casse ».
    fn load(&self, _: &str, _: &[String]) -> Result<Live, OpenError> {
        let (input, mut rx) = tokio::sync::mpsc::channel(4);
        let (tx, output) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let (mut n, mut end) = (0, ("terminé", 0));
            while let Some(Trame::Donnees(b)) = rx.recv().await {
                n += b.len();
                if b.starts_with(b"casse") {
                    end = ("terminé", 3);
                    break;
                }
            }
            let _ = tx.send(Trame::Donnees(format!("reçu {n}\n").into())).await;
            let (raison, code) = (end.0.into(), end.1);
            let _ = tx.send(Trame::Cloture { raison, code }).await;
        });
        Ok(Live { input, output })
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
        let local = ruche_state::Local::ouvrir(&d, &state.read()).unwrap();
        let audit = FileTrail::open(&d.join("audit.log"), state.clone(), Arc::new(local))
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
            operator: Arc::new(OneInstance(d.join("web.log"))),
            sauvegardes: Arc::new(ruche_api::SansSauvegardes),
            copies: Arc::default(),
            disques: Arc::new(ruche_api::SansDisques),
            images: Arc::new(ruche_api::NoImages),
            acces: Arc::default(),
            noeuds: Arc::new(ruche_api::SansNoeuds),
            journal: d.clone(),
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

/// Sorties standard et d'erreur d'une commande qui réussit.
fn outputs(c: &mut Command) -> (String, String) {
    let o = c.assert().success();
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    (text(&o.get_output().stdout), text(&o.get_output().stderr))
}

fn with_services(names: &[(&str, &str)]) -> Server {
    let s = server();
    let f = s.dir.path().join("w.toml");
    for (ns, name) in names {
        std::fs::write(&f, service(ns, name)).unwrap();
        outputs(ruche(&s.socket).args(["apply", "-f"]).arg(&f));
    }
    s
}

#[test]
fn logs_print_only_the_journal_on_stdout() {
    let s = with_services(&[("a/x", "web"), ("a/x", "api")]);
    std::fs::write(s.dir.path().join("web.log"), "un\ndeux\ntrois\n").unwrap();
    let (out, err) = outputs(ruche(&s.socket).args(["logs", "web", "-n", "a/x", "-l", "2"]));
    assert_eq!(out, "deux\ntrois\n");
    assert!(err.contains(INSTANCE), "{err}");
    // Aucun journal : on dit où chercher.
    let o = ruche(&s.socket)
        .args(["logs", "api", "-n", "a/x"])
        .assert()
        .failure();
    let err = String::from_utf8_lossy(&o.get_output().stderr).to_string();
    assert!(
        err.contains("R1302") && err.contains("ruche status"),
        "{err}"
    );
}

#[test]
fn load_sends_a_file_or_a_pipe() {
    let s = server();
    let f = s.dir.path().join("db.toml");
    let load = "[load]\ncommand = [\"psql\"]\n";
    std::fs::write(&f, service("a/x", "db") + load).unwrap();
    outputs(ruche(&s.socket).args(["apply", "-f"]).arg(&f));
    let dump = s.dir.path().join("sauvegarde.sql");
    std::fs::write(&dump, vec![b'x'; 300_000]).unwrap();
    let cmd = || {
        let mut c = ruche(&s.socket);
        c.args(["load", "db", "-n", "a/x"]);
        c
    };
    let (out, err) = outputs(cmd().arg("-f").arg(&dump));
    assert_eq!(out, "reçu 300000\n");
    assert!(err.contains("292 Kio envoyés à db"), "{err}");
    let (out, _) = outputs(cmd().write_stdin("bonjour"));
    assert_eq!(out, "reçu 7\n");
    // Le code de la commande est rendu, avec ce que cela implique.
    let o = cmd().write_stdin("casse").assert().code(3);
    let err = String::from_utf8_lossy(&o.get_output().stderr).to_string();
    assert!(
        err.contains("code 3") && err.contains("--single-transaction"),
        "{err}"
    );
    // Un fichier illisible n'envoie rien.
    let o = cmd().args(["-f", "/absent.sql"]).assert().failure();
    let err = String::from_utf8_lossy(&o.get_output().stderr).to_string();
    assert!(err.contains("/absent.sql"), "{err}");
    // Une lecture qui échoue en route ne passe pas pour une fin.
    let o = cmd().arg("-f").arg(s.dir.path()).assert().failure();
    assert!(o.get_output().stdout.is_empty());
}

#[test]
fn load_refusal_says_what_to_add() {
    let s = with_services(&[("a/x", "web")]);
    let o = ruche(&s.socket)
        .args(["load", "web", "-n", "a/x"])
        .write_stdin("x")
        .assert()
        .failure();
    let err = String::from_utf8_lossy(&o.get_output().stderr).to_string();
    assert!(err.contains("R1306") && err.contains("[load]"), "{err}");
}

#[test]
fn status_says_what_blocks() {
    let s = with_services(&[("a/x", "web"), ("b/y", "api")]);
    let (out, _) = outputs(ruche(&s.socket).arg("status"));
    assert!(
        out.contains("a/x/web") && out.contains("en attente"),
        "{out}"
    );
    assert!(out.contains(&format!("{INSTANCE} (démarrage)")), "{out}");
    assert!(out.contains("↳ redémarrage dans 4 s"), "{out}");
    assert!(out.contains("⚠ volume `data` presque plein"), "{out}");
    assert!(out.contains("b/y/api"), "{out}");
    let (out, _) = outputs(ruche(&s.socket).args(["status", "-n", "a", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["services"].as_array().unwrap().len(), 1);
}

#[test]
fn get_shows_one_object_or_json() {
    let s = with_services(&[("a/x", "web")]);
    let (out, _) = outputs(ruche(&s.socket).args(["get", "service", "web", "-n", "a/x"]));
    assert!(out.starts_with("service/a/x/web (révision 1)"), "{out}");
    assert!(out.contains("resources.memory"), "{out}");
    let (out, _) = outputs(ruche(&s.socket).args(["get", "service", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v[0]["key"], "service/a/x/web");
}

/// Propositions pour `line`, dont le dernier mot est en cours de saisie.
fn proposed(s: &Server, line: &[&str]) -> Vec<String> {
    let o = Command::cargo_bin("ruche")
        .unwrap()
        .env("RUCHE_COMPLETE", "bash")
        .env("RUCHE_SOCKET", &s.socket)
        .env("_CLAP_IFS", "\n")
        .env("_CLAP_COMPLETE_INDEX", line.len().to_string())
        .args(["--", "ruche"])
        .args(line)
        .assert()
        .success();
    let out = String::from_utf8(o.get_output().stdout.clone()).unwrap();
    out.lines().map(|l| l.trim().to_owned()).collect()
}

#[test]
fn completion_offers_commands_options_and_live_names() {
    let s = with_services(&[("a/x", "web"), ("b/y", "api"), ("b/y", "web")]);
    assert_eq!(proposed(&s, &["log"]), ["logs"]);
    assert_eq!(proposed(&s, &["logs", "--sui"]), ["--suivre"]);
    assert_eq!(proposed(&s, &["get", "por"]), ["porte"]);
    assert_eq!(proposed(&s, &["logs", ""])[..2], ["api", "web"]);
    assert_eq!(proposed(&s, &["logs", "-n", "a/x", ""])[0], "web");
    // Le namespace suit le service déjà nommé.
    assert_eq!(proposed(&s, &["logs", "api", "-n", ""]), ["b/y"]);
    assert_eq!(proposed(&s, &["logs", "web", "-n", ""]), ["a/x", "b/y"]);
    assert_eq!(proposed(&s, &["logs", "web", "--instance", ""]), [INSTANCE]);
    assert_eq!(proposed(&s, &["delete", "service", "a"]), ["api"]);
}

/// Ce que bash propose pour `words`, curseur sur le dernier mot, avec le script
/// réel. `caller` est la fonction qui appelle la complétion.
fn bash(s: &Server, caller: &str, words: &[&str]) -> Vec<String> {
    let bin = assert_cmd::cargo::cargo_bin("ruche");
    let script = r#"
source <("$BIN" completion bash)
ruche() { "$BIN" "$@"; }
COMP_WORDS=("$@"); COMP_CWORD=$(($# - 1)); cur=${!#}
[[ $cur == = ]] && cur=
eval "$CALLER() { _ruche ruche \"\$cur\" x; }"
$CALLER
((${#COMPREPLY[@]})) && printf '%s\n' "${COMPREPLY[@]}"
complete -p ruche
"#;
    let o = Command::new("bash")
        .args(["--norc", "-c", script, "bash"])
        .args(words)
        .env("BIN", bin)
        .env("CALLER", caller)
        .env("RUCHE_SOCKET", &s.socket)
        .assert()
        .success();
    let out = String::from_utf8(o.get_output().stdout.clone()).unwrap();
    let mut out: Vec<String> = out.lines().map(str::to_owned).collect();
    let how = out.pop().unwrap();
    assert!(
        !how.contains("default"),
        "pas de repli sur les fichiers : {how}"
    );
    out
}

#[test]
fn bash_script_offers_names_before_options() {
    let s = with_services(&[("a/x", "web"), ("b/y", "api")]);
    let get = |w: &[&str]| bash(&s, "direct", w);
    assert_eq!(get(&["ruche", "logs", ""]), ["api", "web"]);
    assert!(get(&["ruche", "logs", "-"]).contains(&"--niveau".to_owned()));
    // Sans nom à proposer, les options restent.
    assert!(get(&["ruche", "status", ""]).contains(&"--json".to_owned()));
    // bash coupe `--option=valeur` en trois mots.
    let logs = ["ruche", "logs", "--niveau", "="];
    assert_eq!(get(&logs).len(), 4);
    assert_eq!(get(&[&logs[..], &["err"]].concat()), ["erreur"]);
    let ns = ["ruche", "logs", "--namespace", "=", "a/x", ""];
    assert_eq!(get(&ns), ["web"]);
    assert!(get(&["ruche", "inconnue", "x"]).is_empty());
}

/// Sans démon : tout vient du binaire.
fn explain(args: &[&str]) -> std::process::Output {
    let mut c = ruche(Path::new("/nonexistent.sock"));
    c.arg("explain").args(args).output().unwrap()
}

#[test]
fn explain_lists_and_details_without_a_daemon() {
    let text = |args: &[&str]| {
        let o = explain(args);
        assert!(o.status.success(), "{args:?}");
        String::from_utf8(o.stdout).unwrap()
    };
    let list = text(&[]);
    assert!(list.contains(env!("CARGO_PKG_VERSION")), "{list}");
    for kind in ["namespace", "service", "porte", "envol", "instance"] {
        assert!(list.contains(&format!("\n  {kind} ")), "{list}");
    }
    assert!(!text(&["service"]).contains("start_period"));
    assert!(text(&["service", "--tout"]).contains("start_period"));
    let one = text(&["service.probe.interval"]);
    assert!(
        one.contains("\"10s\" par défaut") && one.contains("[probe]"),
        "{one}"
    );
    assert!(text(&["Ingress"]).starts_with("porte\n"));
}

#[test]
fn explain_example_is_accepted_by_apply() {
    let dir = tempfile::tempdir().unwrap();
    for kind in ruche_config::Kind::ALL {
        let o = explain(&[kind.as_str(), "--exemple"]);
        std::fs::write(dir.path().join(format!("{kind}.toml")), o.stdout).unwrap();
    }
    let o = ruche(Path::new("/nonexistent.sock"))
        .args(["apply", "--dry-run", "-f"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(o.status.success() && o.stderr.is_empty(), "{o:?}");
}

#[test]
fn explain_says_what_is_unknown() {
    let o = explain(&["service.prob"]);
    let e = String::from_utf8(o.stderr).unwrap();
    assert!(!o.status.success() && o.stdout.is_empty());
    assert!(e.contains("vouliez-vous dire `service.probe` ?"), "{e}");
    assert!(!explain(&["instance", "--exemple"]).status.success());
}

#[test]
fn completion_offers_objects_then_their_fields() {
    let s = with_services(&[]);
    let kinds = proposed(&s, &["explain", "s"]);
    assert_eq!(kinds, ["service", "secret"]);
    let fields = proposed(&s, &["explain", "service.probe.i"]);
    assert_eq!(fields, ["service.probe.interval"]);
    let sizes = proposed(&s, &["explain", "service.volumes.s"]);
    assert_eq!(sizes, ["service.volumes.size"]);
}

#[test]
fn completion_stays_quiet_without_a_daemon() {
    let o = Command::cargo_bin("ruche")
        .unwrap()
        .env("RUCHE_COMPLETE", "fish")
        .env("RUCHE_SOCKET", "/nonexistent/api.sock")
        .args(["--", "ruche", "logs", "w"])
        .assert()
        .success();
    assert!(o.get_output().stdout.is_empty());
    assert!(o.get_output().stderr.is_empty());
}

/// Le script zsh chargé depuis `fpath` doit appeler la fonction qu'il déclare :
/// son nom vient de clap_complete et peut changer avec lui.
#[test]
fn zsh_script_calls_the_function_it_declares() {
    let (out, _) = outputs(
        Command::cargo_bin("ruche")
            .unwrap()
            .args(["completion", "zsh"]),
    );
    let f = "_clap_dynamic_completer_ruche";
    assert!(out.contains(&format!("function {f}()")), "{out}");
    assert!(out.contains(&format!("{f} \"$@\"")), "{out}");
    assert!(out.contains("RUCHE_COMPLETE_SUDO="), "{out}");
}

#[test]
fn completion_wants_a_shell_or_an_update() {
    for args in [
        &["completion"][..],
        &["completion", "--installer"],
        &["completion", "bash", "--mettre-a-jour"],
    ] {
        let mut c = Command::cargo_bin("ruche").unwrap();
        c.args(args).assert().code(2);
    }
    let mut c = Command::cargo_bin("ruche").unwrap();
    let (help, _) = outputs(c.args(["help", "completion"]));
    assert!(help.contains("sudo ruche completion --mettre-a-jour"));
}

/// `ruche logs` seul montre le journal de Ruche, démon en marche ou arrêté.
#[test]
fn logs_of_the_daemon_by_level() {
    let s = server();
    let line = |n: u64, level: &str, text: &str| {
        format!("{{\"at_ms\":{n}000,\"niveau\":\"{level}\",\"texte\":\"{text}\"}}\n")
    };
    let main = line(1, "info", "prêt") + &line(2, "erreur", "port 443 pris");
    std::fs::write(s.dir.path().join("ruche.log"), main).unwrap();
    let detail = line(3, "detail", "API : GET /v1/status");
    std::fs::write(s.dir.path().join("ruche-detail.log"), detail).unwrap();
    let out = |socket: &Path, args: &[&str]| {
        let o = ruche(socket)
            .arg("logs")
            .args(args)
            .env("TZ", "UTC")
            .output();
        let o = o.unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (o.status.success(), text(&o.stdout), text(&o.stderr))
    };
    let error = "1970-01-01 00:00:02  erreur         port 443 pris\n";
    let info = format!("1970-01-01 00:00:01  info           prêt\n{error}");
    let all = format!("{info}1970-01-01 00:00:03  detail         API : GET /v1/status\n");
    let data = s.dir.path().to_str().unwrap();
    let absent = s.dir.path().join("absent.sock");
    for socket in [&s.socket, &absent] {
        let get = |args: &[&str]| out(socket, &[args, &["--data", data]].concat()).1;
        assert_eq!(get(&[]), info);
        assert_eq!(get(&["--niveau", "erreur"]), error);
        assert_eq!(get(&["--niveau", "detail"]), all);
        assert_eq!(get(&["-l", "1"]), error);
        assert_eq!(get(&["--depuis", "7j"]), "");
        let pretty = get(&["--couleur", "toujours", "--niveau", "erreur"]);
        assert!(pretty.contains("── jeudi 1er janvier 1970"), "{pretty}");
        assert!(pretty.contains("\x1b[1;31mERREUR\x1b[0m"), "{pretty}");
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let recent = line(now.unwrap().as_secs(), "erreur", "disque plein");
    let main = std::fs::read_to_string(s.dir.path().join("ruche.log")).unwrap();
    std::fs::write(s.dir.path().join("ruche.log"), main + &recent).unwrap();
    for socket in [&s.socket, &absent] {
        let (_, o, _) = out(socket, &["--depuis", "2h", "--data", data]);
        assert!(o.contains("disque plein") && o.lines().count() == 1, "{o}");
    }
    let (ok, _, e) = out(&s.socket, &["--depuis", "hier"]);
    assert!(!ok && e.contains("`2h`"), "{e}");
    let (_, _, e) = out(&absent, &["--data", data]);
    assert!(e.contains("le démon ne répond pas"), "{e}");
    // À l'heure de la machine.
    if Path::new("/usr/share/zoneinfo/Europe/Paris").exists() {
        let mut c = ruche(&absent);
        c.args(["logs", "--niveau", "erreur", "--data", data]);
        let (o, _) = outputs(c.env("TZ", "Europe/Paris"));
        assert!(o.contains("1970-01-01 01:00:02"), "{o}");
    }
    let (ok, _, e) = out(&absent, &["--data", "/nulle/part"]);
    assert!(!ok && e.contains("ruche server"), "{e}");

    // Les niveaux ne valent que pour Ruche, et un service a un namespace.
    let (ok, _, e) = out(&s.socket, &["web", "-n", "a/x", "--niveau", "erreur"]);
    assert!(!ok && e.contains("ne s'emploie pas avec"), "{e}");
    let (ok, _, e) = out(&s.socket, &["web"]);
    assert!(!ok && e.contains("--namespace"), "{e}");
    let (ok, _, e) = out(&s.socket, &["--niveau", "fort"]);
    assert!(!ok && e.contains("avertissement"), "{e}");
}

/// Un démarrage manqué laisse sa raison dans le journal.
#[test]
fn a_failed_start_is_in_the_journal() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data");
    let run = |args: &[&str]| {
        let mut c = Command::cargo_bin("ruche").unwrap();
        c.args(args).arg("--data").arg(&data);
        c.arg("--socket").arg("/dev/null/api.sock");
        c.output().unwrap()
    };
    assert!(run(&["init"]).status.success());
    assert!(!run(&["server", "--sans-conteneurs"]).status.success());
    let o = run(&["logs", "--niveau", "erreur"]);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        text.contains("erreur") && text.contains("/dev/null"),
        "{text}"
    );
}

#[test]
fn stop_then_start_a_service() {
    let s = with_services(&[("a/x", "web"), ("a/x", "api")]);
    let run = |args: &[&str]| outputs(ruche(&s.socket).args(args)).0;
    let api = |args: &[&str]| run(&[args, &["api", "-n", "a/x"]].concat());
    let out = api(&["stop"]);
    assert!(out.contains("arrêt de service/a/x/api demandé"), "{out}");
    assert!(out.contains("ruche start api -n a/x"), "{out}");
    assert!(api(&["stop"]).contains("déjà arrêté"));
    let line = |out: &str, name: &str| {
        let l = out.lines().find(|l| l.starts_with(name));
        l.unwrap_or_else(|| panic!("{out}")).to_owned()
    };
    let out = run(&["status"]);
    assert!(line(&out, "a/x/api").contains("arrêté"), "{out}");
    assert!(out.contains("↳ arrêté par alice"), "{out}");
    assert!(line(&out, "a/x/web").contains("en attente"), "{out}");
    // Son instance est encore là : l'arrêt n'est pas fini.
    run(&["stop", "web", "-n", "a/x"]);
    let out = run(&["status"]);
    assert!(line(&out, "a/x/web").contains("arrêt en cours"), "{out}");
    assert!(api(&["start"]).contains("service/a/x/api relancé"));
    assert!(api(&["start"]).contains("n'était pas arrêté"));
}

#[test]
fn a_service_shows_its_versions_and_goes_back() {
    let s = with_services(&[("a/x", "web")]);
    let run =
        |args: &[&str]| outputs(ruche(&s.socket).args([args, &["web", "-n", "a/x"]].concat()));
    let (out, _) = run(&["historique"]);
    assert!(out.contains("VERSION") && out.contains("alice"), "{out}");
    let refused = |args: &[&str]| {
        let args = [args, &["web", "-n", "a/x"]].concat();
        let o = ruche(&s.socket).args(args).output().unwrap();
        assert!(!o.status.success());
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    let err = refused(&["revenir"]);
    assert!(err.contains("R1320"), "{err}");

    let f = s.dir.path().join("web.toml");
    let toml = service("a/x", "web").replace("[probe]", "[env]\nA = \"1\"\n[probe]");
    std::fs::write(&f, toml).unwrap();
    ruche(&s.socket)
        .args(["apply", "-f"])
        .arg(&f)
        .assert()
        .success();
    let (out, _) = run(&["historique"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "{out}");
    assert!(
        lines[1].starts_with("2 ") && lines[1].contains("env"),
        "{out}"
    );
    assert!(lines[1].contains("déclarée"), "{out}");
    assert!(lines[2].starts_with("1 "), "{out}");
    assert!(lines[3].contains("ruche revenir web -n a/x"), "{out}");

    let (out, _) = run(&["revenir"]);
    assert!(out.contains("revenu à la version 1"), "{out}");
    let (out, _) = run(&["historique"]);
    assert!(out.lines().nth(1).unwrap().starts_with("3 "), "{out}");
    let err = refused(&["revenir", "--version", "9"]);
    assert!(err.contains("R1321"), "{err}");
}

/// Un dossier passe en entier ou pas du tout, et `--dry-run` dit ce qui
/// changerait.
#[test]
fn a_set_is_shown_then_sent_whole() {
    let s = server();
    let objs = s.dir.path().join("objets");
    std::fs::create_dir(&objs).unwrap();
    let poser = |f: &str, t: String| std::fs::write(objs.join(f), t).unwrap();
    let config = "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"a/x\"\n[fichiers]\n\"app.toml\" = { depuis = \"app.toml\" }\n";
    poser("a.toml", config.into());
    poser("app.toml", "port = 1\n".into());
    poser("b.toml", service("a/x", "web"));
    poser("c.toml", service("a/x", "api").replace("memory", "memroy"));
    let envoyer = |options: &[&str]| {
        let mut c = ruche(&s.socket);
        c.args(["apply", "--ensemble", "maison", "-f"]).arg(&objs);
        let o = c.args(options).output().unwrap();
        let texte = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (o.status.success(), texte(&o.stdout), texte(&o.stderr))
    };
    let (ok, dit, erreur) = envoyer(&[]);
    assert!(!ok && dit.is_empty(), "{dit}");
    assert!(
        erreur.contains("error[R0104]")
            && erreur.contains("c.toml:9:1")
            && erreur.ends_with("Rien n'a été changé.\n"),
        "{erreur}"
    );

    poser("c.toml", service("a/x", "api"));
    let (ok, dit, erreur) = envoyer(&["--dry-run"]);
    assert!(ok, "{erreur}");
    let attendu = "+ config/a/x/reglages\n+ service/a/x/web\n+ service/a/x/api\n";
    assert_eq!(
        dit,
        format!("{attendu}maison : 3 créés. Rien n'a été changé (`--dry-run`).\n")
    );
    let (_, dit, _) = envoyer(&[]);
    assert_eq!(dit, format!("{attendu}✓ maison : 3 créés (révision 1)\n"));

    poser("app.toml", "port = 2\n".into());
    std::fs::remove_file(objs.join("c.toml")).unwrap();
    let (_, dit, erreur) = envoyer(&[]);
    assert_eq!(
        dit,
        "~ config/a/x/reglages\n! service/a/x/api\n✓ maison : 1 changé, 1 inchangé (révision 2)\n"
    );
    assert!(erreur.contains("--retirer"), "{erreur}");
    let (_, dit, _) = envoyer(&["--retirer"]);
    assert_eq!(
        dit,
        "- service/a/x/api\n✓ maison : 1 retiré, 2 inchangés (révision 3)\n"
    );

    let seul = |options: &[&str]| {
        let mut c = ruche(&s.socket);
        c.args(["apply", "-f"]).arg(objs.join("b.toml"));
        c.args(options).output().unwrap()
    };
    let o = seul(&[]);
    let erreur = String::from_utf8_lossy(&o.stderr);
    assert!(
        erreur.contains("error[R0826]") && erreur.contains("« maison »"),
        "{erreur}"
    );
    assert!(seul(&["--prendre"]).status.success());
}
