//! Deux machines, chacune avec ses services et son disque par défaut.

use super::*;

fn disque(m: &Machine, nom: &str, dossier: &Path) {
    disque_sur(m, nom, &mon_nom(m), dossier);
}

/// Refusé tant que la version des autres n'est pas connue.
pub(super) fn disque_sur(m: &Machine, nom: &str, machine: &str, dossier: &Path) {
    let f = m.data.with_extension("toml");
    let toml = format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"{}\"\nusage = \"sauvegarde\"\ndefaut = true\n",
        dossier.display()
    );
    std::fs::write(&f, toml).unwrap();
    jusqua("disque déclaré", || {
        let o = m.commande().args(["apply", "-f"]).arg(&f).output();
        o.unwrap().status.success()
    });
}

/// Écrit un fichier dans le volume `donnees` de ce service, sur cette machine.
pub(super) fn garnir(m: &Machine, service: &str, texte: &str) {
    let v = m.data.join(format!("volumes/maison_{service}/donnees"));
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("page"), texte).unwrap();
}

fn avis(m: &Machine, service: &str) -> String {
    let e = etat(m);
    let s = e["services"].as_array().unwrap().iter();
    let s = s.clone().find(|s| s["nom"] == service).unwrap();
    s["avertissements"].to_string()
}

/// Déclare, et rend ce que Ruche en dit.
pub(super) fn declarer(m: &Machine, toml: &str) -> String {
    let f = m.data.with_extension("toml");
    std::fs::write(&f, toml).unwrap();
    let o = m.commande().args(["apply", "-f"]).arg(&f).output().unwrap();
    bon(&o) + &err(&o)
}

pub(super) const DONNEES: &str = "[volumes.donnees]\npath = \"/d\"\n";

#[test]
fn each_machine_copies_its_own_services_to_its_own_disk() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let [da, db] = [(); 2].map(|()| tempfile::tempdir_in("/dev/shm").unwrap());
    let (a, b) = duo(&d.path());
    relier(&[&a, &b], &["b"]);
    let nom = mon_nom(&a);
    a.appliquer(MAISON);
    disque(&a, "chez-a", da.path());
    // Seul disque pour l'instant : il ne garde rien de ce qui tourne sur « b ».
    let dit = declarer(&a, &service("base", Some("b"), DONNEES));
    assert!(dit.contains("aucune sauvegarde"), "{dit}");
    assert!(avis(&a, "base").contains("aucune sauvegarde"));
    jusqua("b l'apprend", || est_sur(&b, "base", "b"));
    disque(&b, "chez-b", db.path());
    jusqua("a l'apprend", || !avis(&a, "base").contains("aucune"));
    let dit = declarer(&a, &service("web", None, DONNEES));
    assert!(!dit.contains("aucune sauvegarde"), "{dit}");
    garnir(&a, "web", "de a");
    garnir(&b, "base", "de b");
    bon(&avec_parts(&a, &["unlock"], &a));
    bon(&avec_parts(&b, &["unlock"], &a));

    // Chacune les siens ; ceux de l'autre sont nommés, sans que ce soit un échec.
    let copies = |d: &Path, n: u32| d.join(format!("machine-{n}-1/snapshots"));
    let combien = |d: &Path, n: u32| std::fs::read_dir(copies(d, n)).unwrap().count();
    let dit = a.ok(&["sauvegarde", "lancer"]);
    assert!(dit.contains("✓ maison/web → chez-a"), "{dit}");
    assert!(!dit.contains("✗") && !dit.contains("base →"), "{dit}");
    assert!(dit.contains("↳ sur « b » : maison/base"), "{dit}");
    assert!(combien(da.path(), 1) >= 2 && !copies(db.path(), 1).exists());
    let dit = b.ok(&["sauvegarde", "lancer", "-n", "maison"]);
    assert!(dit.contains("✓ maison/base → chez-b"), "{dit}");
    assert!(
        dit.contains(&format!("↳ sur « {nom} » : maison/web")),
        "{dit}"
    );
    assert_eq!(combien(db.path(), 2), 1);
    let t = a.ok(&["sauvegarde"]);
    // Rien d'autre à dire que : tout est sur la même machine.
    let soucis: Vec<_> = t.lines().filter(|l| l.contains('⚠')).collect();
    assert!(t.contains("↳ sur « b »") && soucis.len() == 1, "{t}");
    assert!(soucis[0].contains("(W1683) : maison/web :"), "{t}");

    // Rien à copier ici, mais tout l'est ailleurs : pas un échec.
    a.appliquer(&MAISON.replace("\"maison\"", "\"cave\""));
    let cave = service("seul", Some("b"), DONNEES).replace("\"maison\"", "\"cave\"");
    a.appliquer(&cave);
    let dit = a.ok(&["sauvegarde", "lancer", "-n", "cave"]);
    assert!(dit.contains("↳ sur « b » : cave/seul"), "{dit}");

    // Où lancer ce qui ne se fait que là-bas.
    for args in [
        &["restaurer", "base", "-n", "maison"][..],
        &["sauvegarde", "lister", "base", "-n", "maison"],
        &["sauvegarde", "lancer", "base", "-n", "maison"],
    ] {
        let o = a.ruche(args);
        refuse(&o, "R1529");
        assert!(err(&o).contains("tourne sur b"), "{}", err(&o));
    }
    let dit = b.ok(&["sauvegarde", "lister", "base", "-n", "maison"]);
    assert!(dit.contains("chez-b") && !dit.contains("chez-a"), "{dit}");

    // Un disque d'une autre machine du cluster, nommé exprès, sert. D'une machine
    // inconnue : dit à la déclaration.
    disque_sur(&a, "perdu", "partie", Path::new("/mnt/perdu"));
    let vers = |d: &str| format!("{DONNEES}[sauvegarde]\nvers = [\"{d}\"]\n");
    let dit = declarer(&a, &service("base", Some("b"), &vers("chez-a")));
    assert!(!dit.contains("W0248"), "{dit}");
    assert!(
        dit.contains("W0252") && dit.contains("disque accepter chez-a"),
        "{dit}"
    );
    let dit = declarer(&a, &service("web", None, &vers("perdu")));
    assert!(dit.contains("W0248") && dit.contains("perdu"), "{dit}");
}

/// Un témoin n'a aucune clé de copie : ce qu'il porte n'est pas sauvegardé, et
/// Ruche le dit partout.
#[test]
fn what_a_witness_carries_is_said_not_saved() {
    let d = tempfile::tempdir().unwrap();
    let dd = tempfile::tempdir_in("/dev/shm").unwrap();
    let (a, b) = duo(d.path());
    a.ok(&["node", "add", "ionos", &b.carte(&[]), "--temoin"]);
    b.ok(&["join", &a.carte(&[])]);
    jusqua("cluster relié", || {
        a.presentes() == 2 && b.presentes() == 2
    });
    a.appliquer(MAISON);
    disque(&a, "chez-a", dd.path());
    disque_sur(&a, "chez-lui", "ionos", dd.path());
    let dit = declarer(&a, &service("cache", Some("ionos"), DONNEES));
    assert!(dit.contains("W0245") && dit.contains("témoin"), "{dit}");
    let dit = avis(&a, "cache");
    assert!(
        dit.contains("pas sauvegardé") && dit.contains("témoin"),
        "{dit}"
    );
    bon(&avec_parts(&a, &["unlock"], &a));
    let dit = a.ok(&["sauvegarde", "lancer"]);
    assert!(
        dit.contains("↳ sur « ionos » : maison/cache") && dit.contains("témoin"),
        "{dit}"
    );
    for args in [
        &["restaurer", "cache", "-n", "maison"][..],
        &["sauvegarde", "lancer", "cache", "-n", "maison"],
    ] {
        let o = a.ruche(args);
        refuse(&o, "R1724");
        assert!(err(&o).contains("témoin"), "{}", err(&o));
    }
    // Aucune clé de copie n'est faite pour lui, ni remise.
    refuse(
        &avec_parts(&a, &["sauvegarde", "cle", "--machine", "ionos"], &a),
        "R1719",
    );
    let o = b.ruche(&["sauvegarde", "lancer"]);
    refuse(&o, "R1724");
    assert!(err(&o).contains("témoin"), "{}", err(&o));
    assert!(!dd.path().join("machine-2-1").exists());
}

/// Un dossier entier passe les mêmes contrôles qu'un objet seul, sur l'état qu'il
/// donnerait.
#[test]
fn a_folder_follows_the_rules_of_disks() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    relier(&[&a, &b], &["b"]);
    let nom = mon_nom(&a);
    let dossier = d.path().join("maison");
    let disque = |nom: &str, machine: &str, defaut: bool| {
        format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"/mnt/{nom}\"\nusage = \"sauvegarde\"\ndefaut = {defaut}\n"
        )
    };
    let envoyer = |fichiers: &[String]| {
        let _ = std::fs::remove_dir_all(&dossier);
        std::fs::create_dir(&dossier).unwrap();
        for (i, t) in fichiers.iter().enumerate() {
            std::fs::write(dossier.join(format!("{i}.toml")), t).unwrap();
        }
        let mut c = a.commande();
        c.args(["apply", "--ensemble", "maison", "--retirer", "-f"]);
        let o = c.arg(&dossier).output().unwrap();
        (o.status.success(), err(&o))
    };
    let vers = |d: &str| format!("{DONNEES}[sauvegarde]\nvers = [\"{d}\"]\n");
    let web = service("web", None, &vers("chez-a"));
    // La version des autres peut ne pas être encore connue.
    jusqua("premier dossier", || envoyer(&[MAISON.into()]).0);

    let (bien, dit) = envoyer(&[web.clone(), MAISON.into()]);
    assert!(!bien && dit.contains("error[R1706]"), "{dit}");
    let deux = [disque("chez-a", &nom, true), disque("usb", &nom, true)];
    let (bien, dit) = envoyer(&[&deux[..], &[MAISON.into()]].concat());
    assert!(!bien && dit.contains("error[R1707]"), "{dit}");

    // Le service avant son disque, et un disque par défaut sur chaque machine.
    let loin = disque("chez-b", "b", true);
    let bon = [web.clone(), deux[0].clone(), loin.clone(), MAISON.into()];
    let (bien, dit) = envoyer(&bon);
    assert!(bien && !dit.contains("W024"), "{dit}");

    // Le défaut passe d'un disque à l'autre dans le même envoi.
    let echange = [
        web.clone(),
        disque("chez-a", &nom, false),
        deux[1].clone(),
        loin.clone(),
        MAISON.into(),
    ];
    let (bien, dit) = envoyer(&echange);
    assert!(bien, "{dit}");

    let ailleurs = [
        service("web", None, &vers("chez-c")),
        echange[1].clone(),
        disque("chez-c", "partie", false),
        MAISON.into(),
    ];
    let (bien, dit) = envoyer(&ailleurs);
    assert!(
        bien && dit.contains("W0248") && dit.contains("chez-c"),
        "{dit}"
    );
    // Retiré alors qu'il est encore cité.
    let (bien, dit) = envoyer(&[ailleurs[0].clone(), MAISON.into()]);
    assert!(!bien && dit.contains("R1708"), "{dit}");
}
