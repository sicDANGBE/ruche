//! La description des champs, la validation et la référence disent la même chose.

use std::collections::BTreeSet;
use std::path::Path;

use ruche_config::niveau::{chemins, niveau_de};
use ruche_config::schema::{
    COMMON, Field, Found, NOTIONS, Need, RESOURCES, Resource, Type, find, from_kube,
};
use ruche_config::{Diagnostic, Kind, Object, load};
use toml_edit::{DocumentMut, Item, TableLike, Value};

const HEAD: &str = "api = \"ruche/v1\"\nname = \"x\"\n";
const IMAGE: &str =
    "registre.example/a@sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// Des fichiers valides qui, à eux tous, écrivent chaque champ.
fn complete(kind: Kind) -> Vec<DocumentMut> {
    let probe = |p: &str, donnees: &str| {
        // Plusieurs copies seulement sans volume.
        let copies = if donnees.is_empty() { 2 } else { 1 };
        // Un seul fichier le fait voir au conteneur ajouté : `[volumes]` doit
        // pouvoir manquer dans un autre.
        let vus = match donnees.contains("ephemere") {
            true => "volumes = { x = \"/g\" }\n",
            false => "",
        };
        format!(
            r#"namespace = "a/b"
node = "h"
copies = {copies}
ports = [80]
type = "stateful"
command = ["/a"]
args = ["b"]
export = true
trace = "autorise"
tmpfs = [{{ path = "/c", size = "1Mi" }}]
image = {{ ref = "{IMAGE}", exceptions = ["P1:/d"] }}
resources = {{ cpu = "1", memory = "2Gi" }}
probe = {{ {p}, interval = "1s", timeout = "1s", failures = 1, start_period = "1s", relance_apres = "1s" }}
demarrage = {{ {p}, timeout = "1s", max = "1s" }}
secrets = {{ x = "/run/secrets/x" }}
load = {{ command = ["/e"] }}
env_de = ["y"]
configs = {{ x = "/n" }}
[env]
X = {{ secret = "f" }}
[containers.x]
image = "{IMAGE}"
exceptions = ["P1:/d"]
cpu = "1"
memory = "1Gi"
probe_tcp = 81
command = ["/a"]
args = ["b"]
tmpfs = ["/c"]
env = {{ X = {{ secret = "f" }} }}
secrets = {{ x = "/run/secrets/x" }}
configs = {{ x = "/i" }}
{vus}{donnees}"#
        )
    };
    let bodies = match kind {
        Kind::Namespace => vec![
            r#"namespace = "plateforme"
registres = ["a.example"]
domaines = ["b.example"]
ports_tcp = 1
images = { niveau = "compat" }
quota = { cpu = "4", memory = "8Gi", disque = "100Gi", debit_disque = "50Mi", projets = 10 }
trace = { url = "https://s3.example/c", region = "d", identifiant = "e", secret = "f", retention_jours = 1 }
"#
            .to_owned(),
        ],
        Kind::Service => vec![
            probe(
                "http = \"/\", port = 80",
                "[volumes]\nx = { path = \"/g\", size = \"1Gi\", ephemere = true }\n",
            ),
            probe(
                "tcp = true, port = 80",
                r#"[volumes]
x = { path = "/g", size = "1Gi" }
data = { path = "/i" }
[sauvegarde]
vers = ["j"]
dossiers = ["x/k", "data"]
exclure = ["x/k/l"]
arret = true
demarrer_apres = ["data/config"]
heure = "03:00"
fuseau = "UTC"
jours = ["lundi"]
"#,
            ),
            probe(
                "exec = [\"/h\"]",
                "[volumes]\nx = { path = \"/g\" }\n[sauvegarde]\nvers = [\"j\"]\nexport = [\"/m\"]\ntoutes_les = \"6h\"\n",
            ),
            probe("exec = [\"/h\"]", ""),
            format!(
                "namespace = \"a/b\"\nnode = \"h\"\nailleurs = true\nimage = {{ ref = \"{IMAGE}\" }}\nresources = {{ cpu = \"1\", memory = \"64Mi\" }}\nprobe = {{ tcp = true, port = 80 }}\n"
            ),
        ],
        Kind::Porte => [
            r#"type = "https", chemin = "/a", http = "clair""#,
            r#"type = "tls", sources = ["192.0.2.0/24"], certificat_client = "requis""#,
        ]
        .map(|e| {
            format!(
                "namespace = \"a/b\"\necoute = {{ hote = \"c.example\", {e} }}\nvers = {{ service = \"d\", port = 1 }}\n"
            )
        })
        .to_vec(),
        Kind::Envol => vec![
            "namespace = \"a\"\nvers = { domaines = [\"b.example\"], ports = [1] }\n".to_owned(),
        ],
        Kind::Secret => vec![
            "namespace = \"a\"\ngenerer = 1\nusage = \"service\"\n".to_owned(),
            "namespace = \"a\"\nvaleur = \"b\"\nusage = \"debug\"\nremplace = \"c\"\n".to_owned(),
        ],
        Kind::Policy => vec![format!(
            r#"namespace = "plateforme"
tls_min = "1.3"
hsts = false
limite_par_ip = 1
sources_tcp = ["192.0.2.0/24"]
debug = {{ outils = "{IMAGE}", outils_trace = "{IMAGE}", depots = ["a.example"] }}
"#
        )],
        Kind::Personne => vec![
            "namespace = \"plateforme\"\nnode = \"h\"\nuid = 1\n".to_owned(),
            "namespace = \"plateforme\"\nuid = 1\ncles = [\"ruche-cle1.AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQFEHwov\"]\n".to_owned(),
            "namespace = \"plateforme\"\nrobot = true\ncles = [\"ruche-cle1.AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQFEHwov\"]\n".to_owned(),
        ],
        Kind::Droit => {
            vec!["namespace = \"a\"\npersonne = \"b\"\ndroits = [\"admin\"]\n".to_owned()]
        }
        Kind::Tache => {
            let reste = format!(
                r#"node = "h"
command = ["/a"]
args = ["b"]
env_de = ["y"]
tmpfs = [{{ path = "/c", size = "1Mi" }}]
image = {{ ref = "{IMAGE}", exceptions = ["P1:/d"] }}
resources = {{ cpu = "1", memory = "2Gi" }}
secrets = {{ x = "/run/secrets/x" }}
configs = {{ x = "/i" }}
[env]
X = {{ secret = "f" }}
[volumes]
x = {{ path = "/g", size = "1Gi" }}
"#
            );
            let quand = [
                r#"heure = "01:00", fuseau = "UTC", jours = ["lundi"]"#,
                r#"toutes_les = "1m""#,
            ];
            let tache = |q: &str| {
                format!(
                    "namespace = \"a/b\"\nhoraire = {{ {q}, rattrapage = \"1s\", duree_max = \"1s\" }}\n{reste}"
                )
            };
            quand.map(tache).to_vec()
        }
        Kind::Disque => [
            "debit_max = \"5Mi\"\npart_max = 50\nheure = \"03:00\"\nfuseau = \"UTC\"\njours = [\"lundi\"]\n",
            "toutes_les = \"6h\"\n",
        ]
        .map(|quand| {
            format!(
                r#"namespace = "plateforme"
type = "vm"
machine = "a"
dossier = "/b"
usage = "sauvegarde"
defaut = true
{quand}"#
            )
        })
        .into_iter()
        .chain([
            "namespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"https://a.example\"\nregion = \"b\"\nseau = \"c\"\nprefixe = \"d\"\nsecret = \"e\"\nreseau_local = true\nusage = \"sauvegarde\"\n"
                .to_owned(),
            "namespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"a.example\"\nexport = \"/b\"\nusage = \"sauvegarde\"\n"
                .to_owned(),
        ])
        .collect(),
        Kind::Config => vec![
            "namespace = \"a\"\n[fichiers]\nx = \"b\"\n[valeurs]\nX = \"b\"\n".to_owned(),
        ],
        Kind::Depot => vec![
            "namespace = \"plateforme\"\nurl = \"https://h.example/a.git\"\nbranche = \"b\"\ndossier = \"c\"\nacces = \"d\"\nnamespaces = [\"e\"]\nsignatures = [\"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB\"]\nretirer = true\n".to_owned(),
        ],
    };
    let doc = |b: &String| format!("{HEAD}kind = \"{kind}\"\n{b}").parse().unwrap();
    bodies.iter().map(doc).collect()
}

fn read(doc: &DocumentMut) -> Result<Object, Vec<Diagnostic>> {
    load(Path::new("t.toml"), &doc.to_string()).map(|l| l.object)
}

/// Chaque champ, avec le chemin de sa table.
fn walk(r: &'static Resource) -> Vec<(Vec<&'static str>, &'static Field)> {
    fn add(
        at: &[&'static str],
        fields: &'static [Field],
        out: &mut Vec<(Vec<&'static str>, &'static Field)>,
    ) {
        for f in fields {
            out.push((at.to_vec(), f));
            let inner = [at, &[f.name]].concat();
            add(&inner, f.fields, out);
        }
    }
    let mut out = Vec::new();
    add(&[], COMMON, &mut out);
    add(&[], r.fields, &mut out);
    out
}

/// Nom écrit dans [`complete`] pour ce champ.
fn key(f: &str) -> &str {
    match f {
        "<nom>" => "x",
        "<NOM>" => "X",
        f => f,
    }
}

/// Table qui contient un champ, si ce fichier complet l'écrit.
fn table<'a>(doc: &'a mut DocumentMut, path: &[&str]) -> Option<&'a mut dyn TableLike> {
    let mut at: &mut dyn TableLike = doc.as_table_mut();
    for p in path {
        let item = at.get_mut(key(p))?;
        at = match item {
            Item::Value(Value::Array(a)) => a.get_mut(0).unwrap().as_inline_table_mut().unwrap(),
            i => i.as_table_like_mut().unwrap(),
        };
    }
    Some(at)
}

/// Les fichiers complets qui écrivent ce champ, après `change`.
fn changed(
    kind: Kind,
    path: &[&str],
    f: &Field,
    change: impl Fn(&mut dyn TableLike, &str),
) -> Vec<(DocumentMut, Result<Object, Vec<Diagnostic>>)> {
    let all = complete(kind).into_iter().filter_map(|mut d| {
        let t = table(&mut d, path)?;
        t.contains_key(key(f.name))
            .then(|| change(t, key(f.name)))?;
        let r = read(&d);
        Some((d, r))
    });
    all.collect()
}

fn set(literal: &str) -> impl Fn(&mut dyn TableLike, &str) {
    let v: Value = literal.parse().unwrap_or_else(|e| panic!("{literal}: {e}"));
    move |t, k| {
        t.insert(k, Item::Value(v.clone()));
    }
}

fn each(mut f: impl FnMut(Kind, &[&'static str], &'static Field, String)) {
    for r in &RESOURCES {
        for (path, field) in walk(r) {
            let name = [&[r.kind.as_str()][..], &path, &[field.name]].concat();
            f(r.kind, &path, field, name.join("."));
        }
    }
}

#[test]
fn complete_files_are_valid_and_write_every_field() {
    for kind in Kind::ALL {
        for d in complete(kind) {
            read(&d).unwrap_or_else(|e| panic!("{d}\n{e:#?}"));
        }
    }
    each(|kind, path, f, name| {
        assert!(!changed(kind, path, f, |_, _| {}).is_empty(), "{name}");
    });
}

#[test]
fn every_described_field_is_read() {
    // Aucun champ n'est une date : s'il est lu, il est refusé.
    each(|kind, path, f, name| {
        for (d, r) in changed(kind, path, f, set("2026-12-27")) {
            let e = r.expect_err(&format!("{name} n'est pas lu :\n{d}"));
            let k = key(f.name);
            let named = |s: &str| s.contains(&format!("`{k}`")) || s.contains(&format!("[{k}]"));
            assert!(e.iter().any(|e| named(&e.message)), "{name} : {e:#?}");
        }
    });
}

#[test]
fn required_means_required() {
    let remove = |t: &mut dyn TableLike, k: &str| {
        t.remove(k);
    };
    each(|kind, path, f, name| {
        let all = changed(kind, path, f, remove);
        let ok = all.iter().filter(|(_, r)| r.is_ok()).count();
        match f.need {
            Need::Required => assert_eq!(ok, 0, "{name} n'est pas obligatoire"),
            Need::Depends(_) => assert!(ok < all.len(), "{name} est facultatif"),
            _ => assert_ne!(ok, 0, "{name} est obligatoire : {all:#?}"),
        }
    });
}

#[test]
fn defaults_are_those_of_the_parser() {
    let remove = |t: &mut dyn TableLike, k: &str| {
        t.remove(k);
    };
    each(|kind, path, f, name| {
        let Need::Default(d) = f.need else { return };
        // Celui-ci est appliqué au montage : voir `ruche-runtime`.
        if name.ends_with(".tmpfs.size") {
            return;
        }
        let without = changed(kind, path, f, remove);
        let with = changed(kind, path, f, set(d));
        let same = without.iter().zip(&with).filter(|((_, a), (_, b))| {
            let (Ok(a), Ok(b)) = (a, b) else { return false };
            assert_eq!(a, b, "{name}");
            true
        });
        assert_ne!(same.count(), 0, "{name}");
    });
}

#[test]
fn examples_and_values_are_accepted() {
    each(|kind, path, f, name| {
        let accepted = |v: &str| {
            changed(kind, path, f, set(v))
                .iter()
                .any(|(_, r)| r.is_ok())
        };
        let list = f.ty == Type::ChoiceList;
        let item = |v: &str| if list { format!("[{v}]") } else { v.to_owned() };
        // Le type et le namespace dépendent de l'objet.
        if !matches!(f.name, "kind" | "namespace") && f.ty != Type::Table {
            assert!(accepted(f.example), "{name} = {}", f.example);
        }
        for (v, _) in f.values {
            assert!(accepted(&item(v)), "{name} = {v}");
        }
        let choice = list || f.ty == Type::Choice;
        assert_eq!(choice, !f.values.is_empty(), "{name}");
        if choice {
            assert!(!accepted(&item("\"autre-chose\"")), "{name}");
        }
    });
}

#[test]
fn resources_are_in_order_with_valid_examples() {
    for (r, kind) in RESOURCES.iter().zip(Kind::ALL) {
        assert_eq!(r.kind, kind);
        assert_eq!(Resource::of(kind).kind, kind);
        let l = load(Path::new("t.toml"), r.example).unwrap_or_else(|e| panic!("{kind} {e:#?}"));
        assert_eq!(l.object.key().kind, kind);
        assert!(l.warnings.is_empty(), "{kind} : {:#?}", l.warnings);
    }
}

#[test]
fn paths_are_found() {
    each(|_, _, f, name| match find(&name) {
        Ok(Found::Field(_, g)) => assert_eq!(f.help, g.last().unwrap().help, "{name}"),
        r => panic!("{name} : {r:?}"),
    });
    for p in [
        "service.volumes.size",
        "service.volumes.data.size",
        "service.volumes.<nom>.size",
    ] {
        assert!(
            matches!(find(p), Ok(Found::Field(_, f)) if f.last().unwrap().name == "size"),
            "{p}"
        );
    }
    assert!(
        matches!(find("service.env.PORT"), Ok(Found::Field(_, f)) if f.last().unwrap().name == "<NOM>")
    );
    assert!(matches!(find("porte"), Ok(Found::Resource(_))));
    assert!(matches!(find("instance"), Ok(Found::Notion(_))));
}

#[test]
fn unknown_paths_suggest_the_closest() {
    let near = |p: &str| find(p).unwrap_err().closest();
    assert_eq!(near("servce").as_deref(), Some("service"));
    assert_eq!(near("service.prob").as_deref(), Some("service.probe"));
    assert_eq!(
        near("service.probe.intervall").as_deref(),
        Some("service.probe.interval")
    );
    assert_eq!(near("service.zzzzzz"), None);
    let e = find("service.ports.x").unwrap_err();
    assert_eq!((e.within.as_str(), e.known.len()), ("service.ports", 0));
}

#[test]
fn kubernetes_words_lead_somewhere() {
    let words = RESOURCES.iter().flat_map(|r| r.kube);
    for w in words.chain(NOTIONS.iter().flat_map(|n| n.kube)) {
        assert!(find(from_kube(w).unwrap()).is_ok(), "{w}");
    }
    assert_eq!(from_kube("pods"), Some("instance"));
    assert_eq!(from_kube("ingress"), Some("porte"));
    assert_eq!(from_kube("ConfigMap"), Some("config"));
    assert_eq!(from_kube("livenessProbe"), Some("service.probe"));
    assert_eq!(from_kube("startupProbe"), Some("service.demarrage"));
    assert_eq!(from_kube("sidecar"), Some("service.containers"));
    assert_eq!(from_kube("CronJob"), Some("tache"));
    assert_eq!(from_kube("autre"), None);
}

#[test]
fn unknown_field_message_points_to_a_real_help_page() {
    let mut pages = 0;
    each(|kind, path, _, name| {
        for mut d in complete(kind) {
            let Some(t) = table(&mut d, path) else {
                continue;
            };
            t.insert("champ_inconnu", Item::Value(1.into()));
            let text = format!("{:?}", read(&d).expect_err(&name));
            let Some((_, rest)) = text.split_once("`ruche explain ") else {
                // `[env]` et `[secrets]` acceptent tout nom.
                assert!(
                    path.iter().any(|p| matches!(
                        *p,
                        "env"
                            | "secrets"
                            | "volumes"
                            | "containers"
                            | "configs"
                            | "fichiers"
                            | "valeurs"
                    )),
                    "{text}"
                );
                continue;
            };
            let page = rest.split('`').next().unwrap();
            assert!(find(page).is_ok(), "{page}");
            pages += 1;
        }
    });
    assert!(pages > 0);
}

const REFERENCE: &str = "../../docs/reference-objets.md";

/// Réécrire la référence : `RUCHE_DOCS=1 cargo test -p ruche-config --test schema`
#[test]
fn reference_is_up_to_date() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(REFERENCE);
    let old = std::fs::read_to_string(&path).unwrap();
    let mut new = put(&old, "écritures", &types());
    new = put(
        &new,
        "objets",
        &RESOURCES.iter().map(chapter).collect::<String>(),
    );
    if std::env::var_os("RUCHE_DOCS").is_some() {
        std::fs::write(&path, &new).unwrap();
        return;
    }
    assert!(
        old == new,
        "docs/reference-objets.md n'est plus à jour : relancez ce test avec RUCHE_DOCS=1"
    );
}

/// Remplace ce qui est entre `<!-- début : nom … -->` et `<!-- fin : nom -->`.
fn put(doc: &str, name: &str, text: &str) -> String {
    let (before, rest) = doc
        .split_once(&format!("<!-- début : {name}"))
        .unwrap_or_else(|| panic!("repère {name}"));
    let (note, rest) = rest.split_once("-->\n").unwrap();
    let end = format!("<!-- fin : {name} -->");
    let (_, after) = rest.split_once(&end).unwrap();
    let text = text.trim();
    format!("{before}<!-- début : {name}{note}-->\n\n{text}\n\n{end}{after}")
}

fn types() -> String {
    let rows = Type::EXPLAINED.map(|t| format!("| {} | {} |\n", t.label(), cell(t.syntax())));
    format!("| Valeur | Écriture |\n|---|---|\n{}", rows.concat())
}

fn cell(s: &str) -> String {
    s.replace('|', "\\|")
}

fn paragraphs(notes: &[&str]) -> String {
    notes.iter().map(|n| format!("{n}\n\n")).collect()
}

fn chapter(r: &Resource) -> String {
    let mut out = format!("## `{}`\n\n{}.\n\n", r.kind, capital(r.summary));
    out += &format!("- Vit dans : {}\n", r.place);
    if !r.kube.is_empty() {
        out += &format!("- Dans Kubernetes : {}\n", r.kube.join(", "));
    }
    out += &format!("\n```toml\n{}```\n\n", r.example);
    out += &paragraphs(r.notes);
    out += &fields("", r.fields);
    out
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    let first = c.next().into_iter().flat_map(char::to_uppercase);
    first.chain(c).collect()
}

/// Tableau des champs, puis chaque section sous son propre titre.
fn fields(at: &str, all: &[Field]) -> String {
    let mut out = String::new();
    let (sections, plain): (Vec<&Field>, Vec<&Field>) =
        all.iter().partition(|f| f.ty == Type::Table);
    if !plain.is_empty() {
        out += "| Champ | Forme | Défaut | Rôle |\n|---|---|---|---|\n";
        for f in &plain {
            out += &row("", f);
            if f.ty == Type::TmpfsList {
                f.fields.iter().for_each(|g| out += &row("tmpfs.", g));
            }
        }
        out += "\n";
        plain.iter().for_each(|f| out += &paragraphs(f.notes));
    }
    for f in sections {
        let path = format!("{at}{}", f.name);
        let need = if f.need == Need::Required {
            " Obligatoire."
        } else {
            ""
        };
        // `[volumes]` ne s'écrit pas seule.
        if let [inner] = f.fields
            && inner.ty == Type::Table
        {
            out += &format!("### `[{path}.{}]`\n\n{}\n\n", inner.name, f.help);
            if inner.fields.iter().any(|f| f.ty == Type::Table) {
                out += &paragraphs(f.notes);
                out += &fields(&format!("{path}.{}.", inner.name), inner.fields);
                continue;
            }
            out += &fields(&format!("{path}.{}.", inner.name), inner.fields);
        } else {
            out += &format!("### `[{path}]`\n\n{}{need}\n\n", f.help);
            out += &fields(&format!("{path}."), f.fields);
        }
        out += &paragraphs(f.notes);
    }
    out
}

fn row(prefix: &str, f: &Field) -> String {
    let need = match f.need {
        Need::Required => "obligatoire".to_owned(),
        Need::Default(d) => format!("`{d}`"),
        Need::Optional => "aucun".to_owned(),
        Need::Depends(d) => d.to_owned(),
    };
    let mut help = f.help.to_owned();
    if !f.values.is_empty() {
        let values = f.values.iter().map(|(v, h)| match h.is_empty() {
            true => format!("`{v}`"),
            false => format!("`{v}` : {h}"),
        });
        let muettes = f.values.iter().all(|(_, h)| h.is_empty());
        let entre = if muettes { ", " } else { ". " };
        help += &format!(". {}", values.collect::<Vec<_>>().join(entre));
    }
    let name = format!("`{prefix}{}`", f.name);
    format!("| {name} | {} | {need} | {} |\n", f.ty.label(), cell(&help))
}

/// Objets de chaque niveau : par ligne, le fichier TOML et ce que l'état en
/// garde, en JSON.
const LEVELS: [&str; 3] = [
    include_str!("niveaux/1.jsonl"),
    include_str!("niveaux/2.jsonl"),
    include_str!("niveaux/3.jsonl"),
];

fn level(n: usize) -> Vec<(String, String)> {
    let lines = LEVELS[n - 1].lines();
    lines.map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// S'il ne passe plus, un Ruche plus ancien ne lirait plus ce que celui-ci
/// écrit : donner au champ neuf `#[serde(default, skip_serializing_if = "…")]`.
/// Ne pas refaire le fichier.
#[test]
fn objects_of_each_level_are_written_the_same() {
    let types: BTreeSet<Kind> = level(LEVELS.len())
        .iter()
        .map(|(_, json)| serde_json::from_str::<Object>(json).unwrap().key().kind)
        .collect();
    assert_eq!(types.len(), Kind::ALL.len());
    for (toml, json) in (1..=LEVELS.len()).flat_map(level) {
        let o: Object = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{json} : {e}"));
        assert_eq!(serde_json::to_string(&o).unwrap(), json);
        let lu = load(Path::new("t.toml"), &toml).unwrap().object;
        assert_eq!(serde_json::to_string(&lu).unwrap(), json, "{toml}");
    }
}

/// Un champ ou une valeur que les niveaux d'avant n'ont pas doit dire le sien,
/// dans `NOUVEAUTES` (`niveau.rs`). Un simple texte changé dans [`complete`]
/// arrive ici aussi : reprendre celui du fichier.
#[test]
fn every_later_field_states_its_level() {
    let lire = |(_, json): (String, String)| chemins(&serde_json::from_str(&json).unwrap());
    let anciens: BTreeSet<String> = (1..LEVELS.len()).flat_map(level).flat_map(lire).collect();
    let dernier = u32::try_from(LEVELS.len()).unwrap();
    for kind in Kind::ALL {
        for d in complete(kind) {
            for c in chemins(&read(&d).unwrap()) {
                // Un volume de plus, au nom libre : `x` montre déjà ses champs.
                if c.starts_with("Service.volumes.data") {
                    continue;
                }
                let sait = anciens.contains(&c) || niveau_de(&c) == Some(dernier);
                assert!(sait, "{c} n'a pas de niveau, ou un trop vieux");
            }
        }
    }
}

/// A écrit `niveaux/3.jsonl` ; sert de modèle pour le prochain niveau.
#[test]
#[ignore = "écrit les objets de référence d'un niveau"]
fn write_the_reference_objects() {
    let mut texte = String::new();
    for kind in Kind::ALL {
        for d in complete(kind) {
            let json = serde_json::to_string(&read(&d).unwrap()).unwrap();
            texte += &serde_json::to_string(&(d.to_string(), json)).unwrap();
            texte.push('\n');
        }
    }
    let f = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/niveaux/3.jsonl");
    std::fs::write(f, texte).unwrap();
}
