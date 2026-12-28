//! Plusieurs objets écrits d'un coup, et l'ensemble auquel ils appartiennent.

use std::path::Path;

use ruche_config::{Object, ObjectKey};
use ruche_core::Name;
use ruche_state::{Applied, Bus, Command, Store, ensemble};

fn objet(nom: &str, valeur: &str) -> Object {
    let t = format!(
        "api = \"ruche/v1\"\nkind = \"config\"\nname = \"{nom}\"\nnamespace = \"a/x\"\n[valeurs]\nA = \"{valeur}\"\n"
    );
    ruche_config::load(Path::new("t.toml"), &t).unwrap().object
}

fn nom(s: &str) -> Name {
    s.parse().unwrap()
}

/// Dépose `objets` dans l'ensemble « maison » et retire `retires`.
fn lot(attendu: u64, objets: &[Object], retires: &[ObjectKey]) -> Command {
    let blobs = objets
        .iter()
        .map(|o| ensemble::donner(&o.key(), &nom("maison")));
    Command::Lot {
        attendu,
        blobs: blobs.collect(),
        objets: objets.to_vec(),
        retires: retires.to_vec(),
    }
}

#[test]
fn a_batch_is_whole_or_nothing() {
    let mut s = Store::new(Bus::new(16));
    s.apply(Command::Put(Box::new(objet("vieux", "1"))));
    let (un, deux, vieux) = (
        objet("un", "1"),
        objet("deux", "1"),
        objet("vieux", "1").key(),
    );
    let tout = lot(1, &[un.clone(), deux.clone()], std::slice::from_ref(&vieux));

    // Un autre a écrit entre-temps.
    s.apply(Command::Put(Box::new(objet("autre", "1"))));
    let avant = s.empreinte();
    assert_eq!(s.apply(tout), Applied::Perime { revision: 2 });
    assert_eq!(s.empreinte(), avant, "rien n'a changé");

    let tout = lot(2, &[un.clone(), deux.clone()], std::slice::from_ref(&vieux));
    assert_eq!(s.apply(tout), Applied::Lot { revision: 3 });
    assert!(s.get(&vieux).is_none());
    for o in [&un, &deux] {
        assert_eq!(s.get(&o.key()).unwrap().revision, 3);
    }
    let membres = ensemble::membres(&s, &nom("maison"));
    assert_eq!(membres, [deux.key(), un.key()]);

    // Sans objet changé, l'appartenance compte quand même pour un changement.
    let prise = Command::Lot {
        attendu: 3,
        objets: vec![],
        retires: vec![],
        blobs: vec![ensemble::donner(&un.key(), &nom("jardin"))],
    };
    assert_eq!(s.apply(prise), Applied::Lot { revision: 4 });
    assert_eq!(ensemble::de(&s, &un.key()), Some(nom("jardin")));
    assert_eq!(ensemble::membres(&s, &nom("maison")), [deux.key()]);
}

/// Un objet refait à la main n'est plus à l'ensemble de l'ancien.
#[test]
fn a_deleted_object_leaves_its_set() {
    let mut s = Store::new(Bus::new(16));
    let un = objet("un", "1");
    s.apply(lot(0, std::slice::from_ref(&un), &[]));
    s.apply(Command::Delete(un.key()));
    s.apply(Command::Put(Box::new(un.clone())));
    assert_eq!(ensemble::de(&s, &un.key()), None);

    s.apply(lot(3, std::slice::from_ref(&un), &[]));
    s.apply(lot(4, &[], &[un.key()]));
    s.apply(Command::Put(Box::new(un.clone())));
    assert_eq!(ensemble::de(&s, &un.key()), None);
}

/// Les abonnés voient chaque objet, et la copie d'essai ne les prévient pas.
#[test]
fn every_object_is_announced_but_a_trial_is_silent() {
    let bus = Bus::new(16);
    let mut s = Store::new(bus.clone());
    let mut vu = bus.subscribe(ruche_state::NamespaceFilter::All);
    let tout = lot(0, &[objet("un", "1"), objet("deux", "1")], &[]);
    let mut essai = s.copie();
    essai.essayer(tout.clone());
    assert_eq!((essai.revision(), s.revision()), (1, 0));
    s.apply(tout);
    let mut noms = vec![];
    while let Some(e) = futures::FutureExt::now_or_never(vu.recv()) {
        let ruche_state::Event::Changed { key, revision: 1 } = e else {
            panic!("{e:?}")
        };
        noms.push(key.name.to_string());
    }
    assert_eq!(noms, ["un", "deux"]);
}

#[test]
fn a_deleted_repository_forgets_its_commits() {
    use ruche_state::depot::{self, Accepte, Applique, Etat, Pause, Suivi};
    let t = "api = \"ruche/v1\"\nkind = \"depot\"\nname = \"maison\"\nnamespace = \"plateforme\"\nurl = \"https://h.test/a.git\"\nnamespaces = [\"a/x\"]\n";
    let o = ruche_config::load(Path::new("t.toml"), t).unwrap().object;
    let mut s = Store::new(Bus::new(16));
    let n = nom("maison");
    s.apply(Command::Put(Box::new(o.clone())));
    let applique = Applique {
        commit: "abc".into(),
        titre: "premier".into(),
        par: "alice".into(),
        le: 1,
        source: "x".into(),
    };
    let r = s.apply(Command::Lot {
        attendu: 1,
        objets: vec![],
        retires: vec![],
        blobs: depot::noter_applique(&n, &applique).into(),
    });
    assert_eq!(r, Applied::Lot { revision: 2 });
    let suivi = Suivi {
        etat: Etat::AJour,
        vu: None,
        raison: None,
        objets: vec![],
        corrige: None,
        en_trop: vec![],
    };
    let accepte = Accepte {
        commit: "abc".into(),
        par: "alice".into(),
    };
    s.apply(suivi.ecriture(&n));
    s.apply(accepte.ecriture(&n));
    let pause = Pause {
        par: "alice".into(),
        le: 1,
    };
    s.apply(depot::suspendre(&n, Some(&pause)));
    assert_eq!(depot::pause(&s, &n).as_ref(), Some(&pause));
    s.apply(depot::suspendre(&n, None));
    assert_eq!(depot::pause(&s, &n), None);
    s.apply(depot::suspendre(&n, Some(&pause)));
    for key in ["depot/maison/futur", "depot/maison-2/suivi"] {
        s.apply(Command::PutBlob {
            key: key.into(),
            value: vec![1],
        });
    }
    s.apply(Command::Put(Box::new(o.clone())));
    assert_eq!(depot::applique(&s, &n), Some(applique));
    assert_eq!(depot::suivi(&s, &n), Some(suivi));
    assert_eq!(depot::accepte(&s, &n), Some(accepte));

    s.apply(Command::Delete(o.key()));
    assert_eq!(depot::applique(&s, &n), None);
    assert_eq!(depot::suivi(&s, &n), None);
    assert_eq!(depot::accepte(&s, &n), None);
    assert_eq!(depot::pause(&s, &n), None);
    assert_eq!(s.blob("depot/maison/futur"), None);
    assert!(s.blob("depot/maison-2/suivi").is_some());
}
