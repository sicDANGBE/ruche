//! Lecture par HTTPS d'un dépôt privé, dans son processus sans droits.

mod support;

use ruche_git::{Contenu, Demande, Lecture, Signature};
use support::Serveur;

const WEB: &str = "kind = \"service\"\nname = \"web\"\nnamespace = \"boutique\"\n";

fn neuf(s: &Serveur, d: Demande) -> Contenu {
    match s.lire(d) {
        Ok(Lecture::Neuf(c)) => *c,
        r => panic!("{r:?}"),
    }
}

#[test]
fn a_private_repository_is_read_and_its_signature_checked() {
    for hachage in ["sha1", "sha256"] {
        let s = Serveur::new(hachage);
        s.ecrire("prod/web.toml", WEB);
        s.ecrire("prod/base/b.toml", WEB);
        s.ecrire("prod/LISEZMOI.md", "rien");
        s.ecrire("essai/autre.toml", "illisible");
        let id = s.commit("Mettre web en service\n\ndétail", Some("alice"));
        let d = || Demande {
            dossier: "prod".into(),
            ..s.demande()
        };
        let c = neuf(&s, d());
        assert_eq!((&c.commit, &c.titre[..]), (&id, "Mettre web en service"));
        assert_eq!(c.auteur, "Alice");
        assert!(matches!(c.signature, Signature::Valide(_)), "{c:?}");
        assert!(c.suit, "rien n'est encore en service");
        let f = c.fichiers.unwrap();
        let noms: Vec<_> = f.iter().map(|f| &f.nom[..]).collect();
        assert_eq!(noms, ["prod/base/b.toml", "prod/web.toml"]);
        assert_eq!(f[1].texte, WEB);

        // Rien de neuf : rien n'est relu.
        let connu = Some(id.clone());
        assert_eq!(s.lire(Demande { connu, ..d() }), Ok(Lecture::Inchange));

        s.commit("par une autre clé", Some("mallory"));
        let c = neuf(&s, d());
        assert!(matches!(c.signature, Signature::Inconnue(_)), "{c:?}");
        s.commit("sans signature", None);
        assert_eq!(neuf(&s, d()).signature, Signature::Absente);
    }
}

#[test]
fn a_rewritten_branch_does_not_follow() {
    let s = Serveur::new("sha1");
    let premier = s.commit("un", None);
    let base = Some(s.commit("deux", None));
    let d = |base: &Option<String>| Demande {
        base: base.clone(),
        ..s.demande()
    };
    s.commit("trois", None);
    assert!(neuf(&s, d(&base)).suit);
    // Loin derrière : l'historique est complété.
    for i in 0..60 {
        s.git(&["commit", "-q", "--allow-empty", "-m", &format!("{i}")]);
    }
    s.commit("loin", None);
    assert!(neuf(&s, d(&base)).suit);

    s.git(&["reset", "-q", "--hard", &premier]);
    s.commit("autre histoire", None);
    assert!(!neuf(&s, d(&base)).suit);
    assert!(neuf(&s, d(&Some(premier))).suit);
}

#[test]
fn refusals_say_what_to_do() {
    let s = Serveur::new("sha1");
    s.commit("un", None);
    let dit = |d: Demande| s.lire(d).unwrap_err();
    let acces = Some("expire".to_owned());
    let e = dit(Demande {
        acces,
        ..s.demande()
    });
    assert!(e.contains("le jeton de `acces` est refusé"), "{e}");
    assert!(!e.contains("expire\""), "{e}");
    let e = dit(Demande {
        acces: None,
        ..s.demande()
    });
    assert!(e.contains("il faut `acces`"), "{e}");
    let branche = "prod".to_owned();
    let e = dit(Demande {
        branche,
        ..s.demande()
    });
    assert!(e.contains("la branche `prod` n'existe pas"), "{e}");
    let url = s.demande().url.replace("equipe", "ancien");
    let e = dit(Demande { url, ..s.demande() });
    assert!(e.contains("url = \"https://ailleurs.fr/app.git\""), "{e}");
    let url = "https://localhost:1/x.git".to_owned();
    let e = dit(Demande { url, ..s.demande() });
    assert!(e.contains("connexion impossible"), "{e}");
}

#[test]
fn files_are_refused_as_a_whole() {
    let s = Serveur::new("sha1");
    let lire = || {
        s.commit("essai", None);
        neuf(&s, s.demande()).fichiers
    };
    s.ecrire("web.toml", WEB);
    std::os::unix::fs::symlink("/etc/passwd", s.copie().join("lien.toml")).unwrap();
    let e = lire().unwrap_err();
    assert!(e.contains("`lien.toml` est un lien"), "{e}");
    std::fs::remove_file(s.copie().join("lien.toml")).unwrap();

    std::fs::write(s.copie().join("b.toml"), b"\xff").unwrap();
    assert!(lire().unwrap_err().contains("UTF-8"));
    s.ecrire("b.toml", &"#".repeat(2 << 20));
    assert!(lire().unwrap_err().contains("b.toml"));
    std::fs::remove_file(s.copie().join("b.toml")).unwrap();
    assert_eq!(lire().unwrap().len(), 1);

    let c = neuf(
        &s,
        Demande {
            dossier: "absent".into(),
            ..s.demande()
        },
    );
    assert!(c.fichiers.unwrap_err().contains("`absent`"));
}

#[test]
fn a_config_takes_its_files_from_the_commit() {
    let s = Serveur::new("sha1");
    let config = |chemin: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"config\"\nname = \"web\"\nnamespace = \"boutique\"\n\n\
             [fichiers]\n\"app.toml\" = {{ depuis = \"{chemin}\" }}\n"
        )
    };
    s.ecrire("prod/web.toml", &config("reglages/app.toml"));
    s.ecrire("prod/reglages/app.toml", "port = 80\n");
    s.commit("un", None);
    let f = neuf(&s, s.demande()).fichiers.unwrap();
    assert_eq!(f.len(), 1, "un réglage n'est pas un objet : {f:?}");
    assert!(f[0].texte.contains("port = 80"), "{f:?}");

    s.ecrire("prod/web.toml", &config("absent.toml"));
    s.commit("deux", None);
    let e = neuf(&s, s.demande()).fichiers.unwrap_err();
    assert!(e.contains("prod/absent.toml"), "{e}");
}
