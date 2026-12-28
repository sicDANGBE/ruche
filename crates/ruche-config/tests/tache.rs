//! Lecture et contrôle de l'objet `tache`.

use std::path::Path;
use std::time::Duration;

use ruche_config::{Diagnostic, Jour, Kind, Object, Quand, TacheSpec, load, niveau};

const RESTE: &str = r#"command = ["/bin/nettoyer"]
[image]
ref = "docker.io/library/busybox@sha256:0000000000000000000000000000000000000000000000000000000000000000"
[resources]
cpu = "100m"
memory = "64Mi"
"#;

fn lire(tete: &str, horaire: &str) -> Result<Object, Vec<Diagnostic>> {
    let t = format!(
        "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"nettoyage\"\nnamespace = \"maison/site\"\n{tete}{RESTE}{horaire}"
    );
    load(Path::new("t.toml"), &t).map(|l| l.object)
}

fn tache(horaire: &str) -> TacheSpec {
    match lire("", horaire).unwrap() {
        Object::Tache(t) => t,
        o => panic!("{o:?}"),
    }
}

/// Codes d'erreur de cet horaire.
fn refus(horaire: &str) -> Vec<&'static str> {
    let e = lire("", horaire).unwrap_err();
    assert!(e.iter().all(|d| d.help.is_some()), "{e:#?}");
    e.iter().map(|d| d.code).collect()
}

#[test]
fn a_task_has_a_time_and_a_program() {
    let t = tache(
        "[horaire]\nheure = \"03:05\"\njours = [\"lundi\", \"jeudi\"]\nfuseau = \"Europe/Paris\"\nrattrapage = \"2h\"\nduree_max = \"30m\"\n",
    );
    assert_eq!(
        t.horaire.quand,
        Quand::Heure {
            heure: 3,
            minute: 5,
            jours: vec![Jour::Lundi, Jour::Jeudi],
            fuseau: "Europe/Paris".into()
        }
    );
    assert_eq!(t.horaire.rattrapage, Duration::from_secs(7200));
    assert_eq!(t.horaire.duree_max, Duration::from_secs(1800));
    assert_eq!(
        t.programme.command.as_deref(),
        Some(&["/bin/nettoyer".to_owned()][..])
    );
    let o = Object::Tache(t);
    assert_eq!(o.key().to_string(), "tache/maison/site/nettoyage");
    assert_eq!(o.key().kind, Kind::Tache);
    assert_eq!(
        niveau::requis(&o).map(|n| (n.champ, n.niveau)),
        Some(("tache", 2))
    );
}

#[test]
fn a_period_needs_no_time_zone() {
    let t = tache("[horaire]\ntoutes_les = \"15m\"\n");
    assert_eq!(t.horaire.quand, Quand::ToutesLes(Duration::from_secs(900)));
    assert_eq!(t.horaire.rattrapage, Duration::ZERO);
    assert_eq!(t.horaire.duree_max, Duration::from_secs(3600));
}

#[test]
fn an_unclear_time_is_refused() {
    let avec = |l: &str| refus(&format!("[horaire]\n{l}\n"));
    assert_eq!(refus(""), ["R0106"], "sans horaire");
    assert_eq!(
        avec("rattrapage = \"1h\""),
        ["R0270"],
        "ni heure ni période"
    );
    assert_eq!(
        avec("heure = \"03:00\"\nfuseau = \"UTC\"\ntoutes_les = \"1h\""),
        ["R0270"],
        "les deux"
    );
    assert_eq!(avec("heure = \"03:00\""), ["R0106"], "sans fuseau");
    for h in ["3h", "24:00", "03:60", "3:00", "03:00:00", ""] {
        assert_eq!(
            avec(&format!("heure = \"{h}\"\nfuseau = \"UTC\"")),
            ["R0271"],
            "{h}"
        );
    }
    assert_eq!(
        avec("heure = \"03:00\"\nfuseau = \"Europe/Pari\""),
        ["R0272"]
    );
    assert_eq!(
        avec("heure = \"03:00\"\nfuseau = \"UTC\"\njours = [\"lundis\"]"),
        ["R0273"]
    );
    assert_eq!(
        avec("heure = \"03:00\"\nfuseau = \"UTC\"\njours = []"),
        ["R0273"]
    );
    assert_eq!(avec("toutes_les = \"1h\"\njours = [\"lundi\"]"), ["R0270"]);
    assert_eq!(avec("toutes_les = \"30s\""), ["R0274"]);
    assert_eq!(avec("toutes_les = \"169h\""), ["R0274"]);
    assert_eq!(avec("toutes_les = \"1h\"\nduree_max = \"0s\""), ["R0274"]);
}

#[test]
fn what_makes_a_service_is_refused() {
    for l in [
        "ports = [80]\n",
        "copies = 2\n",
        "export = true\n",
        "trace = \"autorise\"\n",
    ] {
        let e = lire(l, "[horaire]\ntoutes_les = \"1h\"\n").unwrap_err();
        assert_eq!(e[0].code, "R0104", "{l}");
    }
    let e = lire(
        "",
        "[horaire]\ntoutes_les = \"1h\"\n[probe]\ntcp = true\nport = 1\n",
    )
    .unwrap_err();
    assert_eq!(e[0].code, "R0104");
}
