//! Autocomplétion : commandes et options par clap, noms par le démon.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use clap::ValueEnum;
use clap_complete::CompletionCandidate;
use clap_complete::env::{CompleteEnv, EnvCompleter, Fish, Zsh};
use ruche_api::{ApiClient, ClientError};
use ruche_config::Kind;
use ruche_config::schema::{Field, Found, NOTIONS, RESOURCES, find};
use serde_json::Value;

use crate::{DEFAULT_SOCKET, fail};

/// Variable posée par le script du shell quand il demande des propositions.
const VAR: &str = "RUCHE_COMPLETE";
/// Non vide si la ligne en cours de saisie commence par `sudo`.
const VAR_SUDO: &str = "RUCHE_COMPLETE_SUDO";
/// Au-delà, mieux vaut ne rien proposer que bloquer la saisie.
const TIMEOUT: Duration = Duration::from_millis(800);
/// sudo et son journal prennent plus de temps.
const TIMEOUT_SUDO: Duration = Duration::from_secs(2);

/// Celui de clap propose les fichiers du dossier courant quand il n'a rien à
/// dire, et ne sait pas compléter `--option=valeur`.
const BASH: &str = include_str!("ruche.bash");

/// Chargé depuis `fpath`, le script de clap ne fait que se déclarer : sans
/// cet appel, le premier Tab de chaque terminal resterait sans effet.
const ZSH_AUTOLOAD: &str = r#"
if [ "$funcstack[1]" = "_ruche" ]; then
    _clap_dynamic_completer_ruche "$@"
fi
"#;

/// Shells pris en charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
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

/// Script qui relie le shell à `ruche`.
fn text(shell: Shell) -> std::io::Result<String> {
    let clap = |s: &dyn EnvCompleter| {
        let mut out = Vec::new();
        s.write_registration(VAR, "ruche", "ruche", "ruche", &mut out)?;
        String::from_utf8(out).map_err(std::io::Error::other)
    };
    Ok(match shell {
        Shell::Bash => BASH.to_owned(),
        Shell::Zsh => {
            let call = format!("{VAR}=\"zsh\"");
            let sudo = format!("{call} {VAR_SUDO}=\"${{funcstack[(r)_sudo]}}\"");
            clap(&Zsh)?.replace(&call, &sudo) + ZSH_AUTOLOAD
        }
        Shell::Fish => clap(&Fish)?,
    })
}

/// Où le shell cherche le script, pour tous les comptes.
fn place(shell: Shell) -> &'static Path {
    Path::new(match shell {
        Shell::Bash => "/etc/bash_completion.d/ruche",
        Shell::Zsh => "/usr/local/share/zsh/site-functions/_ruche",
        Shell::Fish => "/etc/fish/completions/ruche.fish",
    })
}

/// Tous les fichiers que Ruche peut avoir installés pour l'autocomplétion.
pub fn files() -> impl Iterator<Item = PathBuf> {
    Shell::value_variants().iter().map(|s| place(*s).into())
}

/// `ruche completion <shell> [--installer]`
pub(crate) fn script(shell: Shell, install: bool) -> ExitCode {
    let r = text(shell).and_then(|t| match install {
        true => put(place(shell), &t),
        false => std::io::stdout().write_all(t.as_bytes()),
    });
    match r {
        Ok(()) if install => {
            let to = place(shell).display();
            println!("✓ autocomplétion installée dans {to}");
            println!(
                "  Ouvrez un nouveau terminal, ou dans celui-ci : {}",
                match shell {
                    Shell::Bash | Shell::Fish => format!("source {to}"),
                    Shell::Zsh => "exec zsh".to_owned(),
                }
            );
            if shell == Shell::Bash {
                warn_without_loader();
            }
            ExitCode::SUCCESS
        }
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if install && e.kind() == std::io::ErrorKind::PermissionDenied => {
            fail(format!("{} : {e}", place(shell).display()));
            eprintln!("   = aide : relancez avec `sudo`");
            ExitCode::FAILURE
        }
        Err(e) => fail(e),
    }
}

/// `ruche completion --mettre-a-jour`
pub(crate) fn update() -> ExitCode {
    match refresh() {
        Ok(done) => {
            for to in done {
                println!("✓ autocomplétion à jour dans {}", to.display());
            }
            println!("  Ouvrez un nouveau terminal pour l'utiliser.");
            warn_without_loader();
            ExitCode::SUCCESS
        }
        Err(e) => {
            fail(&e);
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                eprintln!("   = aide : relancez avec `sudo`");
            }
            ExitCode::FAILURE
        }
    }
}

/// Écrit les scripts de cette version pour tous les comptes : celui de bash
/// toujours, ceux de zsh et de fish s'ils sont déjà installés. Rend les
/// fichiers écrits.
pub fn refresh() -> std::io::Result<Vec<PathBuf>> {
    refresh_in(Path::new("/"))
}

fn refresh_in(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut done = Vec::new();
    for shell in Shell::value_variants() {
        let to = place(*shell);
        let to = root.join(to.strip_prefix("/").unwrap_or(to));
        if *shell != Shell::Bash && !to.exists() {
            continue;
        }
        text(*shell)
            .and_then(|t| put(&to, &t))
            .map_err(|e| std::io::Error::new(e.kind(), format!("{} : {e}", to.display())))?;
        done.push(to);
    }
    Ok(done)
}

fn warn_without_loader() {
    if !Path::new(BASH_COMPLETION).exists() {
        eprintln!("⚠ sans le paquet `bash-completion`, bash ne la chargera pas seul");
        eprintln!("   = aide : `sudo apt install bash-completion`");
    }
}

/// Ce qui charge `/etc/bash_completion.d` à l'ouverture d'un terminal.
const BASH_COMPLETION: &str = "/usr/share/bash-completion/bash_completion";

fn put(to: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(to, text)?;
    // Lisible par tous, quel que soit l'umask de root.
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o644))
}

/// Mots déjà tapés : le shell les passe après `--`.
fn words() -> Vec<String> {
    let mut a = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    a.by_ref().find(|w| w == "--");
    a.collect()
}

/// Valeur déjà tapée d'une option : `-n x`, `--namespace x` ou `--namespace=x`.
fn option(words: &[String], names: &[&str]) -> Option<String> {
    let v = words.iter().enumerate().find_map(|(i, w)| {
        if names.contains(&w.as_str()) {
            return Some(words.get(i + 1).cloned().unwrap_or_default());
        }
        let (name, v) = w.split_once('=')?;
        names.contains(&name).then(|| v.to_owned())
    });
    v.filter(|v| !v.is_empty())
}

fn namespace_typed(words: &[String]) -> Option<String> {
    option(words, &["-n", "--namespace"])
}

/// Réponse du démon ; rien s'il est absent, lent, ou refuse. `command` donne la
/// même réponse en ligne de commande.
fn ask(path: &str, command: &[&str]) -> Value {
    let words = words();
    let sur = option(&words, &["--sur"]);
    let socket = option(&words, &["--socket"])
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
        let api = match &sur {
            // Une clé fermée le reste : Tab ne pose pas de question.
            Some(nom) => {
                let cle = option(&words, &["--cle"]).map(PathBuf::from);
                match crate::cible::client(nom, cle.as_deref(), true).await {
                    Ok(api) => api,
                    Err(_) => return vec![],
                }
            }
            None => ApiClient::new(&socket),
        };
        let r = tokio::time::timeout(TIMEOUT, api.request("GET", path, None, &[])).await;
        match r {
            Ok(Ok((200, b))) => b,
            Ok(Err(ClientError::Connect { source, .. }))
                if source.kind() == std::io::ErrorKind::PermissionDenied
                    && std::env::var_os(VAR_SUDO).is_some_and(|v| !v.is_empty()) =>
            {
                with_sudo(&socket, command).await
            }
            _ => vec![],
        }
    });
    serde_json::from_slice(&r).unwrap_or_default()
}

/// Même question par `sudo`, que la personne vient de taper sur cette ligne.
/// Seulement si sudo n'a pas de mot de passe à demander, et toujours une
/// lecture fixe : rien de la ligne n'est lancé, sauf la socket choisie.
async fn with_sudo(socket: &Path, command: &[&str]) -> Vec<u8> {
    let out = tokio::process::Command::new("sudo")
        .args(["-n", "ruche", "--socket"])
        .arg(socket)
        .args(command)
        .arg("--json")
        .env_remove(VAR)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match tokio::time::timeout(TIMEOUT_SUDO, out).await {
        Ok(Ok(o)) if o.status.success() => o.stdout,
        _ => vec![],
    }
}

/// `(namespace, nom)` des objets lisibles d'un type.
fn list(kind: &str) -> Vec<(String, String)> {
    let v = ask(&format!("/v1/objects/{kind}"), &["get", kind]);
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

pub(crate) fn taches() -> Vec<CompletionCandidate> {
    names_of(Kind::Tache)
}

/// Volumes laissés, `service/volume`.
pub(crate) fn volumes() -> Vec<CompletionCandidate> {
    let v = ask("/v1/volumes", &["volume"]);
    let tous = v["volumes"].as_array().cloned().unwrap_or_default();
    let laisses = tous.iter().filter(|v| v["laisse"].is_u64());
    let nommes = laisses.filter_map(|v| {
        let [ns, s, n] = ["namespace", "service", "volume"].map(|c| v[c].as_str());
        Some((ns?.to_owned(), format!("{}/{}", s?, n?)))
    });
    named(nommes.collect(), namespace_typed(&words()).as_deref())
}

/// Services et tâches.
pub(crate) fn programmes() -> Vec<CompletionCandidate> {
    let mut all = list(Kind::Service.as_str());
    all.extend(list(Kind::Tache.as_str()));
    named(all, namespace_typed(&words()).as_deref())
}

pub(crate) fn secrets() -> Vec<CompletionCandidate> {
    names_of(Kind::Secret)
}

pub(crate) fn people() -> Vec<CompletionCandidate> {
    names_of(Kind::Personne)
}

pub(crate) fn depots() -> Vec<CompletionCandidate> {
    names_of(Kind::Depot)
}

/// Disques déclarés, et celui de Ruche.
pub(crate) fn disques() -> Vec<CompletionCandidate> {
    let mut noms = named(list(Kind::Disque.as_str()), None);
    noms.push(CompletionCandidate::new("interne"));
    noms
}

/// Machines retenues pour `--sur`.
pub(crate) fn cibles() -> Vec<CompletionCandidate> {
    let noms = crate::cible::noms().into_iter();
    noms.map(CompletionCandidate::new).collect()
}

/// Machines du cluster.
pub(crate) fn nodes() -> Vec<CompletionCandidate> {
    let v = ask("/v1/noeuds", &["node"]);
    let noms = v["noeuds"].as_array().into_iter().flatten();
    noms.filter_map(|n| Some(CompletionCandidate::new(n["nom"].as_str()?)))
        .collect()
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
    let dit = |m: &str| words.iter().any(|w| w == m);
    match () {
        () if dit("secret") => Kind::Secret,
        () if dit("tache") => Kind::Tache,
        () => Kind::Service,
    }
}

pub(crate) fn objects() -> Vec<CompletionCandidate> {
    names_of(target(&words()))
}

/// Types et notions, puis les champs de ce qui est tapé avant le dernier point.
pub(crate) fn explained() -> Vec<CompletionCandidate> {
    let words = words();
    let typed = words.last().map(String::as_str).unwrap_or_default();
    let offer =
        |name: String, help: &'static str| CompletionCandidate::new(name).help(Some(help.into()));
    let Some((path, _)) = typed.rsplit_once('.') else {
        let kinds = RESOURCES.iter().map(|r| (r.kind.as_str(), r.summary));
        let notions = NOTIONS.iter().map(|n| (n.name, n.summary));
        let all = kinds.chain(notions);
        return all.map(|(n, s)| offer(n.to_owned(), s)).collect();
    };
    let fields: Vec<&Field> = match find(path) {
        Ok(Found::Resource(r)) => r.all_fields().collect(),
        Ok(Found::Field(_, chain)) => {
            let inner = chain.last().map_or(&[][..], |f| f.fields);
            match inner {
                // Un nom au choix peut être sauté.
                [free] if free.is_free() => free.fields.iter().collect(),
                _ => inner.iter().collect(),
            }
        }
        _ => vec![],
    };
    fields
        .iter()
        .map(|f| offer(format!("{path}.{}", f.name), f.ty.label()))
        .collect()
}

/// Namespaces de l'objet déjà nommé, sinon tous.
pub(crate) fn namespaces() -> Vec<CompletionCandidate> {
    let words = words();
    let mut objets = list(target(&words).as_str());
    if ["logs", "stop", "start"]
        .iter()
        .any(|c| words.iter().any(|w| w == c))
    {
        objets.extend(list(Kind::Tache.as_str()));
    }
    let typed: BTreeSet<String> = objets
        .into_iter()
        .filter(|(_, name)| words.contains(name))
        .map(|(ns, _)| ns)
        .collect();
    let all = if typed.is_empty() {
        let declared = list(Kind::Namespace.as_str());
        // Sans réponse du démon, proposer le seul `plateforme` tromperait.
        let platform = (!declared.is_empty()).then(|| "plateforme".to_owned());
        declared
            .into_iter()
            .map(|(parent, name)| match parent.as_str() {
                "plateforme" => name,
                p => format!("{p}/{name}"),
            })
            .chain(platform)
            .collect()
    } else {
        typed
    };
    all.into_iter().map(CompletionCandidate::new).collect()
}

/// Instances des services déjà nommés sur la ligne, sinon toutes.
pub(crate) fn instances() -> Vec<CompletionCandidate> {
    let words = words();
    let v = ask("/v1/status", &["status"]);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_rewrites_bash_and_what_is_already_installed() {
        let root = tempfile::tempdir().unwrap();
        let at = |s| root.path().join(place(s).strip_prefix("/").unwrap());
        put(&at(Shell::Zsh), "ancien").unwrap();
        let done = refresh_in(root.path()).unwrap();
        assert_eq!(done, [at(Shell::Bash), at(Shell::Zsh)]);
        for s in [Shell::Bash, Shell::Zsh] {
            assert_eq!(std::fs::read_to_string(at(s)).unwrap(), text(s).unwrap());
        }
        assert!(!at(Shell::Fish).exists());
    }
}
