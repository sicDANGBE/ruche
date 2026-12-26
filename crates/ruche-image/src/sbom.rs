//! Liste des paquets d'une image (SBOM), au format CycloneDX 1.5.
//!
//! On lit ce que l'image dit d'elle-même : bases des paquets du système et
//! fichiers de verrouillage. Ce qu'on ne sait pas lire est signalé, jamais
//! passé sous silence : une liste qui se croit complète est pire que pas de
//! liste.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};

use crate::RootfsLayers;

/// Un paquet. L'ordre de tri est celui de la sortie.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Package {
    name: String,
    version: Option<String>,
    /// Fichier où il a été lu en premier.
    source: String,
}

/// Paquets trouvés dans une image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sbom {
    /// Par identifiant universel (`pkg:…`).
    packages: BTreeMap<String, Package>,
    /// Ce qui n'a pas pu être lu.
    incomplete: BTreeSet<String>,
}

/// À augmenter quand la lecture s'améliore : les listes d'avant sont refaites.
pub(crate) const VERSION: u32 = 1;
/// Fichier de verrouillage lu au plus : le JSON lu occupe bien plus en mémoire.
const MAX_LOCK: usize = 8 * 1024 * 1024;

impl Sbom {
    /// Identifiants des paquets, triés.
    pub fn purls(&self) -> impl Iterator<Item = &str> {
        self.packages.keys().map(String::as_str)
    }

    /// Document CycloneDX : les mêmes octets pour la même image.
    pub fn to_cyclonedx(&self) -> Vec<u8> {
        let components: Vec<Value> = self
            .packages
            .iter()
            .map(|(purl, p)| {
                let mut c = json!({
                    "type": "library",
                    "bom-ref": purl,
                    "name": p.name,
                    "purl": purl,
                    "properties": [{ "name": "ruche:source", "value": p.source }],
                });
                if let Some(v) = &p.version {
                    c["version"] = json!(v);
                }
                c
            })
            .collect();
        let notes: Vec<Value> = self
            .incomplete
            .iter()
            .map(|n| json!({ "name": "ruche:incomplet", "value": n }))
            .collect();
        // Même sans rien d'illisible, un programme copié à la main échappe
        // à toute base : on ne promet pas « complet ».
        let aggregate = match self.incomplete.is_empty() {
            true => "unknown",
            false => "incomplete",
        };
        let doc = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.5",
            "version": 1,
            "metadata": { "component": { "type": "container", "name": "image" }, "properties": notes },
            "components": components,
            "compositions": [{ "aggregate": aggregate }],
        });
        doc.to_string().into_bytes()
    }

    fn add(&mut self, purl: String, name: &str, version: Option<&str>, source: &str) {
        self.packages.entry(purl).or_insert_with(|| Package {
            name: name.to_owned(),
            version: version.map(str::to_owned),
            source: source.to_owned(),
        });
    }
}

/// Encodage des identifiants `pkg:` : tout sauf lettres, chiffres et `-._~`.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `pkg:type/a/b@version`, chaque partie encodée.
fn purl(kind: &str, path: &[&str], version: Option<&str>) -> String {
    let path: Vec<String> = path.iter().map(|p| enc(p)).collect();
    let version = version.map(|v| format!("@{}", enc(v))).unwrap_or_default();
    format!("pkg:{kind}/{}{version}", path.join("/"))
}

/// Fichiers intéressants d'une image, par chemin absolu, tels qu'on les voit.
fn interesting(layers: &RootfsLayers) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for root in &layers.lower_dirs {
        if !seen.insert(root) {
            continue;
        }
        let mut todo = vec![root.clone()];
        while let Some(dir) = todo.pop() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let (path, name) = (e.path(), e.file_name());
                let name = name.to_string_lossy();
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                let wanted = match is_dir {
                    true => name == "node_modules" || name.ends_with(".dist-info"),
                    false => {
                        matches!(
                            &*name,
                            "package-lock.json" | "poetry.lock" | "composer.lock" | "pom.xml"
                        ) || name.ends_with(".jar")
                    }
                };
                let rel = path.strip_prefix(root).unwrap_or(&path);
                if wanted && layers.lookup(rel).as_ref() == Some(&path) {
                    found.insert(format!("/{}", rel.to_string_lossy()));
                }
                if is_dir {
                    todo.push(path);
                }
            }
        }
    }
    found
}

/// Lit les paquets d'une image.
pub fn generate(layers: &RootfsLayers) -> Sbom {
    let mut out = Sbom::default();
    system(layers, &mut out);
    let files = interesting(layers);
    let vendored = |p: &str| p.matches("/node_modules/").count() > 0;
    for f in &files {
        let parse: fn(&str, &str, &mut Sbom) -> Option<()> = match f.rsplit('/').next() {
            // Un module livré avec son propre verrou n'a pas installé ce qu'il cite.
            Some("package-lock.json") if !vendored(f) => npm,
            Some("poetry.lock") => poetry,
            Some("composer.lock") => composer,
            Some("pom.xml") => pom,
            _ => continue,
        };
        let read = layers.read(f).filter(|b| b.len() <= MAX_LOCK);
        let read = read.and_then(|b| String::from_utf8(b).ok());
        if read.and_then(|t| parse(&t, f, &mut out)).is_none() {
            out.incomplete
                .insert(format!("{f} : illisible ou trop gros"));
        }
    }
    unlisted(&files, &mut out);
    out
}

/// Bibliothèques présentes que rien ne liste.
fn unlisted(files: &BTreeSet<String>, out: &mut Sbom) {
    let python = out.packages.keys().any(|p| p.starts_with("pkg:pypi/"));
    let mut said_jar = false;
    for f in files {
        let (dir, name) = f.rsplit_once('/').unwrap_or(("", f));
        if name == "node_modules" && !f[..f.len() - name.len()].contains("/node_modules/") {
            if !files.contains(&format!("{dir}/package-lock.json")) {
                out.incomplete
                    .insert(format!("{f} : modules Node sans package-lock.json"));
            }
        } else if name.ends_with(".dist-info") && !python {
            out.incomplete
                .insert(format!("{dir} : paquets Python sans poetry.lock"));
        } else if name.ends_with(".jar") && !said_jar {
            said_jar = true;
            out.incomplete
                .insert(format!("{f} : bibliothèques des archives Java non lues"));
        }
    }
}

/// Vrai si `at` est un dossier de cette couche, sans aucun lien en chemin : une
/// couche du dessous peut en avoir un que l'image ne montre plus.
fn real_dir(layer: &Path, at: &Path) -> bool {
    let mut cur = layer.to_owned();
    at.components().all(|c| {
        cur.push(c);
        std::fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir())
    })
}

/// Champs `Clé: valeur` d'une base, paquet par paquet.
fn stanzas<'a>(text: &'a str, sep: &'a str) -> impl Iterator<Item = BTreeMap<&'a str, &'a str>> {
    text.split("\n\n").map(move |b| {
        let lines = b.lines().filter(|l| !l.starts_with([' ', '\t']));
        lines.filter_map(|l| l.split_once(sep)).collect()
    })
}

fn system(layers: &RootfsLayers, out: &mut Sbom) {
    let text = |p: &str| {
        let b = layers.read(p)?;
        Some(String::from_utf8_lossy(&b).into_owned())
    };
    let os = text("etc/os-release").or_else(|| text("usr/lib/os-release"));
    let id = |default: &str| {
        let os = os.as_deref().unwrap_or_default();
        os.lines()
            .find_map(|l| l.strip_prefix("ID="))
            .map(|v| v.trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_owned())
    };
    let mut add = |kind, distro: &str, f: (&str, &str, Option<&&str>), source: &str| {
        let mut p = purl(kind, &[distro, f.0], Some(f.1));
        if let Some(a) = f.2 {
            p += &format!("?arch={}", enc(a));
        }
        out.add(p, f.0, Some(f.1), source);
    };

    if let Some(db) = text("lib/apk/db/installed") {
        for s in stanzas(&db, ":") {
            if let (Some(n), Some(v)) = (s.get("P"), s.get("V")) {
                add(
                    "apk",
                    &id("alpine"),
                    (n, v, s.get("A")),
                    "/lib/apk/db/installed",
                );
            }
        }
    }
    let mut dpkg = |db: &str, source: &str| {
        for s in stanzas(db, ": ") {
            // Absent chez distroless, où tout ce qui est cité est installé.
            let installed = s.get("Status").is_none_or(|v| v.ends_with(" installed"));
            if let (Some(n), Some(v), true) = (s.get("Package"), s.get("Version"), installed) {
                add("deb", &id("debian"), (n, v, s.get("Architecture")), source);
            }
        }
    };
    if let Some(db) = text("var/lib/dpkg/status") {
        dpkg(&db, "/var/lib/dpkg/status");
    }
    let dir = "var/lib/dpkg/status.d";
    let at = layers.resolve(dir).unwrap_or_default();
    let names: BTreeSet<_> = layers
        .lower_dirs
        .iter()
        .filter(|l| !at.as_os_str().is_empty() && real_dir(l, &at))
        .filter_map(|l| std::fs::read_dir(l.join(&at)).ok())
        .flat_map(|d| d.flatten().map(|e| e.file_name()))
        .collect();
    for n in names {
        let p = Path::new(dir).join(&n);
        if let Some(db) = text(&p.to_string_lossy()) {
            dpkg(&db, &format!("/{}", p.display()));
        }
    }
    let rpm = [
        "var/lib/rpm/rpmdb.sqlite",
        "var/lib/rpm/Packages",
        "var/lib/rpm/Packages.db",
        "usr/lib/sysimage/rpm/rpmdb.sqlite",
        "usr/lib/sysimage/rpm/Packages.db",
    ];
    if let Some(p) = rpm.iter().find(|p| layers.lookup(p).is_some()) {
        out.incomplete
            .insert(format!("/{p} : base RPM, que Ruche ne lit pas"));
    }
}

fn npm(text: &str, file: &str, out: &mut Sbom) -> Option<()> {
    let v: Value = serde_json::from_str(text).ok()?;
    let mut add = |name: &str, p: &Value| {
        if let Some(version) = p["version"].as_str() {
            let path: Vec<&str> = name.splitn(2, '/').collect();
            out.add(purl("npm", &path, Some(version)), name, Some(version), file);
        }
    };
    if let Some(all) = v["packages"].as_object() {
        for (path, p) in all {
            // Un lien vers un dossier voisin n'a pas de version : ignoré.
            if let Some((_, name)) = path.rsplit_once("node_modules/") {
                add(p["name"].as_str().unwrap_or(name), p);
            }
        }
        return Some(());
    }
    let mut todo = vec![v["dependencies"].as_object()?];
    while let Some(deps) = todo.pop() {
        for (name, p) in deps {
            add(name, p);
            todo.extend(p["dependencies"].as_object());
        }
    }
    Some(())
}

fn poetry(text: &str, file: &str, out: &mut Sbom) -> Option<()> {
    let doc: toml_edit::DocumentMut = text.parse().ok()?;
    for p in doc.get("package")?.as_array_of_tables()? {
        let field = |k| p.get(k).and_then(|v| v.as_str());
        let (Some(name), version) = (field("name"), field("version")) else {
            continue;
        };
        let normal = name.to_ascii_lowercase().replace(['_', '.'], "-");
        out.add(purl("pypi", &[&normal], version), name, version, file);
    }
    Some(())
}

fn composer(text: &str, file: &str, out: &mut Sbom) -> Option<()> {
    let v: Value = serde_json::from_str(text).ok()?;
    let main = v.get("packages")?.as_array()?;
    let dev = v["packages-dev"].as_array().into_iter().flatten();
    for p in main.iter().chain(dev) {
        if let Some(name) = p["name"].as_str() {
            let version = p["version"].as_str();
            let path: Vec<&str> = name.split('/').collect();
            out.add(purl("composer", &path, version), name, version, file);
        }
    }
    Some(())
}

/// Retire chaque bloc `<!-- … -->`, `<tag>…</tag>`.
fn without(text: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(open) {
        out.push_str(before);
        rest = after.split_once(close).map_or("", |(_, r)| r);
    }
    out + rest
}

/// Contenu du premier `<tag>`.
fn inner<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{tag}>"))?;
    Some(rest.split_once(&format!("</{tag}>"))?.0.trim())
}

/// Dépendances directes d'un `pom.xml`. Pas d'analyseur XML complet : ce
/// fichier est écrit par Maven et n'a ni entités ni attributs à ces endroits.
fn pom(text: &str, file: &str, out: &mut Sbom) -> Option<()> {
    let mut xml = without(text, "<!--", "-->");
    if !xml.contains("<project") {
        return None;
    }
    let properties = inner(&xml, "properties").unwrap_or_default().to_owned();
    // `<nom>valeur</nom>`, l'un après l'autre.
    let tags = properties.split('<').filter_map(|t| t.split_once('>'));
    let properties: BTreeMap<&str, &str> = tags
        .filter(|(name, _)| !name.starts_with('/'))
        .map(|(name, value)| (name, value.trim()))
        .collect();
    for tag in ["dependencyManagement", "build", "profiles", "exclusions"] {
        xml = without(&xml, &format!("<{tag}>"), &format!("</{tag}>"));
    }
    let mut rest = xml.as_str();
    while let Some((_, after)) = rest.split_once("<dependency>") {
        let (block, tail) = after.split_once("</dependency>")?;
        rest = tail;
        let (Some(group), Some(name)) = (inner(block, "groupId"), inner(block, "artifactId"))
        else {
            continue;
        };
        let version = inner(block, "version").and_then(|v| {
            match v.strip_prefix("${").and_then(|v| v.strip_suffix('}')) {
                Some(p) => properties.get(p).copied(),
                None => Some(v),
            }
        });
        out.add(purl("maven", &[group, name], version), name, version, file);
    }
    Some(())
}
