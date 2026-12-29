//! `ruche image` de bout en bout : démon sans conteneurs, registre local.
#[path = "../../ruche-image/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};
use support::{E, TestRegistry, layer};

fn bin() -> Command {
    Command::cargo_bin("ruche").unwrap()
}

struct Daemon {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn start(reg: &TestRegistry) -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let o = bin().args(["init", "--data"]).arg(&data).output().unwrap();
        assert!(o.status.success());
        let socket = dir.path().join("api.sock");
        let child = bin()
            .arg("--socket")
            .arg(&socket)
            .args(["server", "--sans-conteneurs", "--data"])
            .arg(&data)
            .arg("--miroir")
            .arg(format!("{0}=http://{0}", reg.registry()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let d = Daemon {
            child,
            socket,
            _dir: dir,
        };
        let start = Instant::now();
        while !d.run(&["status"]).status.success() {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(50));
        }
        d
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = bin();
        c.arg("--socket").arg(&self.socket).args(args);
        c.output().unwrap()
    }

    fn apply(&self, file: &str, body: &str) -> Output {
        let p: &Path = &self._dir.path().join(file);
        std::fs::write(p, body).unwrap();
        self.run(&["apply", "-f", p.to_str().unwrap()])
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

#[tokio::test(flavor = "multi_thread")]
async fn image_check_reports_each_rule_and_fails_on_a_missing_one() {
    let reg = TestRegistry::start().await;
    let l = reg.put_layer(layer(&[
        E::Mode("bin/su", 0o4755, b"x"),
        E::Mode("bin/\u{1b}[2J", 0o4755, b"x"),
    ]));
    let m = reg.put_manifest(reg.raw_config(json!({ "User": "1000" })), &[l]);
    let image = reg.image("app", &m).reference;
    let d = Daemon::start(&reg);

    let o = d.run(&["image", "check", &image]);
    let t = out(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("✓ P1 "), "{t}");
    assert!(t.contains("✗ P2 "), "{t}");
    assert!(t.contains("/bin/su"), "{t}");
    assert!(t.contains("⚠ P7 "), "{t}");
    assert!(t.contains("refusée au niveau `durci`"), "{t}");
    assert!(
        !t.contains('\u{1b}'),
        "un nom de fichier pilote le terminal"
    );

    let o = d.run(&["image", "check", &image, "--json"]);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["regles"].as_array().unwrap().len(), 11);

    // Son étiquette donne la même référence, à recopier.
    reg.tag("v1", &m);
    let (nom, _) = image.split_once('@').unwrap();
    let o = d.run(&["image", "empreinte", &format!("{nom}:v1")]);
    assert!(o.status.success(), "{}", out(&o));
    let attendu = format!("# {nom}:v1\nref = \"{image}\"\n");
    assert_eq!(String::from_utf8_lossy(&o.stdout), attendu);

    // Les registres du namespace s'appliquent.
    let ns = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\n";
    let o = d.apply("ns.toml", ns);
    assert!(o.status.success(), "{}", out(&o));
    let o = d.run(&["image", "check", &image, "-n", "maison"]);
    let t = out(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("error[R0300]"), "{t}");
}

fn ns(name: &str, reg: &str, level: Option<&str>) -> String {
    let more = level.map_or(String::new(), |l| format!("[images]\nniveau = \"{l}\"\n"));
    format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{name}\"\nnamespace = \"plateforme\"\nregistres = [\"{reg}\"]\n{more}"
    )
}

fn service(ns: &str, image: &str, exceptions: &[&str]) -> String {
    let e: Vec<String> = exceptions.iter().map(|e| format!("\"{e}\"")).collect();
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"{ns}\"\n[image]\nref = \"{image}\"\nexceptions = [{}]\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        e.join(", ")
    )
}

/// Image conforme sauf ce que `config` et `entries` y mettent.
fn publish(reg: &TestRegistry, config: Value, entries: &[E]) -> String {
    let l = reg.put_layer(layer(entries));
    let m = reg.put_manifest(reg.raw_config(config), &[l]);
    reg.image("app", &m).reference
}

fn private_key() -> String {
    let body = "MC4CAQAwBQYDK2VwBCIEIA".repeat(3);
    format!("-----BEGIN {} KEY-----\n{body}\n-----END\n", "PRIVATE")
}

#[tokio::test(flavor = "multi_thread")]
async fn durci_refuses_root_image_with_harden_command() {
    let reg = TestRegistry::start().await;
    let image = publish(&reg, json!({}), &[E::File("a", b"x")]);
    let d = Daemon::start(&reg);
    // Sans niveau écrit : un namespace neuf est durci.
    assert!(
        d.apply("n.toml", &ns("maison", &reg.registry(), None))
            .status
            .success()
    );
    let o = d.apply("s.toml", &service("maison", &image, &[]));
    let t = out(&o);
    assert!(!o.status.success(), "{t}");
    assert!(t.contains("error[R0801]"), "{t}");
    assert!(
        t.contains(&format!("ruche harden {image} -t web -n maison")),
        "{t}"
    );
    assert!(
        !d.run(&["get", "service", "web", "-n", "maison"])
            .status
            .success()
    );
    // La même image durcie d'un utilisateur passe.
    let image = publish(&reg, json!({ "User": "1000" }), &[E::File("a", b"x")]);
    let o = d.apply("s.toml", &service("maison", &image, &[]));
    assert!(o.status.success(), "{}", out(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn compat_does_not_pull_at_apply() {
    let reg = TestRegistry::start().await;
    let image = publish(&reg, json!({}), &[E::File("a", b"x")]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), Some("compat")));
    let o = d.apply("s.toml", &service("maison", &image, &[]));
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(reg.hits(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn exact_exception_unblocks_and_is_audited() {
    let reg = TestRegistry::start().await;
    let key = private_key();
    let image = publish(
        &reg,
        json!({ "User": "1000" }),
        &[E::File("usr/lib/python3/test/clef.pem", key.as_bytes())],
    );
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), None));
    let o = d.apply("s.toml", &service("maison", &image, &[]));
    let t = out(&o);
    assert!(t.contains("error[R0810]"), "{t}");
    let exception = "P10:/usr/lib/python3/test/clef.pem";
    assert!(
        t.contains(&format!("exceptions = [\"{exception}\"]")),
        "{t}"
    );

    // Un autre chemin ne débloque rien.
    let o = d.apply(
        "s.toml",
        &service(
            "maison",
            &image,
            &[
                "P10:/usr/lib/python3/test",
                "P2:/usr/lib/python3/test/clef.pem",
            ],
        ),
    );
    assert!(out(&o).contains("error[R0810]"), "{}", out(&o));

    let o = d.apply(
        "s.toml",
        &service("maison", &image, &[exception, "P2:/bin/su"]),
    );
    let t = out(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("W0822") && t.contains("P2:/bin/su"), "{t}");
    assert!(!t.contains(exception), "celle qui sert : {t}");
    let t = out(&d.run(&["audit", "list"]));
    assert!(t.contains(exception), "{t}");
    assert!(!t.contains("P2:/bin/su"), "seule l'exception utile : {t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_down_refuses_apply_clearly() {
    let reg = TestRegistry::start().await;
    let d = Daemon::start(&reg);
    // Port 1 : rien n'écoute.
    d.apply("n.toml", &ns("maison", "127.0.0.1:1", None));
    let image = format!("127.0.0.1:1/x/y@sha256:{}", "0".repeat(64));
    let o = d.apply("s.toml", &service("maison", &image, &[]));
    let t = out(&o);
    assert!(!o.status.success(), "{t}");
    assert!(t.contains("error[R0303]"), "{t}");
    assert!(t.contains("réessayez quand le registre répond"), "{t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn raising_level_lists_noncompliant_services_and_keeps_them_running() {
    let reg = TestRegistry::start().await;
    let image = publish(&reg, json!({}), &[E::File("a", b"x")]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), Some("compat")));
    d.apply("s.toml", &service("maison", &image, &[]));
    let o = d.apply("n.toml", &ns("maison", &reg.registry(), Some("durci")));
    let t = out(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("W0821") && t.contains("maison/web"), "{t}");
    let o = d.run(&["get", "service", "web", "-n", "maison"]);
    assert!(o.status.success(), "le service reste en place");
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_namespace_is_refused() {
    let reg = TestRegistry::start().await;
    let image = publish(&reg, json!({ "User": "1" }), &[E::File("a", b"x")]);
    let d = Daemon::start(&reg);
    let o = d.apply("s.toml", &service("absent", &image, &[]));
    assert!(out(&o).contains("error[R0823]"), "{}", out(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn image_volume_not_mounted_warns() {
    let reg = TestRegistry::start().await;
    let config =
        json!({ "User": "1", "Volumes": {"/data": {}}, "Labels": {"io.ruche.volumes": "/data"} });
    let image = publish(&reg, config, &[E::File("a", b"x")]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), None));
    let s = service("maison", &image, &[]);
    let t = out(&d.apply("s.toml", &s));
    assert!(t.contains("W0823") && t.contains("path = \"/data\""), "{t}");
    let t = out(&d.apply("s.toml", &format!("{s}[volumes.d]\npath = \"/data\"\n")));
    assert!(!t.contains("W0823"), "{t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_sbom_generated_at_check() {
    let reg = TestRegistry::start().await;
    let image = publish(
        &reg,
        json!({ "User": "1" }),
        &[
            E::File("etc/os-release", b"ID=alpine\n"),
            E::File("lib/apk/db/installed", b"P:musl\nV:1.2.5-r8\nA:x86_64\n"),
        ],
    );
    let d = Daemon::start(&reg);
    let o = d.run(&["image", "check", &image]);
    assert!(out(&o).contains("✓ P5 "), "{}", out(&o));
    let o = d.run(&["image", "sbom", &image]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{}", out(&o)));
    assert_eq!(v["components"][0]["name"], "musl");
    // Rangée avec l'image : la deuxième demande rend les mêmes octets.
    let blobs = |d: &Daemon| {
        std::fs::read_dir(d._dir.path().join("data/images/blobs/sha256"))
            .unwrap()
            .count()
    };
    let n = blobs(&d);
    assert_eq!(d.run(&["image", "sbom", &image]).stdout, o.stdout);
    assert_eq!(blobs(&d), n);
}

/// Référence écrite par `ruche harden`, seule sur la sortie.
fn harden(d: &Daemon, image: &str, more: &[&str]) -> (Output, String) {
    let args = ["harden", image, "-t", "web", "-n", "maison"];
    let o = d.run(&[&args[..], more].concat());
    let r = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    (o, r)
}

#[tokio::test(flavor = "multi_thread")]
async fn hardened_image_is_admitted_in_its_namespace_only() {
    let reg = TestRegistry::start().await;
    let image = publish(
        &reg,
        json!({ "Volumes": {"/data": {}} }),
        &[E::Mode("bin/su", 0o4755, b"x"), E::DirMode("open", 0o777)],
    );
    let d = Daemon::start(&reg);
    for n in ["maison", "autre"] {
        d.apply("n.toml", &ns(n, &reg.registry(), None));
    }
    let (o, r) = harden(&d, &image, &["--tmpfs", "/var/cache/x"]);
    let t = out(&o);
    assert!(o.status.success(), "{t}");
    assert!(r.starts_with("local/web@sha256:"), "{t}");
    for w in [
        "/bin/su",
        "/open",
        "/data",
        "/var/cache/x",
        "65532",
        "essayez",
        "variante",
    ] {
        assert!(t.contains(w), "{w} : {t}");
    }
    // Toutes ses couches ont leur archive ici : elle se copiera entière.
    let blob = |digest: &str| {
        let hex = digest.rsplit_once("sha256:").unwrap().1;
        d._dir.path().join("data/images/blobs/sha256").join(hex)
    };
    let m: Value = serde_json::from_slice(&std::fs::read(blob(&r)).unwrap()).unwrap();
    let couches = m["layers"].as_array().unwrap();
    assert_eq!(couches.len(), 2);
    for c in couches {
        assert!(blob(c["digest"].as_str().unwrap()).is_file(), "{c}");
    }
    let s = service("maison", &r, &[]);
    let o = d.apply("s.toml", &format!("{s}[volumes.d]\npath = \"/data\"\n"));
    assert!(o.status.success(), "{}", out(&o));
    let t = out(&d.apply("s.toml", &service("autre", &r, &[])));
    assert!(t.contains("error[R0830]"), "{t}");
    // Un namespace ne s'ouvre pas les images des autres en citant `local`.
    d.apply("n.toml", &ns("autre", "local/maison", None));
    let t = out(&d.apply("s.toml", &service("autre", &r, &[])));
    assert!(t.contains("error[R0830]"), "{t}");
    let o = d.run(&["image", "check", &r, "-n", "maison"]);
    assert!(o.status.success(), "{}", out(&o));
    let t = out(&d.run(&["audit", "list"]));
    assert!(t.contains("image-harden") && t.contains(&r), "{t}");

    // Rejouée, elle n'a plus rien à corriger et rend la même référence.
    let (o, again) = harden(&d, &r, &[]);
    assert!(o.status.success() && again == r, "{}", out(&o));
    assert!(out(&o).contains("déjà conforme"), "{}", out(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn secret_not_fixed_but_reported() {
    let reg = TestRegistry::start().await;
    let key = private_key();
    let image = publish(&reg, json!({}), &[E::File("srv/clef.pem", key.as_bytes())]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), None));
    let images = || {
        std::fs::read_dir(d._dir.path().join("data/images/images/sha256"))
            .unwrap()
            .count()
    };
    let (o, r) = harden(&d, &image, &[]);
    let t = out(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert_eq!(r, "", "aucune référence");
    assert_eq!(images(), 1, "aucune image");
    assert!(
        t.contains("error[R0810]") && t.contains("/srv/clef.pem"),
        "{t}"
    );
    assert!(!t.contains("MC4CAQAw"), "{t}");

    // Clé d'exemple d'une image publique : la même exception que le service.
    let e = "P10:/srv/clef.pem";
    let (o, r) = harden(&d, &image, &["--exception", e]);
    assert!(o.status.success(), "{}", out(&o));
    let t = out(&d.apply("s.toml", &service("maison", &r, &[])));
    assert!(
        t.contains("error[R0810]"),
        "l'image la porte toujours : {t}"
    );
    let o = d.apply("s.toml", &service("maison", &r, &[e]));
    assert!(o.status.success(), "{}", out(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn harden_refuses_bad_options() {
    let reg = TestRegistry::start().await;
    let image = publish(&reg, json!({}), &[E::File("a", b"x")]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), None));
    for (args, code) in [
        (["--user", "0"], "R0832"),
        (["--tmpfs", "/a/../b"], "R0212"),
        (["--tmpfs", "/a,/b"], "R0212"),
        (["--exception", "P1:USER"], "R0822"),
    ] {
        let (o, _) = harden(&d, &image, &args);
        let t = out(&o);
        assert!(!o.status.success() && t.contains(code), "{args:?} : {t}");
    }
    let o = d.run(&["harden", &image, "-t", "web", "-n", "absent"]);
    assert!(out(&o).contains("error[R0823]"), "{}", out(&o));
    let o = d.run(&["harden", &image, "-t", "Pas Un Nom", "-n", "maison"]);
    assert!(!o.status.success(), "{}", out(&o));
}

/// Un nom de fichier de l'image ne pilote ni le terminal ni une commande collée.
#[tokio::test(flavor = "multi_thread")]
async fn hostile_file_name_stays_text() {
    let reg = TestRegistry::start().await;
    let key = private_key();
    let name = "a/\u{1b}[2J'; touch pwned; '";
    let image = publish(&reg, json!({}), &[E::File(name, key.as_bytes())]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), None));
    for o in [
        harden(&d, &image, &[]).0,
        d.apply("s.toml", &service("maison", &image, &[])),
    ] {
        let t = out(&o);
        assert!(t.contains("R0810") && t.contains("touch pwned"), "{t}");
        assert!(!t.contains('\u{1b}'), "{t:?}");
        assert!(
            !t.contains("--exception") && !t.contains("exceptions ="),
            "{t}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn harden_exceptions_are_audited() {
    let reg = TestRegistry::start().await;
    let key = private_key();
    let image = publish(&reg, json!({}), &[E::File("srv/clef.pem", key.as_bytes())]);
    let d = Daemon::start(&reg);
    d.apply("n.toml", &ns("maison", &reg.registry(), None));
    let (o, _) = harden(&d, &image, &["--exception", "P10:/srv/clef.pem"]);
    assert!(o.status.success(), "{}", out(&o));
    let t = out(&d.run(&["audit", "list"]));
    assert!(t.contains("P10:/srv/clef.pem"), "{t}");
}
