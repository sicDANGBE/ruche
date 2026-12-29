//! Ce que tout support doit faire, quel qu'il soit.

use std::io::ErrorKind;
use std::time::{Duration, SystemTime};

use ruche_coffre::Support;

fn liste(s: &dyn Support, dossier: &str) -> Vec<(String, u64)> {
    let mut l = s.lister(dossier).unwrap();
    l.sort();
    l
}

/// Passe tout le contrat sur un support vide.
pub fn passer(s: &dyn Support) {
    // Écrire, relire, remplacer.
    let nom = "data/ab/abcd";
    s.ecrire(nom, b"premier").unwrap();
    s.ecrire(nom, b"0123456789").unwrap();
    assert_eq!(s.lire_tout(nom, 10).unwrap(), b"0123456789");
    let e = s.lire_tout(nom, 9).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::FileTooLarge);
    let e = s.lire_tout("data/ab/absent", 9).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
    s.ecrire("vide", b"").unwrap();
    assert_eq!(s.lire_tout("vide", 0).unwrap(), b"");

    // Une plage est rendue entière, ou pas du tout.
    assert_eq!(s.lire(nom, 2, 3).unwrap(), b"234");
    assert_eq!(s.lire(nom, 0, 10).unwrap(), b"0123456789");
    assert_eq!(s.lire(nom, 10, 0).unwrap(), b"");
    for (debut, taille) in [(8, 3), (10, 1), (11, 0), (u64::MAX, 1), (0, usize::MAX)] {
        let e = s.lire(nom, debut, taille).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UnexpectedEof, "{debut} {taille}");
    }
    let e = s.lire("absent", 0, 1).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);

    // Neuf : jamais par-dessus, et un seul gagnant.
    let e = s.ecrire_neuf(nom, b"x").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    assert_eq!(s.lire_tout(nom, 10).unwrap(), b"0123456789");
    let gagnants: Vec<u8> = std::thread::scope(|t| {
        let tous: Vec<_> = (0..8u8)
            .map(|n| t.spawn(move || (n, s.ecrire_neuf("config", &[n]))))
            .collect();
        let finis = tous.into_iter().map(|f| f.join().unwrap());
        finis
            .filter_map(|(n, r)| match r {
                Ok(()) => Some(n),
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::AlreadyExists, "{e}");
                    None
                }
            })
            .collect()
    });
    assert_eq!(gagnants.len(), 1);
    assert_eq!(s.lire_tout("config", 1).unwrap(), gagnants);

    // Lister : sous-dossiers compris, sans les voisins de nom.
    for n in 0..5 {
        s.ecrire(&format!("data/c{n}/c{n}"), &[0; 3]).unwrap();
    }
    s.ecrire("database/x", b"x").unwrap();
    let mut voulu = vec![("ab/abcd".to_owned(), 10)];
    voulu.extend((0..5).map(|n| (format!("c{n}/c{n}"), 3)));
    assert_eq!(liste(s, "data"), voulu);
    assert_eq!(liste(s, "absent"), []);

    // La date est celle de l'écriture.
    let age = SystemTime::now().duration_since(s.date(nom).unwrap());
    assert!(age.unwrap_or_default() < Duration::from_secs(120));
    assert_eq!(s.date("absent").unwrap_err().kind(), ErrorKind::NotFound);

    // Déplacer : le contenu suit, et remplace.
    let vers = "corbeille/2026-12-28/data/ab/abcd";
    s.ecrire(vers, b"ancien").unwrap();
    s.deplacer(nom, vers).unwrap();
    assert_eq!(s.lire_tout(vers, 10).unwrap(), b"0123456789");
    let e = s.lire_tout(nom, 10).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert_eq!(liste(s, "data").len(), 5);
    let e = s.deplacer(nom, vers).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert_eq!(s.lire_tout(vers, 10).unwrap(), b"0123456789");
    // Sur lui-même : surtout ne rien perdre.
    s.deplacer(vers, vers).unwrap();
    assert_eq!(s.lire_tout(vers, 10).unwrap(), b"0123456789");
    let e = s.deplacer("absent", "absent").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);

    s.effacer(vers).unwrap();
    s.effacer_vides("corbeille").unwrap();
    assert_eq!(liste(s, "corbeille"), []);
    s.nettoyer().unwrap();

    // Aucun nom ne sort du dépôt.
    for faux in ["", "../dehors", "/etc/passwd", "data/../../dehors", "."] {
        let e = [
            s.ecrire(faux, b"x").unwrap_err(),
            s.ecrire_neuf(faux, b"x").unwrap_err(),
            s.lire(faux, 0, 1).unwrap_err(),
            s.lire_tout(faux, 1).unwrap_err(),
            s.lister(faux).unwrap_err(),
            s.date(faux).unwrap_err(),
            s.effacer(faux).unwrap_err(),
            s.deplacer(faux, "x").unwrap_err(),
            s.deplacer("config", faux).unwrap_err(),
        ];
        assert!(
            e.iter().all(|e| e.kind() == ErrorKind::InvalidInput),
            "{faux} {e:?}"
        );
    }
    assert_eq!(s.lire_tout("config", 1).unwrap(), gagnants);
}
