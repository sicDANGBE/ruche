//! Passage d'un document TOML brut à un objet validé.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::ops::Range;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use ruche_core::{CleAdmin, CleSsh, Cpu, Memory, Name, NamespacePath, PLATFORM};
use toml_edit::{Item, TableLike};

use crate::diag::{Diagnostic, SourceMap};
use crate::horaire::{Horaire, Jour, Quand, fuseau_connu};
use crate::objects::*;
use crate::parse::{RawDocument, parse_document};
use crate::schema::{self, Field};

/// Un objet validé et ses avertissements.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// L'objet.
    pub object: Object,
    /// Avertissements (le fichier reste accepté).
    pub warnings: Vec<Diagnostic>,
}

/// Lit et valide un fichier d'objet. Renvoie toutes les erreurs trouvées.
pub fn load(path: &Path, source: &str) -> Result<Loaded, Vec<Diagnostic>> {
    let raw = parse_document(path, source)?;
    let mut cx = Cx {
        map: raw.source(),
        kind: raw.kind(),
        errors: Vec::new(),
        warnings: Vec::new(),
        within: String::new(),
    };
    let object = build(&mut cx, &raw);
    match object {
        Some(object) if cx.errors.is_empty() => Ok(Loaded {
            object,
            warnings: cx.warnings,
        }),
        _ => Err(cx.errors),
    }
}

struct Cx<'a> {
    map: &'a SourceMap,
    kind: &'a str,
    errors: Vec<Diagnostic>,
    warnings: Vec<Diagnostic>,
    /// Table où sont prises les sections : vide à la racine, sinon son nom et
    /// un point.
    within: String,
}

/// Nom de la table principale dans les messages.
const ROOT: &str = "la racine";

/// Une table en cours de lecture : on note les clés lues pour signaler les autres.
struct Sec<'t> {
    t: &'t dyn TableLike,
    label: String,
    span: Range<usize>,
}

impl Cx<'_> {
    fn err(
        &mut self,
        code: &'static str,
        msg: impl Into<String>,
        span: Range<usize>,
    ) -> &mut Diagnostic {
        self.errors
            .push(Diagnostic::error(code, msg).at(self.map, span));
        self.errors.last_mut().expect("poussé juste avant")
    }

    /// Signale les champs que [`schema`] ne décrit pas.
    fn unknown_keys(&mut self, sec: &Sec<'_>, fields: &[Field]) {
        let names = fields.iter().map(|f| f.name).collect();
        self.keys_outside(sec, names);
    }

    /// De même à la racine, avec les champs communs à tous les objets.
    fn unknown_root(&mut self, root: &Sec<'_>, fields: &[Field]) {
        let names = schema::COMMON.iter().chain(fields).map(|f| f.name);
        self.keys_outside(root, names.collect());
    }

    fn keys_outside(&mut self, sec: &Sec<'_>, allowed: Vec<&str>) {
        for (k, item) in sec.t.iter() {
            if allowed.contains(&k) {
                continue;
            }
            let span = sec
                .t
                .key(k)
                .and_then(|k| k.span())
                .or_else(|| item.span())
                .unwrap_or(0..0);
            let mut d =
                Diagnostic::error("R0104", format!("champ inconnu `{k}` dans {}", sec.label))
                    .at(self.map, span)
                    .label("champ inconnu");
            d = match closest(k, &allowed) {
                Some(s) => d.help(format!("vouliez-vous dire `{s}` ?")),
                None => d.help(format!(
                    "champs permis : {} ; `ruche explain {}` les détaille",
                    allowed.join(", "),
                    self.path(sec),
                )),
            };
            self.errors.push(d);
        }
    }

    /// Chemin de cette table pour `ruche explain`.
    fn path(&self, sec: &Sec<'_>) -> String {
        // `la racine`, `[probe]`, `[volumes.data]`, `[env] NOM` ou `tmpfs`.
        match sec.label.strip_prefix('[').and_then(|l| l.split_once(']')) {
            Some((name, _)) => format!("{}.{name}", self.kind),
            None if sec.label == ROOT => self.kind.to_owned(),
            None => format!("{}.{}", self.kind, sec.label),
        }
    }

    fn item_span(sec: &Sec<'_>, key: &str) -> Range<usize> {
        sec.t
            .get(key)
            .and_then(Item::span)
            .unwrap_or(sec.span.clone())
    }

    fn missing(&mut self, sec: &Sec<'_>, key: &str, example: &str) {
        // Déjà signalé comme faute de frappe (`memroy` → `memory`) : pas de second message.
        let typo_help = format!("vouliez-vous dire `{key}` ?");
        let label = format!("dans {}", sec.label);
        if self.errors.iter().any(|e| {
            e.code == "R0104"
                && e.help.as_deref() == Some(&typo_help)
                && e.message.ends_with(&label)
        }) {
            return;
        }
        self.err(
            "R0106",
            format!("champ `{key}` manquant dans {}", sec.label),
            sec.span.clone(),
        )
        .help = Some(format!("ajoutez par exemple `{example}`"));
    }

    fn wrong_type(&mut self, sec: &Sec<'_>, key: &str, expected: &str) {
        let span = Self::item_span(sec, key);
        self.err(
            "R0107",
            format!("`{key}` dans {} doit être {expected}", sec.label),
            span,
        );
    }

    fn opt_str(&mut self, sec: &Sec<'_>, key: &str) -> Option<String> {
        let item = sec.t.get(key)?;
        match item.as_str() {
            Some(s) => Some(s.to_owned()),
            None => {
                self.wrong_type(sec, key, "une chaîne");
                None
            }
        }
    }

    fn req_str(&mut self, sec: &Sec<'_>, key: &str, example: &str) -> Option<String> {
        if sec.t.get(key).is_none() {
            self.missing(sec, key, example);
            return None;
        }
        self.opt_str(sec, key)
    }

    fn opt_int(&mut self, sec: &Sec<'_>, key: &str, max: i64) -> Option<i64> {
        let item = sec.t.get(key)?;
        match item.as_integer() {
            Some(n) if (0..=max).contains(&n) => Some(n),
            Some(_) => {
                let span = Self::item_span(sec, key);
                self.err("R0107", format!("`{key}` hors limites (0 à {max})"), span);
                None
            }
            None => {
                self.wrong_type(sec, key, "un entier");
                None
            }
        }
    }

    fn port(&mut self, sec: &Sec<'_>, key: &str, required: bool) -> Option<u16> {
        if required && sec.t.get(key).is_none() {
            self.missing(sec, key, &format!("{key} = 8080"));
            return None;
        }
        let n = self.opt_int(sec, key, i64::from(u16::MAX))?;
        u16::try_from(n).ok()
    }

    fn opt_bool(&mut self, sec: &Sec<'_>, key: &str) -> Option<bool> {
        let item = sec.t.get(key)?;
        match item.as_bool() {
            Some(b) => Some(b),
            None => {
                self.wrong_type(sec, key, "`true` ou `false`");
                None
            }
        }
    }

    fn str_list(&mut self, sec: &Sec<'_>, key: &str) -> Option<Vec<String>> {
        let item = sec.t.get(key)?;
        let arr = item.as_array().map(|a| {
            a.iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        });
        match arr {
            Some(Some(v)) => Some(v),
            _ => {
                self.wrong_type(sec, key, "une liste de chaînes");
                None
            }
        }
    }

    /// Mots d'une commande. Ils se lisent dans `ruche get`, dans l'audit et
    /// dans la liste des processus : un secret n'a rien à y faire.
    fn words(&mut self, sec: &Sec<'_>, key: &str) -> Option<Vec<String>> {
        let v = self.str_list(sec, key)?;
        let span = Cx::item_span(sec, key);
        if v.iter().any(|w| w.contains('\0')) {
            self.err("R0207", format!("`{key}` contient un octet nul"), span);
            return None;
        }
        if v.iter().any(|w| ruche_core::declared_secret("", w)) {
            self.warnings.push(
                Diagnostic::warning("W0203", format!("`{key}` contient un secret en clair"))
                    .at(self.map, span)
                    .label("visible dans `ruche get`, l'audit et la liste des processus")
                    .help("donnez-le par un fichier, avec la section `[secrets]`"),
            );
        }
        Some(v)
    }

    /// Commande : au moins un programme.
    fn program(&mut self, sec: &Sec<'_>, key: &str) -> Option<Vec<String>> {
        let v = self.words(sec, key)?;
        if v.first().is_none_or(String::is_empty) {
            let span = Cx::item_span(sec, key);
            self.err("R0207", format!("`{key}` ne nomme aucun programme"), span)
                .help = Some(format!(
                "par exemple `{key} = [\"/bin/programme\", \"argument\"]`"
            ));
            return None;
        }
        Some(v)
    }

    fn port_list(&mut self, sec: &Sec<'_>, key: &str) -> Option<Vec<u16>> {
        let item = sec.t.get(key)?;
        let arr = item.as_array().map(|a| {
            a.iter()
                .map(|v| v.as_integer().and_then(|n| u16::try_from(n).ok()))
                .collect::<Option<Vec<_>>>()
        });
        match arr {
            Some(Some(v)) => Some(v),
            _ => {
                self.wrong_type(sec, key, "une liste de ports (1 à 65535)");
                None
            }
        }
    }

    fn parsed<T: FromStr>(
        &mut self,
        sec: &Sec<'_>,
        key: &str,
        example: &str,
        required: bool,
    ) -> Option<T>
    where
        T::Err: CodedError,
    {
        let s = if required {
            self.req_str(sec, key, example)?
        } else {
            self.opt_str(sec, key)?
        };
        match s.parse::<T>() {
            Ok(v) => Some(v),
            Err(e) => {
                let span = Self::item_span(sec, key);
                self.err(e.code(), e.to_string(), span).help =
                    Some(format!("par exemple `{example}`"));
                None
            }
        }
    }

    fn duration(&mut self, sec: &Sec<'_>, key: &str, default: Duration) -> Duration {
        let Some(s) = self.opt_str(sec, key) else {
            return default;
        };
        match parse_duration(&s) {
            Some(d) => d,
            None => {
                let span = Self::item_span(sec, key);
                self.err("R0203", format!("durée `{s}` invalide"), span)
                    .help =
                    Some("utilisez un entier suivi de ms, s, m ou h, par exemple `10s`".into());
                default
            }
        }
    }

    fn section<'t>(&mut self, root: &'t dyn TableLike, key: &str) -> Option<Sec<'t>> {
        let item = root.get(key)?;
        match item.as_table_like() {
            Some(t) => Some(Sec {
                t,
                label: format!("[{}{key}]", self.within),
                span: root
                    .key(key)
                    .and_then(|k| k.span())
                    .or_else(|| item.span())
                    .unwrap_or(0..0),
            }),
            None => {
                let span = item.span().unwrap_or(0..0);
                self.err(
                    "R0107",
                    format!("`{key}` doit être une table `[{}{key}]`", self.within),
                    span,
                );
                None
            }
        }
    }
}

/// Erreur qui porte un code de diagnostic.
pub trait CodedError: std::fmt::Display {
    /// Code stable.
    fn code(&self) -> &'static str;
}

impl CodedError for ruche_core::QuantityError {
    fn code(&self) -> &'static str {
        ruche_core::QuantityError::code(self)
    }
}

impl CodedError for ruche_core::NameError {
    fn code(&self) -> &'static str {
        ruche_core::NameError::code(self)
    }
}

impl CodedError for ImageError {
    fn code(&self) -> &'static str {
        "R0210"
    }
}

/// Erreur de référence d'image.
#[derive(Debug, thiserror::Error)]
#[error("image `{0}` non épinglée par empreinte")]
pub struct ImageError(String);

impl FromStr for ImageRef {
    type Err = ImageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ImageError(s.to_owned());
        let (name, digest) = s.split_once('@').ok_or_else(err)?;
        let hex = digest.strip_prefix("sha256:").ok_or_else(err)?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(err());
        }
        let (registry, repository) = match name.split_once('/') {
            Some((first, rest))
                if first.contains('.')
                    || first.contains(':')
                    || matches!(first, "localhost" | "local") =>
            {
                (first.to_owned(), rest.to_owned())
            }
            _ => ("docker.io".to_owned(), name.to_owned()),
        };
        if repository.is_empty() || repository.contains(':') {
            return Err(err());
        }
        Ok(ImageRef {
            reference: s.to_owned(),
            registry,
            repository,
            digest: digest.to_owned(),
        })
    }
}

/// Lit `10s`, `500ms`, `2m`, `1h`.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let (n, unit) = s
        .find(|c: char| !c.is_ascii_digit())
        .map(|i| s.split_at(i))?;
    let n: u64 = n.parse().ok()?;
    match unit {
        "ms" => Some(Duration::from_millis(n)),
        "s" => Some(Duration::from_secs(n)),
        "m" => n.checked_mul(60).map(Duration::from_secs),
        "h" => n.checked_mul(3600).map(Duration::from_secs),
        _ => None,
    }
}

pub(crate) fn closest<'a>(word: &str, candidates: &[&'a str]) -> Option<&'a str> {
    candidates
        .iter()
        .map(|c| (levenshtein(word, c), *c))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn build(cx: &mut Cx<'_>, raw: &RawDocument) -> Option<Object> {
    let root_table = raw.doc().as_table();
    let root = Sec {
        t: root_table,
        label: ROOT.to_owned(),
        span: 0..0,
    };
    let Some(kind) = Kind::parse(raw.kind()) else {
        let span = Cx::item_span(&root, "kind");
        let known: Vec<&str> = Kind::ALL.iter().map(|k| k.as_str()).collect();
        cx.err(
            "R0108",
            format!("type d'objet inconnu `{}`", raw.kind()),
            span,
        )
        .help = Some(format!("types connus : {}", known.join(", ")));
        return None;
    };
    let name: Option<Name> = cx.parsed(&root, "name", "name = \"mon-service\"", true);
    let namespace: Option<NamespacePath> =
        cx.parsed(&root, "namespace", "namespace = \"equipe/projet\"", true);
    match kind {
        Kind::Namespace => namespace_obj(cx, &root, name?, namespace?),
        Kind::Service => service_obj(cx, &root, name, namespace),
        Kind::Porte => porte_obj(cx, &root, name, namespace),
        Kind::Envol => envol_obj(cx, &root, name, namespace),
        Kind::Secret => secret_obj(cx, &root, name, namespace),
        Kind::Policy => policy_obj(cx, &root, name, namespace),
        Kind::Personne => personne_obj(cx, &root, name, namespace),
        Kind::Droit => droit_obj(cx, &root, name, namespace),
        Kind::Disque => disque_obj(cx, &root, name, namespace),
        Kind::Config => config_obj(cx, &root, name, namespace),
        Kind::Tache => tache_obj(cx, &root, name, namespace),
        Kind::Depot => depot_obj(cx, &root, name, namespace),
    }
}

fn namespace_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Name,
    parent: NamespacePath,
) -> Option<Object> {
    cx.unknown_root(root, schema::NAMESPACE);
    let path_str = if parent.is_platform() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    };
    let path = match path_str.parse::<NamespacePath>() {
        Ok(p) if !p.is_platform() => p,
        _ => {
            let span = Cx::item_span(root, "namespace");
            cx.err(
                "R0111",
                format!("namespace `{path_str}` impossible : trois niveaux au plus"),
                span,
            )
            .help = Some(format!(
                "un namespace de niveau 2 a pour parent `{PLATFORM}`, un projet a pour parent un niveau 2"
            ));
            return None;
        }
    };
    let registries = cx.str_list(root, "registres").unwrap_or_default();
    let domains = cx.str_list(root, "domaines").unwrap_or_default();
    let quota = cx.opt_int(root, "ports_tcp", 290).unwrap_or(0);
    let trace = cx.section(root.t, "trace").and_then(|s| trace_copy(cx, &s));
    let image_level = cx
        .section(root.t, "images")
        .and_then(|s| image_level(cx, &s));
    let enveloppe = cx
        .section(root.t, "quota")
        .and_then(|s| quota_obj(cx, &s, &parent));
    Some(Object::Namespace(NamespaceSpec {
        name,
        parent,
        path,
        registries,
        domains,
        tcp_port_quota: u16::try_from(quota).unwrap_or(0),
        trace,
        image_level,
        quota: enveloppe,
    }))
}

/// Le noyau ne partage pas moins d'une milliseconde par dixième de seconde.
const CPU_MIN: u32 = 10;
/// En dessous, les services attendraient le disque sans fin.
const DEBIT_DISQUE_MIN: u64 = 1 << 20;

fn quota_obj(cx: &mut Cx<'_>, s: &Sec<'_>, parent: &NamespacePath) -> Option<Quota> {
    cx.unknown_keys(s, schema::NAMESPACE_QUOTA);
    if s.t.is_empty() {
        cx.err("R0106", "`[quota]` ne fixe rien", s.span.clone())
            .help = Some(
            "donnez `cpu`, `memory`, `disque`, `debit_disque` ou `projets`, ou retirez la section"
                .into(),
        );
    }
    let projets = cx.opt_int(s, "projets", 255);
    if projets == Some(0) {
        let span = Cx::item_span(s, "projets");
        cx.err("R0107", "`projets` : au moins 1", span);
    }
    let cpu: Option<Cpu> = cx.parsed(s, "cpu", "cpu = \"4\"", false);
    if cpu.is_some_and(|c| c.0 < CPU_MIN) {
        let span = Cx::item_span(s, "cpu");
        cx.err("R0107", format!("`cpu` : au moins `{CPU_MIN}m`"), span);
    }
    let debit: Option<Memory> = cx.parsed(s, "debit_disque", "debit_disque = \"50Mi\"", false);
    if debit.is_some_and(|d| d.0 < DEBIT_DISQUE_MIN) {
        let span = Cx::item_span(s, "debit_disque");
        cx.err("R0107", "`debit_disque` : au moins `1Mi`", span);
    }
    let reserves = [
        ("projets", projets.is_some()),
        ("debit_disque", debit.is_some()),
    ];
    for (champ, _) in reserves
        .into_iter()
        .filter(|(_, mis)| *mis && !parent.is_platform())
    {
        let span = Cx::item_span(s, champ);
        cx.err("R0836", format!("`{champ}` se fixe sur l'équipe"), span)
            .help = Some(format!(
            "retirez cette ligne, ou écrivez-la dans le namespace `{parent}`"
        ));
    }
    Some(Quota {
        cpu,
        debit_disque: debit,
        memory: cx.parsed(s, "memory", "memory = \"8Gi\"", false),
        disque: cx.parsed(s, "disque", "disque = \"100Gi\"", false),
        projets: projets.and_then(|n| u32::try_from(n).ok()),
    })
}

fn image_level(cx: &mut Cx<'_>, s: &Sec<'_>) -> Option<Level> {
    cx.unknown_keys(s, schema::NAMESPACE_IMAGES);
    let v = cx.req_str(s, "niveau", "niveau = \"durci\"")?;
    let msg = match v.as_str() {
        "compat" => return Some(Level::Compat),
        "durci" => return Some(Level::Durci),
        "signe" | "signé" => {
            "niveau `signe` pas encore disponible : prévu avec la signature des images".to_owned()
        }
        v => format!("niveau `{v}` inconnu"),
    };
    let span = Cx::item_span(s, "niveau");
    cx.err("R0820", msg, span).help = Some(
        "niveaux : \"durci\" (l'image respecte le profil Ruche), \"compat\" (toute image épinglée)"
            .into(),
    );
    None
}

/// Règles du profil dont un manque bloque, donc qui admettent une exception.
const EXCEPTION_RULES: [&str; 6] = ["P1", "P2", "P3", "P5", "P9", "P10"];

/// Chemin acceptable pour un dossier en mémoire.
pub fn tmpfs_path(p: &str) -> bool {
    p.starts_with('/') && p.len() > 1 && p.split('/').all(|c| c != ".." && c != ".")
}

/// `exceptions = ["P10:/chemin/exact"]`
fn image_exceptions(cx: &mut Cx<'_>, s: &Sec<'_>) -> Vec<String> {
    let list = cx.str_list(s, "exceptions").unwrap_or_default();
    for e in &list {
        let (rule, what) = e.split_once(':').unwrap_or((e, ""));
        let msg = if !EXCEPTION_RULES.contains(&rule) {
            format!("exception `{e}` : règle inconnue, ou qui ne bloque pas")
        } else if what.is_empty() || what.contains('*') {
            format!("exception `{e}` : un chemin exact est attendu, sans `*`")
        } else {
            continue;
        };
        let span = Cx::item_span(s, "exceptions");
        cx.err("R0822", msg, span).help = Some(format!(
            "forme : `\"P10:/usr/lib/python3/test/clef.pem\"` ; règles : {}",
            EXCEPTION_RULES.join(", ")
        ));
    }
    list
}

fn trace_copy(cx: &mut Cx<'_>, s: &Sec<'_>) -> Option<TraceCopy> {
    cx.unknown_keys(s, schema::NAMESPACE_TRACE);
    let url = cx.req_str(
        s,
        "url",
        "url = \"https://s3.eu-west-3.amazonaws.com/seau\"",
    );
    let bad = url.as_deref().is_some_and(|u| !object_url(u));
    if bad {
        let span = Cx::item_span(s, "url");
        cx.err(
            "R0260",
            "adresse attendue : `https://hôte/seau` ou `https://hôte/seau/préfixe`",
            span,
        )
        .help = Some("lettres, chiffres, `-`, `_` et `.` seulement, sans `?` ni `#`".into());
    }
    let region = cx.req_str(s, "region", "region = \"eu-west-3\"");
    let key_id = cx.req_str(s, "identifiant", "identifiant = \"AKIA…\"");
    for (key, v) in [("region", &region), ("identifiant", &key_id)] {
        let word = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
        if v.as_deref()
            .is_some_and(|v| v.is_empty() || !v.bytes().all(word))
        {
            let span = Cx::item_span(s, key);
            cx.err("R0260", format!("`{key}` : valeur impossible"), span);
        }
    }
    let secret = cx.parsed(s, "secret", "secret = \"s3-trace\"", true);
    let days = cx.opt_int(s, "retention_jours", 3650).unwrap_or(365);
    if days == 0 {
        let span = Cx::item_span(s, "retention_jours");
        cx.err("R0260", "`retention_jours` : au moins 1", span);
    }
    Some(TraceCopy {
        url: url.filter(|_| !bad)?,
        region: region?,
        key_id: key_id?,
        secret: secret?,
        retention_days: u16::try_from(days).ok()?,
    })
}

/// `https://hôte[:port]/seau[/préfixe]`, sans rien qui demande d'être échappé
/// dans la signature des requêtes.
fn object_url(u: &str) -> bool {
    let Some((host, path)) = u.strip_prefix("https://").and_then(|r| r.split_once('/')) else {
        return false;
    };
    let word = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    let (name, port) = host.split_once(':').unwrap_or((host, "443"));
    word(name)
        && port.parse::<u16>().is_ok_and(|p| p > 0)
        && path
            .trim_end_matches('/')
            .split('/')
            .all(|p| word(p) && p != "." && p != "..")
}

fn service_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    let r = root.t;
    cx.unknown_root(root, schema::SERVICE);
    let ports = cx.port_list(root, "ports").unwrap_or_default();
    let copies = copies(cx, root);
    let export = cx.opt_bool(root, "export").unwrap_or(false);
    let trace = match cx.opt_str(root, "trace").as_deref() {
        None | Some("refuse") => false,
        Some("autorise") => true,
        Some(other) => {
            let span = Cx::item_span(root, "trace");
            cx.err(
                "R0206",
                format!("valeur `{other}` inconnue pour `trace`"),
                span,
            )
            .help = Some("valeurs permises : \"refuse\" (défaut), \"autorise\"".into());
            false
        }
    };

    let load = cx.section(r, "load").and_then(|s| {
        cx.unknown_keys(&s, schema::SERVICE_LOAD);
        if !s.t.contains_key("command") {
            cx.missing(&s, "command", "command = [\"psql\", \"-U\", \"postgres\"]");
        }
        cx.program(&s, "command")
    });

    let (probe, timing) = match cx.section(r, "probe") {
        Some(s) => probe(cx, &s),
        None => {
            cx.err("R0201", "sonde de vie manquante", 0..0).help =
                Some("chaque service doit avoir une section [probe], par exemple `[probe]` `http = \"/\"` `port = 8080`".into());
            (None, ProbeTiming::default())
        }
    };

    let start = cx.section(r, "demarrage").and_then(|s| start(cx, r, &s));

    let p = programme(cx, root, schema::SERVICE_VOLUME);
    let genre = genre(cx, root, &p.ecrits);
    let sauvegarde = cx
        .section(r, "sauvegarde")
        .and_then(|s| sauvegarde(cx, &s, &p.ecrits));
    let containers = containers(cx, r, &p.volumes, &ports);
    let attache = match (p.volumes.is_empty(), sauvegarde.is_some(), genre) {
        (false, ..) => Some("qui a des volumes"),
        (_, true, _) => Some("qui a une section [sauvegarde]"),
        (.., Some(Genre::Stateful)) => Some("`stateful`"),
        _ => None,
    };
    let ailleurs = ailleurs(cx, root, p.node.is_some(), attache);

    Some(Object::Service(ServiceSpec {
        ports,
        export,
        trace,
        load,
        probe_timing: timing,
        start,
        copies,
        containers,
        genre,
        sauvegarde,
        ailleurs,
        ..p.service(name, namespace, probe)?
    }))
}

/// Ce qu'un service et une tâche écrivent de la même façon.
struct Programme {
    image: Option<ImageRef>,
    exceptions: Vec<String>,
    resources: Option<Resources>,
    command: Option<Vec<String>>,
    args: Option<Vec<String>>,
    env: BTreeMap<String, EnvValue>,
    env_from: Vec<Name>,
    secret_files: BTreeMap<Name, String>,
    configs: BTreeMap<Name, String>,
    volumes: BTreeMap<Name, VolumeSpec>,
    ecrits: Volumes,
    tmpfs: Vec<String>,
    tmpfs_sizes: BTreeMap<String, Memory>,
    node: Option<Name>,
}

impl Programme {
    /// Rien s'il manque un champ, déjà signalé.
    fn service(
        self,
        name: Option<Name>,
        namespace: Option<NamespacePath>,
        probe: Option<Probe>,
    ) -> Option<ServiceSpec> {
        Some(ServiceSpec {
            name: name?,
            namespace: namespace?,
            image: self.image?,
            resources: self.resources?,
            probe: probe?,
            probe_timing: ProbeTiming::default(),
            env: self.env,
            volumes: self.volumes,
            tmpfs: self.tmpfs,
            tmpfs_sizes: self.tmpfs_sizes,
            ports: vec![],
            export: false,
            secret_files: self.secret_files,
            trace: false,
            image_exceptions: self.exceptions,
            command: self.command,
            args: self.args,
            load: None,
            node: self.node,
            ailleurs: false,
            configs: self.configs,
            env_from: self.env_from,
            start: None,
            copies: 1,
            containers: BTreeMap::new(),
            genre: None,
            sauvegarde: None,
            config_files: BTreeMap::new(),
        })
    }
}

fn programme(cx: &mut Cx<'_>, root: &Sec<'_>, volume: &'static [Field]) -> Programme {
    let r = root.t;
    let command = cx.program(root, "command");
    let args = cx.words(root, "args");
    let mut exceptions = Vec::new();
    let image = match cx.section(r, "image") {
        Some(s) => {
            cx.unknown_keys(&s, schema::SERVICE_IMAGE);
            exceptions = image_exceptions(cx, &s);
            cx.parsed::<ImageRef>(
                &s,
                "ref",
                "docker.io/library/nginx@sha256:<empreinte>",
                true,
            )
        }
        None => {
            cx.err("R0106", "section [image] manquante", 0..0).help =
                Some("ajoutez `[image]` avec `ref = \"registre/image@sha256:…\"`".into());
            None
        }
    };

    let resources = match cx.section(r, "resources") {
        Some(s) => {
            cx.unknown_keys(&s, schema::SERVICE_RESOURCES);
            let cpu = cx.parsed(&s, "cpu", "cpu = \"500m\"", true);
            let memory = cx.parsed(&s, "memory", "memory = \"256Mi\"", true);
            cpu.zip(memory)
                .map(|(cpu, memory)| Resources { cpu, memory })
        }
        None => {
            cx.err("R0106", "section [resources] manquante", 0..0).help =
                Some("ajoutez `[resources]` avec `cpu = \"500m\"` et `memory = \"256Mi\"`".into());
            None
        }
    };

    let env = env(cx, r);
    let secret_files = secret_files(cx, r);

    let (tmpfs, tmpfs_sizes) = tmpfs(cx, root, resources.as_ref().map(|r| r.memory));

    let mut volumes = BTreeMap::new();
    // Tous les volumes écrits, même ceux refusés plus bas.
    let mut ecrits = Volumes::new();
    if let Some(s) = cx.section(r, "volumes") {
        for (k, item) in s.t.iter() {
            ecrits.insert(k.to_owned(), false);
            let span = s.t.key(k).and_then(|k| k.span()).unwrap_or(0..0);
            let Some(t) = item.as_table_like() else {
                cx.err(
                    "R0107",
                    format!("le volume `{k}` doit être une table `[volumes.{k}]`"),
                    span,
                );
                continue;
            };
            let sub = Sec {
                t,
                label: format!("[volumes.{k}]"),
                span: span.clone(),
            };
            if t.contains_key("disque") {
                let span = Cx::item_span(&sub, "disque");
                cx.err(
                    "R1704",
                    format!("choisir le disque du volume `{k}` n'est pas encore possible"),
                    span,
                )
                .help = Some(
                    "retirez `disque` : un volume reste sur le disque de sa machine. Pour ses copies, écrivez `[sauvegarde]` avec `vers`".into(),
                );
            }
            cx.keys_outside(&sub, volume_keys(volume));
            let vname: Option<Name> = match k.parse() {
                Ok(n) => Some(n),
                Err(e) => {
                    cx.err("R0111", format!("{e}"), span.clone());
                    None
                }
            };
            let path = cx.req_str(&sub, "path", "path = \"/data\"");
            if let Some(p) = &path
                && !p.starts_with('/')
            {
                let span = Cx::item_span(&sub, "path");
                cx.err("R0211", format!("chemin de volume `{p}` relatif"), span)
                    .help =
                    Some("utilisez un chemin absolu dans le conteneur, par exemple `/data`".into());
            }
            let size: Option<Memory> = cx.parsed(&sub, "size", "size = \"1Gi\"", false);
            if let Some(s) = size
                && s.0 < 1 << 20
            {
                let span = Cx::item_span(&sub, "size");
                cx.err("R0214", format!("volume `{k}` de {} octets", s.0), span)
                    .help = Some("ajoutez l'unité, par exemple `size = \"5Gi\"`".into());
            }
            let ephemere = cx.opt_bool(&sub, "ephemere").unwrap_or(false);
            ecrits.insert(k.to_owned(), ephemere);
            if let (Some(n), Some(path)) = (vname, path) {
                let v = VolumeSpec {
                    path,
                    size,
                    ephemere,
                };
                volumes.insert(n, v);
            }
        }
    }

    let hidden: Vec<&str> = volumes
        .values()
        .map(|v| v.path.as_str())
        .chain(tmpfs.iter().map(String::as_str))
        .collect();
    let configs = config_dirs(cx, r, &hidden);
    let env_from = env_from(cx, root);
    Programme {
        image,
        exceptions,
        resources,
        command,
        args,
        env,
        env_from,
        secret_files,
        configs,
        volumes,
        ecrits,
        tmpfs,
        tmpfs_sizes,
        node: node(cx, root),
    }
}

fn tache_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::TACHE);
    let horaire = match cx.section(root.t, "horaire") {
        Some(s) => horaire(cx, &s),
        None => {
            cx.err("R0106", "section [horaire] manquante", 0..0).help = Some(
                "ajoutez `[horaire]` avec `toutes_les = \"1h\"`, ou `heure = \"03:00\"` et `fuseau = \"Europe/Paris\"`".into(),
            );
            None
        }
    };
    // Jamais essayée : une tâche finit, elle ne répond à personne.
    let probe = Probe::Exec { cmd: vec![] };
    let programme = programme(cx, root, schema::TACHE_VOLUME).service(name, namespace, Some(probe));
    Some(Object::Tache(TacheSpec {
        horaire: horaire?,
        programme: programme?,
    }))
}

/// Section `[horaire]`.
fn horaire(cx: &mut Cx<'_>, s: &Sec<'_>) -> Option<Horaire> {
    const SEMAINE: Duration = Duration::from_secs(7 * 24 * 3600);
    let before = cx.errors.len();
    cx.unknown_keys(s, schema::TACHE_HORAIRE);
    let a = |k: &str| s.t.contains_key(k);
    let msg = match (a("heure"), a("toutes_les")) {
        (true, true) => Some("`heure` et `toutes_les` ensemble"),
        (false, false) => Some("ni `heure` ni `toutes_les` dans [horaire]"),
        (false, true) if a("jours") || a("fuseau") => {
            Some("`jours` et `fuseau` ne vont qu'avec `heure`")
        }
        _ => None,
    };
    if let Some(m) = msg {
        cx.err("R0270", m, s.span.clone()).help = Some(
            "soit `heure = \"03:00\"` avec `fuseau`, et `jours` au besoin ; soit `toutes_les = \"15m\"`".into(),
        );
    }
    let quand = match a("heure") {
        true => heure(cx, s),
        false => {
            let p = cx.duration(s, "toutes_les", Duration::from_secs(3600));
            if !(Duration::from_secs(60)..=SEMAINE).contains(&p) {
                let span = Cx::item_span(s, "toutes_les");
                cx.err("R0274", "`toutes_les` : de `1m` à `168h`", span).help =
                    Some("plus souvent, faites-en un `service` ; plus rarement, écrivez `heure` et `jours`".into());
            }
            Some(Quand::ToutesLes(p))
        }
    };
    let rattrapage = cx.duration(s, "rattrapage", Duration::ZERO);
    let duree_max = cx.duration(s, "duree_max", Duration::from_secs(3600));
    for (k, d, min) in [("rattrapage", rattrapage, 0), ("duree_max", duree_max, 1)] {
        if !(Duration::from_secs(min)..=SEMAINE).contains(&d) {
            let span = Cx::item_span(s, k);
            cx.err("R0274", format!("`{k}` : de `{min}s` à `168h`"), span)
                .help = Some(format!("par exemple `{k} = \"1h\"`"));
        }
    }
    let quand = quand.filter(|_| cx.errors.len() == before)?;
    Some(Horaire {
        quand,
        rattrapage,
        duree_max,
    })
}

/// `heure`, `jours` et `fuseau`.
fn heure(cx: &mut Cx<'_>, s: &Sec<'_>) -> Option<Quand> {
    let h = cx.opt_str(s, "heure").and_then(|h| {
        let lue = h.split_once(':').and_then(|(a, b)| {
            let n = |t: &str, max: u8| {
                let deux = t.len() == 2 && t.bytes().all(|c| c.is_ascii_digit());
                deux.then(|| t.parse::<u8>().ok())?.filter(|n| *n < max)
            };
            Some((n(a, 24)?, n(b, 60)?))
        });
        if lue.is_none() {
            let span = Cx::item_span(s, "heure");
            cx.err("R0271", format!("heure `{h}` invalide"), span).help =
                Some("deux chiffres pour l'heure et pour les minutes, de `00:00` à `23:59`".into());
        }
        lue
    });
    let fuseau = cx.req_str(s, "fuseau", "fuseau = \"Europe/Paris\"");
    let connu = |f: &String| fuseau_connu(f);
    if let Some(f) = fuseau.as_ref().filter(|f| !connu(f)) {
        let span = Cx::item_span(s, "fuseau");
        cx.err("R0272", format!("fuseau `{f}` inconnu"), span).help =
            Some("un nom de la base IANA : `Europe/Paris`, `Africa/Porto-Novo`, `UTC`…".into());
    }
    let mut jours = vec![];
    if let Some(noms) = cx.str_list(s, "jours") {
        let inconnu = noms.iter().find(|n| Jour::parse(n).is_none());
        let msg = match inconnu {
            Some(n) => Some(format!("jour `{n}` inconnu")),
            None => noms.is_empty().then(|| "`jours` est vide".to_owned()),
        };
        if let Some(m) = msg {
            let span = Cx::item_span(s, "jours");
            let tous = Jour::ALL.map(Jour::as_str).join(", ");
            cx.err("R0273", m, span).help = Some(format!(
                "jours : {tous} ; tous les jours : retirez ce champ"
            ));
        }
        jours = noms.iter().filter_map(|n| Jour::parse(n)).collect();
        jours.sort_unstable();
        jours.dedup();
    }
    let (heure, minute) = h?;
    Some(Quand::Heure {
        heure,
        minute,
        jours,
        fuseau: fuseau?,
    })
}

/// Champs lus dans un volume, et `disque`, refusé avec sa propre phrase.
fn volume_keys(champs: &'static [Field]) -> Vec<&'static str> {
    let lus = champs.iter().map(|f| f.name);
    lus.chain(["disque"]).collect()
}

/// Volumes écrits dans le fichier ; vrai pour un volume éphémère.
type Volumes = BTreeMap<String, bool>;

fn gardes(volumes: &Volumes) -> impl Iterator<Item = &str> {
    let gardes = volumes.iter().filter(|(_, ephemere)| !**ephemere);
    gardes.map(|(nom, _)| nom.as_str())
}

/// `type = "stateless"` ou `"stateful"`. Écrit, il doit dire vrai : un volume
/// oublié là perdrait ses données.
fn genre(cx: &mut Cx<'_>, root: &Sec<'_>, volumes: &Volumes) -> Option<Genre> {
    let ecrit = cx.opt_str(root, "type")?;
    let span = Cx::item_span(root, "type");
    match ecrit.as_str() {
        "stateful" => return Some(Genre::Stateful),
        "stateless" => {}
        autre => {
            cx.err("R1701", format!("type de service inconnu `{autre}`"), span)
                .help = Some("valeurs permises : \"stateless\", \"stateful\"".into());
            return None;
        }
    }
    if let Some(nom) = gardes(volumes).next() {
        cx.err(
            "R1701",
            format!("un service `stateless` ne garde rien, or le volume `{nom}` est à garder"),
            span,
        )
        .help = Some(format!(
            "écrivez `type = \"stateful\"`, ou `ephemere = true` dans `[volumes.{nom}]` si son contenu peut se perdre"
        ));
    } else if root.t.contains_key("sauvegarde") {
        cx.err(
            "R1701",
            "un service `stateless` n'a rien à copier, or il a une section [sauvegarde]",
            span,
        )
        .help = Some("retirez `[sauvegarde]`, ou écrivez `type = \"stateful\"`".into());
    }
    Some(Genre::Stateless)
}

/// `heure`, `jours`, `fuseau` ou `toutes_les`, écrits à même `[sauvegarde]` ou un
/// disque. Aucun : pas d'horaire.
fn quand(cx: &mut Cx<'_>, s: &Sec<'_>) -> Option<Quand> {
    let mut t = toml_edit::Table::new();
    for champ in schema::QUAND {
        if let Some((k, v)) = s.t.get_key_value(champ.name) {
            t.insert_formatted(k, v.clone());
        }
    }
    let premier = t.iter().next().map(|(k, _)| k.to_owned())?;
    if !t.contains_key("heure") && !t.contains_key("toutes_les") {
        let span = Cx::item_span(s, &premier);
        let msg = format!("`{premier}` sans `heure` dans {}", s.label);
        cx.err("R0270", msg, span).help =
            Some("ajoutez `heure = \"03:00\"`, ou écrivez seulement `toutes_les = \"6h\"`".into());
        return None;
    }
    let seule = Sec {
        t: &t,
        label: s.label.clone(),
        span: Cx::item_span(s, &premier),
    };
    // Une copie manquée se rattrape toujours, et sa durée a ses propres bornes.
    horaire(cx, &seule).map(|h| h.quand)
}

fn sauvegarde(cx: &mut Cx<'_>, s: &Sec<'_>, volumes: &Volumes) -> Option<SauvegardeSpec> {
    cx.unknown_keys(s, schema::SERVICE_SAUVEGARDE);
    let vers = disques(cx, s);
    let export = cx.program(s, "export");
    let exclure = dossiers(cx, s, "exclure", volumes);
    let dossiers = dossiers(cx, s, "dossiers", volumes);
    let arret = cx.opt_bool(s, "arret").unwrap_or(false);
    let demarrer_apres = demarrer_apres(cx, s, volumes, &dossiers, &exclure);
    // Un `stateless` ou un dossier nommé ont déjà leur propre message.
    let muette =
        dossiers.is_empty() && exclure.is_empty() && !cx.errors.iter().any(|e| e.code == "R1701");
    if muette && !s.t.contains_key("export") && gardes(volumes).next().is_none() {
        cx.err(
            "R1702",
            "[sauvegarde] ne copie rien : ce service n'a aucun volume à garder",
            s.span.clone(),
        )
        .help = Some(
            "retirez `ephemere = true` du volume à copier, ajoutez un volume, ou écrivez `export`"
                .into(),
        );
    }
    if s.t.contains_key("export") {
        let en_trop = [
            ("dossiers", s.t.contains_key("dossiers")),
            ("exclure", s.t.contains_key("exclure")),
            ("arret", arret),
            ("demarrer_apres", s.t.contains_key("demarrer_apres")),
        ];
        for (cle, _) in en_trop.into_iter().filter(|(_, ecrit)| *ecrit) {
            let span = Cx::item_span(s, cle);
            cx.err("R1702", format!("`{cle}` ne va pas avec `export`"), span)
                .help = Some(
                "avec `export`, la copie est la sortie de la commande, lancée dans le service en marche : gardez l'un ou l'autre"
                    .into(),
            );
        }
    }
    let quand = quand(cx, s);
    let regle = SauvegardeSpec {
        vers: vers?,
        export,
        dossiers,
        exclure,
        arret,
        quand,
        demarrer_apres,
    };
    let dehors = regle.hors_copie(gardes(volumes));
    if !dehors.is_empty() {
        let noms: Vec<String> = dehors.iter().map(|n| format!("`{n}`")).collect();
        let noms = noms.join(", ");
        let (cle, texte, aide) = match regle.export {
            Some(_) => (
                "export",
                format!(
                    "`export` ne copie que la base, et ce service garde plusieurs volumes : {noms}"
                ),
                "mettez ce qui n'est pas la base dans un autre service",
            ),
            None => (
                "dossiers",
                format!("volume {noms} hors des copies : `dossiers` ne le nomme pas"),
                "ajoutez-le à `dossiers`",
            ),
        };
        cx.warnings.push(
            Diagnostic::warning("W0249", texte)
                .at(cx.map, Cx::item_span(s, cle))
                .label("le reste ne reviendra pas avec le serveur")
                .help(format!(
                    "{aide}, ou écrivez `ephemere = true` dans un volume dont le contenu peut se perdre"
                )),
        );
    }
    Some(regle)
}

/// `vers = ["coffre", "pc"]`
fn disques(cx: &mut Cx<'_>, s: &Sec<'_>) -> Option<Vec<Name>> {
    let exemple = "vers = [\"coffre\"]";
    if !s.t.contains_key("vers") {
        cx.missing(s, "vers", exemple);
        return None;
    }
    let liste = cx.str_list(s, "vers")?;
    let span = Cx::item_span(s, "vers");
    if liste.is_empty() {
        cx.err("R1702", "`vers` ne nomme aucun disque", span).help =
            Some(format!("par exemple `{exemple}`"));
        return None;
    }
    let mut out: Vec<Name> = Vec::new();
    for l in &liste {
        match l.parse::<Name>() {
            Ok(n) if out.contains(&n) => {
                let msg = format!("le disque `{n}` est deux fois dans `vers`");
                cx.err("R1702", msg, span.clone()).help =
                    Some("une seconde copie va sur un autre disque".into());
            }
            Ok(n) => out.push(n),
            Err(e) => {
                cx.err(e.code(), e.to_string(), span.clone()).help =
                    Some(format!("par exemple `{exemple}`"));
            }
        }
    }
    Some(out)
}

/// `demarrer_apres = "data/config"`, ou une liste : ces dossiers doivent être copiés.
fn demarrer_apres(
    cx: &mut Cx<'_>,
    s: &Sec<'_>,
    volumes: &Volumes,
    copies: &[String],
    exclus: &[String],
) -> Vec<String> {
    const CLE: &str = "demarrer_apres";
    let seul = s.t.get(CLE).and_then(|i| i.as_str());
    let liste = match seul {
        Some(d) => vec![d.to_owned()],
        None => cx.str_list(s, CLE).unwrap_or_default(),
    };
    // Avec `export`, un seul message suffit.
    if s.t.contains_key("export") {
        return liste;
    }
    let bons = verifier_dossiers(cx, s, CLE, volumes, &liste);
    for d in liste.iter().filter(|_| bons) {
        let dans = |l: &[String]| l.iter().any(|x| est_dans(d, x));
        let pourquoi = if dans(exclus) {
            "`exclure` le laisse hors des copies"
        } else if !copies.is_empty() && !dans(copies) {
            "`dossiers` ne le copie pas"
        } else {
            continue;
        };
        let msg = format!("`{d}` dans `{CLE}` ne reviendrait jamais : {pourquoi}");
        cx.err("R1702", msg, Cx::item_span(s, CLE)).help =
            Some("nommez un dossier copié, ou retirez `demarrer_apres`".into());
    }
    liste
}

/// Liste de `volume/chemin`, chacun dans un volume gardé.
fn dossiers(cx: &mut Cx<'_>, s: &Sec<'_>, cle: &str, volumes: &Volumes) -> Vec<String> {
    let liste = cx.str_list(s, cle).unwrap_or_default();
    verifier_dossiers(cx, s, cle, volumes, &liste);
    liste
}

/// Faux si l'un de ces dossiers n'est pas `volume/chemin`, dans un volume gardé.
fn verifier_dossiers(
    cx: &mut Cx<'_>,
    s: &Sec<'_>,
    cle: &str,
    volumes: &Volumes,
    liste: &[String],
) -> bool {
    let mut bons = true;
    let gardes: Vec<&str> = gardes(volumes).collect();
    for d in liste {
        let volume = d.split('/').next().unwrap_or_default();
        let ephemere = volumes.get(volume) == Some(&true);
        let msg = if ephemere {
            format!("`{d}` dans `{cle}` : le volume `{volume}` est éphémère, donc jamais copié")
        } else if !gardes.contains(&volume) {
            format!("`{d}` dans `{cle}` ne commence pas par le nom d'un volume du service")
        } else if !d.split('/').all(vrai_nom) || d.contains('\0') {
            format!("chemin `{d}` impossible dans `{cle}`")
        } else {
            continue;
        };
        bons = false;
        let span = Cx::item_span(s, cle);
        cx.err("R1702", msg, span).help = Some(match gardes.first() {
            Some(v) => format!(
                "écrivez le volume puis le chemin, sans `..`, par exemple `{v}/config` ; volumes gardés : {}",
                gardes.join(", ")
            ),
            None => "ce service n'a aucun volume à garder : ajoutez `[volumes.data]`".into(),
        });
    }
    bons
}

/// Nom de fichier ou de dossier dans un chemin.
fn vrai_nom(n: &str) -> bool {
    !matches!(n, "" | "." | "..")
}

/// Section `[env]`.
fn env(cx: &mut Cx<'_>, r: &dyn TableLike) -> BTreeMap<String, EnvValue> {
    let mut env = BTreeMap::new();
    if let Some(s) = cx.section(r, "env") {
        for (k, item) in s.t.iter() {
            let span = s.t.key(k).and_then(|k| k.span()).unwrap_or(0..0);
            if let Some(v) = item.as_str() {
                if ruche_core::looks_secret(k, v) {
                    cx.warnings.push(
                        Diagnostic::warning(
                            "W0201",
                            format!("`{k}` ressemble à un secret écrit en clair"),
                        )
                        .at(cx.map, span)
                        .label("valeur en clair")
                        .help(format!(
                            "créez un objet `secret` et écrivez `{k} = {{ secret = \"nom\" }}`"
                        )),
                    );
                }
                env.insert(k.to_owned(), EnvValue::Plain(v.to_owned()));
            } else if let Some(t) = item.as_table_like() {
                let sub = Sec {
                    t,
                    label: format!("{} {k}", s.label),
                    span: span.clone(),
                };
                cx.unknown_keys(&sub, schema::SERVICE_ENV_SECRET);
                if let Some(n) = cx.parsed::<Name>(&sub, "secret", "{ secret = \"nom\" }", true) {
                    cx.warnings.push(
                        Diagnostic::warning(
                            "W0202",
                            format!("le secret `{n}` passe par une variable d'environnement"),
                        )
                        .at(cx.map, span)
                        .label("visible de tout le processus et de ses enfants")
                        .help(format!(
                            "si l'application sait lire un fichier, ajoutez `[secrets]` avec `{n} = \"/run/secrets/{n}\"` et donnez-lui ce chemin"
                        )),
                    );
                    env.insert(k.to_owned(), EnvValue::Secret(n));
                }
            } else {
                cx.err(
                    "R0107",
                    format!(
                        "`{k}` dans {} doit être une chaîne ou `{{ secret = \"nom\" }}`",
                        s.label
                    ),
                    span,
                );
            }
        }
    }
    env
}

/// Conteneurs ajoutés, sections `[containers.<nom>]`.
fn containers(
    cx: &mut Cx<'_>,
    r: &dyn TableLike,
    volumes: &BTreeMap<Name, VolumeSpec>,
    ports: &[u16],
) -> BTreeMap<Name, SideSpec> {
    const MAX: usize = 5;
    let mut out: BTreeMap<Name, SideSpec> = BTreeMap::new();
    let Some(all) = cx.section(r, "containers") else {
        return out;
    };
    if all.t.len() > MAX {
        let msg = format!("{} conteneurs ajoutés, {MAX} au plus", all.t.len());
        cx.err("R0107", msg, all.span.clone()).help = Some(
            "un pod sert à ce qui ne vit pas séparément : faites des autres des `service`".into(),
        );
    }
    let mut taken = ports.to_vec();
    for (k, _) in all.t.iter() {
        cx.within = "containers.".into();
        let Some(s) = cx.section(all.t, k) else {
            continue;
        };
        cx.within = format!("containers.{k}.");
        cx.unknown_keys(&s, schema::SERVICE_CONTAINER);
        let name = match k.parse::<Name>() {
            Ok(n) => Some(n),
            Err(e) => {
                cx.err("R0111", format!("{e}"), s.span.clone());
                None
            }
        };
        let image = cx.parsed::<ImageRef>(
            &s,
            "image",
            "docker.io/library/redis@sha256:<empreinte>",
            true,
        );
        let image_exceptions = image_exceptions(cx, &s);
        let cpu = cx.parsed(&s, "cpu", "cpu = \"200m\"", true);
        let memory = cx.parsed(&s, "memory", "memory = \"64Mi\"", true);
        let probe_tcp = cx.port(&s, "probe_tcp", false);
        if let Some(p) = probe_tcp {
            if taken.contains(&p) {
                let span = Cx::item_span(&s, "probe_tcp");
                cx.err("R0218", format!("le port {p} est déjà pris dans ce pod"), span)
                    .help = Some(
                    "les conteneurs d'un pod partagent leur adresse : chacun écoute sur ses propres ports".into(),
                );
            }
            taken.push(p);
        }
        let mut seen = BTreeMap::new();
        if let Some(v) = cx.section(s.t, "volumes") {
            for (k, _) in v.t.iter() {
                let Some(path) = cx.opt_str(&v, k) else {
                    continue;
                };
                let span = Cx::item_span(&v, k);
                let known = volumes.keys().find(|n| n.as_str() == k);
                match known {
                    None => {
                        cx.err("R0219", format!("ce service n'a pas de volume `{k}`"), span)
                            .help = Some(format!("déclarez-le d'abord par `[volumes.{k}]`"));
                    }
                    Some(_) if !tmpfs_path(&path) => {
                        cx.err("R0211", format!("chemin de volume `{path}` invalide"), span)
                            .help = Some(format!(
                            "utilisez un chemin absolu, sans `..`, par exemple `{k} = \"/data\"`"
                        ));
                    }
                    Some(n) => {
                        seen.insert(n.clone(), path);
                    }
                }
            }
        }
        let mut tmpfs = cx.str_list(&s, "tmpfs").unwrap_or_default();
        if let Some(bad) = tmpfs.iter().find(|p| !tmpfs_path(p)) {
            let span = Cx::item_span(&s, "tmpfs");
            cx.err("R0212", format!("chemin tmpfs `{bad}` invalide"), span)
                .help =
                Some("utilisez un chemin absolu, sans `..`, par exemple `/var/cache/nginx`".into());
            tmpfs.clear();
        }
        let hidden: Vec<&str> = seen.values().chain(&tmpfs).map(String::as_str).collect();
        let configs = config_dirs(cx, s.t, &hidden);
        let (command, args) = (cx.program(&s, "command"), cx.words(&s, "args"));
        let (env, secret_files) = (env(cx, s.t), secret_files(cx, s.t));
        let (Some(name), Some(image), Some(cpu), Some(memory)) = (name, image, cpu, memory) else {
            continue;
        };
        out.insert(
            name,
            SideSpec {
                image,
                resources: Resources { cpu, memory },
                image_exceptions,
                probe_tcp,
                command,
                args,
                tmpfs,
                env,
                secret_files,
                volumes: seen,
                configs,
                config_files: BTreeMap::new(),
            },
        );
    }
    cx.within.clear();
    out
}

/// `tmpfs = ["/chemin", { path = "/chemin", size = "256Mi" }]`. Une taille
/// au-delà de la mémoire du service ne servirait à rien : le noyau tuerait
/// l'application avant qu'elle soit atteinte.
fn tmpfs(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    memory: Option<Memory>,
) -> (Vec<String>, BTreeMap<String, Memory>) {
    let (mut paths, mut sizes) = (Vec::new(), BTreeMap::new());
    let Some(item) = root.t.get("tmpfs") else {
        return (paths, sizes);
    };
    let Some(list) = item.as_array() else {
        cx.wrong_type(root, "tmpfs", TMPFS_FORM);
        return (paths, sizes);
    };
    for v in list {
        let span = v.span().unwrap_or(0..0);
        let (path, size) = if let Some(p) = v.as_str() {
            (Some(p.to_owned()), None)
        } else if let Some(t) = v.as_inline_table() {
            let sub = Sec {
                t,
                label: "tmpfs".into(),
                span: span.clone(),
            };
            cx.unknown_keys(&sub, schema::SERVICE_TMPFS);
            let path = cx.req_str(&sub, "path", "path = \"/var/cache/nginx\"");
            let size: Option<Memory> = cx.parsed(&sub, "size", "size = \"256Mi\"", false);
            (path, size)
        } else {
            cx.wrong_type(root, "tmpfs", TMPFS_FORM);
            continue;
        };
        let Some(path) = path else { continue };
        if !tmpfs_path(&path) {
            cx.err("R0212", format!("chemin tmpfs `{path}` invalide"), span)
                .help = Some(
                "utilisez un chemin absolu dans le conteneur, sans `..`, par exemple `/var/cache/nginx`"
                    .into(),
            );
            continue;
        }
        if let Some(size) = size {
            if memory.is_some_and(|m| size > m) {
                let msg = format!("le tmpfs `{path}` est plus grand que la mémoire du service");
                cx.err("R0213", msg, span).help = Some(
                    "un tmpfs compte dans `memory` : augmentez-la, ou utilisez un volume".into(),
                );
            }
            sizes.insert(path.clone(), size);
        }
        paths.push(path);
    }
    (paths, sizes)
}

const TMPFS_FORM: &str = "une liste de chemins ou de `{ path = \"/chemin\", size = \"256Mi\" }`";

/// Section `[secrets]` : `nom = "/run/secrets/fichier"`.
fn secret_files(cx: &mut Cx<'_>, root: &dyn TableLike) -> BTreeMap<Name, String> {
    const DIR: &str = "/run/secrets/";
    let mut out: BTreeMap<Name, String> = BTreeMap::new();
    let Some(s) = cx.section(root, "secrets") else {
        return out;
    };
    for (k, _) in s.t.iter() {
        let name = match k.parse::<Name>() {
            Ok(n) => n,
            Err(e) => {
                let span = s.t.key(k).and_then(|k| k.span()).unwrap_or(0..0);
                cx.err("R0111", format!("{e}"), span);
                continue;
            }
        };
        let Some(path) = cx.opt_str(&s, k) else {
            continue;
        };
        let ok = path
            .strip_prefix(DIR)
            .is_some_and(|f| !matches!(f, "" | "." | "..") && !f.contains(['/', '\0']));
        let twice = out.values().any(|p| *p == path);
        if ok && !twice {
            out.insert(name, path);
            continue;
        }
        let msg = if twice {
            format!("deux secrets vont dans `{path}`")
        } else {
            format!("`{path}` n'est pas un fichier de {DIR}")
        };
        let span = Cx::item_span(&s, k);
        cx.err("R0204", msg, span).help = Some(format!(
            "un secret se monte directement dans {DIR}, par exemple `{k} = \"{DIR}{k}\"`"
        ));
    }
    out
}

/// Dossiers en mémoire ou du système : ce qu'on y poserait serait masqué.
const COVERED: [&str; 6] = ["/dev", "/proc", "/run", "/sys", "/tmp", "/var/run"];

/// Section `[configs]` : `nom = "/dossier"`.
fn config_dirs(cx: &mut Cx<'_>, root: &dyn TableLike, hidden: &[&str]) -> BTreeMap<Name, String> {
    let mut out = BTreeMap::new();
    let Some(s) = cx.section(root, "configs") else {
        return out;
    };
    for (k, _) in s.t.iter() {
        let name = match k.parse::<Name>() {
            Ok(n) => n,
            Err(e) => {
                let span = s.t.key(k).and_then(|k| k.span()).unwrap_or(0..0);
                cx.err("R0111", format!("{e}"), span);
                continue;
            }
        };
        let Some(dir) = cx.opt_str(&s, k) else {
            continue;
        };
        let span = Cx::item_span(&s, k);
        let plain = |c: &str| !matches!(c, "" | "." | "..") && !c.contains('\0');
        let ok = dir
            .strip_prefix('/')
            .is_some_and(|d| d.trim_end_matches('/').split('/').all(plain));
        if !ok {
            cx.err(
                "R0215",
                format!("`{dir}` n'est pas un dossier du conteneur"),
                span,
            )
            .help = Some(format!(
                "utilisez un chemin absolu, sans `..`, par exemple `{k} = \"/etc/app\"`"
            ));
            continue;
        }
        let within = |top: &&str| Path::new(&dir).starts_with(top);
        if let Some(top) = COVERED.iter().chain(hidden).find(|t| within(t)) {
            cx.err("R0216", format!("`{dir}` serait masqué par `{top}`"), span)
                .help = Some(
                "les fichiers d'une `config` se posent sur ceux de l'image : choisissez un dossier hors des volumes, des `tmpfs` et des dossiers du système".into(),
            );
            continue;
        }
        out.insert(name, dir);
    }
    out
}

/// `env_de = ["reglages"]`.
fn env_from(cx: &mut Cx<'_>, root: &Sec<'_>) -> Vec<Name> {
    let mut out = Vec::new();
    for n in cx.str_list(root, "env_de").unwrap_or_default() {
        match n.parse::<Name>() {
            Ok(n) => out.push(n),
            Err(e) => {
                let span = Cx::item_span(root, "env_de");
                cx.err("R0111", format!("{e}"), span);
            }
        }
    }
    out
}

fn probe(cx: &mut Cx<'_>, s: &Sec<'_>) -> (Option<Probe>, ProbeTiming) {
    cx.unknown_keys(s, schema::SERVICE_PROBE);
    let d = ProbeTiming::default();
    let timing = ProbeTiming {
        interval: cx.duration(s, "interval", d.interval),
        timeout: cx.duration(s, "timeout", d.timeout),
        failures: cx
            .opt_int(s, "failures", 100)
            .map_or(d.failures, |n| u32::try_from(n).unwrap_or(d.failures)),
        start_period: cx.duration(s, "start_period", d.start_period),
        restart_after: cx.duration(s, "relance_apres", d.restart_after),
    };
    let help = "par exemple `http = \"/healthz\"` avec `port = 8080`";
    (probe_test(cx, s, help), timing)
}

/// Instances à lancer. Un volume n'en admet qu'une.
fn copies(cx: &mut Cx<'_>, root: &Sec<'_>) -> u32 {
    let Some(n) = cx.opt_int(root, "copies", 20) else {
        return 1;
    };
    let span = Cx::item_span(root, "copies");
    if n == 0 {
        cx.err("R0107", "`copies` doit valoir au moins 1", span)
            .help = Some("pour arrêter un service sans l'effacer : `ruche stop <nom>`".into());
        return 1;
    }
    let volumes = root.t.get("volumes").and_then(|v| v.as_table_like());
    if n > 1 && volumes.is_some_and(|v| !v.is_empty()) {
        cx.err("R0217", "plusieurs `copies` d'un service qui a un volume", span)
            .help = Some(
            "deux instances sur les mêmes fichiers les abîmeraient : retirez `copies`. Une base se copie avec sa propre réplication, un service par copie".into(),
        );
        return 1;
    }
    u32::try_from(n).unwrap_or(1)
}

/// Sonde de démarrage. Sans section, c'est `[probe]` qui sert.
fn start(cx: &mut Cx<'_>, r: &dyn TableLike, s: &Sec<'_>) -> Option<StartProbe> {
    cx.unknown_keys(s, schema::SERVICE_DEMARRAGE);
    let timeout = cx.duration(s, "timeout", ProbeTiming::default().timeout);
    let max = cx.duration(s, "max", Duration::from_secs(60));
    if let Some(p) = r.get("probe").and_then(|p| p.as_table_like())
        && p.contains_key("start_period")
    {
        let span = p.key("start_period").and_then(|k| k.span());
        cx.warnings.push(
            Diagnostic::warning("W0204", "`start_period` ne sert plus avec `[demarrage]`")
                .at(cx.map, span.unwrap_or(0..0))
                .help("écrivez cette durée dans `max`, sous `[demarrage]`"),
        );
    }
    let help = "écrivez `http`, `tcp` ou `exec`. Pour garder la même sonde avec plus de temps, retirez `[demarrage]` et écrivez `start_period` dans `[probe]`";
    let probe = probe_test(cx, s, help)?;
    Some(StartProbe {
        probe,
        timeout,
        max,
    })
}

/// Ce qu'une sonde vérifie : `http`, `tcp` ou `exec`.
fn probe_test(cx: &mut Cx<'_>, s: &Sec<'_>, help: &str) -> Option<Probe> {
    let present: Vec<&str> = ["http", "tcp", "exec"]
        .into_iter()
        .filter(|k| s.t.contains_key(k))
        .collect();
    if present.len() != 1 {
        cx.err(
            "R0202",
            format!(
                "la sonde {} doit avoir exactement un type parmi `http`, `tcp` et `exec`",
                s.label
            ),
            s.span.clone(),
        )
        .help = Some(help.into());
        return None;
    }
    match present[0] {
        "http" => {
            let path = cx.opt_str(s, "http");
            let port = cx.port(s, "port", true);
            path.zip(port)
                .map(|(path, port)| Probe::Http { path, port })
        }
        "tcp" => {
            cx.opt_bool(s, "tcp");
            cx.port(s, "port", true).map(|port| Probe::Tcp { port })
        }
        _ => cx.program(s, "exec").map(|cmd| Probe::Exec { cmd }),
    }
}

fn porte_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::PORTE);
    let listen = match cx.section(root.t, "ecoute") {
        Some(s) => {
            cx.unknown_keys(&s, schema::PORTE_ECOUTE);
            let ty = cx.opt_str(&s, "type").unwrap_or_else(|| "https".into());
            let host = if s.t.contains_key("hote") {
                cx.opt_str(&s, "hote")
            } else {
                cx.err("R0221", format!("une porte `{ty}` doit indiquer `hote`"), s.span.clone()).help =
                    Some("ajoutez par exemple `hote = \"app.example.org\"` (le nom doit être un domaine attribué au namespace)".into());
                None
            };
            match ty.as_str() {
                "https" => {
                    for k in ["sources", "certificat_client"] {
                        if s.t.contains_key(k) {
                            let span = Cx::item_span(&s, k);
                            cx.err(
                                "R0222",
                                format!("`{k}` ne s'applique qu'aux portes `tls`"),
                                span,
                            );
                        }
                    }
                    let path = cx.opt_str(&s, "chemin").unwrap_or_else(|| "/".into());
                    let http = match cx.opt_str(&s, "http").as_deref() {
                        None | Some("refuse") => Some(HttpMode::Refuse),
                        Some("redirection") => Some(HttpMode::Redirect),
                        Some("clair") => Some(HttpMode::Clear),
                        Some(other) => {
                            let span = Cx::item_span(&s, "http");
                            cx.err("R0224", format!("valeur `{other}` inconnue pour `http`"), span).help =
                                Some("valeurs permises : \"refuse\" (défaut), \"redirection\", \"clair\"".into());
                            None
                        }
                    };
                    host.zip(http)
                        .map(|(host, http)| Listen::Https { host, path, http })
                }
                "tls" => {
                    for k in ["chemin", "http"] {
                        if s.t.contains_key(k) {
                            let span = Cx::item_span(&s, k);
                            cx.err(
                                "R0220",
                                format!("`{k}` ne s'applique pas à une porte `tls`"),
                                span,
                            )
                            .help = Some("retirez ce champ, ou utilisez `type = \"https\"`".into());
                        }
                    }
                    let client_cert = match cx.opt_str(&s, "certificat_client").as_deref() {
                        None | Some("facultatif") => false,
                        Some("requis") => true,
                        Some(other) => {
                            let span = Cx::item_span(&s, "certificat_client");
                            cx.err(
                                "R0225",
                                format!("valeur `{other}` inconnue pour `certificat_client`"),
                                span,
                            )
                            .help = Some(
                                "valeurs permises : \"requis\", \"facultatif\" (défaut)".into(),
                            );
                            false
                        }
                    };
                    let sources = cx.str_list(&s, "sources").unwrap_or_default();
                    host.map(|host| Listen::Tls {
                        host,
                        sources,
                        client_cert,
                    })
                }
                other => {
                    let span = Cx::item_span(&s, "type");
                    cx.err("R0223", format!("type de porte inconnu `{other}`"), span).help = Some(
                        "types connus : https (port 443) et tls (port dédié). Rien n'est jamais exposé en clair : pour un broker ou une base, utilisez `tls`".into(),
                    );
                    None
                }
            }
        }
        None => {
            cx.err("R0106", "section [ecoute] manquante", 0..0);
            None
        }
    };
    let target = target(cx, root);
    Some(Object::Porte(PorteSpec {
        name: name?,
        namespace: namespace?,
        listen: listen?,
        target: target?,
    }))
}

fn target(cx: &mut Cx<'_>, root: &Sec<'_>) -> Option<Target> {
    let Some(s) = cx.section(root.t, "vers") else {
        cx.err("R0106", "section [vers] manquante", 0..0).help =
            Some("ajoutez `[vers]` avec `service = \"nom\"` et `port = 8080`".into());
        return None;
    };
    cx.unknown_keys(&s, schema::PORTE_VERS);
    let service = cx.parsed(&s, "service", "service = \"web\"", true);
    let port = cx.port(&s, "port", true);
    service
        .zip(port)
        .map(|(service, port)| Target { service, port })
}

fn envol_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::ENVOL);
    let Some(s) = cx.section(root.t, "vers") else {
        cx.err("R0106", "section [vers] manquante", 0..0);
        return None;
    };
    cx.unknown_keys(&s, schema::ENVOL_VERS);
    let domains = cx.str_list(&s, "domaines").filter(|d| !d.is_empty());
    if domains.is_none() && !cx.errors.iter().any(|e| e.code == "R0107") {
        cx.err(
            "R0230",
            "un envol doit lister au moins un domaine",
            s.span.clone(),
        )
        .help = Some("ajoutez par exemple `domaines = [\"api.example.org\"]`".into());
    }
    let ports = cx.port_list(&s, "ports").unwrap_or_else(|| vec![443]);
    Some(Object::Envol(EnvolSpec {
        name: name?,
        namespace: namespace?,
        domains: domains?,
        ports,
    }))
}

fn secret_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::SECRET);
    let source = match (
        root.t.contains_key("valeur"),
        root.t.contains_key("generer"),
    ) {
        (true, false) => {
            let span = Cx::item_span(root, "valeur");
            cx.warnings.push(
                Diagnostic::warning("W0210", "valeur de secret écrite dans un fichier")
                    .at(cx.map, span)
                    .label("en clair sur le disque")
                    .help("préférez `generer = 32`, ou `ruche secret set` qui lit la valeur sur l'entrée standard"),
            );
            cx.opt_str(root, "valeur").map(SecretSource::Value)
        }
        (false, true) => cx
            .opt_int(root, "generer", 4096)
            .and_then(|n| u16::try_from(n).ok())
            .map(SecretSource::Generate),
        _ => {
            cx.err(
                "R0240",
                "un secret doit avoir exactement un champ parmi `valeur` et `generer`",
                0..0,
            )
            .help =
                Some("ajoutez `generer = 32` pour une valeur aléatoire de 32 caractères".into());
            None
        }
    };
    let usage = match cx.opt_str(root, "usage").as_deref() {
        None | Some("service") => Usage::Service,
        Some("debug") => Usage::Debug,
        Some(other) => {
            let span = Cx::item_span(root, "usage");
            cx.err(
                "R0241",
                format!("valeur `{other}` inconnue pour `usage`"),
                span,
            )
            .help = Some("valeurs permises : \"service\" (défaut), \"debug\"".into());
            Usage::Debug
        }
    };
    let replaces: Option<Name> = cx.parsed(root, "remplace", "remplace = \"db-url\"", false);
    if replaces.is_some() && usage == Usage::Service {
        let span = Cx::item_span(root, "remplace");
        cx.err(
            "R0241",
            "`remplace` ne s'applique qu'à un secret de débogage",
            span,
        )
        .help = Some("ajoutez `usage = \"debug\"`".into());
    }
    Some(Object::Secret(SecretSpec {
        name: name?,
        namespace: namespace?,
        source: source?,
        usage,
        replaces,
        generated: None,
        modified: None,
    }))
}

/// Taille maximale d'une `config` : chaque machine la garde en mémoire.
pub const CONFIG_MAX: usize = 256 * 1024;

fn config_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::CONFIG);
    let before = cx.errors.len();
    let mut texts = |section: &str, code, ok: fn(&str) -> bool, why: &str| {
        let mut out = BTreeMap::new();
        let Some(s) = cx.section(root.t, section) else {
            return out;
        };
        for (k, item) in s.t.iter() {
            let span = s.t.key(k).and_then(|k| k.span()).unwrap_or(0..0);
            if !ok(k) {
                cx.err(code, format!("nom `{k}` impossible dans [{section}]"), span)
                    .help = Some(why.into());
                continue;
            }
            if item
                .as_table_like()
                .is_some_and(|t| t.contains_key("depuis"))
            {
                cx.err("R0262", format!("`{k}` n'a pas été lu"), span).help = Some(
                    "`depuis` est lu par `ruche apply`, sur votre poste : envoyez ce fichier avec cette commande".into(),
                );
                continue;
            }
            let Some(v) = cx.opt_str(&s, k) else { continue };
            if section == "valeurs" && ruche_core::looks_secret(k, &v) {
                cx.warnings.push(
                    Diagnostic::warning(
                        "W0201",
                        format!("`{k}` ressemble à un secret écrit en clair"),
                    )
                    .at(cx.map, span)
                    .label("valeur en clair")
                    .help("une `config` n'est pas chiffrée : créez un objet `secret`"),
                );
            }
            out.insert(k.to_owned(), v);
        }
        out
    };
    let file = |n: &str| !matches!(n, "" | "." | "..") && !n.contains(['/', '\0']) && n.len() < 256;
    let var = |n: &str| !n.is_empty() && !n.contains(['=', '\0']);
    let files = texts(
        "fichiers",
        "R0261",
        file,
        "un nom de fichier simple, sans `/` : le dossier se choisit dans `[configs]` du service",
    );
    let values = texts("valeurs", "R0261", var, "un nom de variable, sans `=`");
    let empty = files.is_empty() && values.is_empty();
    if empty && cx.errors.len() == before {
        cx.err("R0260", "cette `config` ne contient rien", 0..0)
            .help = Some("ajoutez `[fichiers]` ou `[valeurs]`".into());
    }
    let size: usize = files
        .iter()
        .chain(&values)
        .map(|(k, v)| k.len() + v.len())
        .sum();
    if size > CONFIG_MAX {
        cx.err(
            "R0263",
            format!("`config` de {} Kio, 256 au plus", size.div_ceil(1024)),
            0..0,
        )
        .help = Some("mettez les gros fichiers dans l'image ou dans un volume".into());
    }
    Some(Object::Config(ConfigSpec {
        name: name?,
        namespace: namespace?,
        files,
        values,
    }))
}

fn policy_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::POLICY);
    let tls_min = match cx.opt_str(root, "tls_min").as_deref() {
        None | Some("1.2") => TlsVersion::V1_2,
        Some("1.3") => TlsVersion::V1_3,
        Some(other) => {
            let span = Cx::item_span(root, "tls_min");
            cx.err("R0250", format!("version TLS `{other}` non permise"), span)
                .help = Some("valeurs permises : \"1.2\", \"1.3\"".into());
            TlsVersion::V1_2
        }
    };
    let hsts = cx.opt_bool(root, "hsts").unwrap_or(true);
    let rate = cx.opt_int(root, "limite_par_ip", 1_000_000).unwrap_or(100);
    let sources = cx.str_list(root, "sources_tcp").unwrap_or_default();
    let debug = cx
        .section(root.t, "debug")
        .map(|s| debug_policy(cx, &s))
        .unwrap_or_default();
    if let Some(ns) = &namespace
        && !ns.is_platform()
    {
        let span = Cx::item_span(root, "namespace");
        cx.err(
            "R0251",
            "les règles socles vivent dans le namespace `plateforme`",
            span,
        );
    }
    Some(Object::Policy(PolicySpec {
        name: name?,
        namespace: namespace?,
        tls_min,
        hsts,
        rate_limit_per_ip: u32::try_from(rate).unwrap_or(100),
        tcp_sources: sources,
        debug,
    }))
}

fn debug_policy(cx: &mut Cx<'_>, s: &Sec<'_>) -> DebugPolicy {
    cx.unknown_keys(s, schema::POLICY_DEBUG);
    let image = "ghcr.io/moi/debug@sha256:<empreinte>";
    let repositories = cx.str_list(s, "depots").unwrap_or_default();
    let bad = repositories.iter().find(|d| {
        d.is_empty()
            || !d
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    });
    if let Some(d) = bad {
        let span = Cx::item_span(s, "depots");
        cx.err(
            "R0252",
            format!("dépôt `{d}` : un nom de domaine est attendu"),
            span,
        )
        .help = Some("par exemple `depots = [\"dl-cdn.alpinelinux.org\"]`".into());
    }
    DebugPolicy {
        tools: cx.parsed(s, "outils", image, false),
        trace_tools: cx.parsed(s, "outils_trace", image, false),
        repositories,
    }
}

fn personne_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::PERSONNE);
    if namespace.as_ref().is_some_and(|n| !n.is_platform()) {
        let span = Cx::item_span(root, "namespace");
        cx.err(
            "R1102",
            "les personnes vivent dans le namespace `plateforme`",
            span,
        )
        .help = Some("ce qu'une personne peut faire ailleurs s'écrit dans un objet `droit`".into());
    }
    if !root.t.contains_key("uid") && !root.t.contains_key("cles") {
        cx.missing(root, "uid", "uid = 1001");
    }
    let uid = cx.opt_int(root, "uid", i64::from(u32::MAX) - 1);
    if uid == Some(0) {
        let span = Cx::item_span(root, "uid");
        cx.err("R1102", "root n'est pas une personne", span).help =
            Some("donnez à chacun son propre compte Unix (`id -u alice`)".into());
    }
    let robot = cx.opt_bool(root, "robot").unwrap_or(false);
    if robot && (root.t.contains_key("uid") || !root.t.contains_key("cles")) {
        let span = Cx::item_span(root, "robot");
        cx.err("R1106", "un robot a une clé, et pas de compte Unix", span)
            .help = Some("donnez `cles`, et retirez `uid`".into());
    }
    Some(Object::Personne(PersonneSpec {
        name: name?,
        namespace: namespace?,
        uid: uid.and_then(|u| u32::try_from(u).ok()),
        node: node(cx, root),
        cles: cles_de(cx, root),
        robot,
    }))
}

/// Machine choisie. Seul le cluster sait si elle existe.
fn node(cx: &mut Cx<'_>, root: &Sec<'_>) -> Option<Name> {
    cx.parsed(root, "node", "node = \"pc\"", false)
}

/// `ailleurs = true` : une autre machine si la sienne manque.
fn ailleurs(cx: &mut Cx<'_>, root: &Sec<'_>, node: bool, attache: Option<&str>) -> bool {
    let oui = cx.opt_bool(root, "ailleurs").unwrap_or(false);
    let span = Cx::item_span(root, "ailleurs");
    if let Some(pourquoi) = attache.filter(|_| oui) {
        cx.err(
            "R0217",
            format!("`ailleurs` sur un service {pourquoi}"),
            span,
        )
        .help = Some("il partirait sans ses données : retirez `ailleurs`".into());
    } else if oui && !node {
        cx.err("R0217", "`ailleurs` sans `node`", span).help = Some(
            "sans `node`, Ruche choisit déjà la machine : retirez `ailleurs`, ou dites laquelle vous préférez avec `node`".into(),
        );
    }
    oui
}

/// Clés d'une personne : le PC, une de secours, et de quoi en changer.
const CLES_MAX: usize = 8;

fn cles_de(cx: &mut Cx<'_>, root: &Sec<'_>) -> Vec<CleAdmin> {
    if !root.t.contains_key("cles") {
        return vec![];
    }
    let list = cx.str_list(root, "cles").unwrap_or_default();
    let span = Cx::item_span(root, "cles");
    if list.len() > CLES_MAX {
        let m = format!("{} clés : {CLES_MAX} au plus par personne", list.len());
        cx.err("R1105", m, span.clone()).help = Some("retirez celles qui ne servent plus".into());
    }
    if list.is_empty() && !root.t.contains_key("uid") {
        cx.err("R1105", "ni compte ni clé", span.clone()).help =
            Some("donnez au moins un `uid` ou une clé".into());
    }
    let mut out: Vec<CleAdmin> = Vec::new();
    for t in &list {
        match t.parse::<CleAdmin>() {
            Ok(c) if out.contains(&c) => {
                cx.err("R1105", "clé donnée deux fois", span.clone());
            }
            Ok(c) => out.push(c),
            Err(e) => {
                cx.err("R1105", e.to_string(), span.clone()).help = Some(
                    "`ruche cle`, sur le PC de cette personne, affiche la clé à recopier".into(),
                );
            }
        }
    }
    out
}

fn droit_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::DROIT);
    let person: Option<Name> = cx.parsed(root, "personne", "personne = \"alice\"", true);
    if !root.t.contains_key("droits") {
        cx.missing(root, "droits", "droits = [\"debug\"]");
    }
    let list = cx.str_list(root, "droits")?;
    let span = Cx::item_span(root, "droits");
    let known: Vec<&str> = RightName::ALL.iter().map(|r| r.as_str()).collect();
    let known = format!("droits connus : {}", known.join(", "));
    if list.is_empty() {
        cx.err("R1103", "aucun droit accordé", span.clone()).help = Some(known.clone());
    }
    let mut rights = Vec::new();
    for l in &list {
        match RightName::ALL.into_iter().find(|r| r.as_str() == l) {
            Some(r) if !rights.contains(&r) => rights.push(r),
            Some(_) => {}
            None => {
                cx.err("R1103", format!("droit inconnu `{l}`"), span.clone())
                    .help = Some(known.clone());
            }
        }
    }
    if let Some(ns) = &namespace {
        if ns.depth() > 1 && rights.contains(&RightName::Admin) {
            cx.err(
                "R1103",
                "`admin` se donne sur un namespace de niveau 2, pas sur un projet",
                span.clone(),
            )
            .help = Some("pour un projet, utilisez `membre`".into());
        }
        if ns.is_platform() && rights.contains(&RightName::Membre) {
            cx.err("R1103", "`membre` ne se donne pas sur `plateforme`", span)
                .help = Some("nommez le namespace, ou utilisez `admin`".into());
        }
    }
    Some(Object::Droit(DroitSpec {
        name: name?,
        namespace: namespace?,
        person: person?,
        rights,
        granted_by: None,
        granted_at: None,
    }))
}

/// Où Ruche garde ses données : une copie rangée là partirait avec elles.
const DONNEES: &str = "/var/lib/ruche";

/// Plus lent, une copie ne finirait pas, et un paquet passerait pour un lien mort.
const DEBIT_MIN: u64 = 64 << 10;

/// Son disque, dans `ruche disque`.
const DISQUE_DE_RUCHE: &str = "interne";

fn disque_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    cx.unknown_root(root, schema::DISQUE);
    if namespace.as_ref().is_some_and(|n| !n.is_platform()) {
        let span = Cx::item_span(root, "namespace");
        cx.err(
            "R1705",
            "les disques vivent dans le namespace `plateforme`",
            span,
        )
        .help = Some("les services de tous les projets les nomment dans `[sauvegarde]`".into());
    }
    if name.as_ref().is_some_and(|n| n.as_str() == DISQUE_DE_RUCHE) {
        let span = Cx::item_span(root, "name");
        let msg = format!("`{DISQUE_DE_RUCHE}` est le nom du disque de Ruche");
        cx.err("R1705", msg, span).help =
            Some("prenez un autre nom : `ruche disque` les confondrait".into());
    }
    let sorte = cx.req_str(root, "type", "type = \"vm\"");
    let sorte = sorte.and_then(|s| match s.as_str() {
        "vm" => Some(Sorte::Vm),
        "s3" => Some(Sorte::S3),
        "nfs" => Some(Sorte::Nfs),
        autre => {
            let msg = format!("type de disque inconnu `{autre}`");
            let span = Cx::item_span(root, "type");
            cx.err("R1705", msg, span).help = Some(
                "`\"vm\"` : un dossier d'une machine ; `\"nfs\"` : un export d'un serveur ; `\"s3\"` : un seau"
                    .into(),
            );
            None
        }
    });
    let usage = match cx
        .req_str(root, "usage", "usage = \"sauvegarde\"")
        .as_deref()
    {
        None => None,
        Some("sauvegarde") => Some(UsageDisque::Sauvegarde),
        Some("travail") => {
            let span = Cx::item_span(root, "usage");
            cx.err(
                "R1704",
                "un disque de travail ne peut pas encore se déclarer",
                span,
            )
            .help = Some(
                "les volumes restent sur le disque de leur machine ; écrivez `usage = \"sauvegarde\"` pour un disque de copies".into(),
            );
            None
        }
        Some(autre) => {
            let span = Cx::item_span(root, "usage");
            cx.err(
                "R1705",
                format!("valeur `{autre}` inconnue pour `usage`"),
                span,
            )
            .help = Some("valeur permise : \"sauvegarde\"".into());
            None
        }
    };
    let lieu = sorte.and_then(|s| {
        s.seule(cx, root);
        match s {
            Sorte::Vm => lieu_vm(cx, root),
            Sorte::S3 => lieu_s3(cx, root),
            Sorte::Nfs => lieu_nfs(cx, root),
        }
    });
    let defaut = cx.opt_bool(root, "defaut").unwrap_or(false);
    let quand = quand(cx, root);
    let debit_max: Option<Memory> = cx.parsed(root, "debit_max", "debit_max = \"5Mi\"", false);
    if debit_max.is_some_and(|d| d.0 < DEBIT_MIN) {
        let span = Cx::item_span(root, "debit_max");
        cx.err("R1705", "`debit_max` est trop bas", span).help = Some(
            "`\"64Ki\"` par seconde au moins, soit 5 Gio par jour ; `\"5Mi\"` pour une ligne à 100 Mbit/s".into(),
        );
    }
    let part_max = cx.opt_int(root, "part_max", i64::MAX);
    if part_max.is_some_and(|p| !(1..=95).contains(&p)) {
        let span = Cx::item_span(root, "part_max");
        cx.err("R1705", "`part_max` va de 1 à 95", span).help = Some(
            "en centièmes du disque ; pour qu'une machine ne copie rien ici, ne nommez pas ce disque dans ses services"
                .into(),
        );
    }
    Some(Object::Disque(DisqueSpec {
        name: name?,
        namespace: namespace?,
        usage: usage?,
        lieu: lieu?,
        defaut,
        quand,
        debit_max,
        part_max: part_max.and_then(|p| u8::try_from(p).ok()),
    }))
}

/// Sorte de disque : chacune a ses champs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sorte {
    Vm,
    S3,
    Nfs,
}

const SORTES: [(Sorte, &str, &[&str]); 3] = [
    (
        Sorte::Vm,
        "vm",
        &["machine", "dossier", "debit_max", "part_max"],
    ),
    (
        Sorte::S3,
        "s3",
        &[
            "adresse",
            "region",
            "seau",
            "prefixe",
            "secret",
            "reseau_local",
        ],
    ),
    (Sorte::Nfs, "nfs", &["serveur", "export"]),
];

impl Sorte {
    /// Refuse les champs d'une autre sorte : ignorés, ils tromperaient.
    fn seule(self, cx: &mut Cx<'_>, root: &Sec<'_>) {
        for (_, nom, champs) in SORTES.iter().filter(|(s, ..)| *s != self) {
            for c in champs.iter().filter(|c| root.t.contains_key(c)) {
                let msg = format!("`{c}` ne va qu'avec `type = \"{nom}\"`");
                let span = Cx::item_span(root, c);
                cx.err("R1705", msg, span).help = Some(format!("retirez `{c}`, ou changez `type`"));
            }
        }
    }
}

fn lieu_vm(cx: &mut Cx<'_>, root: &Sec<'_>) -> Option<Lieu> {
    let machine: Option<Name> = cx.parsed(root, "machine", "machine = \"dsm01\"", true);
    let dossier = cx.req_str(root, "dossier", "dossier = \"/mnt/disque2\"");
    let dossier = dossier.and_then(|d| dossier_de_disque(cx, root, &d));
    Some(Lieu::Vm {
        machine: machine?,
        dossier: dossier?,
    })
}

/// Lettres, chiffres, `-`, `_` et `.` : rien à échapper dans une requête signée.
fn mot(t: &str) -> bool {
    let bon = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    !matches!(t, "" | "." | "..") && t.bytes().all(bon)
}

fn lieu_s3(cx: &mut Cx<'_>, root: &Sec<'_>) -> Option<Lieu> {
    let reseau_local = cx.opt_bool(root, "reseau_local").unwrap_or(false);
    let exemple = "adresse = \"https://s3.eu-west-3.amazonaws.com\"";
    let adresse = cx.req_str(root, "adresse", exemple);
    let adresse = adresse.and_then(|a| {
        let msg = match (a.split_once("://"), reseau_local) {
            (Some((_, h)), _) if hote_et_port(h) && lien_local(h) => {
                "`adresse` : 169.254.0.0/16 et fe80::/10 sont refusés, ce ne sont pas des adresses de stockage"
            }
            (Some(("https", h)), _) | (Some(("http", h)), true) if hote_et_port(h) => {
                return Some(a);
            }
            (Some(("http", h)), false) if hote_et_port(h) => {
                "`adresse` : `http://` ne protège rien en route, sauf sur votre réseau"
            }
            // Jamais répétée : une clé a pu y être collée.
            _ => "`adresse` attendue : `https://hôte` ou `https://hôte:port`, sans rien après",
        };
        let span = Cx::item_span(root, "adresse");
        cx.err("R1705", msg, span).help = Some(
            "le seau va dans `seau` ; `http://` demande `reseau_local = true`, vers une machine de votre réseau"
                .into(),
        );
        None
    });
    let mut simple = |champ: &str, exemple: &str| {
        let v = cx.req_str(root, champ, exemple)?;
        if mot(&v) {
            return Some(v);
        }
        let span = Cx::item_span(root, champ);
        cx.err("R1705", format!("`{champ}` : valeur impossible"), span)
            .help = Some("lettres, chiffres, `-`, `_` et `.` seulement".into());
        None
    };
    let region = simple("region", "region = \"eu-west-3\"");
    let seau = simple("seau", "seau = \"copies\"");
    let prefixe = cx.opt_str(root, "prefixe").unwrap_or_default();
    if !prefixe.is_empty() && !prefixe.split('/').all(mot) {
        let span = Cx::item_span(root, "prefixe");
        cx.err("R1705", "`prefixe` : dossier impossible", span).help = Some(
            "par exemple `\"ruche/copies\"` : lettres, chiffres, `-`, `_` et `.`, sans `/` au début"
                .into(),
        );
    }
    let secret = cx.parsed(root, "secret", "secret = \"cle-s3\"", true);
    Some(Lieu::S3 {
        adresse: adresse?,
        region: region?,
        seau: seau?,
        prefixe,
        secret: secret?,
        reseau_local,
    })
}

fn lieu_nfs(cx: &mut Cx<'_>, root: &Sec<'_>) -> Option<Lieu> {
    let serveur = cx.req_str(root, "serveur", "serveur = \"nas.maison\"");
    let serveur = serveur.and_then(|s| {
        if mot(&s) || s.parse::<std::net::Ipv6Addr>().is_ok() {
            if s.parse().is_ok_and(publique) {
                cx.warnings.push(
                    Diagnostic::warning("W0250", "`serveur` est une adresse publique")
                        .at(cx.map, Cx::item_span(root, "serveur"))
                        .label("NFS ne chiffre rien en route, et ne vérifie pas qui répond")
                        .help("prenez l'adresse du serveur sur votre réseau ou dans un VPN, ou un disque `type = \"s3\"` en `https://`"),
                );
            }
            return Some(s);
        }
        let span = Cx::item_span(root, "serveur");
        cx.err("R1705", "`serveur` : nom ou adresse attendu", span)
            .help = Some("le chemin va dans `export`".into());
        None
    });
    let export = cx.req_str(root, "export", "export = \"/volume1/copies\"");
    let export = export.and_then(|e| {
        if let Some(d) = chemin_absolu(&e).filter(|d| d.len() < 1000) {
            return Some(d.to_owned());
        }
        let msg = format!("`export` : `{}` impossible", e.escape_debug());
        let span = Cx::item_span(root, "export");
        cx.err("R1705", msg, span).help = Some(
            "le chemin absolu que le serveur exporte, sans `..` ni `//`, par exemple `/volume1/copies`"
                .into(),
        );
        None
    });
    Some(Lieu::Nfs {
        serveur: serveur?,
        export: export?,
    })
}

/// Ce chemin sans `/` final, s'il est absolu et sans détour.
fn chemin_absolu(ecrit: &str) -> Option<&str> {
    let d = ecrit.strip_suffix('/').unwrap_or(ecrit);
    let droit = |r: &str| r.split('/').all(vrai_nom) && !r.contains(char::is_control);
    match ecrit {
        "/" => Some(ecrit),
        _ => d.strip_prefix('/').is_some_and(droit).then_some(d),
    }
}

/// Vrai si cet `hôte[:port]` est une adresse du seul câble. Chez un hébergeur, l'une
/// d'elles donne les droits de la machine à qui la joint.
fn lien_local(h: &str) -> bool {
    let ip = match h.strip_prefix('[').and_then(|h| h.split_once(']')) {
        Some((ip, _)) => ip,
        None => h.split(':').next().unwrap_or(h),
    };
    ip.parse::<IpAddr>()
        .is_ok_and(|ip| match ip.to_canonical() {
            IpAddr::V4(v4) => v4.is_link_local(),
            IpAddr::V6(v6) => v6.is_unicast_link_local(),
        })
}

/// Vrai si cette adresse est sur Internet, et pas sur un réseau à soi.
fn publique(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            // 100.64.0.0/10 : celles d'un VPN comme Tailscale.
            let partagee = a == 100 && b & 0xc0 == 64;
            !(v4.is_private() || v4.is_loopback() || v4.is_link_local() || partagee)
        }
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()),
    }
}

/// `hôte` ou `hôte:port` ; une adresse IPv6 est entre crochets.
fn hote_et_port(h: &str) -> bool {
    let (nom, reste) = match h.strip_prefix('[').and_then(|h| h.split_once(']')) {
        Some((ip, reste)) => (ip.parse::<std::net::Ipv6Addr>().is_ok(), reste),
        None => match h.split_once(':') {
            Some((n, _)) => (mot(n), &h[n.len()..]),
            None => (mot(h), ""),
        },
    };
    let port = |p: &str| p.parse::<u16>().is_ok_and(|p| p > 0);
    nom && (reste.is_empty() || reste.strip_prefix(':').is_some_and(port))
}

/// Chemin absolu, sans `/` final, hors des données de Ruche.
fn dossier_de_disque(cx: &mut Cx<'_>, root: &Sec<'_>, ecrit: &str) -> Option<String> {
    let d = ecrit.strip_suffix('/').unwrap_or(ecrit);
    let droit = ecrit == "/"
        || d.strip_prefix('/')
            .is_some_and(|r| r.split('/').all(vrai_nom) && !r.contains('\0'));
    let msg = if !droit {
        format!("dossier `{ecrit}` impossible : un chemin absolu est attendu, sans `..` ni `//`")
    } else if Path::new(d).starts_with(DONNEES) {
        format!("le dossier `{ecrit}` est dans les données de Ruche ({DONNEES})")
    } else if ecrit == "/" || Path::new(DONNEES).starts_with(d) {
        format!("le dossier `{ecrit}` contient les données de Ruche ({DONNEES})")
    } else {
        return Some(d.to_owned());
    };
    let span = Cx::item_span(root, "dossier");
    cx.err("R1705", msg, span).help = Some(
        "prenez un dossier d'un autre disque, par exemple `/mnt/disque2` : une copie doit survivre à la perte de l'original"
            .into(),
    );
    None
}

/// Adresse HTTPS complète, sans identifiants ni paramètres.
fn https_simple(url: &str) -> bool {
    let Some((hote, chemin)) = url.strip_prefix("https://").and_then(|r| r.split_once('/')) else {
        return false;
    };
    let permis = |b: u8| b.is_ascii_graphic() && !b"@?#\\\"<>`".contains(&b);
    !hote.is_empty() && !chemin.is_empty() && url.bytes().all(permis)
}

/// Nom de branche que Git accepterait.
fn branche_valide(b: &str) -> bool {
    let interdit = |c: char| c.is_control() || " ~^:?*[\\".contains(c);
    let morceau = |m: &str| !m.is_empty() && !m.starts_with('.') && !m.ends_with(".lock");
    b.split('/').all(morceau)
        && !b.contains(interdit)
        && !b.contains("..")
        && !b.contains("@{")
        && !b.starts_with('-')
        && !b.ends_with('.')
}

fn depot_obj(
    cx: &mut Cx<'_>,
    root: &Sec<'_>,
    name: Option<Name>,
    namespace: Option<NamespacePath>,
) -> Option<Object> {
    const CODE: &str = "R1900";
    cx.unknown_root(root, schema::DEPOT);
    let refuser = |cx: &mut Cx<'_>, champ: &str, m: String, aide: &str| {
        let span = Cx::item_span(root, champ);
        cx.err(CODE, m, span).help = Some(aide.into());
    };
    if namespace.as_ref().is_some_and(|n| !n.is_platform()) {
        let m = "un dépôt se déclare dans le namespace `plateforme`".into();
        let aide = "ce qu'il peut changer s'écrit dans `namespaces`";
        refuser(cx, "namespace", m, aide);
    }
    let url = cx.req_str(
        root,
        "url",
        "url = \"https://gitlab.com/exemple/maison.git\"",
    );
    if url.as_ref().is_some_and(|u| !https_simple(u)) {
        let aide = "de la forme `https://hôte/chemin.git` ; un jeton se met dans le secret `acces`, jamais dans l'adresse";
        refuser(
            cx,
            "url",
            "adresse HTTPS attendue, sans identifiants".into(),
            aide,
        );
    }
    let branche = cx.opt_str(root, "branche").unwrap_or_else(|| "main".into());
    if !branche_valide(&branche) {
        refuser(
            cx,
            "branche",
            format!("branche `{branche}` impossible"),
            "par exemple `main`",
        );
    }
    let dossier = cx.opt_str(root, "dossier").unwrap_or_default();
    let dossier = dossier.trim_matches('/').to_owned();
    let simple = |m: &str| !matches!(m, "" | "." | "..") && !m.contains(['\\', '\0']);
    if !dossier.is_empty() && !dossier.split('/').all(simple) {
        let aide = "chemin depuis la racine du dépôt, sans `..`, par exemple `ruche`";
        refuser(
            cx,
            "dossier",
            format!("dossier `{dossier}` impossible"),
            aide,
        );
    }
    let acces = cx.parsed(root, "acces", "acces = \"jeton-depot\"", false);
    if !root.t.contains_key("namespaces") {
        cx.missing(root, "namespaces", "namespaces = [\"equipe/projet\"]");
    }
    let mut namespaces: Vec<NamespacePath> = vec![];
    let noms = cx.str_list(root, "namespaces");
    if noms.as_ref().is_some_and(Vec::is_empty) {
        let aide = "nommez au moins un namespace que ce dépôt peut changer";
        refuser(cx, "namespaces", "aucun namespace".into(), aide);
    }
    for n in noms.into_iter().flatten() {
        match n.parse::<NamespacePath>() {
            Ok(n) if n.is_platform() => {
                let aide = "nommez les équipes ou les projets, par exemple `maison/site`";
                refuser(
                    cx,
                    "namespaces",
                    "un dépôt n'écrit pas dans `plateforme`".into(),
                    aide,
                );
            }
            Ok(n) => namespaces.push(n),
            Err(e) => refuser(
                cx,
                "namespaces",
                format!("`{n}` : {e}"),
                "attendu `equipe` ou `equipe/projet`",
            ),
        }
    }
    let mut signatures: Vec<CleSsh> = vec![];
    for t in cx.str_list(root, "signatures").into_iter().flatten() {
        match t.parse() {
            Ok(c) => signatures.push(c),
            Err(e) => {
                let aide = "recopiez la ligne de `~/.ssh/id_ed25519.pub` ; pour en créer une : `ssh-keygen -t ed25519`";
                refuser(cx, "signatures", format!("{e}"), aide);
            }
        }
    }
    Some(Object::Depot(DepotSpec {
        name: name?,
        namespace: namespace?,
        url: url?,
        branche,
        dossier,
        acces,
        namespaces,
        signatures,
        retirer: cx.opt_bool(root, "retirer").unwrap_or(false),
    }))
}
