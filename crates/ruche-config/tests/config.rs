//! Objet `config` : ce qu'il accepte, `depuis`, et ce qu'un service en reçoit.

use std::path::Path;

use ruche_config::{ConfigError, ConfigSpec, EnvValue, Object, ServiceSpec, inline_files, load};

const HEAD: &str =
    "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"a/x\"\n";

fn codes(toml: &str) -> Vec<&'static str> {
    match load(Path::new("t.toml"), toml) {
        Ok(_) => vec![],
        Err(e) => e.iter().map(|d| d.code).collect(),
    }
}

fn config(body: &str) -> ConfigSpec {
    match load(Path::new("t.toml"), &format!("{HEAD}{body}"))
        .unwrap()
        .object
    {
        Object::Config(c) => c,
        o => panic!("{o:?}"),
    }
}

fn service(extra: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"a/x\"\nports = [80]\n{extra}\n[image]\nref = \"docker.io/library/nginx@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 80\n",
        "0".repeat(64)
    )
}

fn spec(extra: &str) -> ServiceSpec {
    match load(Path::new("t.toml"), &service(extra)).unwrap().object {
        Object::Service(s) => s,
        o => panic!("{o:?}"),
    }
}

#[test]
fn a_config_needs_content_and_plain_names() {
    let c = config("[fichiers]\n\"a.conf\" = \"x\\ny\"\n[valeurs]\nLANGUE = \"fr\"\n");
    assert_eq!(c.files["a.conf"], "x\ny");
    assert_eq!(c.values["LANGUE"], "fr");
    assert_eq!(codes(HEAD), ["R0260"]);
    for bad in ["a/b", "..", ".", ""] {
        let t = format!("{HEAD}[fichiers]\n\"{bad}\" = \"x\"\n");
        assert_eq!(codes(&t), ["R0261"], "{bad}");
    }
    assert_eq!(
        codes(&format!("{HEAD}[valeurs]\n\"A=B\" = \"x\"\n")),
        ["R0261"]
    );
    let big = format!("{HEAD}[fichiers]\na = \"{}\"\n", "x".repeat(256 * 1024));
    assert_eq!(codes(&big), ["R0263"]);
}

#[test]
fn a_password_in_a_config_is_noticed() {
    let t = format!("{HEAD}[valeurs]\nDB_PASSWORD = \"hunter2hunter2\"\n");
    let l = load(Path::new("t.toml"), &t).unwrap();
    assert_eq!(
        l.warnings.iter().map(|w| w.code).collect::<Vec<_>>(),
        ["W0201"]
    );
}

#[test]
fn config_folders_are_visible_and_absolute() {
    for bad in ["etc", "/", "/a/../b", "/a//b"] {
        let t = service(&format!("configs = {{ r = \"{bad}\" }}"));
        assert_eq!(codes(&t), ["R0215"], "{bad}");
    }
    for bad in ["/tmp/x", "/run", "/proc/1", "/data/conf", "/cache"] {
        let t = service(&format!(
            "tmpfs = [\"/cache\"]\nconfigs = {{ r = \"{bad}\" }}\nvolumes = {{ d = {{ path = \"/data\" }} }}"
        ));
        assert_eq!(codes(&t), ["R0216"], "{bad}");
    }
    // `/database` n'est pas dans `/data`.
    spec("configs = { r = \"/database/\" }\nvolumes = { d = { path = \"/data\" } }");
}

#[test]
fn a_service_receives_files_and_values() {
    let s = spec(
        "env_de = [\"un\", \"deux\"]\nconfigs = { un = \"/etc/app/\" }\nenv = { C = \"service\" }",
    );
    let read = |n: &ruche_core::Name| match n.as_str() {
        "un" => Some(config(
            "[fichiers]\n\"a.conf\" = \"x\"\n[valeurs]\nA = \"1\"\nB = \"1\"\nC = \"1\"\n",
        )),
        "deux" => Some(config("[valeurs]\nB = \"2\"\n")),
        _ => None,
    };
    let full = s.with_configs(read).unwrap();
    assert_eq!(full.config_files["/etc/app/a.conf"], "x");
    let env: Vec<_> = full
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    let plain = |v: &str| EnvValue::Plain(v.into());
    assert_eq!(
        env,
        [
            ("A", plain("1")),
            ("B", plain("2")),
            ("C", plain("service"))
        ]
    );
    // Le contenu ne va jamais dans l'état avec le service.
    assert!(
        !serde_json::to_string(&full)
            .unwrap()
            .contains("config_files")
    );

    let missing = s.with_configs(|_| None).unwrap_err();
    assert_eq!(missing.to_string(), "config « un » absente");
    let twice = spec("configs = { un = \"/etc/app\", deux = \"/etc/app\" }");
    let same = |_: &ruche_core::Name| Some(config("[fichiers]\n\"a.conf\" = \"x\"\n"));
    assert_eq!(
        twice.with_configs(same),
        Err(ConfigError::Twice("/etc/app/a.conf".into()))
    );
}

#[test]
fn files_beside_the_toml_are_read_on_the_same_lines() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("sous")).unwrap();
    let text = "l'été \"ici\"\\\n\tfin\r\n\u{7f}";
    std::fs::write(d.path().join("sous/a.conf"), text).unwrap();
    let toml = format!(
        "{HEAD}[fichiers]\nb = {{ depuis = \"sous/a.conf\" }}\n\"a\" = {{ depuis = \"./sous/a.conf\" }} # note\n[valeurs]\nX = \"y\"\n"
    );
    let at = d.path().join("reglages.toml");
    let (out, used) = inline_files(&at, &toml).unwrap();
    let read = d.path().join("sous/a.conf").canonicalize().unwrap();
    assert_eq!(used, [read.clone(), read]);
    assert_eq!(out.lines().count(), toml.lines().count());
    let Object::Config(c) = load(&at, &out).unwrap().object else {
        panic!()
    };
    assert_eq!((c.files["a"].as_str(), c.files["b"].as_str()), (text, text));
    // Le serveur ne lit jamais un chemin.
    assert_eq!(codes(&toml), ["R0262", "R0262"]);
    // Un autre type de fichier n'est pas touché.
    let s = service("");
    assert_eq!(inline_files(&at, &s).unwrap(), (s, vec![]));
}

#[test]
fn only_text_files_of_the_folder_are_read() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("ici");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(d.path().join("dehors"), "secret").unwrap();
    std::os::unix::fs::symlink("../dehors", dir.join("lien")).unwrap();
    std::fs::write(dir.join("binaire"), [0xff, 0xfe]).unwrap();
    std::fs::write(dir.join("gros"), vec![b'x'; 256 * 1024 + 1]).unwrap();
    for bad in [
        "/etc/hostname",
        "../dehors",
        "lien",
        "absent",
        ".",
        "binaire",
        "gros",
    ] {
        let toml = format!("{HEAD}[fichiers]\na = {{ depuis = \"{bad}\" }}\n");
        let e = inline_files(&dir.join("t.toml"), &toml).expect_err(bad);
        assert_eq!(e[0].code, "R0262", "{bad}");
    }
}
