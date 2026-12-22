//! Autocomplétion : commandes et options par clap, noms par le démon.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap_complete::CompletionCandidate;
use clap_complete::env::{Bash, CompleteEnv, EnvCompleter, Fish, Zsh};
use ruche_api::ApiClient;
use ruche_config::Kind;
use serde_json::Value;

use crate::{DEFAULT_SOCKET, fail};

/// Variable posée par le script du shell quand il demande des propositions.
const VAR: &str = "RUCHE_COMPLETE";
/// Au-delà, mieux vaut ne rien proposer que bloquer la saisie.
const TIMEOUT: Duration = Duration::from_millis(800);

/// Chargé depuis `fpath`, le script de clap ne fait que se déclarer : sans
/// cet appel, le premier Tab de chaque terminal resterait sans effet.
const ZSH_AUTOLOAD: &str = r#"
if [ "$funcstack[1]" = "_ruche" ]; then
    _clap_dynamic_completer_ruche "$@"
fi
"#;

/// Shells pris en charge.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Shell {
    /// Bash.
    Bash,
    /// Zsh.
    Zsh,
    /// Fish.
    Fish,
}

/// Répond au shell et quitte, si c'est lui qui appelle.
pub fn complete_from_env() {
    CompleteEnv::with_factory(crate::aide::command)
        .var(VAR)
        .complete();
}

/// Écrit le script qui relie le shell à `ruche`.
pub(crate) fn script(shell: Shell) -> ExitCode {
    let s: &dyn EnvCompleter = match shell {
        Shell::Bash => &Bash,
        Shell::Zsh => &Zsh,
        Shell::Fish => &Fish,
    };
    let mut out = Vec::new();
    let r = s
        .write_registration(VAR, "ruche", "ruche", "ruche", &mut out)
        .map(|()| {
            if matches!(shell, Shell::Zsh) {
                out.extend_from_slice(ZSH_AUTOLOAD.as_bytes());
            }
        })
        .and_then(|()| std::io::stdout().write_all(&out));
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

/// Mots déjà tapés : le shell les passe après `--`.
fn words() -> Vec<String> {
    let mut a = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    a.by_ref().find(|w| w == "--");
    a.collect()
}

/// Valeur déjà tapée d'une option.
fn option(words: &[String], names: &[&str]) -> Option<String> {
    let i = words.iter().position(|w| names.contains(&w.as_str()))?;
    words.get(i + 1).filter(|v| !v.is_empty()).cloned()
}

fn namespace_typed(words: &[String]) -> Option<String> {
    option(words, &["-n", "--namespace"])
}

/// Réponse du démon ; rien s'il est absent, lent, ou refuse.
fn ask(path: &str) -> Value {
    let socket = option(&words(), &["--socket"])
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("RUCHE_SOCKET").map(PathBuf::from))
        .unwrap_or_else(|| DEFAULT_SOCKET.into());
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Value::Null;
    };
    let r = rt.block_on(async {
        let api = ApiClient::new(&socket);
        tokio::time::timeout(TIMEOUT, api.request("GET", path, None, &[])).await
    });
    match r {
        Ok(Ok((200, b))) => serde_json::from_slice(&b).unwrap_or_default(),
        _ => Value::Null,
    }
}

/// `(namespace, nom)` des objets lisibles d'un type.
fn list(kind: &str) -> Vec<(String, String)> {
    let v = ask(&format!("/v1/objects/{kind}"));
    let keys = v.as_array().into_iter().flatten();
    keys.filter_map(|o| {
        let (_, rest) = o["key"].as_str()?.split_once('/')?;
        let (ns, name) = rest.rsplit_once('/')?;
        Some((ns.to_owned(), name.to_owned()))
    })
    .collect()
}

/// Noms, filtrés par le namespace s'il est déjà tapé ; il est montré à côté.
fn named(all: Vec<(String, String)>, ns: Option<&str>) -> Vec<CompletionCandidate> {
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (n, name) in all {
        if ns.is_none_or(|w| w == n) {
            by_name.entry(name).or_default().push(n);
        }
    }
    by_name
        .into_iter()
        .map(|(name, ns)| CompletionCandidate::new(name).help(Some(ns.join(", ").into())))
        .collect()
}

fn names_of(kind: Kind) -> Vec<CompletionCandidate> {
    named(list(kind.as_str()), namespace_typed(&words()).as_deref())
}

pub(crate) fn services() -> Vec<CompletionCandidate> {
    names_of(Kind::Service)
}

pub(crate) fn secrets() -> Vec<CompletionCandidate> {
    names_of(Kind::Secret)
}

pub(crate) fn people() -> Vec<CompletionCandidate> {
    names_of(Kind::Personne)
}

/// Type visé par la ligne : donné (`get porte …`), ou celui de la commande.
fn target(words: &[String]) -> Kind {
    let given = |c: &String| matches!(c.as_str(), "get" | "delete");
    if words.iter().any(given) {
        return words
            .iter()
            .find_map(|w| Kind::parse(w))
            .unwrap_or(Kind::Service);
    }
    match words.iter().any(|w| w == "secret") {
        true => Kind::Secret,
        false => Kind::Service,
    }
}

pub(crate) fn objects() -> Vec<CompletionCandidate> {
    names_of(target(&words()))
}

/// Namespaces de l'objet déjà nommé, sinon tous.
pub(crate) fn namespaces() -> Vec<CompletionCandidate> {
    let words = words();
    let typed: BTreeSet<String> = list(target(&words).as_str())
        .into_iter()
        .filter(|(_, name)| words.contains(name))
        .map(|(ns, _)| ns)
        .collect();
    let all = if typed.is_empty() {
        let declared = list(Kind::Namespace.as_str()).into_iter();
        declared
            .map(|(parent, name)| match parent.as_str() {
                "plateforme" => name,
                p => format!("{p}/{name}"),
            })
            .chain(["plateforme".to_owned()])
            .collect()
    } else {
        typed
    };
    all.into_iter().map(CompletionCandidate::new).collect()
}

/// Instances des services déjà nommés sur la ligne, sinon toutes.
pub(crate) fn instances() -> Vec<CompletionCandidate> {
    let words = words();
    let v = ask("/v1/status");
    let all: Vec<&Value> = v["services"].as_array().into_iter().flatten().collect();
    let named = |s: &&&Value| {
        s["nom"]
            .as_str()
            .is_some_and(|n| words.iter().any(|w| w == n))
    };
    let some = all.iter().any(|s| named(&s));
    all.iter()
        .filter(|s| !some || named(s))
        .flat_map(|s| s["instances"].as_array().into_iter().flatten())
        .filter_map(|i| {
            let etat = i["etat"].as_str().unwrap_or_default().to_owned();
            Some(CompletionCandidate::new(i["id"].as_str()?).help(Some(etat.into())))
        })
        .collect()
}
