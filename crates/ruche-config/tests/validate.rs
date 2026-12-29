use std::collections::BTreeMap;
use std::path::Path;

use ruche_config::{
    ConfigSpec, Diagnostic, EnvValue, Genre, HttpMode, Kind, Lieu, Listen, Object, Probe, Severity,
    UsageDisque, load,
};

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
        // Les exemples du jalon 1 passent des secrets par l'environnement.
        let autres: Vec<_> = l.warnings.iter().filter(|w| w.code != "W0202").collect();
        assert!(autres.is_empty(), "{f}: {autres:#?}");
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

#[test]
fn tmpfs_size_is_read_and_fits_the_service_memory() {
    let l = load_str(&service_top(
        "tmpfs = [\"/a\", { path = \"/b\", size = \"50Mi\" }, { path = \"/c\" }]",
    ))
    .unwrap();
    let Object::Service(s) = &l.object else {
        panic!()
    };
    assert_eq!(s.tmpfs, ["/a", "/b", "/c"]);
    let sizes: Vec<_> = s
        .tmpfs_sizes
        .iter()
        .map(|(p, m)| (p.as_str(), m.0))
        .collect();
    assert_eq!(sizes, [("/b", 50 << 20)]);
    for (bad, code) in [
        ("{ path = \"/b\", size = \"1Ti\" }", "R0213"),
        ("{ path = \"b\", size = \"1Mi\" }", "R0212"),
        ("{ size = \"1Mi\" }", "R0106"),
        ("{ path = \"/b\", taille = \"1Mi\" }", "R0104"),
        ("3", "R0107"),
    ] {
        let d = load_str(&service_top(&format!("tmpfs = [{bad}]"))).unwrap_err();
        assert_eq!(codes(&d), [code], "{bad}");
    }
}

#[test]
fn volume_size_without_unit_is_refused() {
    let with = |size: &str| {
        load_str(&format!(
            "{}\n[volumes.data]\npath = \"/data\"\nsize = \"{size}\"\n",
            service_top("")
        ))
    };
    assert_eq!(codes(&with("5").unwrap_err()), ["R0214"]);
    assert!(with("1Mi").is_ok());
}

const SECRETS: &str = "\n[secrets]\ndb-url = \"/run/secrets/db\"\n";

#[test]
fn secret_files_and_trace_are_read() {
    let l = load_str(&service(&format!("{PROBE}{SECRETS}"))).unwrap();
    assert!(l.warnings.is_empty(), "{:?}", l.warnings);
    let Object::Service(s) = &l.object else {
        panic!()
    };
    assert_eq!(
        s.secret_files[&"db-url".parse().unwrap()],
        "/run/secrets/db"
    );
    assert!(!s.trace, "refusé par défaut");
    for (v, want) in [("autorise", true), ("refuse", false)] {
        let src = service(PROBE).replace("[image]", &format!("trace = \"{v}\"\n[image]"));
        let Object::Service(s) = load_str(&src).unwrap().object else {
            panic!()
        };
        assert_eq!(s.trace, want);
    }
    let src = service(PROBE).replace("[image]", "trace = \"oui\"\n[image]");
    assert_eq!(codes(&load_str(&src).unwrap_err()), ["R0206"]);
}

#[test]
fn secret_file_must_live_under_run_secrets() {
    for p in [
        "/etc/db",
        "/run/secrets/../x",
        "/run/secrets",
        "/run/secrets/",
        "/run/secrets/.",
        "/run/secrets/a/b",
        "/run/secrets//a",
        "run/secrets/a",
        "/run/secrets/a\\u0000b",
    ] {
        let src = service(&format!("{PROBE}\n[secrets]\ndb = \"{p}\"\n"));
        let d = load_str(&src).unwrap_err();
        assert_eq!(codes(&d), ["R0204"], "{p}");
        assert!(d[0].help.as_deref().unwrap().contains("/run/secrets/db"));
    }
    let twice = service(&format!(
        "{PROBE}\n[secrets]\na = \"/run/secrets/x\"\nb = \"/run/secrets/x\"\n"
    ));
    assert_eq!(codes(&load_str(&twice).unwrap_err()), ["R0204"]);
}

#[test]
fn secret_in_env_suggests_file() {
    let src = service(&format!(
        "{PROBE}\n[env]\nDB_PASSWORD = {{ secret = \"pg\" }}\n"
    ));
    let l = load_str(&src).unwrap();
    assert_eq!(codes(&l.warnings), ["W0202"]);
    let help = l.warnings[0].help.as_deref().unwrap();
    assert!(help.contains("[secrets]"), "{help}");
    assert!(help.contains("pg = \"/run/secrets/pg\""), "{help}");
}

fn secret(extra: &str) -> String {
    format!("api = \"ruche/v1\"\nkind = \"secret\"\nname = \"s\"\nnamespace = \"a/b\"\n{extra}")
}

#[test]
fn debug_secret_names_what_it_replaces() {
    let src = secret("generer = 32\nusage = \"debug\"\nremplace = \"db-url\"\n");
    let Object::Secret(s) = load_str(&src).unwrap().object else {
        panic!()
    };
    assert_eq!(s.usage, ruche_config::Usage::Debug);
    assert_eq!(s.replaces.unwrap().as_str(), "db-url");

    let d = load_str(&secret("generer = 32\nremplace = \"db-url\"\n")).unwrap_err();
    assert_eq!(codes(&d), ["R0241"], "sans `usage = debug`");
    let d = load_str(&secret("generer = 32\nusage = \"tout\"\n")).unwrap_err();
    assert_eq!(codes(&d), ["R0241"]);
}

/// Sinon il suffirait de passer un secret de service en `debug` pour le
/// recevoir dans une session de débogage.
#[test]
fn usage_change_needs_new_value() {
    let d = load_str(&secret("usage = \"debug\"\n")).unwrap_err();
    assert_eq!(codes(&d), ["R0240"]);
}

#[test]
fn path_to_a_secret_file_is_not_a_plain_secret() {
    let src = |v: &str| service(&format!("{PROBE}\n[env]\nDB_PASSWORD_FILE = \"{v}\"\n"));
    let l = load_str(&src("/run/secrets/pg")).unwrap();
    assert!(l.warnings.is_empty(), "{:?}", l.warnings);
    let l = load_str(&src("hunter2")).unwrap();
    assert_eq!(codes(&l.warnings), ["W0201"]);
}

fn doc(kind: &str, ns: &str, extra: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"{kind}\"\nname = \"alice\"\nnamespace = \"{ns}\"\n{extra}"
    )
}

/// La machine se lit sans vérifier qu'elle existe : seul le cluster le sait.
#[test]
fn a_service_and_a_person_may_name_their_machine() {
    let lire = |src: &str| match load_str(src).unwrap().object {
        Object::Service(s) => s.node,
        Object::Personne(p) => p.node,
        _ => panic!(),
    };
    let a_part = |src: String| src.replace("namespace = ", "node = \"pc\"\nnamespace = ");
    let alice = doc("personne", "plateforme", "uid = 1001\n");
    for src in [service(PROBE), alice] {
        assert_eq!(lire(&src), None);
        assert_eq!(lire(&a_part(src.clone())), Some("pc".parse().unwrap()));
        let faux = a_part(src).replace("\"pc\"", "\"Mon PC\"");
        assert_eq!(codes(&load_str(&faux).unwrap_err()), ["R0111"]);
    }
}

#[test]
fn elsewhere_needs_a_machine_and_no_data() {
    let lire = |plus: &str, fin: &str| {
        load_str(&(service(PROBE).replace("namespace = ", &format!("{plus}\nnamespace = ")) + fin))
    };
    let lu = |plus: &str| match lire(plus, "").unwrap().object {
        Object::Service(s) => (s.ailleurs, s.se_place()),
        _ => panic!(),
    };
    assert_eq!(lu(""), (false, true));
    assert_eq!(lu("node = \"pc\""), (false, false));
    let ailleurs = "node = \"pc\"\nailleurs = true";
    assert_eq!(lu(ailleurs), (true, true));
    let volume = "\n[volumes.d]\npath = \"/d\"\n";
    assert_eq!(codes(&lire(ailleurs, volume).unwrap_err()), ["R0217"]);
    let copie = "[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/dump\"]\n";
    assert_eq!(codes(&lire(ailleurs, copie).unwrap_err()), ["R0217"]);
    assert_eq!(codes(&lire("ailleurs = true", "").unwrap_err()), ["R0217"]);
}

#[test]
fn people_live_in_the_platform_and_are_not_root() {
    let Object::Personne(p) = load_str(&doc("personne", "plateforme", "uid = 1001\n"))
        .unwrap()
        .object
    else {
        panic!()
    };
    assert_eq!((p.name.as_str(), p.uid), ("alice", Some(1001)));
    for (ns, uid) in [("a", "1001"), ("plateforme", "0")] {
        let d = load_str(&doc("personne", ns, &format!("uid = {uid}\n"))).unwrap_err();
        assert_eq!(codes(&d), ["R1102"], "{ns} {uid}");
    }
}

#[test]
fn a_person_may_have_keys_instead_of_an_account() {
    let cle = |n| ruche_core::CleAdmin::depuis([n; 32]).to_string();
    let (a, b) = (cle(1), cle(2));
    let load = |extra: String| load_str(&doc("personne", "plateforme", &extra));
    let Object::Personne(p) = load(format!("cles = [\"{a}\", \"{b}\"]\n")).unwrap().object else {
        panic!()
    };
    assert_eq!((p.uid, p.cles.len()), (None, 2));
    let trop: Vec<String> = (0..9).map(|n| format!("\"{}\"", cle(n))).collect();
    for l in [
        String::new(),
        format!("\"{a}\", \"{a}\""),
        format!("\"{}\"", &a[..a.len() - 1]),
        "\"ruche1.AAAA\"".into(),
        trop.join(", "),
    ] {
        let d = load(format!("cles = [{l}]\n")).unwrap_err();
        assert_eq!(codes(&d), ["R1105"], "{l}");
    }
    assert!(load(String::new()).is_err(), "ni compte ni clé");
    load(format!("robot = true\ncles = [\"{a}\"]\n")).unwrap();
    for l in [
        "uid = 1001\n".into(),
        format!("uid = 1001\ncles = [\"{a}\"]\n"),
    ] {
        let d = load(format!("robot = true\n{l}")).unwrap_err();
        assert_eq!(codes(&d), ["R1106"], "{l}");
    }
}

#[test]
fn rights_are_checked_against_their_scope() {
    use ruche_config::RightName;
    let droit = |ns: &str, l: &str| {
        load_str(&doc(
            "droit",
            ns,
            &format!("personne = \"alice\"\ndroits = {l}\n"),
        ))
    };
    let Object::Droit(d) = droit("a/x", "[\"membre\", \"debug-tracer\"]")
        .unwrap()
        .object
    else {
        panic!()
    };
    assert_eq!(d.rights, [RightName::Membre, RightName::DebugTracer]);
    assert_eq!((d.granted_by, d.granted_at), (None, None));
    droit("plateforme", "[\"admin\", \"debug\"]").unwrap();
    droit("a", "[\"admin\"]").unwrap();
    for (ns, l) in [
        ("a", "[]"),
        ("a", "[\"root\"]"),
        ("a/x", "[\"admin\"]"),
        ("plateforme", "[\"membre\"]"),
    ] {
        assert_eq!(codes(&droit(ns, l).unwrap_err()), ["R1103"], "{ns} {l}");
    }
    // Le serveur seul dit qui a accordé un droit, et quand.
    let d = load_str(&doc(
        "droit",
        "a",
        "personne = \"alice\"\ndroits = [\"debug\"]\naccorde_par = \"bob\"\n",
    ))
    .unwrap_err();
    assert_eq!(codes(&d), ["R0104"]);
}

#[test]
fn policy_debug_section() {
    let policy = |debug: &str| {
        load_str(&format!(
            "api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\n[debug]\n{debug}"
        ))
    };
    let pin = format!("ghcr.io/moi/outils@sha256:{}", "0".repeat(64));
    let l = policy(&format!(
        "outils = \"{pin}\"\ndepots = [\"dl-cdn.alpinelinux.org\"]\n"
    ))
    .unwrap();
    let Object::Policy(p) = &l.object else {
        panic!()
    };
    assert_eq!(p.debug.tools.as_ref().unwrap().reference, pin);
    assert_eq!(p.debug.trace_tools, None);
    assert_eq!(p.debug.repositories, ["dl-cdn.alpinelinux.org"]);
    for (bad, code) in [
        ("outils = \"alpine:3\"\n", "R0210"),
        ("depots = [\"https://x.org/\"]\n", "R0252"),
        ("image = \"x\"\n", "R0104"),
    ] {
        let e = policy(bad).unwrap_err();
        assert!(e.iter().any(|d| d.code == code), "{e:#?}");
    }
}

#[test]
fn namespace_trace_copy() {
    let base =
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n";
    let ns = |more: &str| {
        let l = load_str(&format!("{base}{more}"));
        l.map(|l| match l.object {
            Object::Namespace(n) => n,
            _ => panic!(),
        })
    };
    assert_eq!(ns("").unwrap().trace, None, "facultative");
    let good = "[trace]\nurl = \"https://s3.exemple.net/seau/ruche\"\nregion = \"eu-west-3\"\nidentifiant = \"AKID\"\nsecret = \"s3-trace\"\n";
    let t = ns(good).unwrap().trace.unwrap();
    assert_eq!(t.url, "https://s3.exemple.net/seau/ruche");
    assert_eq!((t.secret.as_str(), t.retention_days), ("s3-trace", 365));
    for (from, to) in [
        ("https://", "http://"),
        ("/seau/ruche", ""),
        ("/seau/ruche", "/seau/../autre"),
        ("/seau/ruche", "/seau?x=1"),
        ("s3.exemple.net", "moi@s3.exemple.net"),
        ("eu-west-3", "eu west"),
        ("[trace]\n", "[trace]\nretention_jours = 0\n"),
    ] {
        let d = ns(&good.replace(from, to)).unwrap_err();
        assert_eq!(codes(&d), ["R0260"], "{to}");
    }
}

fn spec(src: &str) -> ruche_config::ServiceSpec {
    let Object::Service(s) = load_str(src).unwrap_or_else(|d| panic!("{d:#?}")).object else {
        panic!()
    };
    s
}

fn words(v: &Option<Vec<String>>) -> Option<Vec<&str>> {
    v.as_ref().map(|v| v.iter().map(String::as_str).collect())
}

#[test]
fn start_and_load_commands_are_read() {
    let s = spec(&service(PROBE));
    assert_eq!((&s.command, &s.args, &s.load), (&None, &None, &None));
    let src = service(&format!(
        "{PROBE}\n[load]\ncommand = [\"psql\", \"-U\", \"postgres\"]\n"
    ))
    .replace(
        "[image]",
        "command = [\"docker-entrypoint.sh\"]\nargs = [\"postgres\", \"-c\", \"shared_buffers=256MB\"]\n[image]",
    );
    let s = spec(&src);
    assert_eq!(words(&s.command).unwrap(), ["docker-entrypoint.sh"]);
    assert_eq!(
        words(&s.args).unwrap(),
        ["postgres", "-c", "shared_buffers=256MB"]
    );
    assert_eq!(words(&s.load).unwrap(), ["psql", "-U", "postgres"]);
    // `args = []` retire le CMD de l'image.
    assert_eq!(spec(&service_top("args = []")).args, Some(vec![]));
}

#[test]
fn commands_without_a_program_are_refused() {
    for bad in [
        "command = []",
        "command = [\"\"]",
        "command = [\"a\\u0000\"]",
    ] {
        let d = load_str(&service_top(bad)).unwrap_err();
        assert_eq!(codes(&d), ["R0207"], "{bad}");
    }
    let d = load_str(&service_top("args = [\"a\\u0000b\"]")).unwrap_err();
    assert_eq!(codes(&d), ["R0207"]);
    let d = load_str(&service("\n[probe]\nexec = []\n")).unwrap_err();
    assert_eq!(codes(&d), ["R0207"]);
    let d = load_str(&service(&format!("{PROBE}\n[load]\n"))).unwrap_err();
    assert_eq!(codes(&d), ["R0106"]);
    let d = load_str(&service_top("command = \"postgres -c x=1\"")).unwrap_err();
    assert_eq!(codes(&d), ["R0107"], "une chaîne n'est pas découpée");
}

/// Une commande se lit dans `ruche get`, dans l'audit et dans `ps`.
#[test]
fn secrets_written_in_a_command_are_reported() {
    let url = "postgres://u:motdepasse@db/x";
    for src in [
        service_top(&format!("args = [\"{url}\"]")),
        service(&format!("\n[probe]\nexec = [\"psql\", \"{url}\"]\n")),
        service(&format!(
            "{PROBE}\n[load]\ncommand = [\"psql\", \"{url}\"]\n"
        )),
    ] {
        let l = load_str(&src).unwrap();
        let c = codes(&l.warnings);
        assert_eq!(c, ["W0203"], "{src}");
        assert!(!l.warnings[0].message.contains("motdepasse"));
    }
    let l = load_str(&service_top("args = [\"-c\", \"shared_buffers=256MB\"]")).unwrap();
    assert!(l.warnings.is_empty(), "{:?}", l.warnings);
}

fn disque(extra: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/disque2\"\nusage = \"sauvegarde\"\n{extra}"
    )
}

/// Le service de base, avec un `type`, un volume gardé `data` et le reste.
fn a_donnees(genre: &str, reste: &str) -> String {
    let tete = format!("namespace = \"a/b\"\n{genre}");
    service(&format!(
        "{PROBE}\n[volumes.data]\npath = \"/data\"\n{reste}"
    ))
    .replace("namespace = \"a/b\"\n", &tete)
}

fn refuse(src: &str, code: &str, mot: &str) {
    let d = load_str(src).expect_err(src);
    assert_eq!(codes(&d), [code], "{src}\n{d:#?}");
    assert!(d[0].message.contains(mot), "{mot} : {:#?}", d[0]);
    assert!(d[0].help.is_some(), "aide absente : {:#?}", d[0]);
}

#[test]
fn volume_makes_a_service_stateful() {
    assert_eq!(spec(&service(PROBE)).genre(), Genre::Stateless);
    let s = spec(&a_donnees("", ""));
    assert_eq!((s.genre, s.genre()), (None, Genre::Stateful));
    // Écrit, le type l'emporte.
    let sans_volume = service(PROBE).replace(
        "namespace = \"a/b\"\n",
        "namespace = \"a/b\"\ntype = \"stateful\"\n",
    );
    assert_eq!(spec(&sans_volume).genre(), Genre::Stateful);
    refuse(&a_donnees("type = \"autre\"\n", ""), "R1701", "autre");
}

#[test]
fn stateless_with_a_kept_volume_is_refused() {
    refuse(&a_donnees("type = \"stateless\"\n", ""), "R1701", "`data`");
}

#[test]
fn stateless_with_an_ephemeral_volume_is_fine() {
    for genre in ["", "type = \"stateless\"\n"] {
        let s = spec(&a_donnees(genre, "ephemere = true\n"));
        assert_eq!(s.genre(), Genre::Stateless);
        assert!(s.volumes.values().all(|v| v.ephemere));
    }
}

#[test]
fn stateless_with_a_backup_is_refused() {
    let src = a_donnees(
        "type = \"stateless\"\n",
        "ephemere = true\n[sauvegarde]\nvers = [\"coffre\"]\n",
    );
    refuse(&src, "R1701", "[sauvegarde]");
}

fn sauve(reste: &str) -> String {
    a_donnees(
        "",
        &format!("[volumes.cache]\npath = \"/cache\"\nephemere = true\n[sauvegarde]\n{reste}"),
    )
}

#[test]
fn backup_section_is_read() {
    let s = spec(&sauve(
        "vers = [\"coffre\", \"pc\"]\ndossiers = [\"data/config\", \"data\"]\nexclure = [\"data/tmp\"]\narret = true\n",
    ));
    let b = s.sauvegarde.unwrap();
    let vers: Vec<_> = b.vers.iter().map(|n| n.as_str()).collect();
    assert_eq!(vers, ["coffre", "pc"]);
    assert_eq!(b.dossiers, ["data/config", "data"]);
    assert_eq!(b.exclure, ["data/tmp"]);
    assert!(b.arret && b.export.is_none());
    let s = spec(&sauve("vers = [\"coffre\"]\nexport = [\"pg_dumpall\"]\n"));
    assert_eq!(s.sauvegarde.unwrap().export.unwrap(), ["pg_dumpall"]);
}

#[test]
fn backup_needs_at_least_one_disk() {
    let d = load_str(&sauve("arret = true\n")).unwrap_err();
    assert_eq!(codes(&d), ["R0106"]);
    refuse(&sauve("vers = []\n"), "R1702", "vers");
    refuse(&sauve("vers = [\"c\", \"c\"]\n"), "R1702", "deux fois");
    let d = load_str(&sauve("vers = [\"Pas Un Nom\"]\n")).unwrap_err();
    assert_eq!(codes(&d), ["R0111"]);
}

#[test]
fn backup_that_copies_nothing_is_refused() {
    let ephemere = a_donnees("", "ephemere = true\n[sauvegarde]\nvers = [\"coffre\"]\n");
    refuse(&ephemere, "R1702", "ne copie rien");
    let sans_volume = service(&format!("{PROBE}\n[sauvegarde]\nvers = [\"coffre\"]\n"));
    refuse(&sans_volume, "R1702", "ne copie rien");
    let arret = format!("{sans_volume}dossiers = []\narret = true\n");
    refuse(&arret, "R1702", "ne copie rien");
    // La sortie d'une commande se passe de volume.
    for src in [&ephemere, &sans_volume] {
        assert!(
            load_str(&format!("{src}export = [\"/e\"]\n")).is_ok(),
            "{src}"
        );
    }
}

/// Une seule faute, un seul message : le volume existe, il lui manque `path`.
#[test]
fn volume_without_a_path_is_still_a_volume() {
    for reste in ["", "dossiers = [\"data/x\"]\n", "exclure = [\"data/x\"]\n"] {
        let src = a_donnees("", &format!("[sauvegarde]\nvers = [\"coffre\"]\n{reste}"))
            .replace("path = \"/data\"\n", "");
        let d = load_str(&src).unwrap_err();
        assert_eq!(codes(&d), ["R0106"], "{src}\n{d:#?}");
    }
}

const EXPORT: &str = "vers = [\"coffre\"]\nexport = [\"pg_dumpall\"]\n";

#[test]
fn export_with_dossiers_is_refused() {
    let src = sauve(&format!("{EXPORT}dossiers = [\"data\"]\n"));
    refuse(&src, "R1702", "`dossiers`");
    let src = sauve(&format!("{EXPORT}exclure = [\"data/tmp\"]\n"));
    refuse(&src, "R1702", "`exclure`");
}

#[test]
fn export_with_arret_is_refused() {
    refuse(
        &sauve(&format!("{EXPORT}arret = true\n")),
        "R1702",
        "`arret`",
    );
    assert!(load_str(&sauve(&format!("{EXPORT}arret = false\n"))).is_ok());
}

#[test]
fn dossier_must_start_with_a_volume_name() {
    let avec = |champ: &str, d: &str| sauve(&format!("vers = [\"coffre\"]\n{champ} = [\"{d}\"]\n"));
    for champ in ["dossiers", "exclure"] {
        for bon in ["data", "data/config", "data/a b/é"] {
            assert!(load_str(&avec(champ, bon)).is_ok(), "{champ} {bon}");
        }
        for faux in [
            "../x",
            "autre/x",
            "/data/x",
            "data/../x",
            "data/./x",
            "data//x",
            "data/",
            "database",
            "",
            // Jamais copié.
            "cache/x",
        ] {
            refuse(&avec(champ, faux), "R1702", &format!("`{faux}`"));
        }
    }
}

#[test]
fn early_start_takes_one_folder_or_several() {
    let lu = |reste: &str| {
        let s = spec(&sauve(&format!("vers = [\"coffre\"]\n{reste}")));
        s.sauvegarde.unwrap().demarrer_apres
    };
    assert_eq!(lu("demarrer_apres = \"data/config\"\n"), ["data/config"]);
    let deux = "dossiers = [\"data/a\", \"data/b\"]\nexclure = [\"data/a/tmp\"]\ndemarrer_apres = [\"data/a/x\", \"data/b\"]\n";
    assert_eq!(lu(deux), ["data/a/x", "data/b"]);
    assert!(lu("").is_empty());
}

#[test]
fn early_start_must_name_what_is_copied() {
    let refuse = |reste: &str, dit: &str| {
        let src = sauve(&format!(
            "vers = [\"coffre\"]\n{reste}demarrer_apres = \"data/a\"\n"
        ));
        crate::refuse(&src, "R1702", dit);
    };
    refuse(
        "export = [\"/e\"]\n",
        "`demarrer_apres` ne va pas avec `export`",
    );
    refuse("dossiers = [\"data/ab\"]\n", "`dossiers`");
    refuse("dossiers = [\"data/a/b\"]\n", "`dossiers`");
    refuse("exclure = [\"data/a\"]\n", "`exclure`");
    for faux in ["autre/x", "cache/x", "data/../x", ""] {
        let src = sauve(&format!(
            "vers = [\"coffre\"]\ndemarrer_apres = [\"{faux}\"]\n"
        ));
        crate::refuse(&src, "R1702", &format!("`{faux}`"));
    }
    // Rien n'est gardé, donc rien n'est copié.
    let src = a_donnees(
        "",
        "ephemere = true\n[sauvegarde]\nvers = [\"coffre\"]\ndemarrer_apres = \"data/a\"\n",
    );
    let d = load_str(&src).unwrap_err();
    assert!(codes(&d).contains(&"R1702"), "{d:#?}");
}

#[test]
fn working_disks_are_not_available_yet() {
    refuse(&a_donnees("", "disque = \"nas\"\n"), "R1704", "pas encore");
    let travail = disque("").replace("\"sauvegarde\"", "\"travail\"");
    refuse(&travail, "R1704", "pas encore");
}

#[test]
fn disk_is_read() {
    let Object::Disque(d) = load_str(&disque("")).unwrap().object else {
        panic!()
    };
    assert_eq!(d.usage, UsageDisque::Sauvegarde);
    assert!(!d.defaut);
    let Lieu::Vm { machine, dossier } = &d.lieu else {
        panic!()
    };
    assert_eq!(
        (machine.as_str(), dossier.as_str()),
        ("dsm01", "/mnt/disque2")
    );
    let o = load_str(&disque("defaut = true\n")).unwrap().object;
    assert_eq!(o.key().to_string(), "disque/plateforme/coffre");
    assert!(matches!(o, Object::Disque(d) if d.defaut));
    let ecrit = |de: &str, a: &str| disque("").replace(de, a);
    refuse(&ecrit("\"vm\"", "\"zfs\""), "R1705", "zfs");
    refuse(&ecrit("\"sauvegarde\"", "\"autre\""), "R1705", "autre");
}

/// Le disque `coffre`, dans un seau.
fn disque_s3(fin: &str) -> String {
    format!(
        r#"api = "ruche/v1"
kind = "disque"
name = "coffre"
namespace = "plateforme"
type = "s3"
adresse = "https://s3.exemple.org"
region = "eu-west-3"
seau = "copies"
secret = "cle-s3"
usage = "sauvegarde"
{fin}"#
    )
}

#[test]
fn s3_disk_is_read() {
    let lieu = |src: &str| match load_str(src).unwrap().object {
        Object::Disque(d) => d.lieu,
        _ => panic!(),
    };
    let voulu = |adresse: &str, prefixe: &str, reseau_local| Lieu::S3 {
        adresse: adresse.into(),
        region: "eu-west-3".into(),
        seau: "copies".into(),
        prefixe: prefixe.into(),
        secret: "cle-s3".parse().unwrap(),
        reseau_local,
    };
    let https = "https://s3.exemple.org";
    assert_eq!(lieu(&disque_s3("")), voulu(https, "", false));
    assert_eq!(
        lieu(&disque_s3("prefixe = \"ruche/a\"\nreseau_local = true\n")),
        voulu(https, "ruche/a", true)
    );
    let a = |de: &str, vers: &str, fin: &str| disque_s3(fin).replace(de, vers);
    let http = a(
        "https://s3.exemple.org",
        "http://192.168.1.9:9000",
        "reseau_local = true\n",
    );
    assert_eq!(lieu(&http), voulu("http://192.168.1.9:9000", "", true));

    refuse(&http.replace("reseau_local = true", ""), "R1705", "http://");
    refuse(&a("\"sauvegarde\"", "\"travail\"", ""), "R1704", "travail");
    for faux in [
        "s3.exemple.org",
        "https://",
        "https://s3.exemple.org/copies",
        "https://AKIA:cle@s3.exemple.org",
        "https://s3.exemple.org:0",
        "ftp://s3.exemple.org",
    ] {
        refuse(&a("https://s3.exemple.org", faux, ""), "R1705", "`adresse`");
    }
    for faux in [
        "169.254.169.254",
        "169.254.0.1:9000",
        "[fe80::1]",
        "[::ffff:169.254.1.1]:80",
    ] {
        for sorte in ["https", "http"] {
            let ecrit = a(
                "https://s3.exemple.org",
                &format!("{sorte}://{faux}"),
                "reseau_local = true\n",
            );
            refuse(&ecrit, "R1705", "169.254.0.0/16");
        }
    }
    refuse(&a("eu-west-3", "eu west", ""), "R1705", "`region`");
    refuse(&a("\"copies\"", "\"co/pies\"", ""), "R1705", "`seau`");
    for faux in ["/ruche", "a//b", "a/../b", "a b"] {
        refuse(
            &disque_s3(&format!("prefixe = \"{faux}\"\n")),
            "R1705",
            "`prefixe`",
        );
    }
    // Ce qui est propre à une sorte ne se perd pas en silence dans l'autre.
    for vm in [
        "machine = \"pc\"",
        "dossier = \"/a\"",
        "debit_max = \"5Mi\"",
        "part_max = 20",
    ] {
        let nom = vm.split(' ').next().unwrap();
        refuse(&disque_s3(&format!("{vm}\n")), "R1705", &format!("`{nom}`"));
    }
    refuse(&disque("seau = \"copies\"\n"), "R1705", "`seau`");
}

#[test]
fn nfs_disk_is_read() {
    let ecrit = |serveur: &str, export: &str, fin: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"nas\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"{serveur}\"\nexport = \"{export}\"\nusage = \"sauvegarde\"\n{fin}"
        )
    };
    for (serveur, export, lu) in [
        ("nas.maison", "/volume1/copies/", "/volume1/copies"),
        ("192.168.1.9", "/", "/"),
        ("fd00::9", "/copies à moi", "/copies à moi"),
    ] {
        let Object::Disque(d) = load_str(&ecrit(serveur, export, "")).unwrap().object else {
            panic!()
        };
        let voulu = Lieu::Nfs {
            serveur: serveur.into(),
            export: lu.into(),
        };
        assert_eq!(d.lieu, voulu);
        assert_eq!((d.lieu.sorte(), d.lieu.machine()), ("nfs", None));
    }
    for (serveur, dit) in [
        ("203.0.114.9", true),
        ("2a01::9", true),
        ("192.168.1.9", false),
        ("100.100.1.1", false),
        ("fd00::9", false),
        ("nas.maison", false),
    ] {
        let l = load_str(&ecrit(serveur, "/a", "")).unwrap();
        let vus = codes(&l.warnings);
        assert_eq!(vus.contains(&"W0250"), dit, "{serveur}");
    }
    for faux in ["", "nas:/copies", "nas maison", "a,b", "[fd00::9]"] {
        refuse(&ecrit(faux, "/a", ""), "R1705", "`serveur`");
    }
    for faux in ["", "copies", "/a/../b", "/a//b", "/a\\nb"] {
        refuse(&ecrit("nas", faux, ""), "R1705", "`export`");
    }
    for autre in ["part_max = 20", "seau = \"copies\"", "dossier = \"/a\""] {
        let nom = autre.split(' ').next().unwrap();
        let src = ecrit("nas", "/a", &format!("{autre}\n"));
        refuse(&src, "R1705", &format!("`{nom}`"));
    }
    let o = load_str(&ecrit("nas", "/a", "")).unwrap().object;
    let requis = ruche_config::niveau::requis(&o).map(|n| (n.champ, n.niveau));
    assert_eq!(requis, Some(("type = \"nfs\"", 3)));
}

/// Une clé collée au mauvais endroit ne ressort pas dans l'erreur.
#[test]
fn pasted_key_is_not_repeated() {
    let src = disque_s3("").replace(
        "https://s3.exemple.org",
        "https://AKIA:tresor@s3.exemple.org",
    );
    let d = load_str(&src).unwrap_err();
    assert!(
        d.iter()
            .all(|d| !format!("{} {:?}", d.message, d.help).contains("tresor"))
    );
}

#[test]
fn disk_inside_ruche_data_is_refused() {
    let Object::Disque(d) = load_str(&disque("debit_max = \"5Mi\"\npart_max = 20\n"))
        .unwrap()
        .object
    else {
        panic!()
    };
    assert_eq!(
        (d.debit_max, d.part_max),
        (Some(ruche_core::Memory(5 << 20)), Some(20))
    );
    refuse(&disque("debit_max = \"1Ki\"\n"), "R1705", "trop bas");
    refuse(&disque("part_max = 0\n"), "R1705", "1 à 95");
    refuse(&disque("part_max = 96\n"), "R1705", "1 à 95");
    let vers = |d: &str| disque("").replace("/mnt/disque2", d);
    for faux in [
        "/var/lib/ruche",
        "/var/lib/ruche/",
        "/var/lib/ruche/copies",
        "/var/lib//ruche/copies",
        "/var/./lib/ruche/copies",
        "/mnt/../var/lib/ruche/copies",
        "mnt/disque2",
        "",
    ] {
        refuse(&vers(faux), "R1705", "dossier");
    }
    // Un parent les contient.
    for faux in ["/var/lib", "/var/lib/", "/var", "/"] {
        refuse(&vers(faux), "R1705", "contient les données de Ruche");
    }
    // Même début de nom : ce n'est pas dedans.
    for bon in ["/var/lib/ruche-copies", "/var/lib/autre", "/mnt/ruche/"] {
        assert!(load_str(&vers(bon)).is_ok(), "{bon}");
    }
}

#[test]
fn disk_belongs_to_plateforme() {
    let src = disque("").replace("\"plateforme\"", "\"a\"");
    refuse(&src, "R1705", "`plateforme`");
}

/// `ruche disque` nomme ainsi le disque de Ruche.
#[test]
fn disk_cannot_be_named_like_the_one_of_ruche() {
    let src = disque("").replace("\"coffre\"", "\"interne\"");
    refuse(&src, "R1705", "`interne`");
}

/// Ce qui existait avant ces champs s'écrit toujours sans eux.
#[test]
fn old_files_parse_unchanged() {
    for f in ["n8n.toml", "postgres.toml", "web.toml"] {
        let o = load_str(&fixture(f)).unwrap().object;
        assert_eq!(ruche_config::niveau::requis(&o), None, "{f}");
        let json = serde_json::to_string(&o).unwrap();
        for neuf in ["\"genre\"", "\"ephemere\"", "\"sauvegarde\""] {
            assert!(!json.contains(neuf), "{f} : {json}");
        }
    }
}

/// Un cluster dont une machine en est à un niveau plus bas ne reçoit rien de cela.
#[test]
fn old_level_refuses_the_new_fields() {
    let requis = |src: &str| {
        let o = load_str(src).unwrap_or_else(|d| panic!("{src}\n{d:#?}"));
        ruche_config::niveau::requis(&o.object).map(|n| (n.champ, n.niveau))
    };
    assert_eq!(requis(&disque("")), Some(("disque", 2)));
    assert_eq!(requis(&a_donnees("", "")), None);
    assert_eq!(requis(&a_donnees("", "ephemere = false\n")), None);
    assert_eq!(
        requis(&a_donnees("", "ephemere = true\n")),
        Some(("ephemere", 2))
    );
    assert_eq!(
        requis(&a_donnees("type = \"stateful\"\n", "")),
        Some(("type", 2))
    );
    assert_eq!(
        requis(&a_donnees("", "[sauvegarde]\nvers = [\"coffre\"]\n")),
        Some(("sauvegarde", 2))
    );
    let quand = "toutes_les = \"6h\"\n";
    assert_eq!(requis(&disque(quand)), Some(("heure", 3)));
    assert_eq!(requis(&disque_s3("")), Some(("type = \"s3\"", 3)));
    assert_eq!(
        requis(&disque("debit_max = \"5Mi\"\n")),
        Some(("debit_max", 3))
    );
    assert_eq!(requis(&disque("part_max = 20\n")), Some(("part_max", 3)));
    let service = a_donnees("", &format!("[sauvegarde]\nvers = [\"coffre\"]\n{quand}"));
    assert_eq!(requis(&service), Some(("heure", 3)));
}

/// Le volume oublié ne reviendrait pas avec le serveur : le dire avant.
#[test]
fn kept_volume_left_out_of_the_copies_is_told() {
    let deux = |ephemere: &str, regle: &str| {
        a_donnees(
            "",
            &format!(
                "[volumes.media]\npath = \"/media\"\n{ephemere}[sauvegarde]\nvers = [\"coffre\"]\n{regle}"
            ),
        )
    };
    for (regle, mot) in [
        ("dossiers = [\"data\"]\n", "`media`"),
        ("export = [\"pg_dumpall\"]\n", "`data`, `media`"),
    ] {
        let l = load_str(&deux("", regle)).unwrap();
        let w = l.warnings.iter().find(|w| w.code == "W0249");
        let w = w.unwrap_or_else(|| panic!("{regle} : {:#?}", l.warnings));
        assert!(w.message.contains(mot), "{w:#?}");
        assert!(w.help.as_deref().unwrap().contains("ephemere = true"));
    }
    for (ephemere, regle) in [
        ("", ""),
        ("", "dossiers = [\"data/x\", \"media\"]\n"),
        ("ephemere = true\n", "dossiers = [\"data\"]\n"),
        ("ephemere = true\n", "export = [\"pg_dumpall\"]\n"),
    ] {
        let l = load_str(&deux(ephemere, regle)).unwrap();
        assert!(!codes(&l.warnings).contains(&"W0249"), "{ephemere}{regle}");
    }
}

/// Le même horaire s'écrit à même le disque et à même `[sauvegarde]`.
#[test]
fn schedule_is_read_on_a_disk_and_on_a_service() {
    use ruche_config::{Jour, Quand};
    let lu = |quand: &str| {
        let service = a_donnees("", &format!("[sauvegarde]\nvers = [\"coffre\"]\n{quand}"));
        let Object::Service(s) = load_str(&service).unwrap().object else {
            panic!("service")
        };
        let Object::Disque(d) = load_str(&disque(quand)).unwrap().object else {
            panic!("disque")
        };
        let s = s.sauvegarde.unwrap().quand;
        assert_eq!(s, d.quand, "{quand}");
        s
    };
    assert_eq!(lu(""), None);
    let six = Quand::ToutesLes(std::time::Duration::from_secs(6 * 3600));
    assert_eq!(lu("toutes_les = \"6h\"\n"), Some(six));
    let heure = Quand::Heure {
        heure: 3,
        minute: 0,
        jours: vec![Jour::Lundi],
        fuseau: "Europe/Paris".into(),
    };
    let ecrit = "heure = \"03:00\"\nfuseau = \"Europe/Paris\"\njours = [\"lundi\"]\n";
    assert_eq!(lu(ecrit), Some(heure));
}

#[test]
fn wrong_schedule_is_refused_where_it_is_written() {
    for (quand, code, mot) in [
        ("fuseau = \"UTC\"\n", "R0270", "`fuseau` sans `heure`"),
        ("jours = [\"lundi\"]\n", "R0270", "`jours` sans `heure`"),
        (
            "heure = \"03:00\"\nfuseau = \"UTC\"\ntoutes_les = \"6h\"\n",
            "R0270",
            "ensemble",
        ),
        ("heure = \"3h\"\nfuseau = \"UTC\"\n", "R0271", "`3h`"),
        (
            "heure = \"03:00\"\nfuseau = \"Paris\"\n",
            "R0272",
            "`Paris`",
        ),
        ("heure = \"03:00\"\n", "R0106", "fuseau"),
        ("toutes_les = \"30s\"\n", "R0274", "toutes_les"),
        ("rattrapage = \"1h\"\n", "R0104", "rattrapage"),
    ] {
        refuse(&disque(quand), code, mot);
        let service = a_donnees("", &format!("[sauvegarde]\nvers = [\"coffre\"]\n{quand}"));
        refuse(&service, code, mot);
    }
}

fn service_of(src: &str) -> (ruche_config::ServiceSpec, Vec<&'static str>) {
    let l = load_str(src).unwrap_or_else(|d| panic!("{src}\n{d:#?}"));
    let warnings = codes(&l.warnings);
    match l.object {
        Object::Service(s) => (s, warnings),
        o => panic!("{o:?}"),
    }
}

/// Sans rien de neuf, un service s'écrit dans l'état comme avant : son
/// empreinte ne change pas, et une machine plus ancienne le lit.
#[test]
fn the_two_probes_are_written_only_when_used() {
    let (s, _) = service_of(&service(PROBE));
    assert_eq!(s.start, None);
    assert_eq!(s.probe_timing.restart_after.as_secs(), 300);
    let text = serde_json::to_string(&s).unwrap();
    assert!(!text.contains("restart_after") && !text.contains("\"start\""));
    assert_eq!(
        serde_json::from_str::<ruche_config::ServiceSpec>(&text).unwrap(),
        s
    );
}

#[test]
fn a_start_probe_has_its_own_time_limit() {
    let (s, w) = service_of(&service(&format!(
        "{PROBE}relance_apres = \"0s\"\n[demarrage]\nexec = [\"/app/pret\"]\nmax = \"5m\"\n"
    )));
    assert_eq!(s.probe_timing.restart_after.as_secs(), 0);
    let start = s.start.clone().unwrap();
    assert!(matches!(&start.probe, Probe::Exec { cmd } if cmd == &["/app/pret"]));
    assert_eq!((start.max.as_secs(), start.timeout.as_secs()), (300, 2));
    assert!(w.is_empty(), "{w:?}");
    let used = ruche_config::niveau::requis(&Object::Service(s)).unwrap();
    assert_eq!(used.niveau, 2);
}

#[test]
fn a_start_probe_without_a_test_is_refused() {
    let e = load_str(&service(&format!("{PROBE}[demarrage]\nmax = \"5m\"\n"))).unwrap_err();
    assert_eq!(codes(&e), ["R0202"]);
    assert!(e[0].message.contains("[demarrage]"), "{e:#?}");
    let help = e[0].help.as_deref().unwrap();
    assert!(help.contains("start_period"), "{help}");
}

#[test]
fn start_period_is_useless_next_to_a_start_probe() {
    let (_, w) = service_of(&service(&format!(
        "{PROBE}start_period = \"5m\"\n[demarrage]\ntcp = true\nport = 80\n"
    )));
    assert_eq!(w, ["W0204"]);
}

#[test]
fn copies_are_one_unless_said() {
    let with = |c: &str| service_of(&service_top(c)).0;
    let one = with("");
    assert_eq!(one.copies, 1);
    assert_eq!(with("copies = 1"), one);
    assert!(!serde_json::to_string(&one).unwrap().contains("copies"));
    assert_eq!(with("copies = 3").copies, 3);
    let refused = |src: &str| codes(&load_str(src).unwrap_err());
    assert_eq!(refused(&service_top("copies = 0")), ["R0107"]);
    assert_eq!(refused(&service_top("copies = 21")), ["R0107"]);
}

/// Deux bases sur les mêmes fichiers les abîment.
#[test]
fn a_service_with_a_volume_has_one_copy() {
    let volume = "[volumes.data]\npath = \"/data\"\n";
    let src = service_top("copies = 2") + volume;
    let e = load_str(&src).unwrap_err();
    assert_eq!(codes(&e), ["R0217"], "{e:#?}");
    load_str(&(service_top("copies = 1") + volume)).unwrap();
}

const SIDE: &str = "[containers.cache]\nimage = \"docker.io/library/redis@sha256:0000000000000000000000000000000000000000000000000000000000000000\"\ncpu = \"200m\"\nmemory = \"64Mi\"\n";

#[test]
fn added_containers_are_read_and_seen_as_small_services() {
    let src = service_top("")
        + "[volumes.data]\npath = \"/var/lib/app\"\nsize = \"1Gi\"\n"
        + SIDE
        + "probe_tcp = 6379\n[containers.cache.env]\nMODE = \"cache\"\nCLE = { secret = \"cle\" }\n[containers.cache.volumes]\ndata = \"/data\"\n[containers.cache.configs]\nreglages = \"/etc/redis\"\n";
    let l = load_str(&src).unwrap();
    let Object::Service(s) = &l.object else {
        panic!()
    };
    let name = "cache".parse().unwrap();
    let c = s.container(&name).unwrap();
    assert_eq!((&c.name, &c.namespace), (&s.name, &s.namespace));
    assert_eq!(c.volumes.values().next().unwrap().path, "/data");
    assert_eq!(s.volumes.values().next().unwrap().path, "/var/lib/app");
    assert_eq!(c.env.len(), 2);
    assert!(s.secrets().any(|n| n.as_str() == "cle"));
    assert!(s.config_names().any(|n| n.as_str() == "reglages"));
    assert_eq!(s.images().count(), 2);
    assert_eq!(s.pod_memory().0, s.resources.memory.0 + (64 << 20));

    let config = ConfigSpec {
        name: "reglages".parse().unwrap(),
        namespace: s.namespace.clone(),
        files: [("redis.conf".to_owned(), "x".to_owned())].into(),
        values: BTreeMap::new(),
    };
    let full = s.with_configs(|_| Some(config.clone())).unwrap();
    assert!(full.config_files.is_empty());
    let c = full.container(&name).unwrap();
    assert!(c.config_files.contains_key("/etc/redis/redis.conf"));
}

#[test]
fn a_container_cannot_take_a_port_or_a_volume_that_is_not_its_own() {
    let refused = |more: &str| {
        let e = load_str(&(service_top("ports = [80]") + SIDE + more)).unwrap_err();
        assert!(e.iter().all(|e| e.help.is_some()), "{e:#?}");
        codes(&e).join(" ")
    };
    assert_eq!(refused("probe_tcp = 80\n"), "R0218");
    let second = SIDE.replace("cache", "autre") + "probe_tcp = 81\n";
    assert_eq!(refused(&format!("probe_tcp = 81\n{second}")), "R0218");
    assert_eq!(refused("volumes = { data = \"/data\" }\n"), "R0219");
    assert_eq!(refused("tmpfs = [\"data\"]\n"), "R0212");
    let many: String = (0..5)
        .map(|n| SIDE.replace("cache", &format!("c{n}")))
        .collect();
    assert_eq!(refused(&many), "R0107");
}

#[test]
fn an_unknown_field_of_a_container_names_its_page() {
    let e = load_str(&(service_top("") + SIDE + "zzzzzzz = 1\n")).unwrap_err();
    let help = e[0].help.as_deref().unwrap();
    assert!(
        help.contains("`ruche explain service.containers.cache`"),
        "{help}"
    );
}
