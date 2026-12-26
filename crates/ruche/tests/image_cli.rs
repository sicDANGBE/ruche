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

    // Les registres du namespace s'appliquent.
    let ns = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\n";
    let o = d.apply("ns.toml", ns);
    assert!(o.status.success(), "{}", out(&o));
    let o = d.run(&["image", "check", &image, "-n", "maison"]);
    let t = out(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("error[R0300]"), "{t}");
}
