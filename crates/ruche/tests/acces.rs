//! Administrer à distance : vrai démon, vraie commande `ruche --sur`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use assert_cmd::cargo::cargo_bin;
use ruche_lien::{Identite, tls};
use tokio::io::AsyncReadExt;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const PHRASE: &str = "quatre mots sans rapport";

/// Sans terminal de session : une question imprévue échoue au lieu d'attendre.
fn bin() -> Command {
    let mut c = Command::new("setsid");
    c.arg("--wait").arg(cargo_bin("ruche"));
    c
}

/// Hors des ports que le système prête aux connexions sortantes (32768 et
/// plus) : un autre essai pourrait prendre celui-ci avant que Ruche n'y écoute.
fn port_libre() -> u16 {
    static SUIVANT: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = std::process::id() * 64 + SUIVANT.fetch_add(1, SeqCst);
        let p = 10_000 + (n % 19_000) as u16;
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn sortie(o: Output) -> String {
    assert!(o.status.success(), "{}", err(&o));
    String::from_utf8(o.stdout).unwrap()
}

fn refuse(o: &Output, code: &str) {
    assert!(!o.status.success());
    assert!(err(o).contains(&format!("error[{code}]")), "{}", err(o));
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

/// Lance avec cette entrée standard.
fn avec(mut c: Command, entree: &str) -> Output {
    c.stdin(Stdio::piped());
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut e = c.spawn().unwrap();
    // Une commande qui refuse tôt ne lit pas son entrée.
    let _ = e.stdin.take().unwrap().write_all(entree.as_bytes());
    e.wait_with_output().unwrap()
}

struct Serveur {
    child: Child,
    data: PathBuf,
    admin: u16,
    https: u16,
    parts: Vec<String>,
}

impl Serveur {
    fn neuf(d: &Path) -> Serveur {
        Self::avec(d, &[])
    }

    fn avec(d: &Path, env: &[(&str, String)]) -> Serveur {
        let data = d.join("dsm01");
        let o = bin().args(["init", "--data"]).arg(&data).output().unwrap();
        let parts = sortie(o);
        let parts = parts.lines().filter_map(|l| l.trim().strip_prefix("part "));
        let parts = parts.map(|l| l[4..].to_owned()).collect();
        let https = port_libre();
        let (child, admin) = Self::lancer(&data, https, env);
        let s = Serveur {
            child,
            data,
            admin,
            https,
            parts,
        };
        s.pret();
        sortie(avec(s.ici(&["unlock"]), &s.deux_parts()));
        s
    }

    fn lancer(data: &Path, https: u16, env: &[(&str, String)]) -> (Child, u16) {
        let _ = std::fs::remove_file(data.join("api.sock"));
        let admin = port_libre();
        let journal = std::fs::File::options()
            .create(true)
            .append(true)
            .open(data.with_extension("log"));
        let child = Command::new(cargo_bin("ruche"))
            .envs(env.iter().cloned())
            .arg("--socket")
            .arg(data.join("api.sock"))
            .args(["server", "--sans-conteneurs", "--https"])
            .arg(format!("127.0.0.1:{https}"))
            .arg("--admin")
            .arg(format!("127.0.0.1:{admin}"))
            .arg("--data")
            .arg(data)
            .stdout(Stdio::null())
            .stderr(journal.unwrap())
            .spawn()
            .unwrap();
        (child, admin)
    }

    fn pret(&self) {
        jusqua("démarrage", || {
            self.ici(&["status"]).output().unwrap().status.success()
        });
    }

    fn redemarrer(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        (self.child, self.admin) = Self::lancer(&self.data, self.https, &[]);
        self.pret();
    }

    fn deux_parts(&self) -> String {
        format!("{}\n{}\n", self.parts[0], self.parts[2])
    }

    fn ici(&self, args: &[&str]) -> Command {
        let mut c = bin();
        c.arg("--socket").arg(self.data.join("api.sock")).args(args);
        c
    }

    fn appliquer(&self, toml: &str) {
        let f = self.data.with_extension("toml");
        std::fs::write(&f, toml).unwrap();
        let o = self.ici(&["apply", "-f"]).arg(&f).output().unwrap();
        sortie(o);
    }

    /// Déclare romeo, administrateur, avec ces clés.
    fn declarer(&self, cles: &[&str]) {
        let cles: Vec<String> = cles.iter().map(|c| format!("\"{c}\"")).collect();
        self.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"romeo\"\nnamespace = \"plateforme\"\nuid = 4242\ncles = [{}]\n",
            cles.join(", ")
        ));
        self.appliquer("api = \"ruche/v1\"\nkind = \"droit\"\nname = \"romeo\"\nnamespace = \"plateforme\"\npersonne = \"romeo\"\ndroits = [\"admin\"]\n");
    }

    fn ecoute(&self) -> bool {
        TcpStream::connect(("127.0.0.1", self.admin)).is_ok()
    }

    fn carte(&self) -> String {
        self.carte_vers(self.admin)
    }

    fn carte_vers(&self, port: u16) -> String {
        let a = format!("127.0.0.1:{port}");
        let o = self.ici(&["node", "carte", "--adresse", &a]);
        sortie({ o }.output().unwrap()).trim().to_owned()
    }

    /// Tout ce que la machine a écrit, journal et audit compris.
    fn ecrits(&self) -> Vec<u8> {
        let mut out = std::fs::read(self.data.with_extension("log")).unwrap();
        out.extend(std::fs::read(self.data.join("audit.log")).unwrap());
        out
    }
}

impl Drop for Serveur {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Le poste de romeo.
struct Poste {
    maison: PathBuf,
    cle: String,
}

impl Poste {
    fn neuf(d: &Path, nom: &str) -> Poste {
        use std::os::unix::fs::DirBuilderExt;
        let maison = d.join(nom);
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true)
            .mode(0o700)
            .create(maison.join("run"))
            .unwrap();
        let mut p = Poste {
            maison,
            cle: String::new(),
        };
        p.cle = sortie(avec(p.ruche(&["cle", "creer"]), PHRASE))
            .trim()
            .to_owned();
        sortie(avec(p.ruche(&["cle", "ouvrir"]), PHRASE));
        p
    }

    fn ruche(&self, args: &[&str]) -> Command {
        let mut c = bin();
        c.env("HOME", &self.maison)
            .env_remove("XDG_CONFIG_HOME")
            .env("XDG_RUNTIME_DIR", self.maison.join("run"))
            .args(args);
        c
    }

    fn viser(&self, s: &Serveur, port: u16) {
        let a = format!("127.0.0.1:{port}");
        let carte = s.carte();
        let args = [
            "cible",
            "add",
            "dsm01",
            &carte,
            "--adresse",
            &a,
            "--remplacer",
        ];
        sortie(self.ruche(&args).output().unwrap());
    }

    fn sur(&self, args: &[&str]) -> Command {
        let mut c = self.ruche(&["--sur", "dsm01"]);
        c.args(args);
        c
    }

    fn essai(&self, args: &[&str]) -> Output {
        self.sur(args).output().unwrap()
    }
}

/// Machine et poste déjà reliés.
fn duo(d: &Path) -> (Serveur, Poste) {
    let (s, p) = (Serveur::neuf(d), Poste::neuf(d, "pc"));
    s.declarer(&[&p.cle]);
    jusqua("port ouvert", || s.ecoute());
    p.viser(&s, s.admin);
    (s, p)
}

fn code(secret: &str, decalage: u64) -> String {
    let k = data_encoding::BASE32_NOPAD
        .decode(secret.as_bytes())
        .unwrap();
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("{:06}\n", ruche_debug::totp::totp(&k, t + decalage))
}

/// Inscrit le téléphone de romeo : invitation donnée sur place, enregistrement
/// à distance. Rend l'invitation et le secret.
fn enroler(s: &Serveur, p: &Poste) -> (String, String) {
    let o = s.ici(&["mfa", "inviter", "romeo"]).output().unwrap();
    let invitation = sortie(o);
    let mut e = p.sur(&["mfa", "enroler"]);
    let mut e = e
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut entree = e.stdin.take().unwrap();
    writeln!(entree, "{}", invitation.trim()).unwrap();
    let mut lignes = BufReader::new(e.stdout.take().unwrap()).lines();
    let secret = lignes
        .by_ref()
        .find_map(|l| Some(l.unwrap().split_once("secret  : ")?.1.to_owned()))
        .unwrap();
    entree.write_all(code(&secret, 0).as_bytes()).unwrap();
    drop(entree);
    assert!(e.wait().unwrap().success());
    (invitation, secret)
}

#[test]
fn one_key_and_one_phone_for_the_whole_cluster() {
    let d = tempfile::tempdir().unwrap();
    let (a, p) = duo(d.path());
    let b = d.path().join("b");
    std::fs::create_dir(&b).unwrap();
    let b = Serveur::neuf(&b);
    let ok = |s: &Serveur, args: &[&str]| sortie(s.ici(args).output().unwrap());
    ok(&a, &["node", "add", "b", &b.carte_vers(b.https)]);
    ok(&b, &["join", &a.carte_vers(a.https)]);

    // La clé déclarée sur la première ouvre le port de la seconde.
    jusqua("port de b ouvert", || b.ecoute());
    p.viser(&b, b.admin);
    let etat = sortie(p.essai(&["status"]));
    if etat.contains("verrouillé") {
        sortie(avec(p.sur(&["unlock"]), &a.deux_parts()));
    }
    p.viser(&a, a.admin);
    let (_, secret) = enroler(&a, &p);

    // Son code du téléphone y vaut aussi, une seule fois pour les deux.
    let code = code(&secret, 30);
    p.viser(&b, b.admin);
    refuse(&p.essai(&["mfa", "inviter", "romeo"]), "R1800");
    sortie(avec(p.sur(&["mfa", "code"]), &code));
    let ns = d.path().join("ns.toml");
    std::fs::write(
        &ns,
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n",
    )
    .unwrap();
    let ns = ns.to_str().unwrap();
    sortie(p.essai(&["apply", "-f", ns]));
    jusqua("copié sur a", || {
        ok(&a, &["get", "namespace"]).contains("maison")
    });
    p.viser(&a, a.admin);
    refuse(&avec(p.sur(&["mfa", "code"]), &code), "R1113");

    // Téléphone réinitialisé sur l'une : l'autre redemande un code.
    p.viser(&b, b.admin);
    ok(&a, &["mfa", "reinitialiser", "romeo"]);
    jusqua("code oublié par b", || {
        !p.essai(&["apply", "-f", ns]).status.success()
    });
    // Clé retirée de l'une : l'autre ferme son port.
    a.declarer(&[]);
    jusqua("port de b fermé", || !b.ecoute());
}

/// Registre d'un témoin piraté : lui, et la machine qu'il vise.
#[derive(Debug)]
struct Registre(Vec<ruche_lien::Machine>);

impl ruche_lien::Annuaire for Registre {
    fn par_cle(&self, cle: &ruche_lien::ClePublique) -> Option<ruche_lien::Machine> {
        self.0.iter().find(|m| m.cle == *cle).cloned()
    }
    fn toutes(&self) -> Vec<ruche_lien::Machine> {
        self.0.clone()
    }
}

#[derive(Debug)]
struct Muet;

impl ruche_lien::Service for Muet {
    fn appel(
        &self,
        _: ruche_lien::Machine,
        _: u8,
        _: Vec<u8>,
    ) -> ruche_lien::Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(async { Err("non".into()) })
    }
    fn flux(
        &self,
        _: ruche_lien::Machine,
        _: Vec<u8>,
        _: ruche_lien::Flux,
    ) -> ruche_lien::Attente<'_, ()> {
        Box::pin(async {})
    }
}

/// Un serveur loué, témoin, administré à travers la machine de la maison.
#[tokio::test(flavor = "multi_thread")]
async fn a_witness_is_administered_through_a_trusted_machine() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, p) = tokio::task::block_in_place(|| traverser(d.path()));

    // Piraté, le témoin ne remonte pas vers la maison, même avec la clé d'une
    // personne. La même demande passe quand la machine est de confiance.
    let cle_de = |s: &Serveur| Identite::ouvrir(&s.data).unwrap().cle();
    let machine = |id, nom: &str, s: &Serveur, adresses| ruche_lien::Machine {
        id,
        nom: nom.parse().unwrap(),
        cle: cle_de(s),
        role: ruche_lien::Role::Confiance,
        adresses,
    };
    let coffre = p.maison.join("run/ruche");
    let moi = std::fs::read_dir(coffre).unwrap().next().unwrap().unwrap();
    let moi = Identite::depuis_pkcs8(std::fs::read(moi.path()).unwrap()[8..].to_vec()).unwrap();
    for (de, vers, passe) in [(&b, &a, false), (&a, &b, true)] {
        let vise = machine(1, "vise", vers, vec![format!("127.0.0.1:{}", vers.https)]);
        let r = Registre(vec![vise, machine(2, "pirate", de, vec![])]);
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let qui = Identite::ouvrir(&de.data).unwrap();
        let lien =
            ruche_lien::Lien::demarrer(qui, Arc::new(r), rx, Arc::new(Muet), "0.5.0").unwrap();
        let flux = lien.flux(1, vec![12]).await.unwrap();
        let cfg = tls::client_admin(&moi, cle_de(vers)).unwrap();
        let s = TlsConnector::from(cfg).connect(tls::nom(), flux).await;
        assert_eq!(s.is_ok(), passe, "{s:?}");
    }
}

fn traverser(d: &Path) -> (Serveur, Serveur, Poste) {
    let (a, p) = duo(d);
    let (_, secret) = enroler(&a, &p);
    let b = d.join("b");
    std::fs::create_dir(&b).unwrap();
    let mut b = Serveur::neuf(&b);
    let ok = |s: &Serveur, args: &[&str]| sortie(s.ici(args).output().unwrap());
    let ajout = ["node", "add", "ionos", &b.carte_vers(b.https), "--temoin"];
    ok(&a, &ajout);
    ok(&b, &["join", &a.carte_vers(a.https)]);
    jusqua("copié", || {
        let o = b.ici(&["get", "personne"]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).contains("romeo")
    });
    let nom_de_a = ok(&a, &["node", "--json"]);
    let nom_de_a: serde_json::Value = serde_json::from_str(&nom_de_a).unwrap();
    let nom_de_a = nom_de_a["noeuds"].as_array().unwrap().iter();
    let nom_de_a = nom_de_a.clone().find(|n| n["ici"] == true).unwrap()["nom"].as_str();
    let nom_de_a = nom_de_a.unwrap().to_owned();

    // Sans carte : celle du registre de la machine du milieu.
    sortie(
        p.ruche(&["cible", "add", "ionos", "--par", "dsm01"])
            .output()
            .unwrap(),
    );
    let empreinte = Identite::ouvrir(&b.data).unwrap().cle().empreinte();
    let l = sortie(p.ruche(&["cible"]).output().unwrap());
    assert!(l.contains(&format!("ionos  par dsm01  {empreinte}")), "{l}");
    let ionos = |args: &[&str]| p.ruche(&[&["--sur", "ionos"], args].concat());
    let essai = |args: &[&str]| ionos(args).output().unwrap();

    // Lire : la clé suffit, même si un témoin n'a jamais la clé maître.
    jusqua("ionos répond", || essai(&["status"]).status.success());
    assert!(sortie(essai(&["get", "personne"])).contains("romeo"));
    // Le reste demande le code, que seule la machine de confiance vérifie.
    refuse(&essai(&["node", "carte"]), "R1800");
    let code = code(&secret, 30);
    let o = avec(ionos(&["mfa", "code"]), &code);
    refuse(&o, "R1804");
    assert!(err(&o).contains("--sur dsm01 mfa code"), "{}", err(&o));
    let parts = avec(ionos(&["unlock"]), &a.deux_parts());
    refuse(&parts, "R1804");
    sortie(avec(p.sur(&["mfa", "code"]), &code));
    let carte = sortie(essai(&["node", "carte"]));
    assert_eq!(
        ruche_lien::Carte::lire(carte.trim())
            .unwrap()
            .cle
            .empreinte(),
        empreinte
    );
    // Une action grave aussi, tant que le code a moins de 5 minutes.
    let ici = format!("127.0.0.1:{}", b.https);
    sortie(essai(&["node", "carte", "--adresse", &ici]));
    // Un témoin ne commande toujours pas le cluster.
    let ns = d.join("ns.toml");
    std::fs::write(
        &ns,
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n",
    )
    .unwrap();
    refuse(&essai(&["apply", "-f", ns.to_str().unwrap()]), "R1522");

    // L'audit du témoin dit par où l'on est venu, et qui a vérifié le code.
    let ecrits = b.ecrits();
    let par = format!("\"adresse\":\"par {nom_de_a}\"");
    let atteste = format!("\"atteste\":\"{nom_de_a}\"");
    for x in [&par, &atteste] {
        assert!(contient(&ecrits, x), "{x}");
    }
    for x in [&secret, code.trim()] {
        assert!(!contient(&ecrits, x), "{x}");
    }

    // La machine du milieu n'a pas la clé attendue : refusée avant tout envoi.
    let faux = ruche_lien::Carte {
        cle: Identite::neuve().unwrap().cle(),
        adresses: vec![],
    };
    let ajouter = |args: &[&str]| {
        p.ruche(&[&["cible", "add"], args].concat())
            .output()
            .unwrap()
    };
    sortie(ajouter(&[
        "ionos",
        &faux.texte().unwrap(),
        "--par",
        "dsm01",
        "--remplacer",
    ]));
    refuse(&essai(&["status"]), "R1822");
    refuse(&ajouter(&["absente", "--par", "dsm01"]), "R1820");
    refuse(&ajouter(&["autre", "--par", "ionos"]), "R1820");
    sortie(ajouter(&["ionos", "--par", "dsm01", "--remplacer"]));

    // Par le témoin, on ne va nulle part.
    let direct = format!("127.0.0.1:{}", b.admin);
    let carte_b = b.carte_vers(b.https);
    sortie(ajouter(&["vps", &carte_b, "--adresse", &direct]));
    let carte_a = a.carte_vers(a.https);
    sortie(ajouter(&[&nom_de_a, &carte_a, "--par", "vps"]));
    let o = p.ruche(&["--sur", &nom_de_a, "status"]).output().unwrap();
    refuse(&o, "R1806");
    assert!(err(&o).contains("un témoin ne mène pas"), "{}", err(&o));

    // Devenue de confiance, elle reçoit les parts, mais toujours pas le code :
    // la machine du milieu l'atteste.
    ok(&a, &["node", "role", "ionos", "confiance"]);
    b.redemarrer();
    jusqua("ionos déverrouillé", || {
        avec(ionos(&["unlock"]), &a.deux_parts()).status.success()
    });
    refuse(&avec(ionos(&["mfa", "code"]), "123456\n"), "R1804");
    sortie(essai(&["apply", "-f", ns.to_str().unwrap()]));
    ok(&a, &["node", "role", "ionos", "temoin"]);
    jusqua("ionos témoin", || {
        let o = essai(&["apply", "-f", ns.to_str().unwrap()]);
        err(&o).contains("R1522")
    });

    // Clé retirée : coupé aussi à travers la machine du milieu.
    let secours = Poste::neuf(d, "secours");
    a.declarer(&[&p.cle, &secours.cle]);
    secours.viser(&a, a.admin);
    let args = ["cible", "add", "ionos", "--par", "dsm01"];
    jusqua("clé copiée", || {
        secours.ruche(&args).output().unwrap().status.success()
            && secours
                .ruche(&["--sur", "ionos", "status"])
                .output()
                .unwrap()
                .status
                .success()
    });
    // Atteint directement, un témoin ne se fait pas donner de code non plus.
    secours.viser(&b, b.admin);
    let o = avec(secours.sur(&["node", "carte"]), "123456\n");
    refuse(&o, "R1800");
    assert!(err(&o).contains("--par <machine>"), "{}", err(&o));
    secours.viser(&a, a.admin);
    let mut suivi = secours.ruche(&["--sur", "ionos", "logs", "-f"]);
    let mut suivi = suivi
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(suivi.try_wait().unwrap().is_none());
    a.declarer(&[&p.cle]);
    jusqua("suivi coupé", || suivi.try_wait().unwrap().is_some());
    (a, b, p)
}

#[test]
fn a_whole_life_without_ssh() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Serveur::neuf(d.path());
    let p = Poste::neuf(d.path(), "pc");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!s.ecoute(), "aucune clé déclarée : aucun port");
    p.viser(&s, s.admin);
    refuse(&p.essai(&["status"]), "R1821");
    s.declarer(&[&p.cle]);
    jusqua("port ouvert", || s.ecoute());

    // Lire : la clé suffit. Modifier : non.
    sortie(p.essai(&["status"]));
    let ns = d.path().join("ns.toml");
    std::fs::write(
        &ns,
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n",
    )
    .unwrap();
    let ns = ns.to_str().unwrap();
    refuse(&p.essai(&["mfa", "inviter", "romeo"]), "R1800");
    let o = p.essai(&["apply", "-f", ns]);
    assert!(
        !o.status.success() && err(&o).contains("code du téléphone"),
        "{}",
        err(&o)
    );

    // Téléphone : invitation donnée sur place, enregistrement à distance.
    let (invitation, secret) = enroler(&s, &p);
    let suivant = code(&secret, 30);
    sortie(avec(p.sur(&["mfa", "code"]), &suivant));
    sortie(p.essai(&["apply", "-f", ns]));
    refuse(&avec(p.sur(&["mfa", "code"]), &suivant), "R1113");

    // La machine redémarre : verrouillée, puis rouverte d'ici.
    s.redemarrer();
    jusqua("port ouvert", || s.ecoute());
    p.viser(&s, s.admin);
    sortie(p.essai(&["status"]));
    refuse(&p.essai(&["get", "namespace"]), "R1801");
    let mauvaises = format!("{}\n{}\n", s.parts[0], s.parts[0]);
    assert!(!avec(p.sur(&["unlock"]), &mauvaises).status.success());
    sortie(avec(p.sur(&["unlock"]), &s.deux_parts()));
    assert!(sortie(p.essai(&["get", "namespace"])).contains("maison"));
    // Le code d'avant le redémarrage ne vaut plus.
    let o = p.essai(&["apply", "-f", ns]);
    assert!(!o.status.success(), "{}", err(&o));

    // L'audit dit qui, avec quelle clé et d'où ; aucun secret nulle part.
    let ecrits = s.ecrits();
    let cle: ruche_core::CleAdmin = p.cle.parse().unwrap();
    for x in [&cle.empreinte(), "\"adresse\":\"127.0.0.1\"", "romeo"] {
        assert!(contient(&ecrits, x), "{x}");
    }
    for x in [&s.parts[0], &s.parts[2], &secret, PHRASE, invitation.trim()] {
        assert!(!contient(&ecrits, x), "{x}");
    }
}

#[test]
fn a_robot_deploys_without_a_phone_and_nothing_more() {
    let d = tempfile::tempdir().unwrap();
    let (s, p) = duo(d.path());
    let robot = Poste::neuf(d.path(), "robot");
    robot.viser(&s, s.admin);
    let doc = |kind: &str, name: &str, ns: &str, reste: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"{kind}\"\nname = \"{name}\"\nnamespace = \"{ns}\"\n{reste}"
        )
    };
    let droit = "personne = \"robot\"\ndroits = [\"membre\"]\n";
    let cles = format!("robot = true\ncles = [\"{}\"]\n", robot.cle);
    s.appliquer(&doc("namespace", "maison", "plateforme", ""));
    s.appliquer(&doc("namespace", "autre", "plateforme", ""));
    s.appliquer(&doc("personne", "robot", "plateforme", &cles));
    s.appliquer(&doc("droit", "robot", "maison", droit));

    let essai = |p: &Poste, toml: String| {
        let f = d.path().join("essai.toml");
        std::fs::write(&f, toml).unwrap();
        p.essai(&["apply", "-f", f.to_str().unwrap()])
    };
    let secret = |ns: &str| doc("secret", "jeton", ns, "generer = 16\n");
    sortie(essai(&robot, secret("maison")));
    let o = essai(&robot, secret("autre"));
    assert!(err(&o).contains("n'a pas le droit"), "{}", err(&o));
    // Un dossier entier de même, mais jamais avec un droit dedans.
    let dossier = d.path().join("depot");
    std::fs::create_dir(&dossier).unwrap();
    let ensemble = |p: &Poste| {
        let f = dossier.to_str().unwrap();
        p.essai(&["apply", "-f", f, "--ensemble", "depot"])
    };
    let depose = |nom: &str, toml: String| std::fs::write(dossier.join(nom), toml).unwrap();
    depose("a.toml", doc("secret", "cle", "maison", "generer = 16\n"));
    let o = ensemble(&p);
    assert!(err(&o).contains("code du téléphone"), "{}", err(&o));
    sortie(ensemble(&robot));
    depose("a.toml", doc("secret", "cle", "maison", "generer = 32\n"));
    depose("b.toml", doc("droit", "plus", "maison", droit));
    let o = ensemble(&robot);
    assert!(!o.status.success());
    let o = s.ici(&["get", "droit"]).output().unwrap();
    assert!(!sortie(o).contains("plus"));
    // Une personne, elle, doit encore donner son code.
    let o = essai(&p, secret("maison"));
    assert!(err(&o).contains("code du téléphone"), "{}", err(&o));
    for o in [
        essai(&robot, doc("droit", "plus", "maison", droit)),
        essai(&robot, doc("personne", "robot", "plateforme", &cles)),
        robot.essai(&["mfa", "inviter", "robot"]),
        robot.essai(&["admin", "exterieur", "oui"]),
    ] {
        assert!(!o.status.success());
        assert!(err(&o).contains("un robot ne touche"), "{}", err(&o));
    }
    // Ni aux copies.
    let restaurer = ["restaurer", "site", "-n", "maison"];
    for c in [
        &["sauvegarde", "lancer"][..],
        &["sauvegarde", "lancer", "site", "-n", "maison"],
        &["sauvegarde", "lister", "site", "-n", "maison"],
        &["disque", "mesurer", "coffre"],
        &restaurer,
    ] {
        let o = robot.essai(c);
        assert!(!o.status.success());
        assert!(err(&o).contains("n'a pas le droit"), "{c:?} : {}", err(&o));
    }
    refuse(&robot.essai(&["sauvegarde", "cle"]), "R1824");
    refuse(&robot.essai(&["disque", "accepter", "coffre"]), "R1814");
}

#[test]
fn port_443_administers_only_when_asked() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, p) = duo(d.path());
    let (_, secret) = enroler(&s, &p);
    let dehors = |s: &Serveur, p: &Poste| {
        let (carte, a) = (s.carte(), format!("127.0.0.1:{}", s.https));
        let args = [
            "cible",
            "add",
            "dehors",
            &carte,
            "--adresse",
            &a,
            "--remplacer",
        ];
        sortie(p.ruche(&args).output().unwrap());
    };
    let essai =
        |p: &Poste, args: &[&str]| p.ruche(&["--sur", "dehors"]).args(args).output().unwrap();
    dehors(&s, &p);
    refuse(&essai(&p, &["status"]), "R1821");
    assert!(sortie(p.essai(&["admin"])).contains("fermée"));
    refuse(&p.essai(&["admin", "exterieur", "oui"]), "R1800");
    sortie(avec(p.sur(&["mfa", "code"]), &code(&secret, 30)));
    sortie(p.essai(&["admin", "exterieur", "oui"]));
    jusqua("443 ouvert", || essai(&p, &["status"]).status.success());

    // Mêmes clés que sur le réseau local, et rien pour les autres.
    let inconnu = Poste::neuf(d.path(), "inconnu");
    dehors(&s, &inconnu);
    refuse(&essai(&inconnu, &["status"]), "R1823");
    assert!(contient(&s.ecrits(), "\"ouvert\":true"));
    jusqua("refus signalé", || {
        contient(&s.ecrits(), "refusée à 127.0.0.1 (443)")
    });

    // Il le reste après un redémarrage.
    s.redemarrer();
    jusqua("443 ouvert", || essai(&p, &["status"]).status.success());
    sortie(avec(
        {
            let mut c = p.ruche(&["--sur", "dehors"]);
            c.arg("unlock");
            c
        },
        &s.deux_parts(),
    ));

    // Fermé : ce qui y passait est coupé, le réseau local continue.
    jusqua("port ouvert", || s.ecoute());
    p.viser(&s, s.admin);
    let suivi = |mut c: Command| {
        let c = c.args(["logs", "-f"]).stdout(Stdio::null());
        c.stderr(Stdio::null()).spawn().unwrap()
    };
    let mut loin = suivi(p.ruche(&["--sur", "dehors"]));
    let mut pres = suivi(p.sur(&[]));
    std::thread::sleep(Duration::from_secs(1));
    assert!(loin.try_wait().unwrap().is_none());
    sortie(s.ici(&["admin", "exterieur", "non"]).output().unwrap());
    jusqua("suivi coupé", || loin.try_wait().unwrap().is_some());
    refuse(&essai(&p, &["status"]), "R1821");
    assert!(pres.try_wait().unwrap().is_none());
    let _ = pres.kill();
    let _ = pres.wait();
}

/// Site de publication d'une version signée par `cle`. Rend son adresse.
fn publier(d: &Path, version: &str, programme: &str) -> String {
    use std::io::Read;
    let (nom, arch) = (d.join("publie"), std::env::consts::ARCH);
    std::fs::create_dir(&nom).unwrap();
    let ici = env!("CARGO_PKG_VERSION").rsplit_once('.').unwrap().0;
    let faire = format!(
        "ssh-keygen -q -t ed25519 -N '' -f ../cle && printf %s \"$1\" > ruche-{arch} \
         && printf 'version {version}\\ndepuis {ici}\\n' > FICHE && sha256sum ruche-{arch} >> FICHE \
         && ssh-keygen -q -Y sign -f ../cle -n ruche-version FICHE"
    );
    let mut c = Command::new("sh");
    let c = c.args(["-ec", &faire, "sh", programme]).current_dir(&nom);
    assert!(c.status().unwrap().success());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let version = version.to_owned();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut lu = Vec::new();
            let mut b = [0; 1024];
            while !lu.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => lu.extend(&b[..n]),
                    _ => break,
                }
            }
            let lu = String::from_utf8_lossy(&lu).into_owned();
            let chemin = lu.split(' ').nth(1).unwrap_or("");
            let fin = "connection: close\r\n";
            if chemin == "/latest" {
                let r = format!(
                    "HTTP/1.1 302 Found\r\nlocation: /tag/v{version}\r\ncontent-length: 0\r\n{fin}\r\n"
                );
                let _ = s.write_all(r.as_bytes());
                continue;
            }
            let f = nom.join(chemin.rsplit('/').next().unwrap());
            let (statut, corps) = match std::fs::read(f) {
                Ok(b) => ("200 OK", b),
                Err(_) => ("404 Not Found", vec![]),
            };
            let n = corps.len();
            let t = format!("HTTP/1.1 {statut}\r\ncontent-length: {n}\r\n{fin}\r\n");
            let _ = s.write_all(t.as_bytes()).and_then(|()| s.write_all(&corps));
        }
    });
    url
}

#[test]
fn a_machine_is_updated_from_the_desk() {
    let d = tempfile::tempdir().unwrap();
    let mineure = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ".",
        env!("CARGO_PKG_VERSION_MINOR")
    );
    let neuve = &format!("{mineure}.999");
    let url = publier(d.path(), neuve, &format!("#!/bin/sh\necho ruche {neuve}\n"));
    // À la place de systemd : installe, ou échoue la première fois.
    let maj = d.path().join("maj.sh");
    let script = "#!/bin/sh\nd=$(dirname \"$0\")\ntest -e $d/bien && s='\"faite\"' || s='{\"echec\":\"le service a/web n est plus pret\"}'\n\
                  echo $1 >> $d/lances\nsleep 1\necho \"{\\\"version\\\":[NEUVE],\\\"phase\\\":$s}\" > $2.neuf && mv $2.neuf $2\n";
    std::fs::write(&maj, script.replace("NEUVE", &neuve.replace('.', ","))).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&maj, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = [
        ("RUCHE_TEST_MAJ", maj.to_str().unwrap().to_owned()),
        ("RUCHE_URL", url),
        ("RUCHE_CLES", format!("{}/cle.pub", d.path().display())),
    ];
    let s = Serveur::avec(d.path(), &env);
    let p = Poste::neuf(d.path(), "pc");
    s.declarer(&[&p.cle]);
    jusqua("port ouvert", || s.ecoute());
    p.viser(&s, s.admin);

    let vu = sortie(p.essai(&["update", "--verifier"]));
    assert!(vu.contains(&format!("→ {neuve}")), "{vu}");
    refuse(&p.essai(&["update"]), "R1800");
    let (_, secret) = enroler(&s, &p);
    sortie(avec(p.sur(&["mfa", "code"]), &code(&secret, 30)));
    assert!(sortie(p.essai(&["update", "0.0.1"])).contains("pas en arrière"));
    for v in [format!("{neuve}-rc1"), format!("{mineure}.998")] {
        refuse(&p.essai(&["update", &v]), "R1815");
    }
    let lances = || std::fs::read_to_string(d.path().join("lances")).unwrap_or_default();
    assert_eq!(lances(), "", "refusée avant de rien lancer");

    let o = p.essai(&["update"]);
    refuse(&o, "R1815");
    assert!(err(&o).contains("a/web"), "{}", err(&o));
    // Demandée à nouveau, elle repart.
    std::fs::write(d.path().join("bien"), "").unwrap();
    let vu = sortie(p.essai(&["update"]));
    assert!(vu.contains(&format!("est en Ruche {neuve}")), "{vu}");
    assert_eq!(lances().lines().count(), 2);

    // Un programme changé après la signature n'est jamais lancé.
    let publie = format!("publie/ruche-{}", std::env::consts::ARCH);
    std::fs::write(d.path().join(publie), "#!/bin/sh\necho pirate\n").unwrap();
    let o = p.essai(&["update"]);
    assert!(err(&o).contains("l'empreinte du programme"), "{}", err(&o));
    assert_eq!(lances().lines().count(), 2);
    let ecrits = s.ecrits();
    assert!(
        contient(&ecrits, "\"action\":\"update\"") && contient(&ecrits, &format!("ruche/{neuve}"))
    );
    // Chaque issue est à l'audit, échecs d'avant compris.
    jusqua("fins inscrites", || {
        let t = String::from_utf8_lossy(&s.ecrits()).into_owned();
        t.matches("\"maj-fin\"").count() >= 3
    });
}

#[test]
fn a_withdrawn_key_is_cut_at_once() {
    let d = tempfile::tempdir().unwrap();
    let (s, p) = duo(d.path());
    let secours = Poste::neuf(d.path(), "secours");
    secours.viser(&s, s.admin);
    refuse(&secours.essai(&["status"]), "R1823");
    s.declarer(&[&p.cle, &secours.cle]);
    let suivi = |p: &Poste| {
        let mut c = p.sur(&["logs", "-f"]);
        c.stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let (mut a, mut b) = (suivi(&p), suivi(&secours));
    std::thread::sleep(Duration::from_secs(1));
    assert!(a.try_wait().unwrap().is_none() && b.try_wait().unwrap().is_none());
    // Un conteneur lancé maintenant n'hérite d'aucune de ces connexions.
    for f in std::fs::read_dir(format!("/proc/{}/fdinfo", s.child.id())).unwrap() {
        let f = f.unwrap();
        let n: u32 = f.file_name().to_str().unwrap().parse().unwrap();
        let Ok(t) = std::fs::read_to_string(f.path()) else {
            continue;
        };
        let flags = t.lines().find_map(|l| l.strip_prefix("flags:")).unwrap();
        let flags = u32::from_str_radix(flags.trim(), 8).unwrap();
        assert!(n <= 2 || flags & 0o2_000_000 != 0, "descripteur {n} : {t}");
    }
    s.declarer(&[&secours.cle]);
    let debut = Instant::now();
    jusqua("suivi coupé", || a.try_wait().unwrap().is_some());
    assert!(debut.elapsed() < Duration::from_secs(2));
    refuse(&p.essai(&["status"]), "R1823");
    sortie(secours.essai(&["status"]));
    assert!(b.try_wait().unwrap().is_none(), "l'autre clé continue");
    // Plus aucune clé : plus de port, plus de suivi.
    s.declarer(&[]);
    jusqua("port fermé", || !s.ecoute());
    jusqua("suivi coupé", || b.try_wait().unwrap().is_some());
}

/// Réponse à des octets qui ne sont pas le protocole de Ruche.
fn sonder(port: u16, octets: &[u8]) -> Vec<u8> {
    let mut t = TcpStream::connect(("127.0.0.1", port)).unwrap();
    t.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
    let _ = t.write_all(octets);
    let _ = t.shutdown(std::net::Shutdown::Write);
    let mut b = vec![];
    let _ = t.read_to_end(&mut b);
    b
}

/// Poignée de main, puis premier octet reçu.
async fn entrer(port: u16, cfg: Arc<rustls::ClientConfig>) -> std::io::Result<u8> {
    let t = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let mut s = TlsConnector::from(cfg).connect(tls::nom(), t).await?;
    s.read_u8().await
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_and_machines_get_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (s, p) = tokio::task::block_in_place(|| duo(d.path()));
    for x in [
        &b"GET /v1/status HTTP/1.1\r\nhost: x\r\n\r\n"[..],
        b"SSH-2.0-OpenSSH_9.6\r\n",
        b"\x16\x03\x01\x00\x05hello",
        b"\x16\x03\x01\xff\xff",
        b"\0",
        b"",
    ] {
        let r = tokio::task::block_in_place(|| sonder(s.admin, x));
        assert!(r.is_empty(), "{x:?} : {r:?}");
    }
    // Sa propre clé de machine, une clé inconnue : rien, par aucun protocole.
    let machine = Identite::ouvrir(&s.data).unwrap();
    let inconnu = Identite::neuve().unwrap();
    let elle = machine.cle();
    for moi in [&machine, &inconnu] {
        for cfg in [tls::client_admin(moi, elle), tls::client(moi, elle)] {
            assert!(entrer(s.admin, cfg.unwrap()).await.is_err());
        }
    }
    let ecrits = String::from_utf8_lossy(&s.ecrits()).into_owned();
    let dits = ecrits.matches("administration à distance refusée").count();
    assert_eq!(dits, 1, "un avertissement par minute au plus\n{ecrits}");
    tokio::task::block_in_place(|| sortie(p.essai(&["status"])));
}

/// Relaie vers `port` en gardant une copie de tout.
fn ecouter_aux_portes(port: u16) -> (u16, Arc<Mutex<Vec<u8>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let ici = l.local_addr().unwrap().port();
    let vu = Arc::new(Mutex::new(vec![]));
    let garde = vu.clone();
    std::thread::spawn(move || {
        for a in l.incoming().flatten() {
            let b = TcpStream::connect(("127.0.0.1", port)).unwrap();
            for (mut de, mut vers) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)] {
                let garde = garde.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while let Ok(n @ 1..) = de.read(&mut buf) {
                        garde.lock().unwrap().extend_from_slice(&buf[..n]);
                        if vers.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = vers.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
    (ici, vu)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_man_in_the_middle_reads_and_gets_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (s, p) = tokio::task::block_in_place(|| duo(d.path()));
    // Passif : il voit passer des octets illisibles.
    let (port, vu) = ecouter_aux_portes(s.admin);
    tokio::task::block_in_place(|| {
        p.viser(&s, port);
        assert!(sortie(p.essai(&["get", "personne", "--json"])).contains("romeo"));
    });
    let vu = vu.lock().unwrap().clone();
    assert!(vu.len() > 500);
    for x in ["romeo", "HTTP/1.1", "/v1/", "personne"] {
        assert!(!contient(&vu, x), "{x}");
    }
    // Actif : il se fait passer pour la machine, et accepte n'importe qui.
    #[derive(Debug)]
    struct Tous;
    impl tls::Personnes for Tous {
        fn admise(&self, _: &ruche_core::CleAdmin) -> bool {
            true
        }
    }
    let faux = Identite::neuve().unwrap();
    let tls = TlsAcceptor::from(tls::serveur_admin(&faux, Arc::new(Tous)).unwrap());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let faux = tokio::spawn(async move {
        let (t, _) = l.accept().await.unwrap();
        tls.accept(t).await.is_ok()
    });
    let o = tokio::task::block_in_place(|| {
        p.viser(&s, port);
        p.essai(&["status"])
    });
    refuse(&o, "R1822");
    assert!(!faux.await.unwrap(), "la personne ne s'est pas présentée");
}

#[test]
fn the_key_stays_closed_without_its_passphrase() {
    let d = tempfile::tempdir().unwrap();
    let (s, p) = duo(d.path());
    let o = avec(p.ruche(&["cle", "creer"]), PHRASE);
    refuse(&o, "R1811");
    assert_eq!(sortie(p.ruche(&["cle"]).output().unwrap()).trim(), p.cle);
    sortie(p.ruche(&["cle", "fermer"]).output().unwrap());
    refuse(&p.essai(&["status"]), "R1812");
    refuse(
        &avec(p.ruche(&["cle", "ouvrir"]), "autre phrase longue"),
        "R1812",
    );
    refuse(&p.essai(&["status"]), "R1812");
    sortie(avec(p.ruche(&["cle", "ouvrir"]), PHRASE));
    sortie(p.essai(&["status"]));
    // Dossier de session ouvert à d'autres : la clé n'y est pas lue.
    let run = p.maison.join("run/ruche");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o750)).unwrap();
    refuse(&p.essai(&["status"]), "R1812");
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Ce qui n'agit que sur place le dit, au lieu d'agir ici.
    let data = d.path().join("rien");
    let data = data.to_str().unwrap();
    for c in [
        &["init", "--data", data][..],
        &["check"],
        &["uninstall"],
        &["doctor"],
        &["test", "disque"],
        &["restaurer", "--machine"],
        &["sauvegarde", "cle"],
        &["cle"],
    ] {
        refuse(&p.essai(c), "R1824");
    }
    assert!(!Path::new(data).exists());
    let o = p.ruche(&["--sur", "inconnue", "status"]).output().unwrap();
    refuse(&o, "R1820");
    // Une autre carte sous le même nom : jamais en silence.
    let autre = ruche_lien::Carte {
        cle: Identite::neuve().unwrap().cle(),
        adresses: vec!["192.168.1.4:443".into()],
    };
    let autre = autre.texte().unwrap();
    refuse(
        &p.ruche(&["cible", "add", "dsm01", &autre])
            .output()
            .unwrap(),
        "R1820",
    );
    sortie(
        p.ruche(&["cible", "add", "autre", &autre])
            .output()
            .unwrap(),
    );
    let l = sortie(p.ruche(&["cible"]).output().unwrap());
    assert!(
        l.contains("192.168.1.4:30000") && l.contains("dsm01"),
        "{l}"
    );
    sortie(p.ruche(&["cible", "retirer", "autre"]).output().unwrap());
    // Démon arrêté : pas de repli sur le journal de cette machine-ci.
    drop(s);
    refuse(&p.essai(&["logs"]), "R1821");
}

/// Machine installée avec `--admin`, jamais mise en route.
fn neuve(d: &Path, cle: &str) -> Serveur {
    let data = d.join("neuve");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("premier-admin"), cle).unwrap();
    let https = port_libre();
    let (child, admin) = Serveur::lancer(&data, https, &[]);
    let s = Serveur {
        child,
        data,
        admin,
        https,
        parts: vec![],
    };
    jusqua("machine neuve à l'écoute", || s.ecoute());
    s
}

#[test]
fn a_new_machine_is_set_up_from_the_desk() {
    let d = tempfile::tempdir().unwrap();
    let (p, voleur) = (Poste::neuf(d.path(), "pc"), Poste::neuf(d.path(), "voleur"));
    let mut s = neuve(d.path(), &p.cle);
    let carte = ruche_lien::Carte {
        cle: Identite::ouvrir(&s.data).unwrap().cle(),
        adresses: vec![],
    };
    let carte = carte.texte().unwrap();
    let a = format!("127.0.0.1:{}", s.admin);
    for poste in [&p, &voleur] {
        let args = ["cible", "add", "dsm01", &carte, "--adresse", &a];
        sortie(poste.ruche(&args).output().unwrap());
    }

    // Une seule clé entre, pour une seule action.
    let init = ["init", "--personne", "romeo"];
    refuse(&voleur.essai(&init), "R1823");
    refuse(&p.essai(&["status"]), "R1807");
    refuse(&p.essai(&["get", "personne"]), "R1807");
    // Remonter un serveur ici demande d'abord la clé maître, et dit où la créer.
    let mut c = s.ici(&[
        "restaurer",
        "--machine",
        "--depuis",
        "/nulle-part",
        "--data",
    ]);
    let o = c.arg(&s.data).stdin(Stdio::null()).output().unwrap();
    assert!(!o.status.success());
    if nix::unistd::geteuid().is_root() {
        assert!(err(&o).contains("--sur <machine> init"), "{}", err(&o));
    }
    assert!(!s.data.join("master.check").exists());

    // Interrompue avant que les parts soient rangées : elles n'ouvrent rien.
    let abandon = {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        let maitre = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&maitre).unwrap();
        unlockpt(&maitre).unwrap();
        let chemin = ptsname(&maitre, vec![]).unwrap().into_string().unwrap();
        let tty = || {
            let mut o = std::fs::File::options();
            Stdio::from(o.read(true).write(true).open(&chemin).unwrap())
        };
        let mut c = p.sur(&init);
        c.stdin(tty()).stdout(tty()).stderr(tty());
        let mut c = c.spawn().unwrap();
        let mut vu = Vec::new();
        let mut maitre = std::fs::File::from(maitre);
        while !contient(&vu, "Ctrl-C pour renoncer") {
            let mut b = [0; 4096];
            let n = maitre.read(&mut b).unwrap();
            vu.extend(&b[..n]);
        }
        c.kill().unwrap();
        c.wait().unwrap();
        let vu = String::from_utf8(vu).unwrap();
        let l = vu.lines().find(|l| l.contains("part 1")).unwrap();
        l.trim().to_owned()
    };
    assert!(!s.data.join("master.check").exists());
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    (s.child, s.admin) = Serveur::lancer(&s.data, s.https, &[]);
    jusqua("machine neuve relancée", || s.ecoute());
    let a = format!("127.0.0.1:{}", s.admin);
    for poste in [&p, &voleur] {
        let args = [
            "cible",
            "add",
            "dsm01",
            &carte,
            "--adresse",
            &a,
            "--remplacer",
        ];
        sortie(poste.ruche(&args).output().unwrap());
    }

    let mut c = p.sur(&init);
    let mut c = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut entree = c.stdin.take().unwrap();
    let mut lignes = BufReader::new(c.stdout.take().unwrap()).lines();
    let mut vues = vec![];
    let secret = lignes
        .by_ref()
        .map(Result::unwrap)
        .find_map(|l| {
            let s = l.split_once("secret  : ").map(|s| s.1.to_owned());
            vues.push(l);
            s
        })
        .unwrap();
    entree.write_all(code(&secret, 0).as_bytes()).unwrap();
    drop(entree);
    assert!(c.wait().unwrap().success(), "{vues:?}");
    let parts = vues.iter().filter_map(|l| l.trim().strip_prefix("part "));
    s.parts = parts.map(|l| l[4..].to_owned()).collect();
    assert_eq!(s.parts.len(), 3);
    assert!(
        !vues.iter().any(|l| l.trim() == abandon),
        "les parts abandonnées reviennent"
    );
    for f in ["premier-admin", "neuf"] {
        assert!(!s.data.join(f).exists(), "{f}");
    }

    // Déverrouillée, administrée, et fermée aux autres.
    assert!(!sortie(p.essai(&["status"])).contains("verrouillé"));
    refuse(&voleur.essai(&["status"]), "R1823");
    refuse(&p.essai(&init), "R1808");
    sortie(avec(p.sur(&["mfa", "code"]), &code(&secret, 30)));
    refuse(&avec(p.sur(&["mfa", "code"]), &code(&secret, 30)), "R1113");
    sortie(p.essai(&["mfa", "reinitialiser", "romeo"]));
    // Les parts n'ont jamais été écrites sur la machine.
    let ecrits = s.ecrits();
    for x in s.parts.iter().chain([&secret]) {
        assert!(!contient(&ecrits, x));
    }
    // Un redémarrage ne rouvre pas la première mise en route.
    s.redemarrer();
    refuse(&p.sur(&init).output().unwrap(), "R1821");
}

#[test]
fn a_new_machine_set_up_on_the_spot_keeps_its_own_state() {
    let d = tempfile::tempdir().unwrap();
    let p = Poste::neuf(d.path(), "pc");
    let mut s = neuve(d.path(), &p.cle);
    let carte = ruche_lien::Carte {
        cle: Identite::ouvrir(&s.data).unwrap().cle(),
        adresses: vec![],
    };
    let a = format!("127.0.0.1:{}", s.admin);
    let args = [
        "cible",
        "add",
        "dsm01",
        &carte.texte().unwrap(),
        "--adresse",
        &a,
    ];
    sortie(p.ruche(&args).output().unwrap());
    let o = bin()
        .args(["init", "--data"])
        .arg(&s.data)
        .output()
        .unwrap();
    s.parts = sortie(o)
        .lines()
        .filter_map(|l| Some(l.trim().strip_prefix("part ")?[4..].to_owned()))
        .collect();
    let o = p.essai(&["init", "--personne", "romeo"]);
    refuse(&o, "R1808");
    assert!(err(&o).contains("sur place"), "{}", err(&o));
    s.redemarrer();
    sortie(avec(s.ici(&["unlock"]), &s.deux_parts()));
    assert!(!s.data.join("premier-admin").exists());
}
