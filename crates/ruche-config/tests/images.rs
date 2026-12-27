//! Réglages d'admission : `[images] niveau` et `[image] exceptions`.
use std::path::Path;

use ruche_config::{Diagnostic, Level, Loaded, Object, load};

fn namespace(more: &str) -> Result<Loaded, Vec<Diagnostic>> {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n{more}"
    );
    load(Path::new("n.toml"), &src)
}

fn service(exceptions: &str) -> Result<Loaded, Vec<Diagnostic>> {
    let pin = "0".repeat(64);
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\n[image]\nref = \"docker.io/x/y@sha256:{pin}\"\nexceptions = [{exceptions}]\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n"
    );
    load(Path::new("s.toml"), &src)
}

fn level(l: Loaded) -> Option<Level> {
    match l.object {
        Object::Namespace(n) => n.image_level,
        _ => unreachable!(),
    }
}

#[test]
fn level_is_read_and_absent_stays_absent() {
    assert_eq!(level(namespace("").unwrap()), None);
    let l = |v: &str| level(namespace(&format!("[images]\nniveau = \"{v}\"\n")).unwrap());
    assert_eq!(l("compat"), Some(Level::Compat));
    assert_eq!(l("durci"), Some(Level::Durci));
    assert!(Level::Compat < Level::Durci);
}

#[test]
fn signed_level_is_announced_for_later() {
    for v in ["signe", "signé"] {
        let e = namespace(&format!("[images]\nniveau = \"{v}\"\n")).unwrap_err();
        assert_eq!((e[0].code, e[0].line), ("R0820", 6), "{e:?}");
        assert!(e[0].message.contains("signature"), "{e:?}");
    }
    let e = namespace("[images]\nniveau = \"dur\"\n").unwrap_err();
    assert_eq!(e[0].code, "R0820");
    assert!(e[0].help.as_deref().unwrap().contains("\"durci\""));
}

#[test]
fn exact_exceptions_are_kept() {
    let l = service("\"P10:/usr/lib/python3/test/clef.pem\", \"P2:/bin/su\"").unwrap();
    let Object::Service(s) = l.object else {
        unreachable!()
    };
    assert_eq!(
        s.image_exceptions,
        ["P10:/usr/lib/python3/test/clef.pem", "P2:/bin/su"]
    );
}

#[test]
fn unknown_exception_rule_refused() {
    for (e, why) in [
        ("P12:/x", "règle"),
        ("P8:/bin/sh", "règle"),
        ("/x", "règle"),
        ("P10:", "chemin exact"),
        ("P10:/x/*", "chemin exact"),
        ("P10", "chemin exact"),
    ] {
        let d = service(&format!("\"{e}\"")).unwrap_err();
        assert_eq!((d[0].code, d[0].line), ("R0822", 7), "{e}");
        assert!(d[0].message.contains(why), "{e} : {}", d[0].message);
    }
}

#[test]
fn local_images_have_their_own_registry() {
    let pin = "0".repeat(64);
    let i: ruche_config::ImageRef = format!("local/web@sha256:{pin}").parse().unwrap();
    assert_eq!((&*i.registry, &*i.repository), ("local", "web"));
    // Sans nom, ou avec le nom d'un vrai dépôt, rien ne change.
    let i: ruche_config::ImageRef = format!("local@sha256:{pin}").parse().unwrap();
    assert_eq!(i.registry, "docker.io");
}
