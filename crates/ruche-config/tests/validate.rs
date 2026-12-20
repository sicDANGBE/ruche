use std::path::Path;

use ruche_config::{Diagnostic, EnvValue, HttpMode, Kind, Listen, Object, Probe, Severity, load};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .unwrap()
}

fn load_str(src: &str) -> Result<ruche_config::Loaded, Vec<Diagnostic>> {
    load(Path::new("t.toml"), src)
}

fn codes(d: &[Diagnostic]) -> Vec<&'static str> {
    d.iter().map(|d| d.code).collect()
}

const PIN: &str = "@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn service(extra: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"s\"\nnamespace = \"a/b\"\n\n[image]\nref = \"docker.io/x/y{PIN}\"\n\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n{extra}"
    )
}

const PROBE: &str = "\n[probe]\ntcp = true\nport = 80\n";

#[test]
fn fixtures_load() {
    for f in [
        "n8n.toml",
        "postgres.toml",
        "web.toml",
        "porte-https.toml",
        "porte-tls.toml",
        "envol.toml",
        "namespace.toml",
        "secret.toml",
        "policy.toml",
    ] {
        let l = load(Path::new(f), &fixture(f)).unwrap_or_else(|d| panic!("{f}: {d:#?}"));
        assert!(l.warnings.is_empty(), "{f}: {:#?}", l.warnings);
    }
}

#[test]
fn n8n_fields() {
    let l = load_str(&fixture("n8n.toml")).unwrap();
    let Object::Service(s) = &l.object else {
        panic!()
    };
    assert_eq!(s.resources.cpu.0, 500);
    assert_eq!(s.image.registry, "docker.io");
    assert!(matches!(&s.probe, Probe::Http { path, port: 5678 } if path == "/healthz"));
    assert_eq!(s.probe_timing.interval.as_secs(), 10);
    assert_eq!(s.probe_timing.failures, 3);
    assert!(
        matches!(s.env.get("DB_POSTGRESDB_PASSWORD"), Some(EnvValue::Secret(n)) if n.as_str() == "pg-password")
    );
    assert_eq!(l.object.key().kind, Kind::Service);
    assert_eq!(
        l.object.key().namespace.to_string(),
        "maison/automatisation"
    );
}

#[test]
fn namespace_key_is_full_path() {
    let l = load_str(&fixture("namespace.toml")).unwrap();
    let Object::Namespace(n) = &l.object else {
        panic!()
    };
    assert_eq!(n.path.to_string(), "maison/automatisation");
    assert_eq!(n.tcp_port_quota, 2);
}

#[test]
fn service_without_probe_is_rejected() {
    let d = load_str(&service("")).unwrap_err();
    let d = d.iter().find(|d| d.code == "R0201").unwrap();
    assert!(d.help.as_deref().unwrap().contains("[probe]"));
}

#[test]
fn probe_needs_exactly_one_kind() {
    let d = load_str(&service("\n[probe]\ntcp = true\nhttp = \"/\"\nport = 80\n")).unwrap_err();
    assert!(codes(&d).contains(&"R0202"));
}

#[test]
fn unknown_field_suggests_closest() {
    let src = service(PROBE).replace("memory = ", "memroy = ");
    let d = load_str(&src).unwrap_err();
    let u = d.iter().find(|d| d.code == "R0104").unwrap();
    assert_eq!(u.message, "champ inconnu `memroy` dans [resources]");
    assert_eq!(u.help.as_deref(), Some("vouliez-vous dire `memory` ?"));
    assert_eq!((u.line, u.column), (11, 1));
}

#[test]
fn image_must_be_pinned() {
    let src = service(PROBE).replace(&format!("docker.io/x/y{PIN}"), "nginx:latest");
    let d = load_str(&src).unwrap_err();
    let i = d.iter().find(|d| d.code == "R0210").unwrap();
    assert!(i.help.as_deref().unwrap().contains("@sha256:"));
}

#[test]
fn secret_value_not_in_service() {
    let l = load_str(&service(&format!(
        "{PROBE}\n[env]\nDB_PASSWORD = \"x\"\nHOST = \"h\"\n"
    )))
    .unwrap();
    assert_eq!(codes(&l.warnings), vec!["W0201"]);
    assert_eq!(l.warnings[0].severity, Severity::Warning);
    assert!(
        l.warnings[0]
            .help
            .as_deref()
            .unwrap()
            .contains("{ secret = ")
    );
}

#[test]
fn stateful_detection() {
    let pg = load_str(&fixture("postgres.toml")).unwrap();
    let web = load_str(&fixture("web.toml")).unwrap();
    let (Object::Service(pg), Object::Service(web)) = (&pg.object, &web.object) else {
        panic!()
    };
    assert!(pg.is_stateful());
    assert!(!web.is_stateful());
}

#[test]
fn porte_tls_rejects_chemin() {
    let src = fixture("porte-tls.toml").replace("type = \"tls\"", "type = \"tls\"\nchemin = \"/\"");
    assert!(codes(&load_str(&src).unwrap_err()).contains(&"R0220"));
}

#[test]
fn porte_tls_requires_hote() {
    let src = fixture("porte-tls.toml").replace("hote = \"pg.example.org\"\n", "");
    assert!(codes(&load_str(&src).unwrap_err()).contains(&"R0221"));
}

#[test]
fn porte_https_requires_hote() {
    let src = fixture("porte-https.toml").replace("hote = \"n8n.example.org\"\n", "");
    assert!(codes(&load_str(&src).unwrap_err()).contains(&"R0221"));
}

#[test]
fn porte_http_default_refuse() {
    let l = load_str(&fixture("porte-https.toml")).unwrap();
    let Object::Porte(p) = &l.object else {
        panic!()
    };
    assert!(matches!(
        &p.listen,
        Listen::Https {
            http: HttpMode::Refuse,
            ..
        }
    ));
    let src = fixture("porte-https.toml")
        .replace("chemin = \"/\"", "chemin = \"/\"\nhttp = \"redirection\"");
    let l = load_str(&src).unwrap();
    let Object::Porte(p) = &l.object else {
        panic!()
    };
    assert!(matches!(
        &p.listen,
        Listen::Https {
            http: HttpMode::Redirect,
            ..
        }
    ));
    let src =
        fixture("porte-https.toml").replace("chemin = \"/\"", "chemin = \"/\"\nhttp = \"oui\"");
    assert!(codes(&load_str(&src).unwrap_err()).contains(&"R0224"));
}

#[test]
fn porte_kinds() {
    let l = load_str(&fixture("porte-tls.toml")).unwrap();
    let Object::Porte(p) = &l.object else {
        panic!()
    };
    assert!(
        matches!(&p.listen, Listen::Tls { host, sources, client_cert: true } if host == "pg.example.org" && sources == &["203.0.113.0/24"])
    );
    assert_eq!(p.target.port, 5432);
    assert_eq!(l.object.key().kind, Kind::Porte);
}

#[test]
fn plain_tcp_is_refused() {
    let src = fixture("porte-tls.toml").replace("type = \"tls\"", "type = \"tcp\"");
    let d = load_str(&src).unwrap_err();
    let t = d.iter().find(|d| d.code == "R0223").unwrap();
    assert!(t.help.as_deref().unwrap().contains("tls"));
}

#[test]
fn envol_requires_domains() {
    let src = fixture("envol.toml").replace(
        "domaines = [\"api.openai.com\", \"*.googleapis.com\"]\n",
        "",
    );
    assert!(codes(&load_str(&src).unwrap_err()).contains(&"R0230"));
}

#[test]
fn secret_needs_one_source() {
    let src = fixture("secret.toml").replace("generer = 32", "");
    assert!(codes(&load_str(&src).unwrap_err()).contains(&"R0240"));
    let src = fixture("secret.toml").replace("generer = 32", "valeur = \"x\"");
    let l = load_str(&src).unwrap();
    assert_eq!(codes(&l.warnings), vec!["W0210"]);
}

#[test]
fn unknown_kind_lists_known() {
    let d = load_str("api = \"ruche/v1\"\nkind = \"pod\"\n").unwrap_err();
    let k = d.iter().find(|d| d.code == "R0108").unwrap();
    assert!(k.help.as_deref().unwrap().contains("service"));
}

#[test]
fn collects_all_errors() {
    let src = service("\n[probe]\ntcp = true\nport = 80\ninterval = \"dix\"\n")
        .replace("memory = \"64Mi\"", "memory = \"64 Mo\"")
        .replace("name = \"s\"", "name = \"S\"");
    let d = load_str(&src).unwrap_err();
    assert_eq!(d.len(), 3, "{d:#?}");
}

#[test]
fn no_migrations_yet() {
    assert!(ruche_config::migrations().is_empty());
}

fn service_top(top: &str) -> String {
    service(PROBE).replacen("\n[image]", &format!("{top}\n\n[image]"), 1)
}

#[test]
fn tmpfs_paths_are_parsed() {
    let l = load_str(&service_top(
        "tmpfs = [\"/var/cache/nginx\", \"/var/log/nginx\"]",
    ))
    .unwrap();
    let Object::Service(s) = &l.object else {
        panic!()
    };
    assert_eq!(s.tmpfs, vec!["/var/cache/nginx", "/var/log/nginx"]);
    assert!(!s.is_stateful());
}

#[test]
fn tmpfs_path_must_be_absolute_and_not_root() {
    for bad in ["\"cache\"", "\"/\"", "\"/a/../b\""] {
        let d = load_str(&service_top(&format!("tmpfs = [{bad}]"))).unwrap_err();
        assert_eq!(codes(&d), vec!["R0212"], "{bad}");
    }
}
