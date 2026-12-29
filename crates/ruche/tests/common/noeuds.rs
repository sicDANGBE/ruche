//! Vrais démons reliés entre eux, sans conteneurs.
#![allow(dead_code)]

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};

use assert_cmd::cargo::CommandCargoExt;
use ruche_lien::{ClePublique, Identite};
use serde_json::Value;

/// De quoi servir des visiteurs sans conteneurs.
#[derive(Debug)]
pub struct Entree {
    /// Où répond chaque service : `RUCHE_TEST_AMONTS`.
    pub amonts: String,
    /// Port en clair.
    pub http: u16,
    pub annuaire: String,
    pub racine: Option<PathBuf>,
    /// Passages ouverts d'ici : `RUCHE_TEST_PASSAGES`.
    pub passages: String,
}

impl Entree {
    fn ajouter(&self, c: &mut Command) {
        c.env("RUCHE_TEST_AMONTS", &self.amonts)
            .env("RUCHE_TEST_PASSAGES", &self.passages)
            .arg("--http")
            .arg(format!("127.0.0.1:{}", self.http))
            .args(["--acme-annuaire", &self.annuaire]);
        if let Some(r) = &self.racine {
            c.arg("--acme-racine").arg(r);
        }
    }
}

fn initialiser(dossier: &Path, nom: &str, ancien: Option<&Path>) -> PathBuf {
    let data = dossier.join(nom);
    let o = bin_de(ancien)
        .args(["init", "--data"])
        .arg(&data)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    std::fs::write(data.with_extension("parts"), &o.stdout).unwrap();
    data
}

/// `maison`, avec son domaine.
pub fn domaine() -> String {
    MAISON.replace("registres", "domaines = [\"example.org\"]\nregistres")
}

pub const SERVICE: &str = "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\n[image]\nref = \"docker.io/x/y@sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n";
pub const MAISON: &str = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\n[images]\nniveau = \"compat\"\n";

pub fn bin() -> Command {
    Command::cargo_bin("ruche").unwrap()
}

/// Celui de `ancien`, ou celui de ce dépôt.
pub fn bin_de(ancien: Option<&Path>) -> Command {
    ancien.map_or_else(bin, Command::new)
}

/// Hors des ports que le système prête aux connexions sortantes (32768 et
/// plus) : un autre essai pourrait prendre celui-ci avant que Ruche n'y écoute.
pub fn port_libre() -> u16 {
    static SUIVANT: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = std::process::id() * 64 + SUIVANT.fetch_add(1, SeqCst);
        let p = 10_000 + (n % 19_000) as u16;
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
}

pub struct Machine {
    pub child: Child,
    pub data: PathBuf,
    pub port: u16,
    pub ancien: Option<PathBuf>,
    pub entree: Option<Arc<Entree>>,
}

impl Machine {
    pub fn neuve(dossier: &Path, nom: &str) -> Machine {
        Machine::neuve_de(dossier, nom, None)
    }

    /// Machine qui sert aussi des visiteurs.
    pub fn neuve_avec(dossier: &Path, nom: &str, entree: Option<Arc<Entree>>) -> Machine {
        Machine::neuve_au_port(dossier, nom, port_libre(), entree)
    }

    pub fn neuve_au_port(
        dossier: &Path,
        nom: &str,
        port: u16,
        entree: Option<Arc<Entree>>,
    ) -> Machine {
        let data = initialiser(dossier, nom, None);
        Machine::demarrer_avec(data, port, None, entree)
    }

    pub fn neuve_de(dossier: &Path, nom: &str, ancien: Option<&Path>) -> Machine {
        let data = initialiser(dossier, nom, ancien);
        Machine::demarrer_de(data, port_libre(), ancien)
    }

    pub fn demarrer(data: PathBuf, port: u16) -> Machine {
        Machine::demarrer_de(data, port, None)
    }

    pub fn demarrer_de(data: PathBuf, port: u16, ancien: Option<&Path>) -> Machine {
        Machine::demarrer_avec(data, port, ancien, None)
    }

    pub fn demarrer_avec(
        data: PathBuf,
        port: u16,
        ancien: Option<&Path>,
        entree: Option<Arc<Entree>>,
    ) -> Machine {
        let _ = std::fs::remove_file(data.join("api.sock"));
        let mut c = bin_de(ancien);
        c.arg("--socket")
            .arg(data.join("api.sock"))
            .args(["server", "--sans-conteneurs", "--https"])
            .arg(format!("127.0.0.1:{port}"))
            .arg("--data")
            .arg(&data)
            // Dix fois plus vite : élection 1,5 s, retour du maître 30 s.
            .env("RUCHE_TEST_ELECTION", "1500")
            .env("RUCHE_TEST_MEMOIRE", (8u64 << 30).to_string());
        // Une seule fois : voir [`Machine::couper_a`].
        let coupure = data.with_extension("coupure");
        if let Ok(etape) = std::fs::read_to_string(&coupure) {
            c.env("RUCHE_TEST_COUPURE", etape);
            std::fs::remove_file(coupure).unwrap();
        }
        if let Some(e) = &entree {
            e.ajouter(&mut c);
        }
        let child = c
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(data.with_extension("log")).unwrap())
            .spawn()
            .unwrap();
        let ancien = ancien.map(Path::to_owned);
        let m = Machine {
            child,
            data,
            port,
            ancien,
            entree,
        };
        jusqua("démarrage", || m.ruche(&["status"]).status.success());
        m
    }

    /// Coupe net, puis redémarre avec les mêmes données.
    pub fn redemarrer(mut self) -> Machine {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        Machine::demarrer_avec(self.data.clone(), self.port, None, self.entree.clone())
    }

    /// Redémarre une machine qui se coupera net à cette étape du rattachement.
    pub fn couper_a(self, etape: &str) -> Machine {
        std::fs::write(self.data.with_extension("coupure"), etape).unwrap();
        self.redemarrer()
    }

    /// Fige la machine, comme coupée des autres, ou la réveille.
    pub fn figer(&self, oui: bool) {
        let signal = if oui { "-STOP" } else { "-CONT" };
        let pid = self.child.id().to_string();
        let fait = Command::new("kill").args([signal, &pid]).status();
        assert!(fait.unwrap().success());
    }

    pub fn commande(&self) -> Command {
        let mut c = bin_de(self.ancien.as_deref());
        c.arg("--socket").arg(self.data.join("api.sock"));
        c
    }

    pub fn ruche(&self, args: &[&str]) -> Output {
        self.commande().args(args).output().unwrap()
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let o = self.ruche(args);
        assert!(o.status.success(), "{args:?} : {}", err(&o));
        String::from_utf8(o.stdout).unwrap()
    }

    pub fn carte(&self, adresses: &[&str]) -> String {
        let mut args = vec!["node", "carte"];
        args.extend(adresses.iter().flat_map(|a| ["--adresse", a]));
        self.ok(&args).trim().to_owned()
    }

    pub fn cle(&self) -> ClePublique {
        Identite::ouvrir(&self.data).unwrap().cle()
    }

    pub fn adresse(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub fn noeuds(&self) -> Vec<Value> {
        let o = self.ruche(&["node", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        v["noeuds"].as_array().unwrap().clone()
    }

    pub fn presentes(&self) -> usize {
        let n = self.noeuds();
        n.iter().filter(|n| n["presente"] == true).count()
    }

    pub fn appliquer(&self, toml: &str) {
        let f = self.data.with_extension("toml");
        std::fs::write(&f, toml).unwrap();
        // Élection dix fois plus courte : une écriture n'a que 0,5 s pour
        // aboutir, et une machine chargée la dépasse. Renvoyer le même objet
        // ne change rien.
        let debut = Instant::now();
        loop {
            let o = self.commande().args(["apply", "-f"]).arg(&f).output();
            let o = o.unwrap();
            let tard = debut.elapsed() > Duration::from_secs(15);
            if o.status.success() {
                return;
            }
            assert!(!tard && err(&o).contains("R1521"), "{}", err(&o));
        }
    }

    /// Tout ce que la machine a écrit, journal compris.
    pub fn ecrits(&self) -> Vec<u8> {
        let mut out = std::fs::read(self.data.with_extension("log")).unwrap();
        out.extend(std::fs::read(self.data.join("audit.log")).unwrap());
        out
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let journal = std::fs::read_to_string(self.data.with_extension("log"));
            eprintln!("{} :\n{}", self.data.display(), journal.unwrap_or_default());
        }
    }
}

pub fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

pub fn jusqua(quoi: &str, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        assert!(debut.elapsed() < Duration::from_secs(20), "jamais : {quoi}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn contient(foin: &[u8], aiguille: &str) -> bool {
    foin.windows(aiguille.len())
        .any(|w| w == aiguille.as_bytes())
}

pub fn refuse(o: &Output, code: &str) {
    assert!(!o.status.success());
    assert!(err(o).contains(&format!("error[{code}]")), "{}", err(o));
}

/// Relie les machines à la première, qui les inscrit sous ces noms.
pub fn relier(m: &[&Machine], noms: &[&str]) {
    let carte = m[0].carte(&[]);
    for (x, nom) in m[1..].iter().zip(noms) {
        m[0].ok(&["node", "add", nom, &x.carte(&[])]);
        x.ok(&["join", &carte]);
    }
    for x in m {
        jusqua("cluster relié", || x.presentes() == m.len());
    }
}

/// Nom de cette machine dans le cluster : celui de l'hôte, pour la première.
pub fn nom(a: &Machine) -> String {
    let n = a.noeuds().into_iter().find(|n| n["ici"] == true).unwrap();
    n["nom"].as_str().unwrap().to_owned()
}

pub fn etat(m: &Machine) -> Value {
    serde_json::from_str(&m.ok(&["status", "--json"])).unwrap()
}

pub fn votantes(m: &Machine) -> usize {
    m.noeuds().iter().filter(|n| n["copie"] == "vote").count()
}

/// Service `nom` de `maison`, avec ces lignes en plus.
pub fn service(nom: &str, node: Option<&str>, fin: &str) -> String {
    let node = node.map_or(String::new(), |n| format!("node = \"{n}\"\n"));
    let s = SERVICE.replace("\"web\"", &format!("\"{nom}\""));
    s.replace("[image]", &format!("{node}[image]")) + fin
}

/// Machine d'un service, et celle qu'il quitte, vues de `m`.
pub fn place(m: &Machine, nom: &str) -> Option<(String, Option<String>)> {
    let v = etat(m);
    let s = v["services"].as_array()?.iter().find(|s| s["nom"] == nom)?;
    let texte = |c: &str| s[c].as_str().map(str::to_owned);
    Some((texte("machine")?, texte("quitte")))
}

pub fn est_sur(m: &Machine, nom: &str, machine: &str) -> bool {
    place(m, nom) == Some((machine.into(), None))
}

pub fn appliquer_refuse(m: &Machine, toml: &str, code: &str) {
    let f = m.data.with_extension("toml");
    std::fs::write(&f, toml).unwrap();
    let o = m.commande().args(["apply", "-f"]).arg(&f).output();
    refuse(&o.unwrap(), code);
}

/// Parts de la clé maître, affichées à la création de la machine.
pub fn parts(m: &Machine) -> Vec<String> {
    let dites = std::fs::read_to_string(m.data.with_extension("parts")).unwrap();
    let mots = dites.split_whitespace();
    let parts: Vec<String> = mots
        .filter(|m| m.starts_with("RUCHE1-"))
        .map(str::to_owned)
        .collect();
    assert_eq!(parts.len(), 3, "{dites}");
    parts
}

pub fn deverrouiller(m: &Machine, parts: &[String]) -> Output {
    let mut c = m.commande();
    c.arg("unlock").stdin(Stdio::piped());
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut c = c.spawn().unwrap();
    let texte = format!("{}\n{}\n", parts[0], parts[2]);
    let _ = c.stdin.take().unwrap().write_all(texte.as_bytes());
    c.wait_with_output().unwrap()
}

pub fn porte(nom: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{nom}\"\nnamespace = \"maison\"\n[ecoute]\ntype = \"https\"\nhote = \"{nom}.example.org\"\nchemin = \"/\"\n[vers]\nservice = \"{nom}\"\nport = 80\n"
    )
}

pub fn attend(m: &Machine) -> usize {
    etat(m)["manque"].as_array().unwrap().len()
}

/// Tous les fichiers de la machine, son journal compris.
pub fn sur_disque(m: &Machine, aiguille: &str) -> bool {
    let o = Command::new("grep")
        .args(["-rlaF", "-D", "skip", "-e", aiguille])
        .arg(&m.data)
        .arg(m.data.with_extension("log"))
        .output()
        .unwrap();
    !o.stdout.is_empty()
}

pub fn secret(nom: &str, valeur: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"{nom}\"\nnamespace = \"maison\"\nvaleur = \"{valeur}\"\n"
    )
}

/// Maître vu par cette machine.
pub fn maitre(m: &Machine) -> Option<String> {
    let n = m.noeuds().into_iter().find(|n| n["maitre"] == true)?;
    Some(n["nom"].as_str()?.to_owned())
}
