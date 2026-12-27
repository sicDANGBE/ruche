//! `ruche node` et `ruche join` entre vrais démons, sans conteneurs.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::cargo::CommandCargoExt;
use serde_json::Value;

fn bin() -> Command {
    Command::cargo_bin("ruche").unwrap()
}

fn port_libre() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

struct Machine {
    child: Child,
    data: PathBuf,
    port: u16,
}

impl Machine {
    fn neuve(dossier: &Path, nom: &str) -> Machine {
        let data = dossier.join(nom);
        let o = bin().args(["init", "--data"]).arg(&data).output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
        Machine::demarrer(data, port_libre())
    }

    fn demarrer(data: PathBuf, port: u16) -> Machine {
        let _ = std::fs::remove_file(data.join("api.sock"));
        let child = bin()
            .arg("--socket")
            .arg(data.join("api.sock"))
            .args(["server", "--sans-conteneurs", "--https"])
            .arg(format!("127.0.0.1:{port}"))
            .arg("--data")
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(data.with_extension("log")).unwrap())
            .spawn()
            .unwrap();
        let m = Machine { child, data, port };
        jusqua("démarrage", || m.ruche(&["status"]).status.success());
        m
    }

    /// Coupe net, puis redémarre avec les mêmes données.
    fn redemarrer(mut self) -> Machine {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        Machine::demarrer(self.data.clone(), self.port)
    }

    fn commande(&self) -> Command {
        let mut c = bin();
        c.arg("--socket").arg(self.data.join("api.sock"));
        c
    }

    fn ruche(&self, args: &[&str]) -> Output {
        self.commande().args(args).output().unwrap()
    }

    fn inviter(&self, args: &[&str]) -> String {
        let o = self.ruche(&[&["node", "invite"], args].concat());
        assert!(o.status.success(), "{}", err(&o));
        let t = String::from_utf8(o.stdout).unwrap();
        t.trim()
            .strip_prefix("sudo ruche join ")
            .unwrap()
            .to_owned()
    }

    fn noeuds(&self) -> Vec<Value> {
        let o = self.ruche(&["node", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        v["noeuds"].as_array().unwrap().clone()
    }

    fn presentes(&self) -> usize {
        let n = self.noeuds();
        n.iter().filter(|n| n["presente"] == true).count()
    }

    fn appliquer(&self, toml: &str) {
        let f = self.data.with_extension("toml");
        std::fs::write(&f, toml).unwrap();
        let o = self.commande().args(["apply", "-f"]).arg(&f).output();
        let o = o.unwrap();
        assert!(o.status.success(), "{}", err(&o));
    }

    /// Tout ce que la machine a écrit, journal compris.
    fn ecrits(&self) -> Vec<u8> {
        let mut out = std::fs::read(self.data.with_extension("log")).unwrap();
        out.extend(std::fs::read(self.data.join("audit.log")).unwrap());
        out
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn jusqua(quoi: &str, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        assert!(debut.elapsed() < Duration::from_secs(20), "jamais : {quoi}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn contient(foin: &[u8], aiguille: &str) -> bool {
    foin.windows(aiguille.len())
        .any(|w| w == aiguille.as_bytes())
}

fn refuse(o: &Output, code: &str) {
    assert!(!o.status.success());
    assert!(err(o).contains(&format!("error[{code}]")), "{}", err(o));
}

#[test]
fn invite_then_join_registers_both() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    assert!(a.noeuds().is_empty(), "seule");
    let jeton = a.inviter(&["ionos", "--temoin"]);
    let o = b.ruche(&["join", &jeton]);
    assert!(o.status.success(), "{}", err(&o));
    let t = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        t.contains(&format!("joint par 127.0.0.1:{}", a.port)),
        "{t}"
    );
    assert!(t.contains("« ionos »"), "{t}");
    for m in [&a, &b] {
        jusqua("deux machines reliées", || m.presentes() == 2);
        let n = m.noeuds();
        assert_eq!(n[0]["role"], "maitre");
        assert_eq!(
            (&n[1]["nom"], &n[1]["role"]),
            (&"ionos".into(), &"temoin".into())
        );
    }
    // Aucune trace du jeton, mais l'arrivée est auditée des deux côtés.
    let secret = &jeton["ruche1.".len()..][60..];
    for m in [&a, &b] {
        assert!(!contient(&m.ecrits(), secret), "jeton écrit");
        assert!(contient(&m.ecrits(), "node-join"));
    }
    assert!(contient(&a.ecrits(), "node-invite"));
    // Une troisième : la deuxième l'apprend de la première.
    let c = Machine::neuve(d.path(), "c");
    let o = c.ruche(&["join", &a.inviter(&["pc"])]);
    assert!(o.status.success(), "{}", err(&o));
    for m in [&a, &b, &c] {
        jusqua("trois machines reliées", || m.presentes() == 3);
    }
    // Le lien revient seul après un redémarrage de chaque côté.
    let (a, b) = (a.redemarrer(), b.redemarrer());
    for m in [&a, &b, &c] {
        jusqua("reliées après redémarrage", || m.presentes() == 3);
    }
    // Seule la machine qui a créé le cluster invite.
    refuse(&b.ruche(&["node", "invite", "x"]), "R1507");
    refuse(&b.ruche(&["join", &a.inviter(&["autre"])]), "R1504");
}

#[test]
fn token_works_once() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    let c = Machine::neuve(d.path(), "c");
    let jeton = a.inviter(&["pc"]);
    // Une autre invitation laisse l'entrée ouverte aux machines inconnues.
    a.inviter(&["autre"]);
    assert!(b.ruche(&["join", &jeton]).status.success());
    refuse(&c.ruche(&["join", &jeton]), "R1501");
    assert_eq!(a.noeuds().len(), 2);
    assert!(c.noeuds().is_empty());
}

#[test]
fn failed_join_changes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    let jeton = a.inviter(&["pc"]);
    let etat = |m: &Machine| {
        let mut f: Vec<_> = std::fs::read_dir(&m.data)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        f.sort();
        (f, std::fs::read(m.data.join("master.check")).unwrap())
    };
    let avant = etat(&b);
    let mut abime = jeton.clone().into_bytes();
    abime[20] ^= 1;
    let abime = String::from_utf8(abime).unwrap();
    refuse(&b.ruche(&["join", &abime]), "R1502");
    refuse(&b.ruche(&["join", "bonjour"]), "R1502");
    refuse(&a.ruche(&["join", &jeton]), "R1502");
    assert_eq!(etat(&b), avant);
    // Machine injoignable.
    let perdu = a.inviter(&["loin", "--adresse", &format!("127.0.0.1:{}", port_libre())]);
    refuse(&b.ruche(&["join", &perdu]), "R1509");
    assert!(b.noeuds().is_empty());
    // Le bon jeton marche ensuite.
    let o = b.ruche(&["join", &jeton]);
    assert!(o.status.success(), "{}", err(&o));
}

#[test]
fn join_refused_when_services_exist() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    b.appliquer(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\n[images]\nniveau = \"compat\"\n",
    );
    b.appliquer("api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\n[image]\nref = \"docker.io/x/y@sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n");
    refuse(&b.ruche(&["join", &a.inviter(&["pc"])]), "R1503");
    assert_eq!(a.noeuds().len(), 1);
}

#[test]
fn taken_name_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    // Deux invitations au même nom : seule la dernière vaut.
    let vieux = a.inviter(&["pc"]);
    let jeton = a.inviter(&["pc"]);
    refuse(&b.ruche(&["join", &vieux]), "R1501");
    assert!(b.ruche(&["join", &jeton]).status.success());
    refuse(&a.ruche(&["node", "invite", "pc"]), "R1505");
    refuse(&a.ruche(&["node", "invite", "Pas Un Nom"]), "R1505");
    refuse(
        &a.ruche(&["node", "invite", "x", "--adresse", "https://a.test"]),
        "R1508",
    );
}

#[test]
fn join_prompt_hides_the_token() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    let jeton = a.inviter(&["pc"]);
    let pty = nix::pty::openpty(None, None).unwrap();
    let mut maitre = std::fs::File::from(pty.master);
    let mut enfant = b
        .commande()
        .arg("join")
        .stdin(pty.slave.try_clone().unwrap())
        .stdout(pty.slave.try_clone().unwrap())
        .stderr(pty.slave)
        .spawn()
        .unwrap();
    let (mut vu, mut tampon) = (Vec::new(), [0u8; 4096]);
    while !contient(&vu, "Jeton : ") {
        let n = maitre.read(&mut tampon).unwrap();
        vu.extend(&tampon[..n]);
    }
    maitre.write_all(format!("{jeton}\n").as_bytes()).unwrap();
    // La fermeture de l'autre côté se lit comme une erreur.
    while let Ok(n) = maitre.read(&mut tampon) {
        vu.extend(&tampon[..n]);
        if n == 0 {
            break;
        }
    }
    let vu = String::from_utf8_lossy(&vu).into_owned();
    assert!(enfant.wait().unwrap().success(), "{vu}");
    assert!(vu.contains("a rejoint le cluster"), "{vu}");
    assert!(!vu.contains("ruche1."), "{vu}");
}
