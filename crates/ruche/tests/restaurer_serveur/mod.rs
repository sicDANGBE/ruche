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

    let (bien, dit) = n.remonter(&depuis, &[&a, &b, &nom]);
    assert!(bien && dit.contains("Démarrez maintenant"), "{dit}");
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
    // Un démon tué net pendant une copie laisse son verrou, périmé après 30 minutes.
    n.arreter();
    let depot = s.disque.mnt.join("machine-1-1");
    restic(&depot, mot.trim(), &["unlock", "--remove-all"]);
    restic(&depot, mot.trim(), &["check", "--read-data"]);
    // Aucune part dans ce que Ruche a écrit.
    for f in ["audit.log", "local.redb", "state/raft.redb"] {
        let b = std::fs::read(n.data().join(f)).unwrap();
        for p in &s.parts {
            assert!(!b.windows(p.len()).any(|w| w == p.as_bytes()), "{f}");
        }
    }
}
