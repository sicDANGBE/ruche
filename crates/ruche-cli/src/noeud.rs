//! `ruche node` et `ruche join` : machines du cluster.

use std::io::IsTerminal;
use std::net::IpAddr;
use std::path::Path;
use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::debug::printable;
use crate::fail;
use crate::master::{give_up, line, read_shares, send};
use crate::mfa::{call, refused};

fn texte(v: &Value) -> String {
    printable(v.as_str().unwrap_or("?")).to_string()
}

async fn ma_carte(api: &ApiClient, adresses: &[String]) -> Result<Value, ExitCode> {
    let body = json!({ "adresses": adresses });
    let r = call(api, "POST", "/v1/noeuds/carte", body).await;
    r.map_err(|(_, code)| code)
}

pub(crate) async fn card(api: &ApiClient, adresses: &[String]) -> ExitCode {
    match ma_carte(api, adresses).await {
        Ok(v) => {
            println!("{}", texte(&v["carte"]));
            let ou = noms(&v["adresses"]).join(", ");
            eprintln!("Empreinte : {}", texte(&v["empreinte"]));
            eprintln!(
                "Adresses  : {}",
                if ou.is_empty() {
                    "aucune, elle appellera les autres"
                } else {
                    &ou
                }
            );
            ExitCode::SUCCESS
        }
        Err(code) => code,
    }
}

fn noms(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().map(texte).collect()
}

/// Services arrêtés parce que la machine qui avait leurs données est partie.
fn dire_arretes(v: &Value) {
    let absents = noms(&v["absents"]);
    if !absents.is_empty() {
        println!("  Ne tournent plus nulle part, leur machine n'étant plus là :");
        for s in absents {
            println!("    {s}");
        }
        println!("  Choisissez-leur une machine avec `node`, puis `ruche apply`");
    }
    let arretes = noms(&v["arretes"]);
    if arretes.is_empty() {
        return;
    }
    println!("  Laissés à l'arrêt, car leurs données étaient sur une autre machine :");
    for s in arretes {
        println!("    {s}");
    }
    println!("  Rétablissez leurs données, puis `ruche start <service> -n <namespace>`");
}

/// Dit ce qu'une inscription a changé, puis quoi faire sur les nouvelles.
async fn bilan(api: &ApiClient, v: &Value) -> ExitCode {
    for (cle, quoi) in [
        ("ajoutees", "inscrite"),
        ("remplacees", "remplacée : l'ancienne clé n'ouvre plus rien"),
        ("changees", "nouvelles adresses"),
        ("entrees", "entrée changée"),
        ("autos", "placement changé"),
        ("retirees", "retirée"),
        ("inchangees", "déjà inscrite"),
    ] {
        for n in noms(&v[cle]) {
            println!("✓ {n} : {quoi}");
        }
    }
    dire_arretes(v);
    let trop = noms(&v["en_trop"]);
    if !trop.is_empty() {
        eprintln!(
            "Absentes du fichier, mais gardées : {}. Pour les retirer : `--retirer`",
            trop.join(", ")
        );
    }
    let neuves = [noms(&v["ajoutees"]), noms(&v["remplacees"])].concat();
    if !neuves.is_empty() {
        let c = match ma_carte(api, &[]).await {
            Ok(c) => c,
            Err(code) => return code,
        };
        eprintln!(
            "\nSur {}, si ce n'est pas déjà fait :\n\n  sudo ruche join {}\n\nEmpreinte de cette machine : {}",
            neuves.join(" et "),
            texte(&c["carte"]),
            texte(&c["empreinte"])
        );
    }
    ExitCode::SUCCESS
}

pub(crate) async fn add(
    api: &ApiClient,
    nom: &str,
    carte: &str,
    temoin: bool,
    remplacer: bool,
) -> ExitCode {
    let m = json!({ "nom": nom, "carte": carte, "temoin": temoin });
    let body = json!({ "machines": [m], "retirer": remplacer });
    match call(api, "POST", "/v1/noeuds", body).await {
        Ok(v) => bilan(api, &v).await,
        Err((_, code)) => code,
    }
}

/// Machines d'un `machines.toml`.
fn machines(source: &str) -> Result<Vec<Value>, String> {
    let doc: toml_edit::DocumentMut = source.parse().map_err(|e| format!("{e}"))?;
    if let Some((k, _)) = doc.iter().find(|(k, _)| *k != "machines") {
        return Err(format!(
            "`{k}` inconnu : une table `[machines.<nom>]` par machine"
        ));
    }
    let tables = doc.get("machines").and_then(|m| m.as_table_like());
    let tables = tables.ok_or("aucune table `[machines.<nom>]`")?;
    let mut out = Vec::new();
    for (nom, m) in tables.iter() {
        let t = m.as_table_like();
        let t = t.ok_or_else(|| format!("`machines.{nom}` doit être une table"))?;
        const CLES: [&str; 5] = ["carte", "temoin", "entree", "repartiteurs", "auto"];
        if let Some((k, _)) = t.iter().find(|(k, _)| !CLES.contains(k)) {
            return Err(format!(
                "`machines.{nom}.{k}` inconnu : `carte`, `temoin`, `entree`, `repartiteurs` ou `auto`"
            ));
        }
        let booleen = |cle: &str| match t.get(cle) {
            None => Ok(None),
            Some(v) => (v.as_bool().map(Some))
                .ok_or_else(|| format!("`machines.{nom}.{cle}` : true ou false")),
        };
        let carte = t.get("carte").and_then(|c| c.as_str());
        let carte = carte.ok_or_else(|| format!("`machines.{nom}.carte` manque"))?;
        let mut m = json!({
            "nom": nom, "carte": carte, "temoin": booleen("temoin")?.unwrap_or(false),
        });
        let repartiteurs = match t.get("repartiteurs") {
            None => Vec::new(),
            Some(v) => {
                let ip = |a: &toml_edit::Value| a.as_str()?.parse::<IpAddr>().ok();
                let ips = v
                    .as_array()
                    .map(|l| l.iter().map(ip).collect::<Option<_>>());
                ips.flatten().ok_or_else(|| {
                    format!("`machines.{nom}.repartiteurs` : liste d'adresses IP entre guillemets")
                })?
            }
        };
        if let Some(a) = booleen("auto")? {
            m["auto"] = json!(a);
        }
        match booleen("entree")? {
            Some(e) => m["entree"] = json!({ "exposee": e, "repartiteurs": repartiteurs }),
            None if repartiteurs.is_empty() => {}
            None => {
                return Err(format!(
                    "`machines.{nom}.repartiteurs` demande `entree = true`"
                ));
            }
        }
        out.push(m);
    }
    if out.is_empty() {
        return Err("aucune table `[machines.<nom>]`".into());
    }
    Ok(out)
}

pub(crate) async fn apply(api: &ApiClient, fichier: &Path, retirer: bool) -> ExitCode {
    let lu = std::fs::read_to_string(fichier).map_err(|e| e.to_string());
    let machines = match lu.and_then(|s| machines(&s)) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error[R1515]: {} : {e}", fichier.display());
            return ExitCode::FAILURE;
        }
    };
    let body = json!({ "machines": machines, "complete": true, "retirer": retirer });
    match call(api, "POST", "/v1/noeuds", body).await {
        Ok(v) => bilan(api, &v).await,
        Err((_, code)) => code,
    }
}

pub(crate) async fn join(api: &ApiClient, carte: &str, adresses: &[String]) -> ExitCode {
    let body = json!({ "carte": carte, "adresses": adresses });
    match call(api, "POST", "/v1/rejoindre", body).await {
        Ok(v) if v["conflits"].as_array().is_some_and(|c| !c.is_empty()) => conflits(&v),
        Ok(v) => {
            let empreinte = texte(&v["empreinte"]);
            if let (Some(nom), Some(par)) = (v["nom"].as_str(), v["par"].as_str()) {
                println!(
                    "✓ {} joint, identité vérifiée ({empreinte})",
                    printable(par)
                );
                println!(
                    "✓ cette machine s'appelle « {} » dans le cluster",
                    printable(nom)
                );
                rattachee(&v);
            } else {
                println!("✓ en attente de la machine d'empreinte {empreinte}, seule acceptée");
                println!("\nSur elle, si ce n'est pas déjà fait :\n");
                println!("  sudo ruche node add <nom> {}", texte(&v["carte"]));
                println!(
                    "\n(avec `--temoin` pour un serveur loué ; depuis votre poste : `ruche --sur <elle> node add …`)"
                );
                println!("\nLe lien se fait ensuite seul, en une minute au plus : `ruche node`");
            }
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Relie cette machine-ci ; vrai si la demande est prise.
pub async fn rejoindre(api: &ApiClient, carte: &str) -> bool {
    join(api, carte, &[]).await == ExitCode::SUCCESS
}

/// Ses services et ceux du cluster ne vont pas ensemble : tous les refus à la
/// fois, avec leur remède.
fn conflits(v: &Value) -> ExitCode {
    eprintln!("error[R1532]: ses services ne vont pas avec ceux du cluster");
    for c in v["conflits"].as_array().into_iter().flatten() {
        eprintln!("\n  - {}", printable(&texte(&c["quoi"])));
        eprintln!("    {}", printable(&texte(&c["remede"])));
    }
    let nom = texte(&v["nom"]);
    eprintln!("\nRien n'a changé, ni ici ni là-bas : cette machine continue seule.");
    eprintln!(
        "Corrigez puis relancez la même commande, ou renoncez : `ruche node evict {}`",
        printable(&nom)
    );
    ExitCode::FAILURE
}

/// Ce que sont devenus les services de la machine qui arrive.
fn rattachee(v: &Value) {
    if let Some(s) = v["souci"].as_str() {
        println!(
            "\nSes services ne sont pas encore dans le cluster : {}",
            printable(s)
        );
        println!("Ils tournent toujours ; nouvel essai toutes les 10 secondes : `ruche node`");
        return;
    }
    let r = &v["rattachee"];
    if r.is_null() {
        return;
    }
    let services = noms(&r["services"]);
    let laisses = noms(&r["laisses"]);
    if services.is_empty() && laisses.is_empty() {
        return;
    }
    let combien = match services.len() {
        0 => "aucun service à reprendre".into(),
        1 => "1 service repris, toujours sur elle".into(),
        n => format!("{n} services repris, toujours sur elle"),
    };
    println!("✓ {combien}");
    for s in &services {
        println!("    {}", printable(s));
    }
    if !laisses.is_empty() {
        println!("\nNon repris, le cluster a les siens :");
        for l in &laisses {
            println!("    {}", printable(l));
        }
    }
    println!("\nCette machine s'ouvre maintenant avec les parts du cluster. Gardez les siennes :");
    println!("elles seules ouvrent son état d'avant, qui revient si elle sort du cluster :");
    println!("  {}", texte(&r["ancien"]));
}

pub(crate) async fn cancel(api: &ApiClient) -> ExitCode {
    match call(api, "DELETE", "/v1/rejoindre", Value::Null).await {
        Ok(_) => {
            println!("✓ cette machine n'attend plus personne");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn list(api: &ApiClient, en_json: bool) -> ExitCode {
    match call(api, "GET", "/v1/noeuds", Value::Null).await {
        Ok(v) if en_json => {
            println!("{v:#}");
            ExitCode::SUCCESS
        }
        Ok(v) => {
            match v["attend"].as_str() {
                Some(e) => println!(
                    "Cette machine attend d'être inscrite par celle d'empreinte {}",
                    printable(e)
                ),
                None => print!("{}{}", tableau(&v["noeuds"]), dns(&v["caa"])),
            }
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn evict(api: &ApiClient, nom: &str) -> ExitCode {
    match call(api, "DELETE", &format!("/v1/noeuds/{nom}"), Value::Null).await {
        Ok(v) => {
            let prevenue = v["prevenue"] == true;
            if v["ici"] == true {
                println!("✓ cette machine a quitté le cluster ; elle garde ses services");
                if !prevenue {
                    println!(
                        "  Les autres ne l'ont pas su : lancez `ruche node evict {nom}` sur le maître"
                    );
                }
            } else {
                println!("✓ {nom} est retiré du cluster : sa clé n'ouvre plus rien ici");
                dire_arretes(&v);
                let recus = noms(&v["recus"]);
                if v["confiance"] == true {
                    println!(
                        "  Machine de confiance : si elle a été volée ou piratée, changez la clé maître (`ruche rekey`), puis tous les secrets"
                    );
                } else if !recus.is_empty() {
                    println!("  Elle connaissait, à changer si elle a été volée ou piratée :");
                    for n in recus {
                        println!("    {n}");
                    }
                }
                if !prevenue {
                    println!(
                        "  Il était absent : ses services tournent peut-être encore. Pour qu'il oublie le cluster : `ruche node evict {nom}` sur lui"
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn port(api: &ApiClient, nom: &str, port: u16) -> ExitCode {
    let path = format!("/v1/noeuds/{nom}/port");
    match call(api, "PUT", &path, json!({ "port": port })).await {
        Ok(_) if port == 443 => {
            println!("✓ les machines joignent {nom} par le 443");
            ExitCode::SUCCESS
        }
        Ok(_) => {
            println!("✓ les machines joignent {nom} par le port {port}, sinon par le 443");
            println!("  Ouvrez {port}/tcp dans son pare-feu, et chez son hébergeur");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn auto(api: &ApiClient, nom: &str, oui: bool) -> ExitCode {
    let path = format!("/v1/noeuds/{nom}/auto");
    if let Err((_, code)) = call(api, "PUT", &path, json!({ "auto": oui })).await {
        return code;
    }
    match oui {
        true => println!("✓ Ruche peut placer des services sur {nom}"),
        false => {
            println!("✓ Ruche ne placera plus rien sur {nom} de lui-même");
            println!("  Ce qui y tourne y reste ; un service peut encore la nommer avec `node`");
        }
    }
    ExitCode::SUCCESS
}

pub(crate) async fn entrance(
    api: &ApiClient,
    nom: &str,
    exposee: bool,
    repartiteurs: &[IpAddr],
) -> ExitCode {
    let path = format!("/v1/noeuds/{nom}/entree");
    let body = json!({ "exposee": exposee, "repartiteurs": repartiteurs });
    if let Err((_, code)) = call(api, "PUT", &path, body).await {
        return code;
    }
    if exposee {
        println!("✓ {nom} reçoit les visiteurs d'Internet, pour tous les sites du cluster");
        if !repartiteurs.is_empty() {
            println!(
                "  Réglez le répartiteur en TCP, sans déchiffrer, avec le protocole PROXY version 2"
            );
        }
        return ExitCode::SUCCESS;
    }
    println!("✓ {nom} est cachée : elle ne sert plus que son réseau privé et les autres machines");
    if let Ok(v) = call(api, "GET", "/v1/noeuds", Value::Null).await {
        let toutes = v["noeuds"].as_array().into_iter().flatten();
        let reste: Vec<String> = toutes
            .filter(|n| n["entree"] == true)
            .map(|n| texte(&n["nom"]))
            .collect();
        match &reste[..] {
            [] => println!("  Plus aucune machine ne reçoit les visiteurs d'Internet"),
            r => println!(
                "  Le DNS des sites doit mener à {} : `ruche node`",
                r.join(" ou ")
            ),
        }
    }
    ExitCode::SUCCESS
}

pub(crate) async fn order(api: &ApiClient, noms: &[String]) -> ExitCode {
    match call(api, "PUT", "/v1/noeuds/ordre", json!({ "ordre": noms })).await {
        Ok(_) => {
            println!("✓ ordre de reprise : {}", noms.join(", "));
            println!("  {} devient maître dès que sa copie est à jour", noms[0]);
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn role(api: &ApiClient, nom: &str, temoin: bool) -> ExitCode {
    let path = format!("/v1/noeuds/{nom}/role");
    match call(api, "PUT", &path, json!({ "temoin": temoin })).await {
        Ok(_) if temoin => {
            println!("✓ {nom} est témoin : elle vote, mais n'ouvre plus les secrets");
            println!("  Si elle a pu être piratée, changez la clé maître : `ruche rekey`");
            ExitCode::SUCCESS
        }
        Ok(_) => {
            println!("✓ {nom} est une machine de confiance : déverrouillez-la avec `ruche unlock`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// `ruche update --suspendre` et `--reprendre`.
pub async fn regler_maj(api: &ApiClient, suspendre: bool) -> Result<(), String> {
    let body = json!({ "suspendre": suspendre });
    if call(api, "PUT", "/v1/noeuds/maj", body).await.is_err() {
        return Err("rien n'a changé".into());
    }
    if suspendre {
        println!("✓ les autres machines gardent leur version, jusqu'à `ruche update --reprendre`");
        println!("  Celle qui est déjà en train de changer va au bout.");
    } else {
        println!("✓ le maître fait à nouveau suivre les autres machines");
    }
    Ok(())
}

/// « en sauvegarde depuis 12 min : ne joint ni pc ni ionos ».
pub(crate) fn sauvegarde(v: &Value) -> Option<String> {
    let depuis = duree(v["depuis"].as_u64()?);
    let absentes = noms(&v["absentes"]);
    let qui = match &absentes[..] {
        [] => "aucun maître".to_owned(),
        [une] => format!("ne joint pas {une}"),
        toutes => format!("ne joint ni {}", toutes.join(" ni ")),
    };
    Some(format!("en sauvegarde depuis {depuis} : {qui}"))
}

/// Refait le cluster à partir de cette machine, après avoir dit ce que cela
/// coûte.
pub(crate) async fn rescue(api: &ApiClient) -> ExitCode {
    let vues = match call(api, "GET", "/v1/noeuds", Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let etat = match call(api, "GET", "/v1/status", Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let machines = vues["noeuds"].as_array().cloned().unwrap_or_default();
    let ici = machines.iter().find(|n| n["ici"] == true);
    let (Some(ici), Some(quoi)) = (ici, sauvegarde(&etat["sauvegarde"])) else {
        eprintln!(
            "error[R1525]: rien à sauver : cette machine est seule, ou le cluster a un maître"
        );
        eprintln!("   = aide : `ruche node` montre les machines");
        return ExitCode::FAILURE;
    };
    let nom = texte(&ici["nom"]);
    let autres = machines.iter().filter(|n| n["ici"] != true);
    let autres: Vec<String> = autres.map(|n| texte(&n["nom"])).collect();
    eprintln!("Cette machine est {quoi}.\n");
    eprintln!("{nom} va refaire le cluster toute seule, à partir de sa copie :");
    eprintln!("  - ce que les autres auraient changé depuis est perdu ;");
    eprintln!(
        "  - {} n'en font plus partie. À n'utiliser que si elles sont perdues",
        autres.join(", ")
    );
    eprintln!("    pour de bon : rallumées ensemble, elles continueraient l'ancien cluster.\n");
    if std::io::stdin().is_terminal() {
        eprint!("Pour continuer, tapez le nom de cette machine ({nom}) : ");
    }
    if line().await.as_deref() != Some(nom.as_str()) {
        eprintln!("Rien n'a changé.");
        return ExitCode::FAILURE;
    }
    let what = "Collez 2 parts de la clé maître, une par ligne";
    let Some(parts) = read_shares(what, true).await else {
        give_up("Rien n'a changé.");
    };
    match send(api, "/v1/noeuds/sauver", &parts).await {
        Ok((200, v)) => {
            println!("✓ {nom} est maître d'un cluster neuf, avec tous vos réglages");
            dire_arretes(&v);
            println!(
                "  Pour chaque machine retrouvée : `ruche node evict <son nom>` sur elle, puis `ruche node add` ici"
            );
            ExitCode::SUCCESS
        }
        Ok((_, v)) => refused(&v),
        Err(e) => fail(e),
    }
}

pub(crate) fn duree(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..172_800 => format!("{} h", s / 3600),
        _ => format!("{} j", s / 86_400),
    }
}

fn etat(n: &Value) -> String {
    if n["ici"] == true {
        return "présent (ici)".into();
    }
    if n["presente"] == true {
        return match n["aller_retour_ms"].as_u64() {
            Some(ms) => format!("présent ({ms} ms)"),
            None => "présent".into(),
        };
    }
    if let Some(r) = n["refus"].as_str() {
        return format!("refusé : {}", printable(r));
    }
    match n["vue_il_y_a"].as_u64() {
        Some(s) => format!("absent depuis {}", duree(s)),
        None => "absent".into(),
    }
}

/// Tableau de `ruche node`.
fn tableau(noeuds: &Value) -> String {
    let noeuds = noeuds.as_array().map(Vec::as_slice).unwrap_or_default();
    if noeuds.is_empty() {
        return "Cette machine est seule. En ajouter une : `ruche node add <nom> <carte>`\n".into();
    }
    let mut lignes = vec![["NOM", "RÔLE", "ÉTAT", "COPIE", "ENTRÉE", "VERSION"].map(String::from)];
    lignes.extend(noeuds.iter().map(|n| {
        let role = match n["role"].as_str() {
            _ if n["maitre"] == true && n["role"] != "maitre" => "maître (intérim)",
            Some("maitre") if n["maitre"] == true => "maître",
            Some("maitre") => "maître choisi",
            Some("temoin") => "témoin",
            _ => "second",
        };
        [
            texte(&n["nom"]),
            role.into(),
            etat(n),
            match n["copie"].as_str() {
                Some("vote") => "vote",
                Some("copie") => "sans voix",
                _ => "en attente",
            }
            .into(),
            match (n["entree"] == true, &noms(&n["repartiteurs"])[..]) {
                (false, _) => "cachée".into(),
                (true, []) => "Internet".into(),
                (true, r) => format!("répartiteur {}", r.join(", ")),
            },
            n["version"]
                .as_str()
                .map_or("-".into(), |v| printable(v).to_string()),
        ]
    }));
    let large = |i: usize| {
        lignes
            .iter()
            .map(|l| l[i].chars().count())
            .max()
            .unwrap_or(0)
    };
    let (a, b, c, d, e) = (large(0), large(1), large(2), large(3), large(4));
    let mut t: String = lignes
        .iter()
        .map(|[nom, r, etat, k, i, v]| {
            format!("{nom:<a$}  {r:<b$}  {etat:<c$}  {k:<d$}  {i:<e$}  {v}\n")
        })
        .collect();
    for n in noeuds {
        if let Some(raison) = n["souci"].as_str() {
            let (nom, raison) = (texte(&n["nom"]), printable(raison));
            t += &match n["copie"].as_str() {
                Some("vote" | "copie") => format!("{nom} : {raison}\n"),
                _ => format!("{nom} n'a pas de copie de l'état : {raison}\n"),
            };
        }
    }
    let fermees: Vec<String> = (noeuds.iter().filter(|n| n["auto"] == false))
        .map(|n| texte(&n["nom"]))
        .collect();
    if !fermees.is_empty() {
        t += &format!(
            "Ruche ne place rien de lui-même sur {}\n",
            fermees.join(", ")
        );
    }
    for n in noeuds {
        if let Some(maj) = n["maj"].as_str() {
            t += &format!("{} : {}\n", texte(&n["nom"]), printable(maj));
        }
    }
    t += &crate::plan::avancement(&json!(noeuds)).unwrap_or_default();
    if noeuds.iter().all(|n| n["maitre"] != true) {
        t += "Aucun maître en ce moment : les services continuent, rien ne peut changer.\n";
    }
    t
}

/// Enregistrements DNS à mettre pour que personne d'autre ne fasse certifier
/// les sites.
fn dns(caa: &Value) -> String {
    let caa = caa.as_object();
    let tous: Vec<(&String, &Value)> = caa.into_iter().flatten().collect();
    let lignes = |choix: &dyn Fn(&Value) -> bool| -> String {
        let choisis = tous.iter().filter(|(_, v)| choix(v));
        choisis
            .map(|(_, v)| format!("  {}\n", texte(&v["ligne"])))
            .collect()
    };
    let mut t = String::new();
    for (titre, l) in [
        (
            "Le DNS (CAA) interdit à Ruche de renouveler ces certificats. Remplacez par :",
            lignes(&|v| v["bloque"] == true),
        ),
        (
            "Une machine exposée, si elle était piratée, pourrait faire certifier vos sites à \
             son nom. Pour l'empêcher, remplacez leurs enregistrements DNS CAA par :",
            lignes(&|v| v["bloque"] != true && v["remplace"] == true),
        ),
        (
            "Une machine exposée, si elle était piratée, pourrait faire certifier vos sites à \
             son nom. Pour l'empêcher, ajoutez à votre DNS :",
            lignes(&|v| v["remplace"] != true),
        ),
    ] {
        if !l.is_empty() {
            t += &format!("\n{titre}\n{l}");
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_caa_is_reported() {
        assert_eq!(dns(&Value::Null), "");
        assert_eq!(dns(&json!({})), "");
        let site =
            |remplace, bloque| json!({ "ligne": "L", "remplace": remplace, "bloque": bloque });
        for (v, dit) in [
            (site(false, false), "ajoutez à votre DNS :\n  L\n"),
            (
                site(true, false),
                "remplacez leurs enregistrements DNS CAA par :\n  L\n",
            ),
            (site(true, true), "interdit à Ruche"),
        ] {
            let t = dns(&json!({ "site.test": v }));
            assert!(t.contains(dit), "{t}");
            assert_eq!(t.matches("  L\n").count(), 1, "{t}");
        }
    }

    #[test]
    fn machine_file_is_read_strictly() {
        let m = machines(
            "[machines.pc]\ncarte = \"x\"\n[machines.ionos]\ncarte = \"y\"\ntemoin = true\n",
        );
        assert_eq!(
            m.unwrap(),
            [
                json!({ "nom": "pc", "carte": "x", "temoin": false }),
                json!({ "nom": "ionos", "carte": "y", "temoin": true }),
            ]
        );
        let m = machines(
            "[machines.a]\ncarte = \"x\"\nentree = true\nrepartiteurs = [\"10.0.0.5\"]\n[machines.b]\ncarte = \"y\"\nentree = false\n",
        );
        let e: Vec<Value> = m.unwrap().iter().map(|m| m["entree"].clone()).collect();
        assert_eq!(
            e,
            [
                json!({ "exposee": true, "repartiteurs": ["10.0.0.5"] }),
                json!({ "exposee": false, "repartiteurs": [] }),
            ]
        );
        for (source, dit) in [
            (
                "[machines.a]\ncarte = \"x\"\nrepartiteurs = [\"10.0.0.5\"]\n",
                "entree = true",
            ),
            (
                "[machines.a]\ncarte = \"x\"\nentree = true\nrepartiteurs = [\"lb\"]\n",
                "adresses IP",
            ),
            ("", "aucune table"),
            ("[machines]\n", "aucune table"),
            ("machine = 1\n", "`machine` inconnu"),
            ("[machines.pc]\n", "`machines.pc.carte` manque"),
            ("[machines.pc]\ncarte = \"x\"\ntémoin = true\n", ""),
            (
                "[machines.pc]\ncarte = \"x\"\nrole = \"t\"\n",
                "`machines.pc.role` inconnu",
            ),
            (
                "[machines.pc]\ncarte = \"x\"\ntemoin = \"oui\"\n",
                "true ou false",
            ),
        ] {
            let e = machines(source).unwrap_err();
            assert!(e.contains(dit), "{e}");
        }
    }

    #[test]
    fn table_shows_role_and_state() {
        let v = json!([
            { "nom": "dsm01", "role": "maitre", "maitre": true, "copie": "vote", "ici": true, "presente": true, "entree": false, "version": "0.2.0" },
            { "nom": "pc", "role": "second", "copie": "vote", "presente": false, "vue_il_y_a": 10_900, "version": "0.2.0" },
            { "nom": "ionos", "role": "temoin", "copie": "copie", "presente": true, "aller_retour_ms": 24, "entree": true, "version": "0.2.0" },
            { "nom": "neuf", "role": "second", "copie": "attente", "souci": "elle a des services", "presente": false, "entree": true, "repartiteurs": ["10.0.0.5"] },
        ]);
        let attendu = "\
NOM    RÔLE    ÉTAT               COPIE       ENTRÉE                VERSION
dsm01  maître  présent (ici)      vote        cachée                0.2.0
pc     second  absent depuis 3 h  vote        cachée                0.2.0
ionos  témoin  présent (24 ms)    sans voix   Internet              0.2.0
neuf   second  absent             en attente  répartiteur 10.0.0.5  -
neuf n'a pas de copie de l'état : elle a des services
";
        assert!(tableau(&v).starts_with(attendu), "{}", tableau(&v));
        assert!(tableau(&json!([])).contains("seule"));
        let interim = json!([
            { "nom": "dsm01", "role": "maitre", "copie": "vote" },
            { "nom": "pc", "role": "second", "maitre": true, "copie": "vote" },
        ]);
        let t = tableau(&interim);
        assert!(
            t.contains("maître choisi") && t.contains("maître (intérim)"),
            "{t}"
        );
        let t = tableau(&json!([{ "nom": "dsm01", "role": "maitre", "copie": "vote" }]));
        assert!(t.contains("Aucun maître"), "{t}");
    }
}
