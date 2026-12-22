//! Ligne de commande de Ruche : définition des commandes et commandes clientes.
#![forbid(unsafe_code)]

mod debug;
mod mfa;
mod secret;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ruche_api::ApiClient;
use ruche_config::{Severity, SourceMap};
use serde_json::Value;

pub use debug::{DebugAction, DebugArgs, DebugCommand};

/// Socket de l'API locale par défaut.
pub const DEFAULT_SOCKET: &str = "/run/ruche/api.sock";

/// Ruche : orchestrateur de conteneurs léger et sûr.
#[derive(Debug, Parser)]
#[command(name = "ruche", version, about)]
pub struct Cli {
    /// Socket de l'API locale.
    #[arg(long, global = true, env = "RUCHE_SOCKET", default_value = DEFAULT_SOCKET)]
    pub socket: PathBuf,
    /// Commande.
    #[command(subcommand)]
    pub command: Commande,
}

/// Commandes.
#[derive(Debug, Subcommand)]
pub enum Commande {
    /// Vérifie les prérequis du système (noyau, cgroups v2, user namespaces, disque chiffré).
    Check {
        /// Dossier de données à vérifier.
        #[arg(long, default_value = "/var/lib/ruche")]
        data: PathBuf,
        /// Accepte un disque non chiffré (avertissement au lieu d'erreur).
        #[arg(long)]
        allow_unencrypted_disk: bool,
    },
    /// Crée un cluster à un membre et sa clé maître (affiche 3 parts, 2 suffisent).
    Init {
        /// Dossier de données.
        #[arg(long, default_value = "/var/lib/ruche")]
        data: PathBuf,
    },
    /// Démarre le démon.
    Server {
        /// Dossier de données.
        #[arg(long, default_value = "/var/lib/ruche")]
        data: PathBuf,
        /// Sans conteneurs, réseau ni proxy : état, secrets et API seulement (tests).
        #[arg(long, hide = true)]
        sans_conteneurs: bool,
        /// Miroir de registre, `registre=https://adresse` (HTTP seulement vers la boucle locale). Répétable.
        #[arg(long = "miroir", value_name = "REGISTRE=URL")]
        miroirs: Vec<String>,
        /// cgroup parent des conteneurs (hors de celui du service, pour survivre à un redémarrage).
        #[arg(long, default_value = "/sys/fs/cgroup/ruche", hide = true)]
        cgroup: PathBuf,
        /// Adresse HTTPS du proxy d'entrée.
        #[arg(long, default_value = "0.0.0.0:443")]
        https: std::net::SocketAddr,
        /// Adresse HTTP (ouverte seulement si une porte l'autorise).
        #[arg(long, default_value = "0.0.0.0:80")]
        http: std::net::SocketAddr,
        /// Annuaire ACME (Let's Encrypt par défaut).
        #[arg(long, default_value = "https://acme-v02.api.letsencrypt.org/directory")]
        acme_annuaire: String,
        /// Contact ACME, par exemple `mailto:ops@example.org`.
        #[arg(long)]
        acme_contact: Option<String>,
        /// Autorités supplémentaires (PEM) pour joindre l'annuaire ACME (serveur de test).
        #[arg(long)]
        acme_racine: Option<PathBuf>,
    },
    /// Déverrouille Ruche avec 2 parts sur 3 (lues sur l'entrée standard).
    Unlock,
    /// Envoie des fichiers d'objets (un fichier ou un dossier de *.toml).
    Apply {
        /// Fichier ou dossier.
        #[arg(short = 'f', long = "file")]
        file: PathBuf,
        /// Valide localement sans rien envoyer.
        #[arg(long)]
        dry_run: bool,
    },
    /// Liste ou affiche des objets.
    Get {
        /// Type (`service`, `porte`, `envol`, `secret`, `namespace`, `policy`, `personne`, `droit`).
        kind: String,
        /// Nom.
        name: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
    },
    /// Supprime un objet.
    Delete {
        /// Type.
        kind: String,
        /// Nom.
        name: String,
        /// Namespace.
        #[arg(short = 'n', long)]
        namespace: String,
    },
    /// État du cluster.
    Status,
    /// Journaux d'un service.
    Logs {
        /// Service.
        service: String,
    },
    /// Journal d'audit.
    Audit {
        /// Action.
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Ouvre un terminal d'outils à côté d'une instance, sans y toucher.
    Debug(DebugCommand),
    /// Valeur d'un secret.
    Secret {
        /// Action.
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Second facteur (application d'authentification), exigé pour tracer.
    Mfa {
        /// Action.
        #[command(subcommand)]
        action: MfaAction,
    },
    /// Gestion des nœuds.
    Node {
        /// Action.
        #[command(subcommand)]
        action: NodeAction,
    },
    /// Ajoute ce nœud à un cluster existant.
    Join {
        /// Adresse d'un membre (port Raft 30001).
        address: String,
    },
}

/// Actions sur l'audit.
#[derive(Debug, Subcommand)]
pub enum AuditAction {
    /// Vérifie la chaîne de hachage et la fin du journal (par le démon).
    Verify {
        /// Vérifie ce fichier sans le démon : une fin effacée n'est alors pas vue.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Affiche les dernières entrées de vos namespaces.
    List {
        /// Namespace, projets compris.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
        /// Service.
        #[arg(long)]
        service: Option<String>,
        /// Action (`apply`, `delete`, `debug-tracer`…).
        #[arg(long)]
        action: Option<String>,
        /// Durée écoulée au plus, par exemple `24h`.
        #[arg(long)]
        depuis: Option<String>,
    },
}

/// Actions sur les secrets.
#[derive(Debug, Subcommand)]
pub enum SecretAction {
    /// Donne une valeur à un secret, lue sur l'entrée standard.
    Set {
        /// Secret.
        nom: String,
        /// Namespace.
        #[arg(short = 'n', long)]
        namespace: String,
    },
    /// Renouvelle un secret généré par Ruche.
    #[command(group = clap::ArgGroup::new("cible").required(true).args(["nom", "service"]))]
    Rotate {
        /// Secret.
        nom: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long)]
        namespace: String,
        /// Liste les secrets de ce service à changer après un traçage, sans
        /// rien changer.
        #[arg(long)]
        service: Option<String>,
    },
}

/// Actions sur le second facteur.
#[derive(Debug, Subcommand)]
pub enum MfaAction {
    /// Crée une invitation à usage unique, valable 24 h (administrateur).
    Inviter {
        /// Personne.
        personne: String,
    },
    /// Enregistre votre application, avec le code d'invitation reçu.
    Enroler,
    /// Oublie le second facteur d'une personne (administrateur).
    Reinitialiser {
        /// Personne.
        personne: String,
    },
}

/// Actions sur les nœuds.
#[derive(Debug, Subcommand)]
pub enum NodeAction {
    /// Exclut un nœud du cluster.
    Evict {
        /// Nœud.
        node: String,
    },
}

fn not_yet(what: &str) -> ExitCode {
    eprintln!("error[R0900]: {what} n'est pas encore disponible au jalon 1");
    eprintln!("   = aide : le jalon 1 fonctionne sur un seul nœud");
    ExitCode::FAILURE
}

/// Exécute une commande qui ne demande pas le démon local en processus.
/// Renvoie `None` pour `check`, `init`, `server` et `unlock`, gérées par le binaire.
pub async fn run_client(cli: &Cli) -> Option<ExitCode> {
    let api = ApiClient::new(&cli.socket);
    Some(match &cli.command {
        Commande::Check { .. } | Commande::Init { .. } | Commande::Server { .. } => {
            return None;
        }
        Commande::Unlock => unlock(&api).await,
        Commande::Join { .. } => not_yet("`ruche join`"),
        Commande::Node {
            action: NodeAction::Evict { .. },
        } => not_yet("`ruche node evict`"),
        Commande::Logs { .. } => not_yet("`ruche logs`"),
        Commande::Apply { file, dry_run } => apply(&api, file, *dry_run).await,
        Commande::Get {
            kind,
            name,
            namespace,
        } => get(&api, kind, name.as_deref(), namespace.as_deref()).await,
        Commande::Delete {
            kind,
            name,
            namespace,
        } => delete(&api, kind, name, namespace).await,
        Commande::Status => status(&api).await,
        Commande::Debug(a) => debug::run(&api, a).await,
        Commande::Secret { action } => secret::run(&api, action).await,
        Commande::Mfa { action } => mfa::run(&api, action).await,
        Commande::Audit {
            action: AuditAction::Verify { file: Some(f) },
        } => audit_verify_file(f),
        Commande::Audit {
            action: AuditAction::Verify { file: None },
        } => audit_verify(&api).await,
        Commande::Audit {
            action:
                AuditAction::List {
                    namespace,
                    service,
                    action,
                    depuis,
                },
        } => {
            let q = [
                ("namespace", namespace),
                ("service", service),
                ("action", action),
                ("depuis", depuis),
            ];
            audit_list(&api, &q).await
        }
    })
}

fn files(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    if path.is_dir() {
        let mut out = Vec::new();
        for e in std::fs::read_dir(path)? {
            let p = e?.path();
            if p.is_dir() {
                out.extend(files(&p)?);
            } else if p.extension().is_some_and(|x| x == "toml") {
                out.push(p);
            }
        }
        out.sort();
        Ok(out)
    } else {
        Ok(vec![path.to_owned()])
    }
}

fn print_diags(list: Option<&Value>) {
    for d in list.and_then(Value::as_array).into_iter().flatten() {
        if let Some(r) = d["rendu"].as_str() {
            eprintln!("{r}");
        }
    }
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("erreur : {e}");
    ExitCode::FAILURE
}

async fn apply(api: &ApiClient, path: &Path, dry_run: bool) -> ExitCode {
    let list = match files(path) {
        Ok(l) => l,
        Err(e) => return fail(format!("{} : {e}", path.display())),
    };
    let mut ok = true;
    for f in list {
        let source = match std::fs::read_to_string(&f) {
            Ok(s) => s,
            Err(e) => {
                ok = false;
                eprintln!("erreur : {} : {e}", f.display());
                continue;
            }
        };
        if dry_run {
            let map = SourceMap::new(&f, &source);
            match ruche_config::load(&f, &source) {
                Ok(l) => {
                    for w in &l.warnings {
                        eprintln!("{}", w.render(&map));
                    }
                    println!("✓ {} valide", l.object.key());
                }
                Err(diags) => {
                    ok = false;
                    for d in diags.iter().filter(|d| d.severity == Severity::Error) {
                        eprintln!("{}", d.render(&map));
                    }
                }
            }
            continue;
        }
        let name = f.display().to_string();
        match api
            .request(
                "POST",
                "/v1/apply",
                Some(source.into_bytes()),
                &[("x-ruche-file", &name)],
            )
            .await
        {
            Ok((200, body)) => {
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                print_diags(v.get("avertissements"));
                println!(
                    "✓ {} (révision {})",
                    v["key"].as_str().unwrap_or("?"),
                    v["revision"]
                );
            }
            Ok((_, body)) => {
                ok = false;
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if v.get("diagnostics").is_some() {
                    print_diags(v.get("diagnostics"));
                } else {
                    eprintln!(
                        "erreur : {name} : {}",
                        v["erreur"].as_str().unwrap_or("refusé")
                    );
                    if let Some(h) = v["aide"].as_str() {
                        eprintln!("   = aide : {h}");
                    }
                }
            }
            Err(e) => return fail(e),
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn get(api: &ApiClient, kind: &str, name: Option<&str>, ns: Option<&str>) -> ExitCode {
    let path = match (name, ns) {
        (Some(n), Some(ns)) => format!("/v1/objects/{kind}/{ns}/{n}"),
        (Some(_), None) => return fail("précisez le namespace avec -n"),
        (None, Some(ns)) => format!("/v1/objects/{kind}?namespace={ns}"),
        (None, None) => format!("/v1/objects/{kind}"),
    };
    match api.request("GET", &path, None, &[]).await {
        Ok((200, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let items = match v {
                Value::Array(a) => a,
                other => vec![other],
            };
            println!("{:<24} {:<20} {:>8}", "NAMESPACE", "NOM", "RÉVISION");
            for it in items {
                let key = it["key"].as_str().unwrap_or("");
                let mut parts: Vec<&str> = key.split('/').collect();
                let n = parts.pop().unwrap_or("");
                let ns = parts.get(1..).map(|p| p.join("/")).unwrap_or_default();
                println!("{ns:<24} {n:<20} {:>8}", it["revision"]);
            }
            ExitCode::SUCCESS
        }
        Ok((_, body)) => fail(error_text(&body)),
        Err(e) => fail(e),
    }
}

fn error_text(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    v["erreur"].as_str().unwrap_or("refusé").to_owned()
}

async fn delete(api: &ApiClient, kind: &str, name: &str, ns: &str) -> ExitCode {
    match api
        .request(
            "DELETE",
            &format!("/v1/objects/{kind}/{ns}/{name}"),
            None,
            &[],
        )
        .await
    {
        Ok((200, _)) => {
            println!("✓ {kind}/{ns}/{name} supprimé");
            ExitCode::SUCCESS
        }
        Ok((_, body)) => fail(error_text(&body)),
        Err(e) => fail(e),
    }
}

async fn unlock(api: &ApiClient) -> ExitCode {
    use std::io::{BufRead, IsTerminal};
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprintln!("Collez 2 parts de la clé maître, une par ligne :");
    }
    let mut shares = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim().to_owned();
        if !line.is_empty() {
            shares.push(line);
        }
        if shares.len() == 2 && std::io::stdin().is_terminal() {
            break;
        }
    }
    match api
        .request(
            "POST",
            "/v1/unlock",
            Some(shares.join("\n").into_bytes()),
            &[],
        )
        .await
    {
        Ok((200, _)) => {
            println!("✓ Ruche est déverrouillé");
            ExitCode::SUCCESS
        }
        Ok((_, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            eprintln!("erreur : {}", v["erreur"].as_str().unwrap_or("refusé"));
            if let Some(h) = v["aide"].as_str() {
                eprintln!("   = aide : {h}");
            }
            ExitCode::FAILURE
        }
        Err(e) => fail(e),
    }
}

async fn status(api: &ApiClient) -> ExitCode {
    match api.request("GET", "/v1/status", None, &[]).await {
        Ok((200, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            println!("Ruche : état à la révision {}", v["revision"]);
            if v["verrouille"].as_bool() == Some(true) {
                println!("⚠ verrouillé : les secrets sont inaccessibles, lancez `ruche unlock`");
            }
            for s in secret::exposed(&v) {
                println!(
                    "⚠ secret {}/{} lisible pendant un traçage, à changer : {}",
                    s.namespace,
                    s.name,
                    s.command()
                );
            }
            ExitCode::SUCCESS
        }
        Ok((_, body)) => fail(error_text(&body)),
        Err(e) => fail(e),
    }
}

/// Date UTC lisible d'un instant en millisecondes depuis 1970.
fn utc(ms: u64) -> String {
    let (days, secs) = (ms / 86_400_000, ms / 1000 % 86_400);
    // Jours vers date civile (algorithme de Howard Hinnant).
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    let (h, min, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}")
}

async fn audit_list(api: &ApiClient, filters: &[(&str, &Option<String>)]) -> ExitCode {
    let q: Vec<String> = filters
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={v}")))
        .collect();
    let path = format!("/v1/audit?{}", q.join("&"));
    match api.request("GET", &path, None, &[]).await {
        Ok((200, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            println!(
                "{:<19}  {:<16} {:<16} {:<7} CIBLE",
                "DATE (UTC)", "QUI", "ACTION", "RÉSULTAT"
            );
            for e in v["entrees"].as_array().into_iter().flatten() {
                let t = |k: &str| e[k].as_str().unwrap_or("").to_owned();
                let details = e
                    .get("details")
                    .map(|d| format!("  {d}"))
                    .unwrap_or_default();
                println!(
                    "{}  {:<16} {:<16} {:<8} {}{details}",
                    utc(e["at_ms"].as_u64().unwrap_or(0)),
                    t("actor"),
                    t("action"),
                    t("outcome"),
                    t("target"),
                );
            }
            if v["tronque"].as_bool() == Some(true) {
                eprintln!("(1000 dernières entrées ; réduisez avec --depuis, -n ou --service)");
            }
            ExitCode::SUCCESS
        }
        Ok((_, body)) => fail(error_text(&body)),
        Err(e) => fail(e),
    }
}

async fn audit_verify(api: &ApiClient) -> ExitCode {
    match api.request("GET", "/v1/audit/verify", None, &[]).await {
        Ok((200, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let n = v["entrees"].as_u64().unwrap_or(0);
            println!("✓ journal d'audit intact : {}", entries(n));
            if v["ruptures"].as_u64().unwrap_or(0) > 0 {
                println!(
                    "⚠ un journal précédent était altéré : voir `ruche audit list --action audit-rompu`"
                );
            }
            ExitCode::SUCCESS
        }
        Ok((_, body)) => fail(error_text(&body)),
        Err(e) => fail(e),
    }
}

fn entries(n: u64) -> String {
    format!("{n} {}", if n > 1 { "entrées" } else { "entrée" })
}

fn audit_verify_file(file: &Path) -> ExitCode {
    match ruche_audit::verify(file, None) {
        Ok(r) => {
            println!("✓ chaîne intacte : {}", entries(r.entries));
            println!(
                "  sans le démon, la fin du journal n'est pas garantie : lancez `ruche audit verify`"
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_dates() {
        for (ms, want) in [
            (0, "1970-01-01 00:00:00"),
            (951_782_400_000, "2000-02-29 00:00:00"),
            (1_766_000_000_123, "2025-12-17 19:33:20"),
            (4_102_444_799_000, "2099-12-31 23:59:59"),
        ] {
            assert_eq!(super::utc(ms), want);
        }
    }
}
