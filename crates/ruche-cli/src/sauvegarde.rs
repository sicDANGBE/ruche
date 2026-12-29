//! `ruche sauvegarde` et `ruche disque` : copies, leurs disques et leur clé.

use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::{Name, human};
use serde_json::{Value, json};

use crate::debug::printable;
use crate::fail;
use crate::master::{Screen, give_up, line, read_shares, send};
use crate::mfa::{Echo, call, refused};
use crate::rendu::{jour, moment};
use crate::restaurer::{attendus, reste};
use crate::status::{json as brut, text};

pub(crate) async fn cle(api: &ApiClient, machine: Option<&Name>) -> ExitCode {
    let what = "Collez 2 parts de la clé maître, une par ligne";
    let Some(shares) = read_shares(what, true).await else {
        give_up("Rien n'a été affiché.");
    };
    let mut chemin = "/v1/sauvegarde/cle".to_owned();
    if let Some(nom) = machine {
        chemin = format!("{chemin}?machine={nom}");
    }
    match send(api, &chemin, &shares).await {
        Ok((200, v)) => {
            let Some(mot) = v["mot_de_passe"].as_str() else {
                return fail("réponse du démon illisible");
            };
            montrer(mot, v["machine"].as_u64().unwrap_or_default(), None).await;
            ExitCode::SUCCESS
        }
        Ok((_, v)) => refused(&v),
        Err(e) => fail(e),
    }
}

/// Le début d'un numéro de copie, comme restic les montre.
pub(crate) fn numero(v: &Value) -> String {
    printable(text(v)).chars().take(8).collect()
}

/// Des fichiers et pourquoi, un par ligne.
pub(crate) fn fichiers(liste: &[Value], total: u64) -> String {
    let un = |f: &Value| {
        let mot = |n: &str| printable(text(&f[n]));
        format!("    {} : {}\n", mot("chemin"), mot("raison"))
    };
    liste.iter().map(un).collect::<String>() + &reste(total, liste.len())
}

/// `ruche sauvegarde`
pub(crate) async fn table(api: &ApiClient, en_json: bool) -> ExitCode {
    match call(api, "GET", "/v1/sauvegarde", Value::Null).await {
        Ok(v) if en_json => brut(&v),
        Ok(v) => {
            print!("{}", tableau(&v));
            print!("{}", projets(&v["projets"]));
            let soucis = problemes(&v["problemes"], |_| true);
            if !soucis.is_empty() {
                println!();
            }
            soucis.iter().for_each(|l| println!("{l}"));
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Ce qui ne va pas dans les copies : une ligne chacun, et quoi faire en dessous.
pub(crate) fn problemes(v: &Value, garder: impl Fn(&Value) -> bool) -> Vec<String> {
    let tous = v.as_array().into_iter().flatten().filter(|p| garder(p));
    tous.flat_map(|p| {
        let mot = |n: &str| printable(text(&p[n]));
        let signe = match text(&p["code"]).starts_with('R') {
            true => "✗",
            false => "⚠",
        };
        [
            format!(
                "{signe} {} ({}) : {}",
                mot("titre"),
                mot("code"),
                mot("detail")
            ),
            format!("  = aide : {}", mot("remede")),
        ]
    })
    .collect()
}

/// Une copie dans sa case : sa date et son disque.
fn case(c: &Value) -> String {
    let date = |n: &str| c[n].as_u64().map(jour);
    let quoi = match text(&c["etat"]) {
        "jamais" => "pas encore".to_owned(),
        "en-cours" => "en cours".to_owned(),
        "incomplete" => format!("⚠ incomplète, {}", date("date").unwrap_or_default()),
        "manquee" => match date("bonne") {
            Some(b) => format!("⚠ échec, bonne : {b}"),
            None => "⚠ échec, aucune bonne".to_owned(),
        },
        _ => date("date").unwrap_or_default(),
    };
    format!("{quoi} ({})", printable(text(&c["disque"])))
}

/// Au-delà, un essai réussi ne dit plus que la copie d'aujourd'hui est bonne.
const RECENT: u64 = 8 * 24 * 3600;

/// « ✓ hier 03:00 », sans le signe s'il a plus de 8 jours.
fn reussi(e: &Value, maintenant: &jiff::Zoned) -> String {
    let a = e["a"].as_u64().unwrap_or_default();
    let limite = a.saturating_add(RECENT);
    let recent = maintenant.timestamp().as_second() < limite.cast_signed();
    format!(
        "{}{}",
        if recent { "✓ " } else { "" },
        moment(a, maintenant)
    )
}

/// Le dernier essai de restauration dans sa case. Rien pour ce qui ne s'essaie pas.
fn essai(e: &Value) -> String {
    let maintenant = jiff::Zoned::now();
    let quand = moment(e["a"].as_u64().unwrap_or_default(), &maintenant);
    let bon = reussi(e, &maintenant);
    match text(&e["resultat"]) {
        "" => "-".into(),
        "identique" => format!("{bon}, contenu identique"),
        "different" if e["mauvais"] == true => format!("⚠ {quand}, contenu différent"),
        "different" => format!("{bon}, rechargée"),
        // Ni bonne, ni mauvaise : pas de signe qui rassure.
        "incomparable" => format!("{quand}, rechargée, contenu non comparable"),
        "echec" => format!("✗ {quand}, échec"),
        "fichiers" if e["mauvais"] == true => format!("⚠ {quand}, fichiers abîmés"),
        "fichiers" => format!("{bon}, {}", part(e)),
        _ => "pas encore".into(),
    }
}

/// « 7 Gio sur 212 Gio » : ce qui a été relu dans une copie de fichiers.
fn part(e: &Value) -> String {
    let taille = |n: &str| e[n].as_u64().unwrap_or_default();
    match (taille("octets"), taille("sur")) {
        (_, 0) => "aucun fichier dans la copie".into(),
        (o, sur) => format!("{} sur {}", human(o), human(sur)),
    }
}

/// « 40 s », « 35 min », « 2 h 10 min ».
fn duree(s: u64) -> String {
    match s {
        0..120 => format!("{s} s"),
        120..7200 => format!("{} min", s.div_ceil(60)),
        _ => match (s / 3600, s % 3600 / 60) {
            (h, 0) => format!("{h} h"),
            (h, m) => format!("{h} h {m} min"),
        },
    }
}

/// Combien de temps prendrait la restauration, d'après ce qui a été mesuré ; avec
/// `demarrer_apres`, avant que le service reparte, puis pour le reste.
fn reprise(r: &Value) -> String {
    if r.is_null() {
        return "-".into();
    }
    match (r["secondes"].as_u64(), r["suite"].as_u64()) {
        (None, _) => "inconnue".into(),
        (Some(s), None) => duree(s),
        (Some(s), Some(reste)) => format!(
            "{} {}, le reste {}",
            printable(text(&r["premiers"])),
            duree(s),
            duree(reste)
        ),
    }
}

/// Ce que la case ne dit pas. Un mauvais essai est déjà parmi les problèmes, sous le tableau.
fn notes_d_essai(e: &Value) -> Vec<String> {
    let mut notes = vec![];
    if let Some(r) = e["raison"].as_str().filter(|_| e["mauvais"] == false) {
        notes.push(format!("↳ essai : {}", printable(r)));
    }
    match (e["reporte"].as_str(), e["prochain"].as_u64()) {
        (Some(r), _) => notes.push(format!("↳ essai reporté : {}", printable(r))),
        (None, Some(t)) => notes.push(format!("↳ premier essai : {}", jour(t))),
        _ => {}
    }
    notes
}

fn tableau(v: &Value) -> String {
    let lignes = v["services"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if lignes.is_empty() {
        return "Rien à copier : aucun service n'a de données à garder.\n".into();
    }
    // Un service peut aller sur plusieurs disques : une ligne chacun.
    let mut cases = vec![[
        "SERVICE".into(),
        "COPIE LOCALE".into(),
        "COPIE AILLEURS".into(),
        "ESSAI".into(),
        "REPRISE ESTIMÉE".into(),
    ]];
    let mut notes = vec![vec![]];
    for l in lignes {
        let copies = l["copies"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let cote = |local: bool| {
            let c = copies.iter().filter(move |c| (c["local"] == true) == local);
            c.map(case).collect::<Vec<String>>()
        };
        let (ici, ailleurs) = (cote(true), cote(false));
        let service = printable(text(&l["service"]));
        for i in 0..ici.len().max(ailleurs.len()).max(1) {
            let mot = |v: &[String]| v.get(i).cloned();
            let vide = |v: &[String]| if v.is_empty() { "-" } else { "" }.to_owned();
            let nom = if i == 0 {
                service.clone()
            } else {
                String::new()
            };
            cases.push([
                nom,
                mot(&ici).unwrap_or_else(|| vide(&ici)),
                mot(&ailleurs).unwrap_or_else(|| vide(&ailleurs)),
                match i {
                    0 => essai(&l["essai"]),
                    _ => String::new(),
                },
                match i {
                    0 => reprise(&l["reprise"]),
                    _ => String::new(),
                },
            ]);
            notes.push(vec![]);
        }
        let fin = notes.last_mut().expect("une ligne au moins");
        if l["sans_copie"] == true {
            fin.push(format!("⚠ {}", printable(text(&l["avis"]))));
        }
        if let Some(m) = l["sur"].as_str() {
            fin.push(sur(&printable(m), l, copies.is_empty()));
        }
        for c in copies {
            if let Some(r) = c["raison"].as_str() {
                fin.push(format!(
                    "↳ {} : {}",
                    printable(text(&c["disque"])),
                    printable(r)
                ));
            }
            for m in c["menage"].as_array().into_iter().flatten() {
                fin.push(format!(
                    "⚠ {} : {}",
                    printable(text(&c["disque"])),
                    printable(text(m))
                ));
            }
        }
        fin.extend(horaire(copies).filter(|_| l["sur"].is_null()));
        fin.extend(notes_d_essai(&l["essai"]));
        let r = &l["reste"];
        if r.is_object() {
            fin.push(format!(
                "⚠ restauration de la copie du {} pas finie, il manque encore {} ; aucune copie avant la fin",
                jour(r["date"].as_u64().unwrap_or_default()),
                attendus(r)
            ));
            if let Some(e) = r["attend"].as_str() {
                fin.push(format!(
                    "⚠ elle attend, et réessaie seule : {}",
                    printable(e)
                ));
                fin.push(format!(
                    "⚠ d'ici là, aucun ménage sur « {} », qui se remplit",
                    printable(text(&r["disque"]))
                ));
            }
        }
        let m = &l["manques"];
        if let Some(total) = m["total"].as_u64() {
            let noms = m["fichiers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let (ns, n) = service.rsplit_once('/').unwrap_or_default();
            fin.push(format!(
                "⚠ {total} fichier(s) de la copie du {} ne sont pas revenus ; les copies se disent incomplètes jusqu'à `ruche restaurer {n} -n {ns} --renoncer`",
                jour(m["copie"].as_u64().unwrap_or_default())
            ));
            fin.extend(fichiers(noms, total).lines().map(str::to_owned));
        }
        if let Some(d) = l["restaurable"].as_u64() {
            let (ns, n) = service.rsplit_once('/').unwrap_or_default();
            fin.push(format!(
                "↳ restauré le {} : `ruche restaurer {n} -n {ns} --annuler` remet le volume d'avant",
                jour(d)
            ));
        }
    }
    let large = |i: usize| {
        let l = cases.iter().map(|c| c[i].chars().count());
        l.max().unwrap_or(0)
    };
    let (a, b, d, e) = (large(0), large(1), large(2), large(3));
    let mut t = String::new();
    for (c, notes) in cases.iter().zip(&notes) {
        let ligne = format!(
            "{:<a$}  {:<b$}  {:<d$}  {:<e$}  {}",
            c[0], c[1], c[2], c[3], c[4]
        );
        t.push_str(ligne.trim_end());
        t.push('\n');
        for n in notes {
            t.push_str(&format!("  {n}\n"));
        }
    }
    t
}

/// Quand partent les prochaines copies d'un service. Un Ruche plus ancien ne le dit pas.
fn horaire(copies: &[Value]) -> Option<String> {
    if copies.iter().any(|c| c["verrouille"] == true) {
        return Some(
            "⚠ copie automatique en attente : Ruche est verrouillé, elle partira après `ruche unlock`"
                .into(),
        );
    }
    let (encore, prevues): (Vec<&Value>, _) = copies.iter().partition(|c| c["encore"] == true);
    let essais = encore.iter().filter_map(|c| c["prochaine"].as_u64());
    if let Some(t) = essais.min() {
        return Some(format!("↳ nouvel essai : {}", jour(t)));
    }
    let mut a_venir: Vec<(u64, String)> = prevues
        .iter()
        .filter_map(|c| Some((c["prochaine"].as_u64()?, printable(text(&c["disque"])))))
        .collect();
    a_venir.sort();
    let (premiere, _) = match a_venir.first() {
        Some(p) => p,
        None if !copies.is_empty() && copies.iter().all(|c| c["horaire"] == false) => {
            return Some("↳ pas d'horaire : seul `ruche sauvegarde lancer` le copie".into());
        }
        None => return None,
    };
    if a_venir.iter().all(|(t, _)| t == premiere) {
        return Some(format!("↳ prochaine copie : {}", jour(*premiere)));
    }
    let chacune = a_venir.iter().map(|(t, d)| format!("{} ({d})", jour(*t)));
    let chacune: Vec<String> = chacune.collect();
    Some(format!("↳ prochaines copies : {}", chacune.join(", ")))
}

/// Un service dont les volumes sont sur une autre machine. `copies` d'ici : il y est
/// parti depuis.
fn sur(machine: &str, l: &Value, jamais_ici: bool) -> String {
    let ou = match l["perdue"] == true {
        true => format!("↳ sa machine, « {machine} », n'est plus dans le cluster"),
        false => format!("↳ sur « {machine} » : `ruche sauvegarde` y montre ses copies"),
    };
    match jamais_ici {
        true => ou,
        false => {
            format!("{ou} ; celles d'ici, et ses volumes d'avant, restent mais ne sont plus copiés")
        }
    }
}

/// `ruche sauvegarde lister <service>`
pub(crate) async fn lister(
    api: &ApiClient,
    service: &str,
    namespace: &str,
    en_json: bool,
) -> ExitCode {
    let chemin = format!("/v1/sauvegarde/copies/{namespace}/{service}");
    match call(api, "GET", &chemin, Value::Null).await {
        Ok(v) if en_json => brut(&v),
        Ok(v) => {
            let (texte, lu) = copies(&v);
            print!("{texte}");
            match lu {
                true => ExitCode::SUCCESS,
                false => ExitCode::FAILURE,
            }
        }
        Err((_, code)) => code,
    }
}

/// Les copies de chaque disque, et si l'un d'eux au moins s'est lu.
fn copies(v: &Value) -> (String, bool) {
    let mut t = String::new();
    let mut lu = false;
    for d in v["disques"].as_array().into_iter().flatten() {
        if let Some(nom) = d["disque"].as_str() {
            t.push_str(&format!("Disque « {} »\n", printable(nom)));
        }
        if let Some(code) = d["code"].as_str() {
            t.push_str(&format!(
                "  ✗ {} : {}\n   = aide : {}\n",
                printable(code),
                printable(text(&d["erreur"])),
                printable(text(&d["aide"]))
            ));
            continue;
        }
        lu = true;
        let copies = d["copies"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if copies.is_empty() {
            t.push_str("  aucune copie\n");
        }
        for c in copies {
            let date = jour(c["date"].as_u64().unwrap_or_default());
            let taille = human(c["octets"].as_u64().unwrap_or_default());
            t.push_str(&format!("  {}  {date}  {taille:>9}", numero(&c["copie"])));
            if c["complet"] != true {
                let n = c["non_copies_total"].as_u64().unwrap_or_default();
                t.push_str(&format!("  ⚠ incomplète, il y manque {n} fichier(s)"));
            }
            let alertes = c["alertes"].as_array().map_or(0, Vec::len);
            if alertes > 0 {
                t.push_str("  ⚠ copie pas sûre");
            }
            t.push('\n');
        }
        for p in d["pannes"].as_array().into_iter().flatten() {
            t.push_str(&format!("  ⚠ {}\n", printable(text(p))));
        }
        match d["abimees"].as_u64().unwrap_or_default() {
            0 => {}
            n => t.push_str(&format!("  ⚠ {n} copie(s) illisible(s), non montrée(s)\n")),
        }
    }
    (t, lu)
}

/// `ruche sauvegarde lancer`
pub(crate) async fn lancer(
    api: &ApiClient,
    service: Option<&str>,
    namespace: Option<&str>,
) -> ExitCode {
    let demande = json!({ "service": service, "namespace": namespace });
    let v = match call(api, "POST", "/v1/sauvegarde/lancer", demande).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let copies = v["copies"].as_array().cloned().unwrap_or_default();
    let ailleurs = v["ailleurs"].as_array().cloned().unwrap_or_default();
    // Rien à copier ici, mais une autre machine a les siens : rien n'a échoué.
    let mut bonnes = !copies.is_empty() || !ailleurs.is_empty();
    for c in &copies {
        let (texte, bonne) = une_copie(c);
        print!("{texte}");
        bonnes &= bonne;
    }
    for a in &ailleurs {
        println!("{}", d_ailleurs(a));
    }
    match bonnes {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    }
}

/// Services qu'une autre machine copie, ou que rien ne copie.
fn d_ailleurs(a: &Value) -> String {
    let services = a["services"].as_array().into_iter().flatten();
    let services: Vec<String> = services.map(|s| printable(text(s))).collect();
    let quoi = match (a["temoin"] == true, a["perdue"] == true) {
        (true, _) => "pas sauvegardé : c'est un témoin, sans clé de copie",
        (_, true) => "pas copié : elle n'est plus dans le cluster",
        _ => "à copier là-bas, avec `ruche sauvegarde lancer`",
    };
    format!(
        "↳ sur « {} » : {} ({quoi})",
        printable(text(&a["machine"])),
        services.join(", ")
    )
}

/// Ce qu'une copie a donné, et si on peut compter dessus.
fn une_copie(c: &Value) -> (String, bool) {
    let (mut t, bonne) = resultat(c);
    for i in c["infos"].as_array().into_iter().flatten() {
        t.push_str(&format!("  ↳ {}\n", printable(text(i))));
    }
    (t, bonne)
}

fn resultat(c: &Value) -> (String, bool) {
    let mot = |v: &Value| printable(v.as_str().unwrap_or_default());
    let mut ou = mot(&c["service"]);
    if let Some(d) = c["disque"].as_str() {
        ou = format!("{ou} → {}", printable(d));
    }
    if let Some(code) = c["code"].as_str() {
        let (e, aide) = (mot(&c["erreur"]), mot(&c["aide"]));
        let code = printable(code);
        return (
            format!("✗ {ou} : {code} : {e}\n   = aide : {aide}\n"),
            false,
        );
    }
    let taille = |n: &str| human(c[n].as_u64().unwrap_or_default());
    let mut fait = format!(
        "{} copiés, {} ajoutés",
        taille("octets"),
        taille("nouveaux")
    );
    match c["changes"].as_u64().unwrap_or_default() {
        0 => {}
        1 => fait.push_str(", 1 fichier modifié pendant la copie"),
        n => fait.push_str(&format!(", {n} fichiers modifiés pendant la copie")),
    }
    let liste = |n: &str| c[n].as_array().cloned().unwrap_or_default();
    let alertes = liste("alertes");
    let complet = c["complet"] == true;
    if complet && alertes.is_empty() {
        return (format!("✓ {ou} : {fait}\n"), true);
    }
    let mut t = format!("⚠ {ou} : {fait}, mais la copie n'est pas sûre\n");
    if !complet {
        let n = c["manquants"].as_u64().unwrap_or_default();
        t.push_str(&format!("  il y manque {n} fichier(s) ou dossier(s) :\n"));
        for f in liste("non_copies") {
            t.push_str(&format!(
                "    {} : {}\n",
                mot(&f["chemin"]),
                mot(&f["raison"])
            ));
        }
    }
    for a in &alertes {
        t.push_str(&format!("  {}\n", mot(a)));
    }
    (t, false)
}

/// `ruche disque accepter <nom>`
pub(crate) async fn accepter(api: &ApiClient, nom: &Name) -> ExitCode {
    let chemin = format!("/v1/disques/{nom}/accepter");
    match call(api, "POST", &chemin, Value::Null).await {
        Ok(v) => {
            println!("✓ disque « {nom} » accepté : la prochaine copie y crée son dépôt");
            if let Some(d) = v["dossier"].as_str() {
                println!(
                    "  les autres machines du cluster peuvent y copier : dossier {}, {} % au plus chacune",
                    crate::debug::printable(d),
                    v["part"]
                );
            }
            if v["systeme"] == true {
                println!(
                    "  ⚠ ce dossier est sur le disque du système. Si un autre disque devait y être, branchez-le, puis relancez cette commande"
                );
            }
            if v["loin"] == true {
                println!(
                    "  lancez aussi cette commande sur la machine qui a ce disque : elle seule l'ouvre aux autres"
                );
            }
            println!("  `ruche disque` le mesurera après cette copie");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// `ruche sauvegarde essayer <service>`
pub(crate) async fn essayer(
    api: &ApiClient,
    service: &str,
    projet: &str,
    depuis: Option<&Name>,
) -> ExitCode {
    eprintln!("Essai de la copie à part : le service n'est pas touché…");
    let chemin = format!("/v1/sauvegarde/essayer/{projet}/{service}");
    match call(api, "POST", &chemin, json!({ "depuis": depuis })).await {
        Ok(v) => {
            let (texte, bon) = essaye(&v);
            print!("{texte}");
            match bon {
                true => ExitCode::SUCCESS,
                false => ExitCode::FAILURE,
            }
        }
        Err((_, code)) => code,
    }
}

/// Ce qu'un essai demandé a donné, et si la copie est bonne.
fn essaye(v: &Value) -> (String, bool) {
    let mot = |n: &str| printable(text(&v[n]));
    let service = mot("service");
    let raison = mot("raison");
    if v["resultat"] == "reporte" {
        return (format!("↳ {service} : pas essayée : {raison}\n"), false);
    }
    if v["resultat"] == "fichiers" {
        let disques = v["disques"].as_array().into_iter().flatten();
        let dits = disques.map(|d| {
            let ou = printable(text(&d["disque"]));
            let quoi = match d["prise"].as_u64() {
                Some(t @ 1..) => format!("copie du {} (« {ou} »)", jour(t)),
                _ => format!("copie de « {ou} »"),
            };
            let n = d["fichiers"].as_u64().unwrap_or_default();
            match (d["mauvais"] == true, n) {
                (false, _) => format!(
                    "✓ {service} : {quoi} relue, {n} fichier(s) comparés, {}\n",
                    part(d)
                ),
                (true, 0) => format!("✗ {service} : la {quoi} ne se lit pas\n"),
                (true, _) => format!(
                    "⚠ {service} : {quoi} abîmée, {} fichier(s) sur {n} comparés\n  ↳ la prochaine nuit la répare, si un autre disque a ce qui manque\n",
                    d["differents"]
                ),
            }
        });
        return (dits.collect(), v["mauvais"] == false);
    }
    let quoi = match v["prise"].as_u64() {
        Some(t @ 1..) => format!("copie du {} (« {} »)", jour(t), mot("disque")),
        _ => format!("copie de « {} »", mot("disque")),
    };
    let duree = duree(v["secondes"].as_f64().unwrap_or(0.0).ceil() as u64);
    let octets = v["octets"].as_u64().unwrap_or_default();
    let mesure = format!("{} en {duree}", human(octets));
    let bon = v["mauvais"] == false;
    let texte = match (text(&v["resultat"]), bon) {
        ("identique", _) => format!("✓ {service} : {quoi} rechargée, contenu identique ; {mesure}"),
        ("incomparable", _) => format!(
            "↳ {service} : {quoi} rechargée, contenu non comparable ; {mesure}\n  ↳ {raison}"
        ),
        ("different", true) => format!("✓ {service} : {quoi} rechargée ; {mesure}\n  ↳ {raison}"),
        ("different", false) => {
            format!("⚠ {service} : {quoi} rechargée, contenu différent ; {mesure}\n  ↳ {raison}")
        }
        _ => format!("✗ {service} : la {quoi} ne se recharge pas\n  ↳ {raison}"),
    };
    (texte + "\n", bon)
}

/// `ruche sauvegarde essayer -n <projet>`
pub(crate) async fn essayer_projet(api: &ApiClient, projet: &str) -> ExitCode {
    eprintln!(
        "Essai du projet « {projet} » à part, avec ses vrais secrets et sans aucun accès à l'extérieur : ses services ne sont pas touchés…"
    );
    let chemin = format!("/v1/sauvegarde/essayer-projet/{projet}");
    match call(api, "POST", &chemin, Value::Null).await {
        Ok(v) => {
            print!("{}", projet_essaye(&v));
            match v["mauvais"] == false {
                true => ExitCode::SUCCESS,
                false => ExitCode::FAILURE,
            }
        }
        Err((_, code)) => code,
    }
}

/// « 3 service(s) sur 4 prêts ».
fn combien(services: &[Value]) -> String {
    let prets = services.iter().filter(|s| s["pret"] == true).count();
    match services.len() {
        n if n == prets => format!("{n} service(s) prêts"),
        n => format!("{prets} service(s) sur {n} prêts"),
    }
}

/// Ce que l'essai d'un projet a donné, service par service.
fn projet_essaye(v: &Value) -> String {
    let projet = printable(text(&v["projet"]));
    if v["resultat"] == "reporte" {
        let raison = printable(text(&v["raison"]));
        return format!("↳ {projet} : pas essayé : {raison}\n");
    }
    let liste = |n: &str| v[n].as_array().map(Vec::as_slice).unwrap_or(&[]).to_owned();
    let services = liste("services");
    let secondes = |s: &Value| duree(s["secondes"].as_f64().unwrap_or(0.0).ceil() as u64);
    let mut t = String::new();
    for s in &services {
        let nom = printable(text(&s["service"]));
        let copie = match s["prise"].as_u64() {
            Some(d) => format!(
                "copie du {} (« {} »), ",
                jour(d),
                printable(text(&s["disque"]))
            ),
            None => String::new(),
        };
        let manque = s["manque"].as_str();
        t += &match (s["pret"] == true, manque) {
            (true, None) => format!("✓ {nom} : {copie}prêt en {}\n", secondes(s)),
            (true, Some(_)) => format!("⚠ {nom} : {copie}prêt en {}\n", secondes(s)),
            (false, _) => format!("✗ {nom} : {copie}{}\n", printable(text(&s["raison"]))),
        };
        let notes = s["notes"].as_array().into_iter().flatten();
        for n in manque.into_iter().chain(notes.map(text)) {
            t += &format!("  ↳ {}\n", printable(n));
        }
    }
    for a in liste("absents") {
        let (nom, raison) = (text(&a["service"]), text(&a["raison"]));
        t += &format!("- {} : {}\n", printable(nom), printable(raison));
    }
    let signe = match (v["mauvais"] == true, v["resultat"] == "pret") {
        (false, _) => "✓",
        (true, true) => "⚠",
        (true, false) => "✗",
    };
    t + &format!(
        "{signe} {projet} : {}, en {} ; tout est effacé\n",
        combien(&services),
        secondes(v)
    )
}

/// Le dernier essai de chaque projet, sous le tableau.
fn projets(v: &Value) -> String {
    let maintenant = jiff::Zoned::now();
    let lignes = v.as_array().into_iter().flatten().map(|p| {
        let services = p["services"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let quand = match p["mauvais"] == true {
            false => reussi(p, &maintenant),
            true => {
                let quand = moment(p["a"].as_u64().unwrap_or_default(), &maintenant);
                let signe = if p["resultat"] == "pret" {
                    "⚠"
                } else {
                    "✗"
                };
                format!("{signe} {quand}")
            }
        };
        let projet = printable(text(&p["projet"]));
        format!(
            "Projet {projet} relancé à part : {quand}, {}\n",
            combien(services)
        )
    });
    let lignes: String = lignes.collect();
    match lignes.is_empty() {
        true => lignes,
        false => format!("\n{lignes}"),
    }
}

/// Ce qu'il y a à accepter pour ce service, dans le tableau des copies.
fn a_accepter(v: &Value, nom: &str) -> Vec<String> {
    let lignes = v["services"].as_array().into_iter().flatten();
    let siennes = lignes.filter(|l| l["service"] == nom);
    let copies = siennes.flat_map(|l| l["copies"].as_array().into_iter().flatten());
    let dites = copies.flat_map(|c| c["a_accepter"].as_array().into_iter().flatten());
    dites.map(|d| text(d).to_owned()).collect()
}

/// `ruche sauvegarde accepter <service>`
pub(crate) async fn accepter_petite(api: &ApiClient, service: &str, projet: &str) -> ExitCode {
    let nom = format!("{projet}/{service}");
    let vues = match call(api, "GET", "/v1/sauvegarde", Value::Null).await {
        Ok(v) => a_accepter(&v, &nom),
        Err((_, code)) => return code,
    };
    // Vide, le serveur dit pourquoi.
    if !vues.is_empty() {
        eprintln!("`{}` :", printable(&nom));
        for v in &vues {
            eprintln!("  ⚠ {}", printable(v));
        }
        eprintln!("Accepter fait partir ses vieilles copies, 30 jours plus tard pour de bon.\n");
        if std::io::stdin().is_terminal() {
            eprint!("Pour continuer, tapez « accepter » : ");
        }
        if line().await.as_deref() != Some("accepter") {
            eprintln!("Rien n'a changé.");
            return ExitCode::FAILURE;
        }
    }
    let chemin = format!("/v1/sauvegarde/accepter/{nom}");
    match call(api, "POST", &chemin, json!({ "vues": vues })).await {
        Ok(_) => {
            println!("✓ accepté : le ménage des vieilles copies de `{nom}` reprend");
            println!("  ce qu'il retire reste 30 jours dans la corbeille du dépôt");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// `ruche sauvegarde cle --renouveler`
pub(crate) async fn renouveler(api: &ApiClient) -> ExitCode {
    eprintln!(
        "Les prochaines copies de cette machine iront dans un dépôt neuf, sous une clé neuve :"
    );
    eprintln!("  - la première reprend tout : il faut autant de place que la première fois ;");
    eprintln!("  - l'ancien dépôt reste, et se lit avec `ruche sauvegarde cle --depuis` et les");
    eprintln!("    parts d'au moment de sa dernière copie : gardez-les tant que vous le gardez.");
    eprintln!("Si des parts ont été volées, faites d'abord `ruche rekey`.\n");
    if std::io::stdin().is_terminal() {
        eprint!("Pour continuer, tapez « renouveler » : ");
    }
    if line().await.as_deref() != Some("renouveler") {
        eprintln!("Rien n'a changé.");
        return ExitCode::FAILURE;
    }
    match call(api, "POST", "/v1/sauvegarde/cle/renouveler", Value::Null).await {
        Ok(v) => {
            let depot = printable(v["depot"].as_str().unwrap_or_default());
            println!("✓ clé renouvelée : la prochaine copie crée le dépôt `{depot}`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Affiche le mot de passe des copies d'une machine, puis comment s'en servir :
/// sur le second écran dans un terminal, seul sur la sortie standard sinon.
pub async fn montrer(mot_de_passe: &str, machine: u64, depot: Option<&Path>) {
    let depot = depot.map_or("<dossier du dépôt>".into(), |d| {
        citer(&printable(&d.display().to_string()))
    });
    let screen = Screen::open();
    eprintln!("Mot de passe des copies de la machine numéro {machine} :");
    eprintln!();
    println!("{mot_de_passe}");
    eprintln!();
    if screen.0 {
        let _echo = Echo::off();
        eprint!("Entrée quand il est copié (il disparaîtra de l'écran) : ");
        if line().await.is_none() {
            drop((_echo, screen));
            give_up("Le mot de passe est effacé de l'écran.");
        }
    }
    drop(screen);
    eprintln!("⚠ Il ouvre à lui seul toutes les copies de cette machine, même après un");
    eprintln!("  `ruche rekey`. Ne le gardez pas et ne l'envoyez pas : 2 parts le redonnent.");
    eprintln!();
    eprintln!("Pour lire les copies avec restic, dans un terminal root (`sudo -s`) :");
    eprintln!("  read -rs RESTIC_PASSWORD");
    eprintln!("puis collez le mot de passe et validez : rien ne s'affiche, et il n'entre pas");
    eprintln!("dans l'historique du terminal. Ensuite :");
    eprintln!("  export RESTIC_PASSWORD");
    eprintln!("  restic -r {depot} snapshots");
    eprintln!("  unset RESTIC_PASSWORD");
}

/// Chemin à recopier dans un shell.
fn citer(chemin: &str) -> String {
    let simple = |c: char| c.is_alphanumeric() || "/._-+,:@%=".contains(c);
    match !chemin.is_empty() && chemin.chars().all(simple) {
        true => chemin.to_owned(),
        false => format!("'{}'", chemin.replace('\'', r"'\''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_concerns_this_service_is_accepted() {
        let v = json!({ "services": [
            { "service": "m/a", "copies": [
                { "disque": "un", "a_accepter": ["petite"], "menage": ["petite", "panne"] },
                { "disque": "deux", "a_accepter": ["abîmée"] },
                { "disque": "trois" },
            ] },
            { "service": "m/b", "copies": [{ "disque": "un", "a_accepter": ["autre"] }] },
        ] });
        assert_eq!(a_accepter(&v, "m/a"), ["petite", "abîmée"]);
        assert!(a_accepter(&v, "m/c").is_empty());
    }

    #[test]
    fn unsafe_copy_is_never_shown_as_good() {
        let bonne = json!({
            "service": "m/site", "disque": "coffre", "octets": 2048, "nouveaux": 1024,
            "complet": true, "manquants": 0, "non_copies": [], "alertes": [],
        });
        let (t, ok) = une_copie(&bonne);
        assert_eq!(t, "✓ m/site → coffre : 2 Kio copiés, 1 Kio ajoutés\n");
        assert!(ok);
        let mut v = bonne.clone();
        v["changes"] = json!(2);
        let (t, ok) = une_copie(&v);
        assert!(t.contains(", 2 fichiers modifiés pendant") && ok, "{t}");
        let mut v = bonne.clone();
        v["alertes"] = json!(["attention"]);
        let (t, ok) = une_copie(&v);
        assert!(
            t.starts_with("⚠") && t.contains("  attention\n") && !ok,
            "{t}"
        );
        let mut v = bonne.clone();
        v["infos"] = json!(["images ailleurs"]);
        let (t, ok) = une_copie(&v);
        assert!(
            t.starts_with("✓") && t.ends_with("  ↳ images ailleurs\n"),
            "{t}"
        );
        assert!(ok);
        let mut v = bonne;
        v["complet"] = json!(false);
        v["manquants"] = json!(1);
        v["non_copies"] = json!([{ "chemin": "v/a", "raison": "illisible" }]);
        let (t, ok) = une_copie(&v);
        assert!(
            t.contains("manque 1") && t.contains("v/a : illisible") && !ok,
            "{t}"
        );
        let v = json!({ "service": "m/site", "code": "R1720", "erreur": "x", "aide": "y" });
        let (t, ok) = une_copie(&v);
        assert_eq!(t, "✗ m/site : R1720 : x\n   = aide : y\n");
        assert!(!ok);
    }

    #[test]
    fn table_tells_each_disk_and_who_has_none() {
        let v = json!({ "services": [
            { "service": "m/base", "sans_copie": false, "restaurable": 1_700_000_000, "copies": [
                { "disque": "coffre", "local": true, "etat": "bonne", "date": 1_800_000_000 },
                { "disque": "usb", "local": true, "etat": "jamais" },
                { "disque": "nas", "local": false, "etat": "manquee", "raison": "R1720 : absent" },
            ] },
            { "service": "m/site", "sans_copie": true, "avis": "aucune sauvegarde : ses données ne sont copiées nulle part", "copies": [] },
            { "service": "m/loin", "sans_copie": false, "sur": "b", "copies": [] },
        ] });
        let t = tableau(&v);
        let l: Vec<&str> = t.lines().collect();
        assert!(l[0].starts_with("SERVICE  COPIE LOCALE"), "{t}");
        assert!(
            l[1].contains(&jour(1_800_000_000)) && l[1].contains("(coffre)"),
            "{t}"
        );
        assert!(l[1].contains("⚠ échec, aucune bonne (nas)  -"), "{t}");
        assert_eq!(l[2].trim(), "pas encore (usb)");
        assert_eq!(l[3], "  ↳ nas : R1720 : absent");
        assert!(l[4].contains("ruche restaurer base -n m --annuler"), "{t}");
        assert!(
            l[5].starts_with("m/site") && l[6].contains("⚠ aucune sauvegarde"),
            "{t}"
        );
        let menage = json!({ "services": [{ "service": "m/base", "copies": [
            { "disque": "usb", "etat": "jamais", "menage": ["la copie a rétréci"] },
        ] }] });
        let dit = tableau(&menage);
        assert!(dit.ends_with("  ⚠ usb : la copie a rétréci\n"), "{dit}");
        assert!(l[7].starts_with("m/loin   -"), "{t}");
        assert_eq!(
            l[8],
            "  ↳ sur « b » : `ruche sauvegarde` y montre ses copies"
        );
        assert!(tableau(&json!({ "services": [] })).contains("Rien à copier"));
    }

    #[test]
    fn table_tells_the_last_trial() {
        let maintenant = jiff::Timestamp::now().as_second();
        let ligne = |essai: Value| {
            let v = json!({ "services": [{ "service": "m/base", "essai": essai, "copies": [
                { "disque": "coffre", "local": true, "etat": "jamais" },
            ] }] });
            let t = tableau(&v);
            // Rien de mesuré ici : la dernière case est vide.
            let l = t.lines().skip(1).map(|l| l.trim_end_matches(['-', ' ']));
            l.collect::<Vec<_>>().join("\n")
        };
        let vu = |resultat: &str, mauvais: bool| json!({ "resultat": resultat, "a": maintenant, "mauvais": mauvais, "raison": "3 lignes" });
        let t = ligne(json!({ "resultat": "identique", "a": maintenant, "mauvais": false }));
        assert!(
            t.contains("  ✓ ") && t.ends_with(", contenu identique"),
            "{t}"
        );
        let t = ligne(vu("different", true));
        assert!(t.contains("⚠") && t.ends_with("contenu différent"), "{t}");
        let t = ligne(vu("different", false));
        assert!(
            t.contains("✓") && t.ends_with("rechargée\n  ↳ essai : 3 lignes"),
            "{t}"
        );
        let t = ligne(vu("incomparable", false));
        assert!(
            !t.contains('✓')
                && t.ends_with(", rechargée, contenu non comparable\n  ↳ essai : 3 lignes"),
            "{t}"
        );
        assert!(ligne(vu("echec", true)).ends_with("échec"));
        let fichiers = |mauvais: bool, a: i64| {
            json!({ "resultat": "fichiers", "a": a, "octets": 7u64 << 30,
            "sur": 212u64 << 30, "mauvais": mauvais })
        };
        let t = ligne(fichiers(false, maintenant));
        assert!(
            t.contains("  ✓ ") && t.ends_with(", 7 Gio sur 212 Gio"),
            "{t}"
        );
        assert!(ligne(fichiers(true, maintenant)).contains("⚠"));
        // Réussi, mais il y a plus de 8 jours : il ne rassure plus.
        let jours = |n: i64| ligne(fichiers(false, maintenant - n * 86_400 + 60));
        assert!(jours(8).contains('✓') && !jours(9).contains('✓'));
        let t = ligne(json!({ "resultat": "jamais", "prochain": 1_800_000_000 }));
        assert!(
            t.contains("pas encore (coffre)  -") && t.contains("  pas encore\n"),
            "{t}"
        );
        assert!(t.ends_with(&jour(1_800_000_000)), "{t}");
        let mut v = vu("identique", false);
        v["raison"] = Value::Null;
        v["reporte"] = json!("plus de mémoire");
        let t = ligne(v);
        assert!(
            t.contains("contenu identique\n  ↳ essai reporté : plus de mémoire"),
            "{t}"
        );
    }

    #[test]
    fn table_estimates_recovery() {
        let ligne = |reprise: Value| {
            let v =
                json!({ "services": [{ "service": "m/base", "copies": [], "reprise": reprise }] });
            let t = tableau(&v);
            assert!(t.lines().next().unwrap().ends_with("  REPRISE ESTIMÉE"));
            t.lines().nth(1).unwrap().to_owned()
        };
        let r = |secondes: Value, suite: Value| json!({ "disque": "coffre", "secondes": secondes, "suite": suite, "premiers": "config" });
        for (dit, voulu) in [
            (Value::Null, "  -"),
            (r(Value::Null, Value::Null), "  inconnue"),
            (r(json!(40), Value::Null), "  40 s"),
            (r(json!(7800), Value::Null), "  2 h 10 min"),
            (r(json!(5), json!(2100)), "  config 5 s, le reste 35 min"),
        ] {
            let l = ligne(dit);
            assert!(l.ends_with(voulu), "{l}");
        }
    }

    #[test]
    fn only_a_good_trial_succeeds() {
        let v = |resultat: &str, mauvais: bool| {
            json!({ "service": "m/base", "disque": "usb", "prise": 1_800_000_000, "octets": 2048,
                "secondes": 7.2, "resultat": resultat, "mauvais": mauvais, "raison": "pourquoi" })
        };
        let (t, bon) = essaye(&v("identique", false));
        let voulu = format!(
            "✓ m/base : copie du {} (« usb ») rechargée, contenu identique ; 2 Kio en 8 s\n",
            jour(1_800_000_000)
        );
        assert_eq!((t, bon), (voulu, true));
        for (r, mauvais, signe, voulu) in [
            ("different", false, "✓", true),
            ("incomparable", false, "↳", true),
            ("different", true, "⚠", false),
            ("echec", true, "✗", false),
            ("reporte", false, "↳", false),
        ] {
            let (t, bon) = essaye(&v(r, mauvais));
            assert!(t.starts_with(signe) && t.contains("pourquoi"), "{t}");
            assert_eq!(bon, voulu, "{t}");
        }
        let f = |mauvais: bool, n: u64| {
            json!({ "disque": "usb", "prise": 1_800_000_000, "fichiers": n, "octets": 2048,
                "sur": 4096, "differents": 1, "mauvais": mauvais })
        };
        let v = |disques: Vec<Value>| {
            let mauvais = disques.iter().any(|d| d["mauvais"] == true);
            json!({ "service": "m/site", "resultat": "fichiers", "mauvais": mauvais, "disques": disques })
        };
        let (t, bon) = essaye(&v(vec![f(false, 3)]));
        assert!(
            bon && t.ends_with("3 fichier(s) comparés, 2 Kio sur 4 Kio\n"),
            "{t}"
        );
        let (t, bon) = essaye(&v(vec![f(false, 3), f(true, 3), f(true, 0)]));
        let signes: String = t.lines().filter_map(|l| l.chars().next()).collect();
        assert!(!bon && signes == "✓⚠ ✗", "{t}");
    }

    #[test]
    fn project_trial_tells_each_service() {
        let maintenant = jiff::Timestamp::now().as_second();
        let v = |web: Value, mauvais: bool, resultat: &str, a: i64| {
            json!({ "projet": "m/site", "resultat": resultat, "mauvais": mauvais, "a": a,
                "secondes": 61.2, "absents": [{ "service": "cron", "raison": "arrêté par zoe" }],
                "services": [
                    { "service": "base", "pret": true, "secondes": 3.1, "disque": "usb",
                        "prise": 1_800_000_000, "notes": ["une note"] },
                    web,
                ] })
        };
        let bon = json!({ "service": "web", "pret": true, "secondes": 5.0 });
        let t = projet_essaye(&v(bon.clone(), false, "pret", maintenant));
        let voulu = format!(
            "✓ base : copie du {} (« usb »), prêt en 4 s\n  ↳ une note\n✓ web : prêt en 5 s\n- cron : arrêté par zoe\n✓ m/site : 2 service(s) prêts, en 62 s ; tout est effacé\n",
            jour(1_800_000_000)
        );
        assert_eq!(t, voulu);
        let mut troue = bon.clone();
        troue["manque"] = json!("aucune sauvegarde");
        let t = projet_essaye(&v(troue, true, "pret", maintenant));
        assert!(t.contains("⚠ web : prêt en 5 s\n  ↳ aucune sauvegarde\n"));
        assert!(t.contains("⚠ m/site : 2 service(s) prêts"), "{t}");
        let rate = json!({ "service": "web", "pret": false, "raison": "code 1" });
        let echec = v(rate, true, "echec", maintenant);
        let t = projet_essaye(&echec);
        assert!(t.contains("✗ web : code 1\n") && t.contains("✗ m/site : 1 service(s) sur 2"));
        let r = json!({ "projet": "m", "resultat": "reporte", "raison": "plus de place" });
        assert_eq!(projet_essaye(&r), "↳ m : pas essayé : plus de place\n");

        // Sous le tableau : ✓ seulement s'il a réussi il y a moins de 8 jours.
        let dit = |v: Value| projets(&json!([v]));
        let t = dit(v(bon.clone(), false, "pret", maintenant));
        assert!(t.starts_with("\nProjet m/site relancé à part : ✓ "), "{t}");
        assert!(t.ends_with(", 2 service(s) prêts\n"), "{t}");
        assert!(!dit(v(bon, false, "pret", maintenant - 9 * 86_400)).contains('✓'));
        assert!(dit(echec).contains("✗"));
        assert_eq!(projets(&Value::Null) + &projets(&json!([])), "");
    }

    #[test]
    fn table_tells_what_is_still_coming_and_what_is_lost() {
        let v = json!({ "services": [
            { "service": "m/video", "copies": [], "reste": { "date": 0, "fichiers": 12,
                "octets": 3 << 20, "secondes": 90, "attend": null } },
            { "service": "m/photo", "copies": [], "reste": { "date": 0, "fichiers": 1,
                "octets": 0, "secondes": null, "attend": "R1720 : absent",
                "disque": "coffre" } },
            { "service": "m/site", "copies": [], "manques": { "copie": 0, "total": 2,
                "fichiers": [{ "chemin": "v/a", "raison": "abîmé" }] } },
        ] });
        let t = tableau(&v);
        for m in [
            "il manque encore 3 Mio en 12 fichier(s), environ 1 min ; aucune copie",
            "elle attend, et réessaie seule : R1720 : absent",
            "aucun ménage sur « coffre »",
            "2 fichier(s) de la copie du",
            "v/a : abîmé",
            "`ruche restaurer site -n m --renoncer`",
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
        assert_eq!(t.matches("elle attend").count(), 1, "{t}");
    }

    #[test]
    fn table_tells_when_the_next_copy_starts() {
        let dit = |copies: Value| horaire(copies.as_array().unwrap());
        let (t, u) = (1_800_000_000, 1_800_003_600);
        let c = |d: &str, t: u64| json!({ "disque": d, "horaire": true, "prochaine": t });
        assert_eq!(
            dit(json!([c("a", t), c("b", t)])).unwrap(),
            format!("↳ prochaine copie : {}", jour(t))
        );
        assert_eq!(
            dit(json!([c("a", u), c("b", t)])).unwrap(),
            format!("↳ prochaines copies : {} (b), {} (a)", jour(t), jour(u))
        );
        let attend = json!([{ "disque": "a", "horaire": true, "verrouille": true }]);
        assert!(dit(attend).unwrap().contains("`ruche unlock`"));
        let rate =
            json!([{ "disque": "a", "horaire": true, "prochaine": t, "encore": true }, c("b", u)]);
        assert_eq!(dit(rate).unwrap(), format!("↳ nouvel essai : {}", jour(t)));
        let sans = json!([{ "disque": "a", "horaire": false }]);
        assert!(dit(sans).unwrap().contains("pas d'horaire"));
        // Un Ruche plus ancien, ou aucun disque.
        assert_eq!(dit(json!([{ "disque": "a" }])), None);
        assert_eq!(dit(json!([])), None);
    }

    #[test]
    fn each_problem_takes_one_line_and_says_what_to_do() {
        let v = json!([
            { "code": "R1680", "titre": "a", "detail": "b", "remede": "c", "dit": false },
            { "code": "W1682", "titre": "d", "detail": "e", "remede": "f", "dit": true },
        ]);
        let l = problemes(&v, |p| p["dit"] != true);
        assert_eq!(l, ["✗ a (R1680) : b", "  = aide : c"]);
        assert_eq!(problemes(&v, |_| true)[2], "⚠ d (W1682) : e");
        assert!(
            problemes(&Value::Null, |_| true).is_empty(),
            "un Ruche plus ancien"
        );
    }

    #[test]
    fn copies_are_listed_disk_by_disk() {
        let v = json!({ "disques": [
            { "disque": "coffre", "abimees": 1, "pannes": ["un ancien dépôt : abîmé"], "copies": [
                { "copie": "0123456789", "date": 1_800_000_000, "octets": 2048, "complet": true, "alertes": [] },
                { "copie": "ffffffffff", "date": 1_700_000_000, "octets": 0, "complet": false, "non_copies_total": 3 },
            ] },
            { "disque": "usb", "code": "R1720", "erreur": "absent", "aide": "branchez-le" },
        ] });
        let (t, lu) = copies(&v);
        assert!(
            t.contains("  01234567  ") && t.contains("2 Kio\n") && lu,
            "{t}"
        );
        assert!(
            t.contains("manque 3 fichier(s)") && t.contains("1 copie(s) illisible(s)"),
            "{t}"
        );
        assert!(t.contains("⚠ un ancien dépôt : abîmé"), "{t}");
        assert!(
            t.contains("Disque « usb »\n  ✗ R1720 : absent\n   = aide : branchez-le"),
            "{t}"
        );
        assert!(!copies(&json!({ "disques": [{ "code": "R1724" }] })).1);
    }

    #[test]
    fn printed_path_is_safe_to_paste() {
        assert_eq!(citer("/mnt/disque2/ruche"), "/mnt/disque2/ruche");
        assert_eq!(citer("/mnt/mon disque"), "'/mnt/mon disque'");
        assert_eq!(citer("/mnt/$(id)'x"), r"'/mnt/$(id)'\''x'");
    }
}
