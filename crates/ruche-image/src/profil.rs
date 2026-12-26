//! Profil Ruche : ce qu'on attend d'une image durcie (spec, §3).

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::faits::{by_content, published};
use crate::{ImageConfig, LayerFacts, RootfsLayers};

/// Étiquette : dossiers à donner en mémoire, séparés par des virgules.
pub const LABEL_TMPFS: &str = "io.ruche.tmpfs";
/// Étiquette : dossiers à garder dans un volume, séparés par des virgules.
pub const LABEL_VOLUMES: &str = "io.ruche.volumes";

/// Dossiers que Ruche rend toujours inscriptibles.
const ALWAYS_WRITABLE: [&str; 2] = ["/tmp", "/run"];

/// Règle du profil.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Rule {
    P1,
    P2,
    P3,
    P4,
    P5,
    P6,
    P7,
    P8,
    P9,
    P10,
    P11,
}

impl Rule {
    /// Toutes, dans l'ordre.
    pub const ALL: [Rule; 11] = [
        Rule::P1,
        Rule::P2,
        Rule::P3,
        Rule::P4,
        Rule::P5,
        Rule::P6,
        Rule::P7,
        Rule::P8,
        Rule::P9,
        Rule::P10,
        Rule::P11,
    ];

    /// Code d'erreur stable.
    pub fn code(self) -> &'static str {
        match self {
            Rule::P1 => "R0801",
            Rule::P2 => "R0802",
            Rule::P3 => "R0803",
            Rule::P4 => "R0804",
            Rule::P5 => "R0805",
            Rule::P6 => "R0806",
            Rule::P7 => "R0807",
            Rule::P8 => "R0808",
            Rule::P9 => "R0809",
            Rule::P10 => "R0810",
            Rule::P11 => "R0811",
        }
    }

    /// Ce que la règle demande.
    pub fn title(self) -> &'static str {
        match self {
            Rule::P1 => "utilisateur non root",
            Rule::P2 => "aucun fichier setuid, aucune capacité de fichier",
            Rule::P3 => "rien d'inscriptible par tous hors de /tmp et /var/tmp",
            Rule::P4 => "une seule couche, dates fixes",
            Rule::P5 => "liste des paquets (SBOM)",
            Rule::P6 => "signature",
            Rule::P7 => "aucune faille critique connue",
            Rule::P8 => "ni shell ni gestionnaire de paquets",
            Rule::P9 => "dossiers inscriptibles déclarés",
            Rule::P10 => "aucun secret dans l'image",
            Rule::P11 => "rien de sensible à portée du débogage",
        }
    }

    /// Vrai si un manque fait refuser l'image au niveau `durci`.
    pub fn blocking(self) -> bool {
        use Rule::*;
        matches!(self, P1 | P2 | P3 | P5 | P9 | P10)
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl FromStr for Rule {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let all = Rule::ALL.into_iter();
        all.into_iter().find(|r| r.to_string() == s).ok_or(())
    }
}

/// Résultat d'une règle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Respectée.
    Ok,
    /// À savoir, sans bloquer.
    Averti,
    /// Manquée : bloque au niveau `durci`.
    Manque,
}

/// Ce qui ne va pas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detail {
    /// Chemin, `env:NOM`… : ce qu'une exception désigne exactement.
    pub sujet: String,
    /// Explication, sans jamais de valeur secrète.
    pub note: Option<String>,
}

/// Avis sur une règle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// Règle.
    pub rule: Rule,
    /// Résultat.
    pub status: Status,
    /// Ce qui ne va pas, trié.
    pub details: Vec<Detail>,
    /// Que faire.
    pub fix: Option<String>,
}

fn detail(sujet: impl Into<String>, note: Option<&str>) -> Detail {
    Detail {
        sujet: sujet.into(),
        note: note.map(str::to_owned),
    }
}

/// Dossiers cités par une étiquette.
pub fn declared(config: &ImageConfig, label: &str) -> Vec<String> {
    let list = config.labels.get(label).map(String::as_str).unwrap_or("");
    list.split([',', ' ', '\n'])
        .map(|p| p.trim_end_matches('/'))
        .filter(|p| p.starts_with('/'))
        .map(str::to_owned)
        .collect()
}

/// Compare une image au profil : un avis par règle, dans l'ordre.
///
/// `facts` suit l'ordre de `layers.lower_dirs` ; `sbom` : la liste des
/// paquets existe.
pub fn check(layers: &RootfsLayers, facts: &[LayerFacts], sbom: bool) -> Vec<Verdict> {
    Rule::ALL
        .into_iter()
        .map(|rule| {
            let (mut details, fix) = match rule {
                Rule::P1 => (user(layers), "`ruche harden` crée l'utilisateur 65532"),
                Rule::P2 => (
                    visible(layers, facts, |f| [&f.setuid[..], &f.file_caps[..]]),
                    "`ruche harden` retire ces droits",
                ),
                Rule::P3 => (
                    visible(layers, facts, |f| [&f.world_writable[..], &[]]),
                    "`ruche harden` ferme ces chemins",
                ),
                Rule::P4 => (reproducible(layers, facts), "rien à faire : simple constat"),
                Rule::P5 => (
                    match sbom {
                        true => vec![],
                        false => vec![detail("SBOM", Some("absente"))],
                    },
                    "Ruche la génère pendant ce contrôle",
                ),
                Rule::P6 => (
                    vec![detail("signature", Some("non vérifiée"))],
                    "prévu avec la signature des images",
                ),
                Rule::P7 => (
                    vec![detail("failles", Some("non vérifié"))],
                    "lancez `trivy image <ref>` ou `grype <ref>`",
                ),
                Rule::P8 => (tools(layers), "partez d'une image sans shell (distroless)"),
                Rule::P9 => (
                    undeclared(&layers.config),
                    "`ruche harden` les déclare d'après les VOLUME de l'image",
                ),
                Rule::P10 => (
                    secrets(&layers.config, facts),
                    "retirez le secret, changez-le, puis reconstruisez l'image : une couche du dessus ne l'efface pas",
                ),
                Rule::P11 => (
                    exposed(layers, facts),
                    "fermez l'interface de débogage, réservez ces fichiers à leur utilisateur",
                ),
            };
            details.sort_by(|a, b| (&a.sujet, &a.note).cmp(&(&b.sujet, &b.note)));
            details.dedup();
            let status = match (details.is_empty(), rule.blocking()) {
                (true, _) => Status::Ok,
                (false, true) => Status::Manque,
                (false, false) => Status::Averti,
            };
            Verdict {
                rule,
                status,
                details,
                fix: (status != Status::Ok).then(|| fix.to_owned()),
            }
        })
        .collect()
}

/// uid d'un `USER` (`uid`, `nom`, avec ou sans `:groupe`), s'il existe.
pub(crate) fn uid_of(layers: &RootfsLayers, user: &str) -> Option<u32> {
    let name = user.split(':').next().unwrap_or(user);
    if let Ok(n) = name.parse() {
        return Some(n);
    }
    let passwd = layers.read("etc/passwd")?;
    String::from_utf8_lossy(&passwd).lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next() == Some(name))
            .then(|| f.nth(1)?.parse().ok())
            .flatten()
    })
}

/// uid et gid d'un `USER` ; sans groupe écrit, celui de `/etc/passwd`, sinon
/// le même numéro que l'utilisateur.
pub(crate) fn ids_of(layers: &RootfsLayers, user: &str) -> Option<(u32, u32)> {
    let uid = uid_of(layers, user)?;
    let field = |file: &str, key: usize, value: &str, want: usize| -> Option<u32> {
        let text = layers.read(file)?;
        let text = String::from_utf8_lossy(&text);
        let mut lines = text.lines().map(|l| l.split(':').collect::<Vec<_>>());
        lines
            .find(|f| f.get(key) == Some(&value))?
            .get(want)?
            .parse()
            .ok()
    };
    let gid = match user.split_once(':') {
        Some((_, g)) => g.parse().ok().or_else(|| field("etc/group", 0, g, 2)),
        None => field("etc/passwd", 2, &uid.to_string(), 3),
    };
    Some((uid, gid.unwrap_or(uid)))
}

fn user(layers: &RootfsLayers) -> Vec<Detail> {
    let Some(u) = layers.config.user.as_deref() else {
        return vec![detail("USER", Some("absent : le programme tourne en root"))];
    };
    match uid_of(layers, u) {
        Some(0) => vec![detail(u, Some("uid 0, donc root"))],
        Some(_) => vec![],
        None => vec![detail(u, Some("absent de /etc/passwd"))],
    }
}

/// Chemins relevés dans une couche et que rien ne cache au-dessus.
pub(crate) fn visible<'a>(
    layers: &RootfsLayers,
    facts: &'a [LayerFacts],
    pick: impl Fn(&'a LayerFacts) -> [&'a [String]; 2],
) -> Vec<Detail> {
    let mut out = Vec::new();
    for (dir, f) in layers.lower_dirs.iter().zip(facts) {
        for p in pick(f).into_iter().flatten() {
            if shows(layers, dir, p).is_some() {
                out.push(detail(p, None));
            }
        }
    }
    out
}

/// Fichier de l'hôte, si c'est bien celui de la couche `dir` que l'on voit.
fn shows(layers: &RootfsLayers, dir: &Path, path: &str) -> Option<std::path::PathBuf> {
    layers.lookup(path).filter(|real| real.starts_with(dir))
}

fn reproducible(layers: &RootfsLayers, facts: &[LayerFacts]) -> Vec<Detail> {
    let mut out = Vec::new();
    if layers.lower_dirs.len() > 1 {
        let n = format!("{} couches", layers.lower_dirs.len());
        out.push(detail("couches", Some(&n)));
    }
    if facts.iter().any(|f| !f.fixed_time) {
        out.push(detail("dates", Some("différentes d'un fichier à l'autre")));
    }
    out
}

/// Noms des shells et gestionnaires de paquets courants.
const TOOLS: [&str; 15] = [
    "sh", "bash", "dash", "ash", "zsh", "busybox", "apk", "apt", "apt-get", "dpkg", "rpm", "yum",
    "dnf", "microdnf", "pacman",
];

fn tools(layers: &RootfsLayers) -> Vec<Detail> {
    let mut out = Vec::new();
    for dir in ["bin", "sbin", "usr/bin", "usr/sbin", "usr/local/bin"] {
        for t in TOOLS {
            let p = Path::new(dir).join(t);
            // Sans suivre les liens : `/bin` renvoie souvent à `/usr/bin`.
            if layers.lookup(&p).is_some() {
                out.push(detail(format!("/{}", p.display()), None));
            }
        }
    }
    out
}

/// Vrai si `path` est dans l'un de ces dossiers, ou dans un dossier que
/// Ruche rend toujours inscriptible.
pub(crate) fn covered(path: &str, known: &[String]) -> bool {
    let known = known.iter().map(String::as_str).chain(ALWAYS_WRITABLE);
    known.into_iter().any(|k| Path::new(path).starts_with(k))
}

/// `VOLUME` que ni l'image ni Ruche ne rendent inscriptibles.
fn undeclared(config: &ImageConfig) -> Vec<Detail> {
    let known: Vec<String> = [LABEL_TMPFS, LABEL_VOLUMES]
        .into_iter()
        .flat_map(|l| declared(config, l))
        .collect();
    let volumes = config.volumes.iter();
    volumes
        .map(|v| v.trim_end_matches('/'))
        .filter(|v| !covered(v, &known))
        .map(|v| detail(v, Some("VOLUME sans étiquette io.ruche")))
        .collect()
}

fn secrets(config: &ImageConfig, facts: &[LayerFacts]) -> Vec<Detail> {
    let mut out: Vec<Detail> = facts
        .iter()
        .flat_map(|f| &f.secrets)
        .filter(|h| !published(&h.path))
        .map(|h| detail(&h.path, Some(&h.motif)))
        .collect();
    for e in &config.env {
        let (k, v) = e.split_once('=').unwrap_or((e, ""));
        if env_secret(k, v) {
            out.push(detail(format!("env:{k}"), Some("variable de l'image")));
        }
    }
    let args = [("ENTRYPOINT", &config.entrypoint), ("CMD", &config.cmd)];
    for (what, words) in args {
        if words.iter().any(|w| !by_content(w.as_bytes()).is_empty()) {
            out.push(detail(what, Some("jeton ou clé dans la commande")));
        }
    }
    out
}

/// Les images officielles exposent des empreintes et des clés publiques sous
/// des noms trompeurs (`GPG_KEY`, `GO_SHA256`).
fn env_secret(name: &str, value: &str) -> bool {
    if !by_content(value.as_bytes()).is_empty() {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    let public = ["GPG", "SHA", "CHECKSUM", "DIGEST"];
    let switch = ["", "yes", "no", "true", "false", "0", "1"];
    !public.iter().any(|w| upper.contains(w))
        && !switch.contains(&value.to_ascii_lowercase().as_str())
        && ruche_core::declared_secret(name, value)
}

/// Ce qu'une session de débogage verrait sans traçage (spec, §9.2.1).
fn exposed(layers: &RootfsLayers, facts: &[LayerFacts]) -> Vec<Detail> {
    let mut out = Vec::new();
    for (dir, f) in layers.lower_dirs.iter().zip(facts) {
        for h in &f.secrets {
            let readable = shows(layers, dir, &h.path)
                .and_then(|p| std::fs::symlink_metadata(p).ok())
                .is_some_and(|m| m.permissions().mode() & 0o004 != 0);
            if readable {
                out.push(detail(&h.path, Some("lisible par tous")));
            }
        }
    }
    let c = &layers.config;
    let options = ["NODE_OPTIONS", "JAVA_TOOL_OPTIONS", "JAVA_OPTS"];
    let env = c.env.iter().filter(|e| {
        let name = e.split('=').next().unwrap_or_default();
        options.contains(&name)
    });
    let words = c.entrypoint.iter().chain(&c.cmd).chain(env);
    if words.into_iter().any(|w| debug_port(w)) {
        let note = "Node ou JVM ouvert au débogage : tout l'environnement y est lisible";
        out.push(detail("commande", Some(note)));
    }
    out
}

fn debug_port(word: &str) -> bool {
    word.contains("--inspect")
        || word.contains("jdwp")
        || word
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "9229" || w == "5005")
}
