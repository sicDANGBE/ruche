//! `ruche unlock` et `ruche rekey` : parts de la clé maître.

use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::debug::printable;
use crate::fail;
use crate::mfa::{Echo, refused};

/// Parts nécessaires.
const NEEDED: usize = 2;

/// Lit une ligne, ou `None` sur Ctrl-C ou à la fin de l'entrée.
pub async fn line() -> Option<String> {
    let read = tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        match std::io::stdin().lock().read_line(&mut s) {
            Ok(n) if n > 0 => Some(s.trim().to_owned()),
            _ => None,
        }
    });
    tokio::select! {
        r = read => r.unwrap_or_default(),
        _ = tokio::signal::ctrl_c() => None,
    }
}

/// Lit 2 parts sans les afficher. L'écho reste coupé d'un bout à l'autre :
/// coller les 2 lignes d'un coup marche aussi. Par un tube, `all` lit jusqu'à
/// la fin. `None` si la saisie s'arrête avant.
pub async fn read_shares(what: &str, all: bool) -> Option<Vec<String>> {
    let terminal = std::io::stdin().is_terminal();
    let _echo = Echo::off();
    let mut shares = Vec::new();
    if terminal {
        eprintln!("{what} (rien ne s'affiche pendant la saisie) :");
    }
    while shares.len() < NEEDED || (all && !terminal) {
        if terminal {
            eprint!("  part {} sur {NEEDED} : ", shares.len() + 1);
        }
        match line().await {
            Some(l) if l.is_empty() => {}
            Some(l) => shares.push(l),
            None if all && !terminal => break,
            None => return None,
        }
    }
    Some(shares)
}

/// Envoie des parts au démon : code et réponse JSON.
pub async fn send(api: &ApiClient, path: &str, shares: &[String]) -> Result<(u16, Value), String> {
    let body = Some(shares.join("\n").into_bytes());
    let (status, b) = api
        .request("POST", path, body, &[])
        .await
        .map_err(|e| e.to_string())?;
    Ok((status, serde_json::from_slice(&b).unwrap_or(Value::Null)))
}

/// Quitte sans attendre le fil qui lit encore l'entrée standard.
pub(crate) fn give_up(why: &str) -> ! {
    eprintln!("\n{why}");
    std::process::exit(130);
}

pub(crate) async fn unlock(api: &ApiClient) -> ExitCode {
    let what = "Collez 2 parts de la clé maître, une par ligne";
    let Some(shares) = read_shares(what, true).await else {
        give_up("Ruche n'a pas été déverrouillé.");
    };
    match send(api, "/v1/unlock", &shares).await {
        Ok((200, _)) => {
            println!("✓ Ruche est déverrouillé");
            ExitCode::SUCCESS
        }
        Ok((_, v)) => refused(&v),
        Err(e) => fail(e),
    }
}

/// Second écran du terminal : son contenu ne reste ni affiché ni dans
/// l'historique de défilement.
pub(crate) struct Screen(pub(crate) bool);

impl Screen {
    pub(crate) fn open() -> Self {
        let on = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if on {
            print!("\x1b[?1049h\x1b[2J\x1b[H");
        }
        Screen(on)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.0 {
            print!("\x1b[2J\x1b[H\x1b[?1049l");
            let _ = std::io::stdout().flush();
        }
    }
}

const UNCHANGED: &str = "Rien n'a changé : les parts actuelles restent bonnes.";

pub(crate) async fn rekey(api: &ApiClient) -> ExitCode {
    let what = "Collez 2 parts actuelles de la clé maître, une par ligne";
    let Some(current) = read_shares(what, false).await else {
        give_up(UNCHANGED);
    };
    let new = match send(api, "/v1/rekey", &current).await {
        Ok((200, v)) => v,
        Ok((_, v)) => return refused(&v),
        Err(e) => return fail(e),
    };
    drop(current);
    let parts = new["parts"].as_array().into_iter().flatten();
    let parts: Vec<String> = parts.filter_map(|s| Some(s.as_str()?.to_owned())).collect();
    if !show(REKEY_INTRO, &parts).await {
        give_up(UNCHANGED);
    }
    loop {
        let what = "Pour vérifier, collez 2 des 3 nouvelles parts";
        let Some(shares) = read_shares(what, false).await else {
            give_up(UNCHANGED);
        };
        match send(api, "/v1/rekey/confirmation", &shares).await {
            Ok((200, v)) => return done(&v),
            // Une part mal recopiée se retape ; tout le reste arrête.
            Ok((_, v)) if v["code"] == "R1401" && std::io::stdin().is_terminal() => {
                refused(&v);
            }
            Ok((_, v)) => return refused(&v),
            Err(e) => {
                eprintln!("erreur : {e}");
                eprintln!(
                    "   = aide : gardez les anciennes et les nouvelles parts : au prochain `ruche unlock`, un seul des deux jeux ouvrira"
                );
                return ExitCode::FAILURE;
            }
        }
    }
}

const REKEY_INTRO: &str =
    "Voici les 3 parts de la nouvelle clé maître. 2 suffisent pour déverrouiller Ruche.
Rangez-les maintenant à 3 endroits différents : elles ne seront plus jamais
affichées. Gardez les anciennes jusqu'à la fin de la commande.";

/// Montre des parts, puis les efface de l'écran ; faux si l'on renonce.
pub async fn show(intro: &str, parts: &[String]) -> bool {
    let screen = Screen::open();
    println!("{intro}");
    println!();
    for (i, s) in parts.iter().enumerate() {
        println!("  part {} : {s}", i + 1);
    }
    println!();
    if !screen.0 {
        return true;
    }
    let _echo = Echo::off();
    print!("Entrée quand les 3 sont rangées (elles disparaîtront), Ctrl-C pour renoncer : ");
    let _ = std::io::stdout().flush();
    line().await.is_some()
}

fn done(v: &Value) -> ExitCode {
    println!("✓ clé maître changée : seules les nouvelles parts ouvrent Ruche");
    let disques = v["disques"].as_array().into_iter().flatten();
    let disques: Vec<&str> = disques.filter_map(Value::as_str).collect();
    if disques.is_empty() {
        println!("  Une copie du disque faite avant s'ouvre toujours avec les anciennes parts :");
        println!("  détruisez les deux, ou changez aussi les secrets si une copie a pu sortir.");
    } else {
        println!(
            "⚠ gardez les anciennes parts jusqu'à la prochaine copie sur chacun de ces disques"
        );
        println!("  de sauvegarde : {}", printable(&disques.join(", ")));
        println!("  D'ici là, si le serveur est perdu, elles seules ouvrent ces copies.");
    }
    if v["nettoye"] != true {
        eprintln!(
            "⚠ des traces de l'ancienne clé restent sur le disque : relancez `ruche unlock` pour les effacer (voir `ruche logs`)"
        );
    }
    ExitCode::SUCCESS
}

const INIT_INTRO: &str =
    "Voici les 3 parts de la clé maître de la machine. 2 suffisent pour déverrouiller
Ruche, ce qu'il demande après chaque redémarrage de la machine.
Rangez-les maintenant à 3 endroits différents, jamais 2 sur ce poste : elles ne
seront plus jamais affichées, et Ruche ne les écrit nulle part. Sans elles, les
données sont perdues.";

/// Attente du démarrage d'une machine neuve.
const DEMARRAGE: Duration = Duration::from_secs(60);

fn compte() -> Option<String> {
    let nom = nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()??
        .name;
    let nom = nom.to_ascii_lowercase();
    (nom != "root" && nom.parse::<ruche_core::Name>().is_ok()).then_some(nom)
}

/// `ruche --sur <machine> init` : crée la clé maître d'une machine neuve, dont
/// les parts ne s'affichent qu'ici.
pub(crate) async fn init(api: &ApiClient, sur: &str, personne: Option<&str>) -> ExitCode {
    let Some(personne) = personne.map(str::to_owned).or_else(compte) else {
        return refused(&json!({
            "code": "R1808",
            "erreur": "sous quel nom vous inscrire sur la machine ?",
            "aide": "par exemple `--personne alice`",
        }));
    };
    let mut neuve = match envoyer(api, "/v1/init", &json!({ "personne": personne })).await {
        Ok((200, v)) => v,
        // Seule une machine neuve connaît ce chemin.
        Ok((_, v)) if v["code"] != "R1808" => {
            return refused(&json!({
                "code": "R1808",
                "erreur": format!("« {sur} » n'est pas une machine neuve : rien n'a changé"),
                "aide": format!("son état : `ruche --sur {sur} status`"),
            }));
        }
        Ok((_, v)) => return refused(&v),
        Err(e) => return fail(e),
    };
    let parts: Vec<String> = serde_json::from_value(neuve["parts"].take()).unwrap_or_default();
    if parts.len() != 3 {
        return fail("réponse incomprise : mettez Ruche à jour ici, ou sur la machine");
    }
    if !show(INIT_INTRO, &parts).await {
        give_up(
            "Abandonné : ces parts n'ouvrent rien. Relancez la commande pour en avoir d'autres.",
        );
    }
    // Réponse perdue, ou machine déjà passée à la suite : `unlock` tranche.
    let jeton = json!({ "jeton": neuve["jeton"] });
    let sure = match envoyer(api, "/v1/init/confirmation", &jeton).await {
        Ok((200, _)) => true,
        Ok((_, v)) if v["code"] == "R1808" => return refused(&v),
        _ => matches!(
            envoyer(api, "/v1/init/confirmation", &jeton).await,
            Ok((200, _))
        ),
    };
    if sure {
        println!("✓ clé maître créée sur « {sur} », et vous en êtes l'administrateur : {personne}");
    } else {
        eprintln!("⚠ « {sur} » n'a pas répondu : je regarde si elle a gardé ces parts…");
    }
    let invitation = neuve["invitation"].as_str().unwrap_or_default();
    let reste = |quoi: &str| {
        eprintln!("Il reste à faire, d'ici :");
        eprintln!(
            "{quoi}  ruche --sur {sur} mfa enroler     avec l'invitation {invitation}, valable 24 h"
        );
        ExitCode::FAILURE
    };
    let debut = Instant::now();
    loop {
        match send(api, "/v1/unlock", &parts[..NEEDED]).await {
            Ok((200, _)) => break,
            _ if debut.elapsed() < DEMARRAGE => {
                tokio::time::sleep(Duration::from_millis(300)).await
            }
            Ok((_, v)) => {
                refused(&v);
                return reste(&format!("  ruche --sur {sur} unlock\n"));
            }
            Err(e) => {
                eprintln!("erreur : {e}");
                return reste(&format!("  ruche --sur {sur} unlock\n"));
            }
        }
    }
    drop(parts);
    println!("✓ Ruche est déverrouillé");
    println!();
    println!("Dernière étape : votre téléphone, demandé pour modifier la machine.");
    if crate::mfa::inscrire(api, invitation).await.is_err() {
        return reste("");
    }
    println!("✓ « {sur} » est prête. Ajoutez une clé de secours : docs/guide-acces-distant.md");
    ExitCode::SUCCESS
}

async fn envoyer(api: &ApiClient, path: &str, corps: &Value) -> Result<(u16, Value), String> {
    let corps = corps.to_string().into_bytes();
    let r = api.request("POST", path, Some(corps), &[]).await;
    let (status, b) = r.map_err(|e| e.to_string())?;
    Ok((status, serde_json::from_slice(&b).unwrap_or(Value::Null)))
}
