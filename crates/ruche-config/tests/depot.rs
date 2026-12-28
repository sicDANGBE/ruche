//! Objet `depot`.

use std::path::Path;

use ruche_config::{DepotSpec, Object, load};

const CLE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";

fn lire(corps: &str) -> Result<DepotSpec, Vec<String>> {
    let t = format!(
        "api = \"ruche/v1\"\nkind = \"depot\"\nname = \"maison\"\nnamespace = \"plateforme\"\n{corps}"
    );
    match load(Path::new("t.toml"), &t) {
        Ok(l) => match l.object {
            Object::Depot(d) => Ok(d),
            o => panic!("{o:?}"),
        },
        Err(d) => Err(d
            .iter()
            .map(|d| format!("{} {}", d.code, d.message))
            .collect()),
    }
}

const URL: &str = "url = \"https://gitlab.com/exemple/maison.git\"\n";

#[test]
fn a_short_file_has_safe_defaults() {
    let d = lire(&format!("{URL}namespaces = [\"perso/videotheque\"]\n")).unwrap();
    assert_eq!((d.branche.as_str(), d.dossier.as_str()), ("main", ""));
    assert!(d.signatures.is_empty() && !d.retirer && d.acces.is_none());
    let d = lire(&format!(
        "{URL}namespaces = [\"a\"]\ndossier = \"/ruche/maison/\"\nsignatures = [\"{CLE} moi@pc\"]\n"
    ))
    .unwrap();
    assert_eq!(d.dossier, "ruche/maison");
    assert_eq!(d.signatures[0].to_string(), CLE);
}

#[test]
fn addresses_that_leak_or_lie_are_refused() {
    for url in [
        "http://gitlab.com/a/b.git",
        "git@gitlab.com:a/b.git",
        "https://moi:jeton@gitlab.com/a/b.git",
        "https://gitlab.com",
        "https:///a",
        "https://gitlab.com/a/b.git?token=x",
        "file:///etc",
    ] {
        let e = lire(&format!("url = \"{url}\"\nnamespaces = [\"a\"]\n")).unwrap_err();
        assert!(e.len() == 1 && e[0].starts_with("R1900"), "{url} : {e:?}");
    }
}

#[test]
fn it_never_writes_everywhere() {
    for (corps, attendu) in [
        ("namespaces = [\"plateforme\"]\n", "R1900"),
        ("namespaces = []\n", "R1900"),
        ("namespaces = [\"a\"]\ndossier = \"../b\"\n", "R1900"),
        ("namespaces = [\"a\"]\nbranche = \"a..b\"\n", "R1900"),
        ("namespaces = [\"a\"]\nbranche = \"-x\"\n", "R1900"),
        (
            "namespaces = [\"a\"]\nsignatures = [\"ssh-rsa AAAA\"]\n",
            "R1900",
        ),
        ("", "R0"),
    ] {
        let e = lire(&format!("{URL}{corps}")).unwrap_err();
        assert!(e.len() == 1 && e[0].starts_with(attendu), "{corps} : {e:?}");
    }
}
