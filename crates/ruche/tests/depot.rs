//! `kind = "depot"` avec le vrai programme et un vrai serveur Git en HTTPS :
//! lecture dans `ruche __depot`, application, attente, accord.

#[path = "../../ruche-git/tests/support/mod.rs"]
mod git;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::cargo::CommandCargoExt;

struct Ruche {
    enfant: Child,
    socket: PathBuf,
}

impl Drop for Ruche {
    fn drop(&mut self) {
        let _ = self.enfant.kill();
        let _ = self.enfant.wait();
    }
}

fn dit(o: &Output) -> String {
    String::from_utf8_lossy(&[&o.stdout[..], &o.stderr].concat()).into_owned()
}

impl Ruche {
    fn lancer(data: &Path, autorite: &Path) -> Ruche {
        let socket = data.join("api.sock");
        let mut c = Command::cargo_bin("ruche").unwrap();
        c.arg("--socket").arg(&socket);
        c.args(["server", "--sans-conteneurs", "--data"]).arg(data);
        let log = std::fs::File::create(data.with_extension("log")).unwrap();
        let c = c.env("SSL_CERT_FILE", autorite);
        let enfant = c.stdout(Stdio::null()).stderr(log).spawn().unwrap();
        let r = Ruche { enfant, socket };
        attendre("démarrage", || {
            r.dire(&["status"], "").status.success().then_some(())
        });
        r
    }

    fn dire(&self, args: &[&str], entree: &str) -> Output {
        use std::io::Write;
        let mut c = Command::cargo_bin("ruche").unwrap();
        c.arg("--socket").arg(&self.socket).args(args);
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut p = c.stderr(Stdio::piped()).spawn().unwrap();
        let _ = p.stdin.take().unwrap().write_all(entree.as_bytes());
        p.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str], entree: &str) -> String {
        let o = self.dire(args, entree);
        assert!(o.status.success(), "{args:?} : {}", dit(&o));
        dit(&o)
    }

    /// `ruche depot`, dès qu'il contient `voulu`.
    fn depot(&self, voulu: &str) -> String {
        attendre(voulu, || {
            let v = self.ok(&["depot"], "");
            if !v.contains(voulu) {
                return None;
            }
            Some(v)
        })
    }
}

fn attendre<T>(quoi: &str, f: impl Fn() -> Option<T>) -> T {
    let debut = Instant::now();
    loop {
        if let Some(t) = f() {
            return t;
        }
        assert!(debut.elapsed() < Duration::from_secs(90), "rien : {quoi}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn config(valeur: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"maison\"\n[valeurs]\nA = \"{valeur}\"\n"
    )
}

#[test]
fn a_push_is_applied_if_signed_and_waits_if_not() {
    let s = git::Serveur::new("sha1");
    s.ecrire("prod/reglages.toml", &config("un"));
    let un = s.commit("Premiers réglages", Some("alice"));

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut c = Command::cargo_bin("ruche").unwrap();
    let o = c.args(["init", "--data"]).arg(&data).output().unwrap();
    assert!(o.status.success(), "{}", dit(&o));
    let texte = dit(&o);
    let parts = texte.lines().filter_map(|l| {
        let l = l.trim().strip_prefix("part ")?;
        Some(l.split_once(" : ")?.1.to_owned())
    });
    let parts: Vec<String> = parts.collect();
    let lancer = || {
        let r = Ruche::lancer(&data, &s.dir.path().join("ca.pem"));
        r.ok(&["unlock"], &format!("{}\n{}\n", parts[0], parts[1]));
        r
    };
    let r = lancer();

    let objet = |nom: &str, texte: String| {
        let f = dir.path().join(nom);
        std::fs::write(&f, texte).unwrap();
        r.ok(&["apply", "-f", f.to_str().unwrap()], "")
    };
    objet(
        "ns.toml",
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n"
            .into(),
    );
    r.ok(
        &["secret", "set", "jeton", "-n", "plateforme"],
        &format!("{}\n", git::JETON),
    );
    let d = s.demande();
    let depot = |acces: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"depot\"\nname = \"maison\"\nnamespace = \"plateforme\"\nurl = \"{}\"\ndossier = \"prod\"\nacces = \"{acces}\"\nnamespaces = [\"maison\"]\nsignatures = [\"{}\"]\n",
            d.url, d.signatures[0]
        )
    };
    objet("depot.toml", depot("oublie"));
    r.depot("ruche secret set oublie");
    // Une autre déclaration est lue tout de suite.
    objet("depot.toml", depot("jeton"));
    let v = r.depot("✓ appliqué");
    assert!(v.contains(&un[..12]) && v.contains("clé SHA256:"), "{v}");
    let lire = |r: &Ruche| r.ok(&["get", "config", "reglages", "-n", "maison"], "");
    assert!(lire(&r).contains("un"));
    assert!(
        std::fs::read_dir(data.join("depot-lecture"))
            .unwrap()
            .next()
            .is_none(),
        "rien ne reste de la lecture"
    );

    s.ecrire("prod/reglages.toml", &config("deux"));
    let deux = s.commit("Depuis un poste inconnu", None);
    // Lu dès le redémarrage : rien n'est attendu de la mémoire du démon.
    drop(r);
    let r = lancer();
    let v = r.depot("⏸ attend votre accord");
    assert!(v.contains("~ config/maison/reglages"), "{v}");
    assert!(!lire(&r).contains("deux"));
    let o = r.dire(&["depot", "accepter", "maison", &un], "");
    assert!(!o.status.success(), "{}", dit(&o));
    let o = r.dire(&["depot", "accepter", "maison"], "");
    assert!(
        !o.status.success() && dit(&o).contains(&deux),
        "{}",
        dit(&o)
    );
    r.ok(&["depot", "accepter", "maison", &deux[..12]], "");
    r.depot("✓ appliqué");
    assert!(lire(&r).contains("deux"));
    let audit = r.ok(&["audit", "list"], "");
    assert!(audit.contains("accepter") && audit.contains(&format!("depot/maison@{}", &deux[..12])));
    r.ok(&["audit", "verify"], "");
    let journal = std::fs::read_to_string(data.with_extension("log")).unwrap();
    assert!(!journal.contains(git::JETON));
}
