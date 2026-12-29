//! `ruche status`, `ruche restart`, `ruche stop`, `ruche start` et `ruche get`.

use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::human;
use serde_json::Value;

use crate::debug::printable;
use crate::fail;
use crate::mfa::call;
use crate::secret;

pub(crate) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

pub(crate) fn json(v: &Value) -> ExitCode {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    ExitCode::SUCCESS
}

/// Services qui devraient marcher et ne marchent pas. Un Ruche verrouillé a déjà
/// sa ligne, et c'est lui la cause.
fn problems(v: &Value) -> usize {
    let all = v["services"].as_array().map(Vec::as_slice);
    let down = |s: &&Value| {
        s["arrete"].is_null() && s["message"].is_string() && s["pretes"].as_u64().unwrap_or(0) == 0
    };
    match v["verrouille"] == true {
        true => 0,
        false => all.unwrap_or_default().iter().filter(down).count(),
    }
}

/// Les deux services de la machine ; rien si `ruche` sert lui-même les visiteurs.
fn deux(v: &Value) -> Option<&'static str> {
    match v["entree"].as_bool()? {
        true => Some("ruche        : en marche\nruche-entree : en marche, reçoit les visiteurs"),
        false => Some(
            "ruche        : en marche\n\
             ⚠ ruche-entree : ne répond pas, les visiteurs risquent de ne pas entrer\n  \
             voir `sudo ruche doctor`",
        ),
    }
}

/// Ce qui ne va pas dans les copies, sauf ce que la ligne d'un service dit déjà.
fn copies(v: &Value) -> Vec<String> {
    if v["copies"].is_array() {
        return crate::sauvegarde::problemes(&v["copies"], |p| p["dit"] != true);
    }
    // Un Ruche plus ancien ne parle que du ménage.
    let pannes = v["menage"].as_array().into_iter().flatten();
    pannes
        .map(|p| format!("⚠ {}", printable(text(p))))
        .collect()
}

/// Plantages passés, et ce qu'il faudra faire au prochain.
fn reprise(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let r = &v["reprise"];
    let (n, dernier) = (r["plantages"].as_u64(), r["dernier"].as_u64());
    if let (Some(n @ 1..), Some(s)) = (n, dernier) {
        let fois = match n {
            1 => "une fois".to_owned(),
            n => format!("{n} fois, la dernière"),
        };
        out.push(format!(
            "⚠ Ruche a planté {fois} le {} et s'est relancé seul : voir `ruche logs`",
            crate::rendu::date(s * 1000)
        ));
    }
    if v["verrouille"] == false && r["reserve"] == false {
        out.push("  si Ruche plante, il faudra relancer `ruche unlock`".to_owned());
    }
    out
}

/// Équipes et projets presque au bout de leur mémoire. Un projet montre aussi
/// son équipe : c'est elle qui le bloque.
fn quotas(v: &Value, ns: Option<&str>) -> Vec<String> {
    let dans = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}/"));
    let pleins = v["quotas"].as_array().into_iter().flatten();
    let pleins = pleins.map(|q| (text(&q["namespace"]), q));
    let pleins = pleins.filter(|(q, _)| ns.is_none_or(|n| dans(q, n) || dans(n, q)));
    pleins
        .map(|(nom, q)| {
            let lire = |c: &str| q[c].as_u64().unwrap_or(0);
            let (promis, accorde) = (lire("promis"), lire("accorde"));
            format!(
                "⚠ {nom} : {}, {} promis sur {} ({}), voir `ruche quota {nom}`",
                text(&q["ressource"]),
                human(promis),
                human(accorde),
                crate::quota::part(promis, accorde)
            )
        })
        .collect()
}

pub(crate) async fn status(api: &ApiClient, ns: Option<&str>, as_json: bool) -> ExitCode {
    let mut v = match call(api, "GET", "/v1/status", Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let within = |s: &Value| {
        let here = text(&s["namespace"]);
        ns.is_none_or(|n| here == n || here.starts_with(&format!("{n}/")))
    };
    for quoi in ["services", "taches"] {
        if let Some(all) = v[quoi].as_array_mut() {
            all.retain(within);
        }
    }
    if as_json {
        return json(&v);
    }
    if v["remplacee"] == true {
        println!("⚠ ce serveur a été remonté ailleurs : il ne copie plus rien. Éteignez-le");
        println!(
            "  ses services et ceux de son remplaçant se gêneraient ; `ruche sauvegarde` dit quel disque"
        );
    }
    println!("Ruche : état à la révision {}", v["revision"]);
    if let Some(l) = deux(&v) {
        println!("{l}");
    }
    if v["verrouille"].as_bool() == Some(true) {
        println!("⚠ verrouillé : les secrets sont inaccessibles, lancez `ruche unlock`");
    }
    let manque = v["manque"].as_array().map_or(0, Vec::len);
    if manque > 0 {
        println!("⚠ {manque} secret(s), volume(s) ou certificat(s) attendus d'une autre machine");
        println!(
            "  l'une des machines de confiance doit être reliée et déverrouillée : `ruche node`"
        );
    }
    let bad = problems(&v);
    if bad > 0 {
        let s = if bad > 1 { "s" } else { "" };
        println!("⚠ {bad} problème{s} : `sudo ruche doctor` dit quoi faire");
    }
    for l in reprise(&v) {
        println!("{l}");
    }
    for l in quotas(&v, ns) {
        println!("{l}");
    }
    if let Some(l) = crate::noeud::sauvegarde(&v["sauvegarde"]) {
        println!("⚠ {l}");
        println!("  les services continuent ; rien d'autre ne peut changer avant leur retour");
    }
    for l in copies(&v) {
        println!("{l}");
    }
    for s in secret::exposed(&v) {
        println!(
            "⚠ secret {}/{} lisible pendant un traçage, à changer : {}",
            s.namespace,
            s.name,
            s.command()
        );
    }
    let liste = |quoi: &str| v[quoi].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let (services, taches) = (liste("services"), liste("taches"));
    if services.is_empty() && taches.is_empty() {
        println!("\nAucun service déclaré.");
    }
    if !services.is_empty() {
        tableau(services);
    }
    if !taches.is_empty() {
        println!();
        let lignes = crate::tache::tableau(taches, crate::tache::maintenant());
        lignes.iter().for_each(|l| println!("{l}"));
    }
    ExitCode::SUCCESS
}

fn tableau(all: &[Value]) {
    let name = |s: &Value| format!("{}/{}", text(&s["namespace"]), text(&s["nom"]));
    let width = all.iter().map(|s| name(s).len()).max().unwrap_or(0).max(7);
    // Hors d'un cluster, aucun service ne nomme de machine.
    let col = all.iter().filter_map(|s| s["machine"].as_str());
    let col = col.map(|m| m.chars().count().max(7)).max();
    let machine = |m: &str| col.map_or(String::new(), |l| format!("{m:<l$}  "));
    println!(
        "\n{:<width$}  {}{:<14}  INSTANCES",
        "SERVICE",
        machine("MACHINE"),
        "ÉTAT"
    );
    for s in all {
        let stopped = s["arrete"].as_str();
        let present = s["instances"].as_array().is_some_and(|i| !i.is_empty());
        let state = match stopped {
            None if s["invisible"] == true => "inconnu",
            Some(_) if present => "arrêt en cours",
            Some(_) => "arrêté",
            None => &match (s["pretes"].as_u64().unwrap_or(0), s["copies"].as_u64()) {
                (0, _) => "en attente".to_owned(),
                (n, Some(c)) if n < c => format!("prêt ({n} sur {c})"),
                _ => "prêt".to_owned(),
            },
        };
        let instances: Vec<String> = s["instances"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                // Pendant un changement de machine, les deux le font tourner.
                let ailleurs = i["machine"].as_str().filter(|m| s["machine"] != **m);
                let sur = ailleurs.map_or(String::new(), |m| format!(", encore sur {m}"));
                format!("{} ({}{sur})", text(&i["id"]), text(&i["etat"]))
            })
            .collect();
        let instances = match instances.is_empty() {
            true if s["invisible"] == true => "?".to_owned(),
            true => "aucune".to_owned(),
            false => instances.join(", "),
        };
        println!(
            "{:<width$}  {}{state:<14}  {instances}",
            name(s),
            machine(text(&s["machine"]))
        );
        if let Some(relais) = s["secours"].as_str() {
            println!(
                "  ↳ {} ne répond pas : {} a pris le relais",
                text(&s["machine"]),
                printable(relais)
            );
        }
        if let Some(depuis) = s["vu_il_y_a"].as_u64() {
            println!(
                "  ↳ {} ne répond pas : c'est son état d'il y a {}",
                text(&s["machine"]),
                crate::noeud::duree(depuis)
            );
        }
        if let Some(by) = stopped {
            let (ns, n) = (text(&s["namespace"]), text(&s["nom"]));
            println!("  ↳ arrêté par {by} ; `ruche start {n} -n {ns}` le relance");
        }
        // Le message peut citer l'application ou un registre.
        let why = match s["message"].as_str() {
            Some(m) => Some(m),
            None if s["invisible"] == true => {
                Some("sa machine n'a rien dit : regardez depuis elle, ou `ruche node`")
            }
            None if s["connu"] == false && stopped.is_none() => {
                Some("pas encore pris en charge par le nœud")
            }
            None => None,
        };
        for l in why.into_iter().flat_map(str::lines) {
            println!("  ↳ {}", printable(l));
        }
        for w in s["avertissements"].as_array().into_iter().flatten() {
            println!("  ⚠ {}", printable(text(w)));
        }
    }
}

pub(crate) async fn restart(api: &ApiClient, service: &str, ns: &str) -> ExitCode {
    let path = format!("/v1/restart/{ns}/{service}");
    match call(api, "POST", &path, Value::Null).await {
        Ok(_) => {
            println!("✓ relance de service/{ns}/{service} demandée");
            println!("  suivez-la avec `ruche status -n {ns}`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Clé de ce qui a été arrêté ou relancé, et si c'est une tâche.
fn vise(v: &Value, service: &str, ns: &str) -> (String, bool) {
    let cle = v["key"].as_str();
    let cle = cle.map_or_else(|| format!("service/{ns}/{service}"), str::to_owned);
    let tache = cle.starts_with("tache/");
    (cle, tache)
}

fn retenu(v: &Value) {
    if v["ici"] == true {
        println!("  en sauvegarde : les autres machines l'apprendront à leur retour");
    }
}

pub(crate) async fn stop(api: &ApiClient, service: &str, ns: &str) -> ExitCode {
    let path = format!("/v1/stop/{ns}/{service}");
    match call(api, "POST", &path, Value::Null).await {
        Ok(v) => {
            let (cle, tache) = vise(&v, service, ns);
            match (v["change"].as_bool(), tache) {
                (Some(false), false) => println!("{cle} est déjà arrêté"),
                (Some(false), true) => println!("{cle} est déjà suspendue"),
                (_, false) => println!("✓ arrêt de {cle} demandé"),
                (_, true) => println!("✓ {cle} suspendue"),
            }
            println!("  sa déclaration, ses volumes et ses secrets sont gardés");
            retenu(&v);
            let dit = if tache { "reprenez-la" } else { "relancez-le" };
            println!("  {dit} avec `ruche start {service} -n {ns}`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn start(api: &ApiClient, service: &str, ns: &str) -> ExitCode {
    let path = format!("/v1/start/{ns}/{service}");
    match call(api, "POST", &path, Value::Null).await {
        Ok(v) => {
            let (cle, tache) = vise(&v, service, ns);
            match (v["change"].as_bool(), tache) {
                (Some(false), false) => println!("{cle} n'était pas arrêté"),
                (Some(false), true) => println!("{cle} n'était pas suspendue"),
                (_, false) => println!("✓ {cle} relancé"),
                (_, true) => println!("✓ {cle} reprise"),
            }
            retenu(&v);
            let le = if tache { "la" } else { "le" };
            println!("  suivez-{le} avec `ruche status -n {ns}`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn get(
    api: &ApiClient,
    kind: &str,
    name: Option<&str>,
    ns: Option<&str>,
    as_json: bool,
) -> ExitCode {
    let path = match (name, ns) {
        (Some(n), Some(ns)) => format!("/v1/objects/{kind}/{ns}/{n}"),
        (Some(_), None) => return fail("précisez le namespace avec -n"),
        (None, Some(ns)) => format!("/v1/objects/{kind}?namespace={ns}"),
        (None, None) => format!("/v1/objects/{kind}"),
    };
    let v = match call(api, "GET", &path, Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    if as_json {
        return json(&v);
    }
    if name.is_some() {
        println!("{} (révision {})", text(&v["key"]), v["revision"]);
        if v["ensemble"].is_string() {
            println!("ensemble : {}", text(&v["ensemble"]));
        }
        // L'objet est rangé sous le nom de son type.
        let objet = v["objet"].as_object().and_then(|o| o.iter().next());
        let mut out = Vec::new();
        match objet {
            Some((_, o)) if kind == "tache" => flatten("", &en_tache(o), &mut out),
            Some((_, o)) => flatten("", o, &mut out),
            None => {}
        }
        let width = out.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
        for (k, v) in out {
            println!("  {k:<width$} = {v}");
        }
        return ExitCode::SUCCESS;
    }
    println!("{:<24} {:<20} {:>8}", "NAMESPACE", "NOM", "RÉVISION");
    for it in v.as_array().into_iter().flatten() {
        let key = text(&it["key"]);
        let mut parts: Vec<&str> = key.split('/').collect();
        let n = parts.pop().unwrap_or("");
        let ns = parts.get(1..).map(|p| p.join("/")).unwrap_or_default();
        println!("{ns:<24} {n:<20} {:>8}", it["revision"]);
    }
    ExitCode::SUCCESS
}

/// Une tâche comme elle s'écrit : son programme n'a ni port ni sonde.
fn en_tache(objet: &Value) -> Value {
    let mut out = objet["programme"].clone();
    let Some(o) = out.as_object_mut() else {
        return objet.clone();
    };
    o.retain(|k, _| !k.starts_with("probe") && k != "ports" && k != "copies");
    let mut h = objet["horaire"].clone();
    let quand = h.as_object_mut().and_then(|h| h.remove("quand"));
    let quand = quand.unwrap_or_default();
    let a = &quand["Heure"];
    if a.is_object() {
        let n = |k: &str| a[k].as_u64().unwrap_or(0);
        h["heure"] = format!("{:02}:{:02}", n("heure"), n("minute")).into();
        h["jours"] = a["jours"].clone();
        h["fuseau"] = a["fuseau"].clone();
    } else {
        h["toutes_les"] = quand["ToutesLes"].clone();
    }
    out["horaire"] = h;
    out
}

/// Une ligne par réglage, `a.b = valeur` ; les réglages absents ne sont pas montrés.
fn flatten(path: &str, v: &Value, out: &mut Vec<(String, String)>) {
    match v {
        Value::Null => {}
        Value::Object(o) if o.len() == 2 && o.contains_key("secs") => {
            out.push((path.to_owned(), format!("{} s", o["secs"])));
        }
        Value::Object(o) => {
            for (k, v) in o {
                let p = match path {
                    // Valeur écrite telle quelle, par opposition à un secret.
                    p if k == "Plain" => p.to_owned(),
                    "" => k.clone(),
                    p => format!("{p}.{k}"),
                };
                flatten(&p, v, out);
            }
        }
        Value::Array(a) if a.is_empty() => {}
        // Les unités des fichiers d'objets.
        Value::Number(n) if path == "resources.cpu" => {
            out.push((path.to_owned(), format!("\"{n}m\"")));
        }
        Value::Number(n) if path == "resources.memory" || path.ends_with(".size") => {
            let mib = n.as_u64().unwrap_or(0) >> 20;
            out.push((path.to_owned(), format!("\"{mib}Mi\"")));
        }
        v => out.push((path.to_owned(), printable(&v.to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_task_is_shown_as_it_is_written() {
        let toml = "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"nuit\"\nnamespace = \"a\"\n[image]\nref = \"docker.io/x/y@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[horaire]\nheure = \"03:05\"\njours = [\"lundi\"]\nfuseau = \"Europe/Paris\"\n";
        let o = ruche_config::load(std::path::Path::new("t.toml"), toml).unwrap();
        let o = serde_json::to_value(&o.object).unwrap();
        let mut out = Vec::new();
        flatten("", &en_tache(&o["Tache"]), &mut out);
        let dit = |k: &str| out.iter().find(|(c, _)| c == k).map(|(_, v)| v.as_str());
        assert_eq!(dit("horaire.heure"), Some("\"03:05\""), "{out:?}");
        assert_eq!(dit("horaire.jours"), Some("[\"lundi\"]"), "{out:?}");
        assert_eq!(dit("resources.memory"), Some("\"64Mi\""));
        assert!(
            !out.iter()
                .any(|(k, _)| k.contains("quand") || k.contains("probe"))
        );
    }

    #[test]
    fn only_broken_services_count() {
        let v = |locked: bool| {
            json!({ "verrouille": locked, "services": [
                { "pretes": 0, "message": "échec", "arrete": null },
                { "pretes": 0, "message": "échec", "arrete": "uid:0" },
                { "pretes": 1, "message": "échec", "arrete": null },
                { "pretes": 0, "message": null, "arrete": null },
            ] })
        };
        assert_eq!((problems(&v(false)), problems(&v(true))), (1, 0));
    }
}
