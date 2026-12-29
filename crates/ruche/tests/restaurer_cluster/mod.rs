//! `ruche restaurer --machine` quand l'ancien serveur était dans un cluster.

use super::*;

mod deux;
mod loin;

/// Dossier ext4 en boucle, qui sait chiffrer des volumes.
struct Ext4(tempfile::TempDir);

fn systeme(cmd: &str, args: &[&str]) {
    let o = Command::new(cmd).args(args).output().unwrap();
    assert!(o.status.success(), "{cmd} {args:?} : {}", err(&o));
}

impl Ext4 {
    fn new() -> Ext4 {
        let d = tempfile::tempdir().unwrap();
        let (img, mnt) = (d.path().join("img"), d.path().join("mnt"));
        std::fs::create_dir(&mnt).unwrap();
        let (img, mnt) = (img.to_str().unwrap(), mnt.to_str().unwrap());
        systeme("truncate", &["-s", "512M", img]);
        systeme("mkfs.ext4", &["-q", "-O", "encrypt", img]);
        systeme("mount", &["-o", "loop", img, mnt]);
        Ext4(d)
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("mnt")
    }
}

impl Drop for Ext4 {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg("-l").arg(self.path()).status();
    }
}

fn sans_root() -> bool {
    let non = !rustix::process::geteuid().is_root();
    if non {
        eprintln!("sauté : il faut être root");
    }
    non
}

fn parts(m: &Machine) -> Vec<String> {
    let dit = std::fs::read_to_string(m.data.with_extension("parts")).unwrap();
    let parts = dit.split_whitespace().filter(|p| p.starts_with("RUCHE1-"));
    parts.map(str::to_owned).collect()
}

/// La commande, sur cette machine, avec ces lignes en entrée.
fn remonter(m: &Machine, args: &[&str], lignes: &[&str]) -> Output {
    let mut c = m.commande();
    c.args(["restaurer", "--machine", "--data"]).arg(&m.data);
    let c = c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut c = c.stderr(Stdio::piped()).spawn().unwrap();
    let texte = format!("{}\n", lignes.join("\n"));
    let _ = c.stdin.take().unwrap().write_all(texte.as_bytes());
    c.wait_with_output().unwrap()
}

fn bon(o: &Output) -> String {
    assert!(o.status.success(), "{}", err(o));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Déclare ce disque sur `m`, ouvre Ruche et copie tout.
fn copier(m: &Machine, disque: &Path) {
    let f = m.data.with_extension("toml");
    let toml = format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{}\"\ndossier = \"{}\"\nusage = \"sauvegarde\"\ndefaut = true\n",
        mon_nom(m),
        disque.display()
    );
    std::fs::write(&f, toml).unwrap();
    // Refusé tant que la version des autres n'est pas connue.
    jusqua("disque déclaré", || {
        let o = m.commande().args(["apply", "-f"]).arg(&f).output();
        o.unwrap().status.success()
    });
    bon(&avec_parts(m, &["unlock"], m));
    m.ok(&["sauvegarde", "lancer"]);
}

#[test]
fn refused_if_the_old_server_answers() {
    if sans_root() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let disque = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut a, mut b) = duo(d.path());
    relier(&[&a, &b], &["b"]);
    copier(&a, disque.path());
    let nom = mon_nom(&a);
    let vraies = parts(&a);
    let lignes = [&*vraies[0], &vraies[2], &nom];
    let depuis = ["--depuis", disque.path().to_str().unwrap()];
    let perdu = [&depuis[..], &["--cluster-perdu"]].concat();

    let mut neuf = Machine::neuve(d.path(), "neuf");
    tuer(&mut neuf);
    let o = remonter(&neuf, &depuis, &lignes);
    refuse(&o, "R1733");
    assert!(err(&o).contains("« b »") && err(&o).contains("--cluster-perdu"));
    // L'ancien répond, puis seulement une autre du cluster dit perdu.
    let o = remonter(&neuf, &perdu, &lignes);
    refuse(&o, "R1712");
    assert!(err(&o).contains(&format!("« {nom} »")), "{}", err(&o));
    tuer(&mut a);
    let o = remonter(&neuf, &perdu, &lignes);
    refuse(&o, "R1712");
    assert!(err(&o).contains("« b » répond") && !err(&o).contains(&nom));
    tuer(&mut b);
    let o = remonter(&neuf, &perdu, &lignes);
    let dit = err(&o);
    assert!(bon(&o).contains("Démarrez maintenant"));
    assert!(
        dit.contains("ne répond plus") && dit.contains("Sortent du cluster") && dit.contains("b"),
        "{dit}"
    );
    let neuf = Machine::demarrer(neuf.data.clone(), neuf.port);
    let dit = bon(&remonter(&neuf, &[], &lignes[..2]));
    assert!(dit.contains("est remonté"), "{dit}");
    let noeuds = neuf.noeuds();
    assert_eq!((noeuds.len(), mon_nom(&neuf)), (1, nom));
    neuf.appliquer(&espace("apres"));
    // Une ancienne qui revient ne lui rend rien.
    let _b = Machine::demarrer(b.data.clone(), b.port);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(neuf.noeuds().len(), 1);
    assert!(connait(&neuf, "apres"));
}

/// Le serveur qui portait les services est perdu, une autre machine les reprend : son
/// état reste, les volumes reviennent des copies.
#[test]
fn cluster_state_wins() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let disque = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut a, b) = duo(&d.path());
    let mut c = Machine::neuve(&d.path(), "c");
    a.appliquer(MAISON);
    a.appliquer(SERVICE);
    let base = SERVICE.replace("\"web\"", "\"site\"");
    a.appliquer(&format!("{base}[volumes]\ndonnees = {{ path = \"/d\" }}\n"));
    relier(&[&a, &b, &c], &["b", "c"]);
    toutes_votent(&a, [&b, &c]);
    let v = a.data.join("volumes/maison_site/donnees");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("page"), "bonjour").unwrap();
    copier(&a, disque.path());
    a.appliquer(&espace("depuis-la-copie"));
    jusqua("b l'apprend", || connait(&b, "depuis-la-copie"));
    let (nom, vraies) = (mon_nom(&a), parts(&a));
    let lignes = [&*vraies[1], &vraies[2], &nom];
    let depuis = ["--depuis", disque.path().to_str().unwrap()];
    // Rien ne manque ici : rien à restaurer.
    let o = remonter(&a, &depuis, &lignes);
    assert!(
        !o.status.success() && err(&o).contains("rien à restaurer"),
        "{}",
        err(&o)
    );

    tuer(&mut a);
    tuer(&mut c);
    jusqua("sauvegarde", || !etat(&b)["sauvegarde"].is_null());
    let mut s = b.commande();
    s.args(["node", "sauver"]).stdin(Stdio::piped());
    let mut s = s
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let entree = format!("b\n{}\n{}\n", vraies[0], vraies[1]);
    s.stdin
        .take()
        .unwrap()
        .write_all(entree.as_bytes())
        .unwrap();
    assert!(s.wait().unwrap().success());
    bon(&avec_parts(&b, &["unlock"], &a));
    let o = remonter(&b, &depuis, &lignes);
    let dit = bon(&o);
    assert!(dit.contains("revenus pour 1 service(s)"), "{dit}");
    assert!(err(&o).contains("Pas touchés : maison/web"), "{}", err(&o));
    let page = b.data.join("volumes/maison_site/donnees/page");
    assert_eq!(std::fs::read_to_string(page).unwrap(), "bonjour");
    assert!(connait(&b, "depuis-la-copie"), "l'état du cluster a gagné");
    assert_eq!(mon_nom(&b), "b");
    let services = etat(&b)["services"].clone();
    assert!(
        services
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["arrete"].is_null())
    );
    // L'ancien, rallumé seul, n'écrit plus sur ces copies.
    let g = std::fs::read_to_string(disque.path().join("machine-1-1/ruche.generation"));
    assert_eq!(g.unwrap(), "1\n");
}
