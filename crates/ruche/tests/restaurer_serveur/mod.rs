//! `ruche restaurer --machine`, la vraie commande, sans conteneurs. Avec eux :
//! `restaurer_vm`.

use super::*;

/// Un Ruche installé ailleurs, encore sans service, et arrêté.
struct Neuf {
    donnees: Disque,
    parts: Vec<String>,
    demon: Option<Child>,
}

impl Neuf {
    fn new() -> Neuf {
        let donnees = Disque::new();
        let parts = initialiser(&donnees.mnt.join("ruche"));
        Neuf {
            donnees,
            parts,
            demon: None,
        }
    }

    fn data(&self) -> PathBuf {
        self.donnees.mnt.join("ruche")
    }

    fn client(&self, args: &[&str]) -> Command {
        let mut c = ruche(&["--socket"]);
        c.arg(self.data().join("api.sock")).args(args);
        c
    }

    fn demarrer(&mut self) {
        self.demon = Some(demon(&self.data()));
        attendre("démon", || {
            let o = self.client(&["status"]).output().unwrap();
            o.status.success()
        });
    }

    fn arreter(&mut self) {
        let mut d = self.demon.take().unwrap();
        let _ = d.kill();
        let _ = d.wait();
    }

    /// La commande, avec ces lignes en entrée.
    fn remonter(&self, args: &[&str], lignes: &[&str]) -> (bool, String) {
        let mut c = self.client(&["restaurer", "--machine", "--data"]);
        let c = c.arg(self.data()).args(args).stdin(Stdio::piped());
        let c = c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut c = c.spawn().unwrap();
        // Refusée avant de lire, elle ferme son entrée.
        let _ = c
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{}\n", lignes.join("\n")).as_bytes());
        let o = c.wait_with_output().unwrap();
        let dit = [&o.stdout[..], &o.stderr[..]].concat();
        let dit = String::from_utf8_lossy(&dit).into_owned();
        for p in lignes.iter().filter(|l| l.starts_with("RUCHE")) {
            assert!(!dit.contains(p), "une part est affichée : {dit}");
        }
        (o.status.success(), dit)
    }
}

impl Drop for Neuf {
    fn drop(&mut self) {
        if self.demon.is_some() {
            self.arreter();
        }
    }
}

fn hote() -> String {
    let nom = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    nom.trim().to_owned()
}

#[test]
fn lost_server_comes_back_with_the_command() {
    if sans_root() {
        return;
    }
    let mut s = Serveur::new();
    let v = s.volumes().join("m_site/v");
    ok(Command::new("sh")
        .arg("-c")
        .current_dir(&v)
        .arg("mkdir sous && head -c 3000000 /dev/urandom > sous/gros && chown -R 165536:165537 ."));
    let avant = portrait(&v);
    ok(&mut s.client(&["sauvegarde", "lancer"]));
    let disque = s.disque.mnt.display().to_string();
    let depuis = ["--depuis", &*disque];
    let (a, b, nom) = (s.parts[1].clone(), s.parts[2].clone(), hote());

    let mut n = Neuf::new();
    // Rien de donné, mauvais dossier, parts d'ici, mauvais nom : rien ne change.
    let (bien, dit) = n.remonter(&[], &[]);
    assert!(!bien && dit.contains("--depuis"), "{dit}");
    let (bien, dit) = n.remonter(&["--depuis", "/nulle-part"], &[&a, &b, &nom]);
    assert!(!bien && dit.contains("R1720"), "{dit}");
    let siennes = n.parts.clone();
    let (bien, dit) = n.remonter(&depuis, &[&siennes[0], &siennes[1], &nom]);
    assert!(!bien && dit.contains("error[R1401]"), "{dit}");
    let (bien, dit) = n.remonter(&depuis, &[&a, &b, "autre"]);
    assert!(!bien && dit.contains("Rien n'a changé"), "{dit}");
    for m in [
        "m/site",
        "Images qui manqueront",
        "exemple.org/site@",
        "ne peut pas vérifier",
    ] {
        assert!(dit.contains(m), "{m} : {dit}");
    }
    assert!(!n.data().join("noeud.cle").exists());

    // Démon en marche : c'est à la personne de l'arrêter.
    n.demarrer();
    let (bien, dit) = n.remonter(&depuis, &[&a, &b, &nom]);
    assert!(!bien && dit.contains("arrêtez `ruche server`"), "{dit}");
    n.arreter();

    // Un autre serveur y renonce : l'ancien retrouve son disque.
    let laisse = Neuf::new();
    let (bien, dit) = laisse.remonter(&["--abandonner"], &[]);
    assert!(!bien && dit.contains("aucune restauration"), "{dit}");
    let (bien, dit) = laisse.remonter(&depuis, &[&a, &b, &nom]);
    assert!(bien && dit.contains("Démarrez maintenant"), "{dit}");
    assert!(!s.lancer().output().unwrap().status.success());
    let (bien, dit) = laisse.remonter(&["--abandonner"], &["autre"]);
    assert!(!bien && dit.contains("Rien n'a changé"), "{dit}");
    let (bien, dit) = laisse.remonter(&["--abandonner"], &[&nom]);
    assert!(bien && dit.contains("a retrouvé ses disques"), "{dit}");
    ok(&mut s.client(&["sauvegarde", "lancer"]));
    let (bien, dit) = laisse.remonter(&depuis, &[&a, &b, &nom]);
    assert!(!bien && dit.contains("error[R1739]"), "{dit}");

    let (bien, dit) = n.remonter(&depuis, &[&a, &b, &nom]);
    assert!(bien && dit.contains("Démarrez maintenant"), "{dit}");
    // Sans systemd, ses options se remettent à la main.
    assert!(dit.contains("--acme-annuaire https://"), "{dit}");
    // L'ancien, encore allumé, n'écrit plus, et le dit.
    let o = s.lancer().output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).contains("R1713"));
    let o = ok(&mut s.client(&["status"]));
    let t = String::from_utf8(o.stdout).unwrap();
    assert!(t.starts_with("⚠ ce serveur a été remonté ailleurs"), "{t}");
    s.demon.kill().unwrap();
    s.demon.wait().unwrap();

    n.demarrer();
    // Coupé net pendant la suite, puis relancé.
    let (bien, dit) = n.remonter(&[], &[&siennes[0], &siennes[1]]);
    assert!(!bien, "ces parts n'ouvrent plus rien : {dit}");
    n.arreter();
    n.demarrer();
    let (bien, dit) = n.remonter(&[], &[&a, &b]);
    assert!(
        bien && dit.contains("est remonté, avec 1 service(s)"),
        "{dit}"
    );
    // Contenu, droits, propriétaires et dates.
    let neuf = n.data().join("volumes/m_site/v");
    let (ici, la) = (neuf.display().to_string(), v.display().to_string());
    let apres = portrait(&neuf).into_iter().map(|l| l.replace(&ici, &la));
    assert_eq!(apres.collect::<Vec<_>>(), avant);
    let o = ok(&mut n.client(&["status"]));
    let t = String::from_utf8(o.stdout).unwrap();
    assert!(
        !t.contains("arrêté par") && !t.contains("remonté ailleurs"),
        "{t}"
    );
    ok(&mut n.client(&["sauvegarde", "lancer"]));
    let (bien, dit) = n.remonter(&depuis, &[&a, &b, &nom]);
    assert!(!bien && dit.contains("error[R1711]"), "{dit}");

    let mut cle = n.client(&["sauvegarde", "cle"]);
    let cle = cle.stdin(Stdio::piped()).stdout(Stdio::piped());
    let cle = cle.stderr(Stdio::null()).spawn();
    let mut cle = cle.unwrap();
    writeln!(cle.stdin.take().unwrap(), "{a}\n{b}").unwrap();
    let mot = String::from_utf8(cle.wait_with_output().unwrap().stdout).unwrap();
    n.arreter();
    let depot = s.disque.mnt.join("machine-1-1");
    let verrous = std::fs::read_dir(depot.join("locks")).unwrap();
    assert_eq!(verrous.count(), 0, "chaque lecture a rendu le sien");
    restic(&depot, mot.trim(), &["check", "--read-data"]);
    // Aucune part dans ce que Ruche a écrit.
    for f in ["audit.log", "local.redb", "state/raft.redb"] {
        let b = std::fs::read(n.data().join(f)).unwrap();
        for p in &s.parts {
            assert!(!b.windows(p.len()).any(|w| w == p.as_bytes()), "{f}");
        }
    }
}

/// À quel ensemble est chaque objet revient avec l'état : renvoyer le même dossier au
/// serveur remonté ne prend, ne change ni ne supprime rien.
#[test]
fn folders_come_back_with_the_server() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    let dossier = s.donnees.mnt.join("maison");
    std::fs::create_dir(&dossier).unwrap();
    let poser = |f: &str, t: &str| std::fs::write(dossier.join(f), t).unwrap();
    let config = "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"m\"\n[valeurs]\nA = \"1\"\n";
    poser("a.toml", SERVICE);
    poser("b.toml", config);
    poser("c.toml", &config.replace("reglages", "vieux"));
    let secret =
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pg\"\nnamespace = \"m\"\ngenerer = 16\n";
    poser("d.toml", secret);
    let envoyer = |mut c: Command, plus: &[&str]| {
        c.arg("-f").arg(&dossier).args(plus);
        let o = ok(&mut c);
        let dit = [&o.stdout[..], &o.stderr[..]].concat();
        String::from_utf8(dit).unwrap()
    };
    let apply = ["apply", "--ensemble", "maison"];
    let dit = envoyer(s.client(&apply), &[]);
    assert!(dit.contains("3 créés, 1 inchangé"), "{dit}");
    ok(&mut s.client(&["sauvegarde", "lancer"]));

    let mut n = Neuf::new();
    let disque = s.disque.mnt.display().to_string();
    let (a, b) = (&s.parts[1], &s.parts[2]);
    let (bien, dit) = n.remonter(&["--depuis", &disque], &[a, b, &hote()]);
    assert!(bien, "{dit}");
    n.demarrer();
    let (bien, dit) = n.remonter(&[], &[a, b]);
    assert!(bien, "{dit}");

    // Un autre dossier ne peut toujours pas les prendre sans le dire.
    let mut autre = n.client(&["apply", "--ensemble", "jardin", "-f"]);
    let o = autre.arg(&dossier).output().unwrap();
    let dit = String::from_utf8_lossy(&o.stderr);
    assert_eq!(dit.matches("error[R0826]").count(), 4, "{dit}");
    let dit = envoyer(n.client(&apply), &["--retirer"]);
    assert!(dit.starts_with("✓ maison : 4 inchangés"), "{dit}");
    // Et il sait toujours ce qui n'est plus dans le dossier.
    std::fs::remove_file(dossier.join("c.toml")).unwrap();
    let dit = envoyer(n.client(&apply), &["--retirer"]);
    assert!(
        dit.contains("- config/m/vieux") && dit.contains("1 retiré, 3 inchangés"),
        "{dit}"
    );
}

/// Une image faite ici, dont la grosse couche fait durer la lecture de l'état.
fn image_locale(s: &Serveur) -> String {
    use sha2::Digest;
    let images = s.donnees.mnt.join("ruche/images");
    let poser = |octets: &[u8]| {
        let h = hex::encode(sha2::Sha256::digest(octets));
        std::fs::write(images.join("blobs/sha256").join(&h), octets).unwrap();
        format!("sha256:{h}")
    };
    let mut couche = vec![0u8; 40 << 20];
    let mut hasard = std::fs::File::open("/dev/urandom").unwrap();
    std::io::Read::read_exact(&mut hasard, &mut couche).unwrap();
    let couche = poser(&couche);
    let config = poser(br#"{"config":{"Cmd":["srv"]}}"#);
    let digest = poser(
        format!(
            r#"{{"config":{{"digest":"{config}"}},"layers":[{{"digest":"{couche}","size":{}}}]}}"#,
            40 << 20
        )
        .as_bytes(),
    );
    let hex = &digest["sha256:".len()..];
    let fiche = format!(
        r#"{{"manifest":"{digest}","config":"{config}","layers":["{couche}"],"local":["m"]}}"#
    );
    std::fs::write(images.join(format!("images/sha256/{hex}.json")), fiche).unwrap();
    let service = SERVICE
        .replace("exemple.org/site@sha256:0000000000000000000000000000000000000000000000000000000000000000", &format!("local/m@{digest}"))
        .replace("\"site\"", "\"web\"");
    let (service, _) = service.split_once("[volumes.v]").unwrap();
    s.appliquer(service);
    digest
}

/// L'état se lit au début de la copie, le reste s'abandonne : le verrou est quand même
/// rendu, sinon restic refuserait d'ouvrir le dépôt pendant 30 minutes.
#[test]
fn reading_the_state_leaves_no_lock_behind() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    image_locale(&s);
    ok(&mut s.client(&["sauvegarde", "lancer"]));
    let disque = s.disque.mnt.display().to_string();
    let n = Neuf::new();
    // Une machine chargée : la lecture passe après tout le monde.
    let fini = std::sync::atomic::AtomicBool::new(false);
    let charge = || {
        while !fini.load(std::sync::atomic::Ordering::Relaxed) {
            std::hint::spin_loop()
        }
    };
    let coeurs = std::thread::available_parallelism().unwrap().get();
    std::thread::scope(|fils| {
        (0..2 * coeurs).for_each(|_| drop(fils.spawn(charge)));
        // Lancée par la commande, sans cgroup : sa mémoire est quand même bornée.
        let bornee = fils.spawn(|| {
            while !fini.load(std::sync::atomic::Ordering::Relaxed) {
                for p in std::fs::read_dir("/proc").unwrap().flatten() {
                    let lire = |f: &str| std::fs::read(p.path().join(f)).unwrap_or_default();
                    let limites = String::from_utf8(lire("limits")).unwrap_or_default();
                    let bornee = limites
                        .lines()
                        .any(|l| l.starts_with("Max data size") && l.contains("402653184"));
                    if bornee && lire("cmdline").ends_with(b"\0__coffre\0") {
                        return true;
                    }
                }
            }
            false
        });
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sans_verrou(&s, &n, &disque)
        }));
        fini.store(true, std::sync::atomic::Ordering::Relaxed);
        r.unwrap();
        assert!(bornee.join().unwrap());
    });
}

fn sans_verrou(s: &Serveur, n: &Neuf, disque: &str) {
    let (bien, dit) = n.remonter(&["--depuis", disque], &[&s.parts[1], &s.parts[2], "autre"]);
    assert!(!bien && dit.contains("Rien n'a changé"), "{dit}");
    let verrous = std::fs::read_dir(s.disque.mnt.join("machine-1-1/locks"));
    assert_eq!(verrous.unwrap().count(), 0);
}
