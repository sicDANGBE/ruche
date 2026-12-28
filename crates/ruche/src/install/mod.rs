//! `ruche install` : installe Ruche sur la machine, ou met à jour celui qui y
//! tourne, sans autre outil que ce binaire.

mod disk;
pub mod host;
pub mod ordre;
pub mod remove;
mod signature;
mod unit;
pub mod update;

use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub use disk::readable;
use ruche_api::ApiClient;
use ruche_cli::InstallArgs;
use ruche_runtime::prereq::{Finding, Severity};
pub use unit::Settings;

use crate::daemon;
use crate::entree::COMPTE;

/// Dossier de données ; l'unité et le montage portent ce nom.
const DATA: &str = "/var/lib/ruche";
/// Service qui sert les visiteurs.
const ENTREE: &str = "ruche-entree.service";
/// Absents du PATH de certains `sudo` et `su`.
const SBIN: [&str; 3] = ["/usr/local/sbin", "/usr/sbin", "/sbin"];

fn finding(
    severity: Severity,
    code: &'static str,
    message: impl Into<String>,
    note: impl Into<String>,
    help: impl Into<String>,
) -> Finding {
    Finding {
        code,
        severity,
        message: message.into(),
        note: note.into(),
        help: help.into(),
    }
}

fn error(
    code: &'static str,
    message: impl Into<String>,
    note: impl Into<String>,
    help: impl Into<String>,
) -> Finding {
    finding(Severity::Error, code, message, note, help)
}

fn warning(
    code: &'static str,
    message: impl Into<String>,
    note: impl Into<String>,
    help: impl Into<String>,
) -> Finding {
    finding(Severity::Warning, code, message, note, help)
}

/// Lance une commande du système ; rend sa sortie, ou pourquoi elle a échoué.
fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let mut path = std::env::var_os("PATH").unwrap_or_default();
    for d in SBIN {
        path.push(":");
        path.push(d);
    }
    let out = Command::new(cmd)
        .args(args)
        .env("PATH", path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("`{cmd}` : {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    Err(format!("`{cmd} {}` : {}", args.join(" "), why.trim()))
}

/// Fichier provisoire à côté de `p`.
fn beside(p: &Path, suffix: &str) -> PathBuf {
    let mut name = p.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

/// Remplace un fichier d'un coup : une coupure laisse l'ancien ou le nouveau.
/// Marche aussi pour un binaire en cours d'exécution.
fn put(to: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let tmp = beside(to, "nouveau");
    let write = || {
        if let Some(d) = to.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        // Quel que soit l'umask de root.
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, to)
    };
    write().map_err(|e| format!("{} : {e}", to.display()))
}

fn same(p: &Path, bytes: &[u8]) -> bool {
    std::fs::read(p).is_ok_and(|b| b == bytes)
}

fn need_root(command: &str) -> Result<(), String> {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    Err(format!(
        "il faut être root : relancez avec `sudo … {command}`"
    ))
}

/// Pose une question ; `None` sans terminal.
fn ask(question: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    eprint!("{question}");
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s).ok()?;
    Some(s.trim().to_owned())
}

/// Affiche les constats ; vrai si rien ne bloque.
fn report(findings: &[Finding]) -> bool {
    for f in findings {
        eprint!("{}", f.render());
    }
    findings.iter().all(|f| f.severity != Severity::Error)
}

fn active(service: &str) -> bool {
    run("systemctl", &["is-active", service]).is_ok()
}

/// Compte sans droits de l'entrée.
fn compte() -> Result<(), String> {
    let connu = nix::unistd::User::from_name(COMPTE).map_err(|e| e.to_string())?;
    if connu.is_some() {
        return Ok(());
    }
    let args = ["--system", "--user-group", "--no-create-home"];
    let args = args
        .into_iter()
        .chain(["--home-dir", "/", "--shell", "/usr/sbin/nologin"]);
    let args: Vec<_> = args.chain([COMPTE]).collect();
    run("useradd", &args).map(drop)
}

/// L'entrée en marche est faite comme celle-ci : inutile de la relancer, et de
/// couper ses longs téléchargements. Son propre programme le dit, même effacé du
/// disque ; une version qui ne sait pas répondre est relancée.
fn entree_pareille() -> bool {
    let pid = run("systemctl", &["show", "-p", "MainPID", "--value", ENTREE]);
    let Some(pid) = pid.ok().and_then(|p| p.trim().parse::<u32>().ok()) else {
        return false;
    };
    pid != 0
        && run(&format!("/proc/{pid}/exe"), &["__empreinte"])
            .is_ok_and(|e| e.trim() == crate::entree::EMPREINTE)
}

/// Attend que l'entrée ait rejoint `ruche`.
async fn entree_reliee(api: &ApiClient) -> Result<(), String> {
    let start = Instant::now();
    while status(api).await.is_none_or(|v| v["entree"] != true) {
        if start.elapsed() > Duration::from_secs(30) {
            return Err(
                "l'entrée des visiteurs ne répond pas. Voir `journalctl -u ruche-entree`".into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// Ce que Ruche répond : verrouillé ou non, ou rien.
async fn locked(api: &ApiClient) -> Option<bool> {
    status(api).await?["verrouille"].as_bool()
}

/// Redémarrer Ruche ne demandera pas de parts : sa clé y survivra (jamais avant
/// la 0.4.0), ou il n'en a pas.
async fn key_kept(api: &ApiClient) -> bool {
    let v = status(api).await.unwrap_or_default();
    v["verrouille"] == false && v["reprise"]["reserve"] == true || temoin(api).await
}

/// Un témoin n'a jamais la clé maître. Jusqu'à la 0.4.0, seule la liste des
/// machines le dit : `/v1/status` le donne verrouillé.
async fn temoin(api: &ApiClient) -> bool {
    let r = api.request("GET", "/v1/noeuds", None, &[]);
    match tokio::time::timeout(Duration::from_secs(5), r).await {
        Ok(Ok((200, b))) => serde_json::from_slice(&b).is_ok_and(|v| temoin_ici(&v)),
        _ => false,
    }
}

fn temoin_ici(noeuds: &serde_json::Value) -> bool {
    let mut tous = noeuds["noeuds"].as_array().into_iter().flatten();
    tous.any(|n| n["ici"] == true && n["role"] == "temoin")
}

async fn status(api: &ApiClient) -> Option<serde_json::Value> {
    let r = api.request("GET", "/v1/status", None, &[]);
    let (200, b) = tokio::time::timeout(Duration::from_secs(5), r)
        .await
        .ok()?
        .ok()?
    else {
        return None;
    };
    serde_json::from_slice(&b).ok()
}

async fn wait_ready(api: &ApiClient) -> Result<(), String> {
    let start = Instant::now();
    while locked(api).await.is_none() {
        if start.elapsed() > Duration::from_secs(60) {
            return Err(
                "Ruche ne répond pas après son démarrage. Voir `ruche logs` et `journalctl -u ruche`"
                    .into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(())
}

/// Déverrouille. `Err` si les parts sont refusées ou Ruche absent.
async fn unlock(api: &ApiClient, shares: &[String]) -> Result<(), String> {
    match ruche_cli::send_shares(api, "/v1/unlock", shares).await? {
        (200, _) => Ok(()),
        (_, v) => {
            ruche_cli::refused(&v);
            Err("ces parts n'ouvrent pas Ruche".into())
        }
    }
}

/// Demande 2 parts et les fait vérifier par le Ruche en marche, avant de
/// l'arrêter : la coupure ne dure que le redémarrage.
async fn shares_first(api: &ApiClient) -> Result<Vec<String>, String> {
    let running = locked(api).await.is_some();
    loop {
        let what =
            "Mise à jour : Ruche va redémarrer. Collez 2 parts de la clé maître, une par ligne";
        let shares = ruche_cli::read_shares(what, true).await.unwrap_or_default();
        if shares.is_empty() {
            return Err(
                "rien n'a été modifié : il faut 2 parts pour rouvrir Ruche après la mise à jour (ou `--rester-verrouille`)"
                    .into(),
            );
        }
        if !running {
            return Ok(shares);
        }
        match unlock(api, &shares).await {
            Ok(()) => return Ok(shares),
            Err(_) if std::io::stdin().is_terminal() => {}
            Err(e) => return Err(format!("{e} : rien n'a été modifié")),
        }
    }
}

const INTRO: &str = "Voici les 3 parts de la clé maître. 2 suffisent pour déverrouiller Ruche, ce
qu'il demande après chaque redémarrage de la machine.
Rangez-les maintenant à 3 endroits différents : elles ne seront plus jamais
affichées, et Ruche ne les écrit nulle part. Sans elles, les données sont perdues.";

/// Accepter un disque en clair est un choix de la personne, jamais un défaut.
fn unencrypted(a: &InstallArgs, findings: &mut Vec<Finding>) {
    let note = "les volumes et les secrets restent chiffrés par Ruche, pas les images, ni l'état, ni le reste du système";
    let title = "disque non chiffré";
    let blocked = findings.iter().any(|f| f.severity == Severity::Error);
    let accepted = a.allow_unencrypted_disk
        || (!a.verifier && !blocked && {
            eprint!(
                "{}",
                warning(
                    "W0004",
                    title,
                    note,
                    "installer le système sur LUKS protège tout le disque"
                )
                .render()
            );
            ask("Continuer sur ce disque ? [o/N] ")
                .is_some_and(|r| matches!(r.as_str(), "o" | "O" | "oui"))
        });
    if !accepted {
        findings.push(error(
            "R0004",
            title,
            note,
            "installez le système sur LUKS, ou acceptez-le avec `--allow-unencrypted-disk`",
        ));
    } else if a.allow_unencrypted_disk {
        findings.push(warning("W0004", title, note, "accepté"));
    }
}

/// `ruche install`
pub async fn install(a: &InstallArgs, socket: &Path) -> Result<(), String> {
    need_root("install")?;
    let units = Path::new(unit::UNITS);
    let current = Settings::read(units)?;
    let mut settings = current.clone().unwrap_or_default();
    settings.change(a)?;
    if settings.get("--data") != Some(DATA) {
        return Err(format!(
            "ce Ruche garde ses données ailleurs que dans {DATA} : mettez-le à jour à la main"
        ));
    }

    let running = active("ruche.service");
    let entree = active(ENTREE);
    // L'un ou l'autre tient déjà le 443.
    let mut findings = host::check(&settings, current.as_ref().filter(|_| running || entree));
    let place = disk::find(a.disque.as_deref(), a.taille);
    match &place {
        Err(f) => findings.push(f.clone()),
        Ok(p) => {
            if p.fresh().is_some_and(|p| !disk::encrypted(p)) {
                unencrypted(a, &mut findings);
            }
        }
    }
    let place = match place {
        Ok(p) if report(&findings) => p,
        r => {
            if r.is_err() {
                report(&findings);
            }
            return Err(
                "rien n'a été modifié : corrigez les erreurs ci-dessus, puis relancez".into(),
            );
        }
    };

    // Ce qui change, avant de toucher à quoi que ce soit.
    let me = std::fs::read("/proc/self/exe").map_err(|e| format!("lecture du binaire : {e}"))?;
    let files = [
        (Path::new(unit::BIN).to_owned(), me, 0o755),
        (
            units.join("ruche.service"),
            unit::SERVICE.as_bytes().to_vec(),
            0o644,
        ),
        (units.join(ENTREE), unit::ENTREE.as_bytes().to_vec(), 0o644),
        (
            units.join(unit::SETTINGS),
            settings.render().into_bytes(),
            0o644,
        ),
    ];
    let stale: Vec<_> = files.iter().filter(|(p, b, _)| !same(p, b)).collect();
    // Avant de remplacer quoi que ce soit : l'unité compte aussi.
    let unite = units.join(ENTREE);
    let garder = entree && !stale.iter().any(|(p, ..)| *p == unite) && entree_pareille();
    let changed = !stale.is_empty() || units.join(unit::ANSIBLE).exists();

    if a.verifier {
        println!("✓ cette machine convient à Ruche : {}", place.describe());
        if current.is_some() && !changed {
            println!("  Ruche est déjà à jour.");
        }
        println!("  Rien n'a été modifié.");
        return Ok(());
    }

    let api = ApiClient::new(socket);
    let baisse = |nom: &str, neuve| {
        let ancienne = std::fs::read_to_string(units.join(nom)).unwrap_or_default();
        unit::reserve_baisse(&ancienne, neuve)
    };
    let vider = running && baisse("ruche.service", unit::SERVICE);
    let vider_entree = entree && baisse(ENTREE, unit::ENTREE);
    let garde = !vider && key_kept(&api).await;
    let shares = if running && changed && !a.rester_verrouille && !garde {
        shares_first(&api).await?
    } else {
        vec![]
    };

    place.prepare()?;
    // Un disque qui vient d'être monté peut être en panne : avant de changer le reste.
    disk::readable(Path::new(DATA)).map_err(|e| format!("les données ne se lisent pas : {e}"))?;
    println!("✓ {}", place.describe());
    if let (Some(t), None) = (a.taille, place.fresh())
        && let Some(done) = place.grow(t)?
    {
        println!("✓ {done}");
    }
    compte()?;
    for (service, oui) in [("ruche.service", vider), (ENTREE, vider_entree)] {
        if oui {
            run("systemctl", &["stop", service])?;
        }
    }
    for (p, b, mode) in &stale {
        put(p, b, *mode)?;
    }
    let ansible = units.join(unit::ANSIBLE);
    if ansible.exists() {
        std::fs::remove_file(&ansible).map_err(|e| format!("{} : {e}", ansible.display()))?;
    }
    if let Err(e) = ruche_cli::refresh_completion() {
        eprintln!("⚠ autocomplétion non installée : {e}");
        eprintln!("   = aide : `sudo ruche completion --mettre-a-jour`");
    }
    run("systemctl", &["daemon-reload"])?;
    run("systemctl", &["enable", "ruche.service", ENTREE])?;
    println!("✓ Ruche {} installé", env!("CARGO_PKG_VERSION"));

    let data = Path::new(DATA);
    let mut fresh = None;
    if !daemon::initialised(data) {
        // Les parts iraient dans un fichier de journal, à côté des données.
        if !std::io::stdout().is_terminal() {
            println!("Il reste à créer la clé maître. Dans un terminal, sur cette machine :");
            println!("  sudo ruche install");
            return Ok(());
        }
        let parts = daemon::create(data).await?;
        if !ruche_cli::show_shares(INTRO, &parts).await {
            daemon::forget_new(data).map_err(|e| e.to_string())?;
            return Err(
                "clé maître abandonnée. Relancez `sudo ruche install` pour en créer une autre"
                    .into(),
            );
        }
        fresh = Some(parts[..2].to_vec());
    }

    if !running || !entree || changed {
        if a.rester_verrouille {
            // Un redémarrage rendrait la clé ; un arrêt la fait oublier.
            run("systemctl", &["stop", "ruche.service"])?;
        }
        match garder {
            true => run("systemctl", &["restart", "ruche.service"])?,
            false => run("systemctl", &["restart", "ruche.service", ENTREE])?,
        };
        wait_ready(&api).await?;
        entree_reliee(&api).await?;
        println!("✓ Ruche est démarré");
    }
    match fresh.or((!shares.is_empty()).then_some(shares)) {
        Some(s) => {
            unlock(&api, &s).await?;
            println!("✓ Ruche est déverrouillé");
        }
        None if locked(&api).await == Some(false) => println!("✓ Ruche est à jour et déverrouillé"),
        None => {
            println!("⚠ Ruche est verrouillé : ses sites ne répondent pas en HTTPS.");
            println!("  Déverrouillez-le : sudo ruche unlock");
            return Ok(());
        }
    }
    if current.is_none() {
        println!();
        println!(
            "Premier service : https://github.com/sicDANGBE/ruche/blob/main/docs/guide-demarrage.md"
        );
        println!("État de Ruche   : sudo ruche status");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_witness_is_known_before_it_says_so() {
        // Réponse de la 0.4.0 à `GET /v1/noeuds`.
        let vu = |role: &str| {
            serde_json::json!({ "attend": null, "noeuds": [
                { "nom": "dsm01", "ici": false, "role": "temoin" },
                { "nom": "ionos", "ici": true, "role": role },
            ]})
        };
        assert!(temoin_ici(&vu("temoin")));
        assert!(!temoin_ici(&vu("second")));
        assert!(!temoin_ici(&serde_json::json!({ "noeuds": [] })));
    }
}
