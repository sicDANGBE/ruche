//! Le démon et ce qu'il est seul à savoir : services, certificats, machines.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use ruche_api::{ApiClient, ClientError};
use ruche_core::human;
use ruche_journal::Entry;
use serde_json::Value;

use super::Theme::{Certificats, Demon, Machines, Services};
use super::machine::{DELAI, Machine};
use super::{Bilan, Constat, Gravite, Theme, duree, nombre};

const JOUR: u64 = 86_400;

/// Pourquoi le démon n'a rien dit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Muet {
    /// Personne n'écoute.
    Absent,
    /// Il a pris l'appel, sans répondre.
    Fige,
    /// Ce compte n'a pas le droit de l'appeler.
    Interdit,
    Autre(String),
}

/// Réponses du démon.
#[derive(Debug)]
pub struct Reponses {
    pub statut: Result<Value, Muet>,
    pub delai: Duration,
    /// `None` : non demandé, ou réservé à l'administrateur.
    pub sante: Option<Value>,
    pub noeuds: Option<Value>,
    /// Les namespaces, pour leurs registres.
    pub namespaces: Option<Value>,
}

/// Interroge le démon, en 5 s au plus.
pub async fn interroger(socket: &Path) -> Reponses {
    let api = ApiClient::new(socket);
    let demande = async |chemin: &str| {
        let r = tokio::time::timeout(DELAI, api.request("GET", chemin, None, &[])).await;
        match r {
            Err(_) => Err(Muet::Fige),
            Ok(Err(ClientError::Connect { source, .. })) => Err(match source.kind() {
                std::io::ErrorKind::PermissionDenied => Muet::Interdit,
                _ => Muet::Absent,
            }),
            Ok(Err(e)) => Err(Muet::Autre(e.to_string())),
            Ok(Ok((200, b))) => serde_json::from_slice(&b).map_err(|e| Muet::Autre(e.to_string())),
            Ok(Ok((401 | 403, _))) => Err(Muet::Interdit),
            Ok(Ok((s, _))) => Err(Muet::Autre(format!("réponse {s}"))),
        }
    };
    let debut = Instant::now();
    let statut = async { (demande("/v1/status").await, debut.elapsed()) };
    let ((statut, delai), sante, noeuds, namespaces) = futures::join!(
        statut,
        demande("/v1/sante"),
        demande("/v1/noeuds"),
        demande("/v1/objects/namespace")
    );
    let (mut statut, noeuds) = (statut, noeuds.ok());
    if let (Ok(s), Some(n)) = (&mut statut, &noeuds) {
        d_ici(s, n);
    }
    Reponses {
        statut,
        delai,
        sante: sante.ok(),
        noeuds,
        namespaces: namespaces.ok(),
    }
}

/// Une machine reliée connaît les réglages de toutes : ne garde que les
/// services qu'elle fait tourner elle-même.
fn d_ici(statut: &mut Value, noeuds: &Value) {
    let liste = noeuds["noeuds"].as_array();
    let liste = liste.filter(|n| n.len() > 1).into_iter().flatten();
    let Some(ici) = liste.into_iter().find(|n| n["ici"] == true) else {
        return;
    };
    if let Some(l) = statut["services"].as_array_mut() {
        l.retain(|s| [&s["machine"], &s["quitte"]].contains(&&ici["nom"]));
    }
}

/// `systemctl show ruche.service`
fn unite(m: &Machine) -> BTreeMap<String, String> {
    let champs =
        "--property=LoadState,ActiveState,NRestarts,Result,MainPID,ActiveEnterTimestampMonotonic";
    let r = m.lancer("systemctl", &["show", "ruche.service", champs]);
    let t = r.map(|s| s.texte).unwrap_or_default();
    let l = t.lines().filter_map(|l| l.split_once('='));
    l.map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

/// Rend vrai si le démon tourne.
pub fn examiner(m: &Machine, r: &Reponses, erreurs: &[Entry], b: &mut Bilan) -> bool {
    let u = unite(m);
    let champ = |k: &str| u.get(k).map(String::as_str).unwrap_or("");
    let relances: u64 = champ("NRestarts").parse().unwrap_or(0);
    let pid = champ("MainPID");
    let statut = match &r.statut {
        Ok(s) => s,
        Err(Muet::Interdit) => {
            b.non_vu(Demon, "ce compte n'a pas le droit d'interroger Ruche");
            return true;
        }
        Err(e) => {
            b.constats.push(muet(m, e, &champ, relances, erreurs));
            return *e != Muet::Absent;
        }
    };
    let verrou = statut["verrouille"] == true;
    let etat = if verrou {
        "verrouillé"
    } else {
        "déverrouillé"
    };
    b.bien(
        Demon,
        format!("en marche, {etat}, réponse en {} ms", r.delai.as_millis()),
    );
    if verrou {
        b.constats.push(
            Constat::new("R1611", Demon, "Ruche est verrouillé")
                .detail("C'est normal après un démarrage de la machine ou un arrêt de Ruche. Ce qui tournait continue, mais les secrets sont fermés. Après un démarrage de la machine, les sites ne répondent pas en HTTPS.")
                .remede("`sudo ruche unlock`, avec 2 parts de la clé maître ; si la machine est reliée à d'autres, celles de la machine qui a créé le cluster, ou du dernier `ruche rekey`"),
        );
    }
    if statut["entree"] == true {
        b.bien(Demon, "`ruche-entree` relié, il reçoit les visiteurs");
    }
    if statut["entree"] == false {
        b.constats.push(
            Constat::new("R1615", Demon, "l'entrée des visiteurs ne répond pas")
                .detail("Ruche fonctionne, mais le service `ruche-entree`, qui reçoit les visiteurs, n'est pas relié à lui.")
                .remede("`sudo systemctl restart ruche-entree` ; la raison est dans `sudo journalctl -u ruche-entree`"),
        );
    }
    let remplace = std::fs::read_link(m.chemin(&format!("/proc/{pid}/exe")))
        .is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"));
    if remplace {
        b.constats.push(
            Constat::new("W1612", Demon, "Ruche a été mis à jour, mais l'ancien tourne encore")
                .remede("`sudo systemctl restart ruche`, puis `sudo ruche unlock` s'il revient verrouillé ; les conteneurs continuent"),
        );
    }
    let marche = m.lire("/proc/uptime").and_then(|u| {
        let u: f64 = u.split(' ').next()?.parse().ok()?;
        let depuis: u64 = champ("ActiveEnterTimestampMonotonic").parse().ok()?;
        Some((u as u64).saturating_sub(depuis / 1_000_000))
    });
    if relances >= 3 && marche.is_some_and(|s| s < 3600) {
        let c = Constat::new("W1613", Demon, "Ruche redémarre souvent").detail(format!(
            "{relances} arrêts anormaux ; il tourne depuis {}.",
            duree(marche.unwrap_or(0))
        ));
        b.constats.push(
            dernieres(m, c, erreurs).remede("la raison est dans `sudo ruche logs --niveau erreur`"),
        );
    }
    true
}

/// Les erreurs du jour les plus récentes.
fn dernieres(m: &Machine, mut c: Constat, erreurs: &[Entry]) -> Constat {
    let recent = |e: &&Entry| m.maintenant().saturating_sub(e.at_ms / 1000) < JOUR;
    for e in erreurs.iter().rev().filter(recent).take(2) {
        let il_y_a = duree(m.maintenant().saturating_sub(e.at_ms / 1000));
        let l = e.text.lines().next().unwrap_or("");
        c = c.detail(format!("Il y a {il_y_a} : {l}"));
    }
    c
}

fn muet<'a>(
    m: &Machine,
    e: &Muet,
    champ: &dyn Fn(&str) -> &'a str,
    relances: u64,
    erreurs: &[Entry],
) -> Constat {
    let c = |t: &str| Constat::new("R1610", Demon, t);
    if *e == Muet::Fige {
        let pid = champ("MainPID");
        let etat = m.lire(&format!("/proc/{pid}/stat")).unwrap_or_default();
        // `12 (ruche) D 1 …`
        let bloque = etat
            .rsplit_once(") ")
            .is_some_and(|(_, r)| r.starts_with('D'));
        let c = c("Ruche ne répond plus").detail(format!(
            "Il a pris l'appel, puis rien en {} s.",
            DELAI.as_secs()
        ));
        return match bloque {
            true => c
                .detail("Il attend une réponse du disque : c'est lui la cause.")
                .remede("si le disque ne revient pas, redémarrez la machine"),
            false => dernieres(m, c, erreurs)
                .remede("`sudo systemctl restart ruche`, puis `sudo ruche unlock` s'il revient verrouillé ; les conteneurs continuent"),
        };
    }
    if let Muet::Autre(e) = e {
        return c("Ruche répond mal")
            .detail(e.clone())
            .remede("`sudo ruche logs`");
    }
    let installe = m.chemin("/etc/systemd/system/ruche.service").exists();
    match (champ("LoadState"), champ("ActiveState")) {
        // Sans systemd qui réponde, son unité le dit.
        (e, _) if e == "not-found" || (e.is_empty() && !installe) => {
            c("Ruche n'est pas installé sur cette machine")
                .remede("https://github.com/sicDANGBE/ruche/blob/main/docs/guide-installation.md")
        }
        (_, "active") if m.chemin("/var/lib/ruche/premier-admin").exists() => {
            c("Ruche attend sa clé maître").remede(
                "depuis votre poste : `ruche --sur <machine> init` ; `sudo ruche install` redonne les commandes",
            )
        }
        (_, "active" | "activating") if relances > 0 => {
            let c = c("Ruche s'arrête dès qu'il démarre").detail(format!(
                "{} par systemd.",
                nombre(relances as usize, "relance", "relances")
            ));
            dernieres(m, c, erreurs).remede("la raison est dans `sudo ruche logs --niveau erreur`")
        }
        (_, "active" | "activating") => {
            c("Ruche démarre").remede("relancez `ruche doctor` dans une minute")
        }
        _ => {
            let mut c = c("Ruche est arrêté");
            if !["", "success"].contains(&champ("Result")) {
                c = c.detail(format!(
                    "Fin anormale, d'après systemd : {}.",
                    champ("Result")
                ));
            }
            dernieres(m, c, erreurs)
                .detail(match m.lancer("systemctl", &["is-active", "ruche-entree.service"]) {
                    Ok(r) if r.texte.trim() == "active" => {
                        "Les conteneurs déjà lancés continuent, sans surveillance, et `ruche-entree` sert toujours leurs sites."
                    }
                    _ => "Les conteneurs déjà lancés continuent, sans surveillance.",
                })
                .remede("`sudo systemctl start ruche`, puis `sudo ruche unlock`")
        }
    }
}

fn texte(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// Une erreur d'écriture ou de lecture, telle que le noyau la nomme.
fn du_disque(message: &str) -> bool {
    // EIO, ENOSPC, EROFS
    ["os error 5)", "os error 28)", "os error 30)"]
        .iter()
        .any(|e| message.contains(e))
}

/// Ce qu'un service qui marche a quand même à dire : son volume, ou ses copies.
fn reserve(nom: &str, dite: &str) -> Constat {
    if dite.starts_with("volume `") {
        return Constat::new("W1620", Services, format!("{nom} : {dite}")).remede(
            "augmentez `size` dans son fichier, puis `ruche apply` ; le service est relancé",
        );
    }
    // Le titre nomme l'alerte : court. La suite dit déjà quoi faire.
    let (titre, suite) = dite.split_once(" ; ").unwrap_or((dite, ""));
    let mut c = Constat::new("W1620", Services, format!("{nom} : {titre}"));
    if !suite.is_empty() {
        c = c.detail(format!("{suite}."));
    }
    c.remede("voyez ses copies : `ruche sauvegarde`")
}

pub fn services(statut: &Value, b: &mut Bilan) {
    let tous = statut["services"].as_array().map(Vec::as_slice);
    let mut prets = 0;
    let mut sans_quota = Vec::new();
    let mut sans_debit = None;
    for s in tous.unwrap_or_default() {
        if !s["arrete"].is_null() {
            continue;
        }
        let (ns, n) = (texte(&s["namespace"]), texte(&s["nom"]));
        let nom = format!("{ns}/{n}");
        for a in s["avertissements"].as_array().into_iter().flatten() {
            let a = texte(a);
            if a.contains("taille non imposée") {
                if !sans_quota.contains(&nom) {
                    sans_quota.push(nom.clone());
                }
                continue;
            }
            // Un choix, pas une panne : `ruche status` et `ruche sauvegarde` le disent.
            if a.starts_with("aucune sauvegarde") {
                continue;
            }
            if let Some(pourquoi) = a.strip_prefix("débit du disque non imposé : ") {
                sans_debit = Some(pourquoi.to_owned());
                continue;
            }
            b.constats.push(reserve(&nom, a));
        }
        let message = s["message"].as_str();
        let pretes = s["pretes"].as_u64().unwrap_or(0);
        let pret = pretes > 0;
        if pret && message.is_none() {
            let copies = s["copies"].as_u64().unwrap_or(1);
            if pretes >= copies {
                prets += 1;
                continue;
            }
            // Le compte change : il reste hors du titre, qui nomme l'alerte.
            let sur = nombre(pretes as usize, "copie prête", "copies prêtes");
            b.constats.push(
                Constat::new(
                    "W1620",
                    Services,
                    format!("{nom} marche, mais pas avec toutes ses copies"),
                )
                .detail(format!("{sur} sur {copies}."))
                .remede(format!(
                    "pendant une mise à jour, attendez une minute ; sinon : `ruche logs {n} -n {ns}`"
                )),
            );
            continue;
        }
        // Une cause déjà trouvée l'explique : la dire une fois.
        let cause = b.constats.iter_mut().find(|c| {
            c.gravite == Gravite::Probleme
                && match c.theme {
                    Theme::Disque => message.is_some_and(du_disque),
                    Theme::Demon => c.code == "R1611" && !pret,
                    _ => false,
                }
        });
        if let Some(c) = cause {
            c.suites.push(format!("{nom} ne démarre pas"));
            continue;
        }
        let (code, titre) = match (pret, message) {
            (true, _) => (
                "W1620",
                format!("{nom} tourne, mais pas avec sa dernière version"),
            ),
            (false, Some(_)) => ("R1620", format!("{nom} ne marche pas")),
            (false, None) => ("W1620", format!("{nom} n'est pas encore prêt")),
        };
        let mut c = Constat::new(code, Services, titre);
        c.details = message
            .into_iter()
            .flat_map(str::lines)
            .map(str::to_owned)
            .collect();
        b.constats.push(match message {
            Some(_) => c.remede(format!("ce qu'il a écrit : `ruche logs {n} -n {ns}`")),
            None => c.remede(format!(
                "s'il vient d'être lancé, attendez une minute ; sinon : `ruche logs {n} -n {ns}`"
            )),
        });
    }
    if !sans_quota.is_empty() {
        b.constats.push(
            Constat::new("W1608", Theme::Disque, "la taille des volumes n'est pas imposée")
                .detail(format!("Un volume peut remplir tout l'espace de Ruche : {}.", sans_quota.join(", ")))
                .detail("Le disque de Ruche a été préparé sans quotas, ou ce noyau n'a pas le module quota_v2 (sur Ubuntu : paquet linux-generic, puis redémarrage).")
                .remede("suivez « Limiter la taille des volumes » dans docs/guide-installation.md ; les services s'arrêtent un moment"),
        );
    }
    if let Some(pourquoi) = sans_debit {
        b.constats.push(
            Constat::new("W1609", Theme::Disque, "le débit du disque n'est pas limité")
                .detail(format!("Une équipe a un `debit_disque`, mais {pourquoi}."))
                .detail("Elle peut ralentir le disque de toutes les autres.")
                .remede("il faut un noyau avec le contrôleur `io` des cgroups, et des données sur un disque, un volume LVM ou un fichier ; sinon retirez `debit_disque` de `[quota]`"),
        );
    }
    if prets > 0 {
        b.bien(Services, nombre(prets, "service prêt", "services prêts"));
    }
}

/// Copies de cette machine, telles que `ruche sauvegarde` les juge.
pub fn copies(statut: &Value, b: &mut Bilan) {
    for p in statut["copies"].as_array().into_iter().flatten() {
        let code = match texte(&p["code"]) {
            "R1680" => "R1680",
            "W1681" => "W1681",
            "W1682" => "W1682",
            "W1683" => "W1683",
            "W1684" => "W1684",
            "W1685" => "W1685",
            "R1687" => "R1687",
            "W1688" => "W1688",
            "W1689" => "W1689",
            "W1690" => "W1690",
            "W1691" => "W1691",
            // D'un Ruche plus récent que cette commande : `ruche sauvegarde` le dit aussi.
            _ => continue,
        };
        let c = Constat::new(code, Services, texte(&p["titre"]));
        let detail = format!("{}.", texte(&p["detail"]));
        b.constats
            .push(c.detail(detail).remede(texte(&p["remede"])));
    }
}

/// Équipes presque au bout de leur mémoire, et celles qui n'ont pas de limite
/// alors que d'autres en ont une.
pub fn quotas(statut: &Value, namespaces: Option<&Value>, b: &mut Bilan) {
    for q in statut["quotas"].as_array().into_iter().flatten() {
        let nom = texte(&q["namespace"]);
        let lire = |c: &str| human(q[c].as_u64().unwrap_or(0));
        let titre = format!(
            "{nom} arrive au bout de son quota ({})",
            texte(&q["ressource"])
        );
        b.constats.push(
            Constat::new("W1670", Services, titre)
                .detail(format!(
                    "{} promis sur {} : le prochain envoi peut être refusé.",
                    lire("promis"),
                    lire("accorde")
                ))
                .remede(format!(
                    "qui prend quoi : `ruche quota {nom}` ; baissez `memory` ou `size` d'un service, ou augmentez `[quota]`"
                )),
        );
    }
    let tous = namespaces.and_then(Value::as_array).into_iter().flatten();
    let equipes = tous.map(|n| &n["objet"]["Namespace"]);
    let equipes: Vec<_> = equipes.filter(|n| n["parent"] == "plateforme").collect();
    for (champ, quoi) in [
        ("memory", "de mémoire"),
        ("cpu", "de processeur"),
        ("debit_disque", "de débit du disque"),
    ] {
        let (avec, sans): (Vec<_>, Vec<_>) = equipes
            .iter()
            .copied()
            .partition(|n: &&Value| n["quota"][champ].is_u64());
        if avec.is_empty() || sans.is_empty() {
            continue;
        }
        let noms: Vec<_> = sans.iter().map(|n| texte(&n["path"])).collect();
        b.constats.push(
            Constat::new(
                "W1671",
                Services,
                format!("des équipes n'ont pas de limite {quoi}"),
            )
            .detail(format!(
                "D'autres en ont une, mais celles-ci peuvent prendre toute la machine : {}.",
                noms.join(", ")
            ))
            .remede(format!(
                "donnez-leur `{champ}` dans `[quota]` : `ruche explain namespace.quota`"
            )),
        );
    }
}

pub fn certificats(sante: &Value, maintenant: u64, b: &mut Bilan) {
    let tous = sante["certificats"].as_array().map(Vec::as_slice);
    let mut bons: Vec<u64> = Vec::new();
    for c in tous.unwrap_or_default() {
        let hote = texte(&c["hote"]);
        let expire = c["expire"].as_u64();
        let reste = expire.map(|e| e.saturating_sub(maintenant));
        let erreur = c["erreur"].as_str();
        let (code, titre) = match (reste, erreur) {
            (Some(0), _) => ("R1640", format!("{hote} : certificat expiré")),
            (None, Some(_)) => (
                "R1640",
                format!("{hote} : Let's Encrypt refuse le certificat"),
            ),
            (Some(r), Some(_)) => (
                "W1640",
                format!("{hote} : renouvellement refusé, il reste {}", duree(r)),
            ),
            (Some(r), None) => {
                bons.push(r);
                continue;
            }
            (None, None) => {
                b.bien(Certificats, format!("{hote} : première demande en cours"));
                continue;
            }
        };
        let mut k = Constat::new(code, Certificats, titre);
        k.details = erreur
            .into_iter()
            .flat_map(str::lines)
            .map(str::to_owned)
            .collect();
        if let Some(t) = c["prochain_essai"].as_u64() {
            k = k.detail(format!(
                "Prochain essai dans {}.",
                duree(t.saturating_sub(maintenant))
            ));
        }
        b.constats.push(
            k.remede(format!("vérifiez que le nom {hote} mène à cette machine, et que le port 443 lui arrive d'Internet (box, hébergeur, pare-feu)")),
        );
    }
    if let Some(premier) = bons.iter().min() {
        b.bien(
            Certificats,
            format!(
                "{}, le premier expire dans {}",
                nombre(bons.len(), "valide", "valides"),
                duree(*premier)
            ),
        );
    }
}

/// `sauvegarde` : ce que `/v1/status` en dit, nul si tout va bien.
pub fn machines(v: &Value, sauvegarde: &Value, b: &mut Bilan) {
    if let Some(s) = sauvegarde["depuis"].as_u64() {
        let absentes = sauvegarde["absentes"].as_array();
        let absentes: Vec<_> = absentes.into_iter().flatten().map(texte).collect();
        let mut c = Constat::new(
            "R1661",
            Machines,
            format!("cette machine est en sauvegarde depuis {}", duree(s)),
        )
        .detail("Elle ne trouve pas de maître. Ses services continuent, mais rien d'autre ne peut changer.");
        if !absentes.is_empty() {
            c = c.detail(format!("Elle ne joint pas : {}.", absentes.join(", ")));
        }
        b.constats.push(
            c.remede(
                "rallumez les autres machines, ou rétablissez leur réseau : elle reprend seule",
            )
            .remede("si elles sont perdues pour de bon : `sudo ruche node sauver`"),
        );
    }
    let toutes = v["noeuds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ici = toutes.iter().find(|n| n["ici"] == true);
    let version = ici.map_or("", |n| texte(&n["version"]));
    let mut presentes = 0;
    let ecart = |n: &Value| {
        let v = texte(&n["version"]);
        !v.is_empty() && !version.is_empty() && v != version
    };
    for n in toutes {
        // Deux versions différentes l'expliquent déjà.
        if ecart(n) && n["presente"] == true {
            continue;
        }
        if let Some(souci) = n["souci"].as_str() {
            b.constats.push(
                Constat::new(
                    "W1661",
                    Machines,
                    format!("la copie des réglages de {} ne va pas", texte(&n["nom"])),
                )
                .detail(souci)
                .remede("`ruche node` montre l'état de chaque copie"),
            );
        }
    }
    for n in toutes.iter().filter(|n| n["ici"] != true) {
        let nom = texte(&n["nom"]);
        if let Some(r) = n["refus"].as_str() {
            b.constats.push(
                Constat::new("R1660", Machines, format!("{nom} refuse le lien"))
                    .detail(r)
                    .remede("voir « En cas de problème » dans docs/guide-cluster.md"),
            );
        } else if n["presente"] != true {
            let depuis = n["vue_il_y_a"].as_u64();
            let depuis = depuis.map_or(String::new(), |s| format!(" depuis {}", duree(s)));
            b.constats.push(
                Constat::new("W1660", Machines, format!("{nom} est absent{depuis}"))
                    .detail("Éteinte, ou aucune des deux machines ne joint l'autre.")
                    .remede(format!(
                        "si {nom} est allumée : `sudo ruche doctor` sur elle, et son port 443"
                    )),
            );
        } else {
            presentes += 1;
            if ecart(n) {
                let sienne = texte(&n["version"]);
                let mut c = Constat::new(
                    "W1660",
                    Machines,
                    format!("{nom} a une autre version de Ruche"),
                )
                .detail(format!("{sienne} là-bas, {version} ici."));
                if let Some(souci) = n["souci"].as_str() {
                    c = c.detail(format!(
                        "Sa copie des réglages attend la mise à jour : {souci}."
                    ));
                }
                b.constats
                    .push(c.remede("`ruche node plan` donne l'ordre des mises à jour"));
            }
        }
    }
    if presentes > 0 {
        b.bien(
            Machines,
            nombre(presentes, "machine reliée", "machines reliées"),
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const UNITE: &str = "systemctl show ruche.service --property=LoadState,ActiveState,NRestarts,Result,MainPID,ActiveEnterTimestampMonotonic";

    fn reponses(statut: Result<Value, Muet>) -> Reponses {
        Reponses {
            statut,
            delai: Duration::from_millis(4),
            sante: None,
            noeuds: None,
            namespaces: None,
        }
    }

    fn demon(unite: &str, statut: Result<Value, Muet>, erreurs: &[Entry]) -> Bilan {
        let d = tempfile::tempdir().unwrap();
        let mut m = Machine::fausse(d.path());
        m.repond(UNITE, Ok(unite));
        let p = d.path().join("proc/12");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("stat"), "12 (ruche) D 1 1").unwrap();
        std::os::unix::fs::symlink("/usr/local/bin/ruche (deleted)", p.join("exe")).unwrap();
        std::fs::write(d.path().join("proc/uptime"), "5000.12 1.0").unwrap();
        let mut b = Bilan::default();
        examiner(&m, &reponses(statut), erreurs, &mut b);
        b
    }

    fn codes(b: &Bilan) -> Vec<&str> {
        b.constats.iter().map(|c| c.code).collect()
    }

    fn service(nom: &str, pretes: u64, message: Option<&str>) -> Value {
        json!({ "namespace": "perso", "nom": nom, "pretes": pretes, "message": message,
                "arrete": null, "avertissements": [] })
    }

    #[test]
    fn silent_daemon_says_why() {
        let erreur = Entry {
            at_ms: Machine::default().maintenant() * 1000 - 90_000,
            level: ruche_journal::Level::Error,
            text: "clé maître absente".into(),
        };
        let un = std::slice::from_ref(&erreur);
        for (unite, muet, attendu) in [
            ("LoadState=not-found", Muet::Absent, "pas installé"),
            (
                "LoadState=loaded\nActiveState=inactive\nResult=success",
                Muet::Absent,
                "est arrêté",
            ),
            (
                "LoadState=loaded\nActiveState=activating\nNRestarts=9",
                Muet::Absent,
                "dès qu'il démarre",
            ),
            (
                "LoadState=loaded\nActiveState=active\nMainPID=99",
                Muet::Fige,
                "ne répond plus",
            ),
        ] {
            let b = demon(unite, Err(muet), un);
            assert_eq!(codes(&b), ["R1610"], "{b:?}");
            let c = &b.constats[0];
            assert!(c.titre.contains(attendu), "{c:?}");
            assert!(!c.remede.is_empty(), "{c:?}");
            let cite = c
                .details
                .iter()
                .any(|d| d == "Il y a 1 min : clé maître absente");
            assert_eq!(cite, attendu != "pas installé", "{c:?}");
        }
        // Bloqué sur le disque : redémarrer le démon n'y changerait rien.
        let b = demon("MainPID=12", Err(Muet::Fige), &[]);
        assert!(
            b.constats[0].remede[0].contains("redémarrez la machine"),
            "{b:?}"
        );
        let b = demon("", Err(Muet::Interdit), &[]);
        assert!(b.constats.is_empty() && b.non_vus.len() == 1);
    }

    #[test]
    fn replaced_binary_and_restart_loop() {
        let ok = || Ok(json!({ "verrouille": false }));
        assert_eq!(codes(&demon("MainPID=12", ok(), &[])), ["W1612"]);
        let seul = Ok(json!({ "verrouille": false, "entree": false }));
        assert_eq!(codes(&demon("MainPID=9", seul, &[])), ["R1615"]);
        let u = "MainPID=9\nNRestarts=4\nActiveEnterTimestampMonotonic=4900000000";
        assert_eq!(codes(&demon(u, ok(), &[])), ["W1613"]);
        // Il tient depuis plus d'une heure : de l'histoire ancienne.
        let u = "MainPID=9\nNRestarts=4\nActiveEnterTimestampMonotonic=1000000";
        assert!(codes(&demon(u, ok(), &[])).is_empty());
    }

    #[test]
    fn teams_without_quota_are_named_only_if_another_has_one() {
        let ns = |parent: &str, nom: &str, quota: Value| json!({ "objet": { "Namespace": { "parent": parent, "path": nom, "quota": quota } } });
        let codes = |statut: Value, n: Value| {
            let mut b = Bilan::default();
            quotas(&statut, Some(&n), &mut b);
            let c = b.constats.iter().map(|c| (c.code, c.details.join(" ")));
            c.collect::<Vec<_>>()
        };
        let sans = json!([
            ns("plateforme", "a", Value::Null),
            ns("plateforme", "b", Value::Null)
        ]);
        assert!(codes(json!({}), sans).is_empty());
        let mixte = json!([
            ns("plateforme", "a", json!({ "memory": 1 })),
            ns("a", "a/projet", Value::Null),
            ns("plateforme", "b", Value::Null)
        ]);
        let c = codes(json!({}), mixte);
        assert_eq!(c.len(), 1);
        assert!(c[0].0 == "W1671" && c[0].1.ends_with(": b."), "{c:?}");
        let part = json!([
            ns("plateforme", "a", json!({ "cpu": 4000 })),
            ns(
                "plateforme",
                "b",
                json!({ "cpu": 1000, "debit_disque": 1 << 20 })
            )
        ]);
        let c = codes(json!({}), part);
        assert_eq!(c.len(), 1);
        assert!(c[0].0 == "W1671" && c[0].1.ends_with(": a."), "{c:?}");
        let plein = json!({ "quotas": [{ "namespace": "a", "ressource": "disque", "promis": 9u64 << 30, "accorde": 10u64 << 30 }] });
        let c = codes(plein, json!([]));
        assert!(
            c[0].0 == "W1670" && c[0].1.contains("9 Gio promis sur 10 Gio"),
            "{c:?}"
        );
    }

    #[test]
    fn a_disk_rate_left_to_itself_is_said_once() {
        let mut s = service("web", 1, None);
        s["avertissements"] = json!(["débit du disque non imposé : ce noyau n'a pas `io`"]);
        let mut b = Bilan::default();
        services(&json!({ "services": [s.clone(), s] }), &mut b);
        assert_eq!(codes(&b), ["W1609"], "{b:?}");
        assert!(b.constats[0].details[0].contains("n'a pas `io`"), "{b:?}");
    }

    #[test]
    fn locked_ruche_explains_waiting_services() {
        let mut b = demon("", Ok(json!({ "verrouille": true })), &[]);
        let attend = Some("en attente : ruche verrouillé (lancez `ruche unlock`)");
        services(
            &json!({ "services": [service("web", 0, attend), service("db", 1, None)] }),
            &mut b,
        );
        assert_eq!(codes(&b), ["R1611"]);
        assert_eq!(b.constats[0].suites, ["perso/web ne démarre pas"]);
    }

    #[test]
    fn a_missing_copy_is_said() {
        let vu = |pretes: u64| {
            let mut b = Bilan::default();
            let mut s = service("web", pretes, None);
            s["copies"] = json!(2);
            services(&json!({ "services": [s] }), &mut b);
            b
        };
        assert!(codes(&vu(2)).is_empty());
        let b = vu(1);
        assert_eq!(codes(&b), ["W1620"]);
        assert_eq!(b.constats[0].details, ["1 copie prête sur 2."]);
        assert!(b.constats[0].titre.contains("ses copies"), "{b:?}");
    }

    #[test]
    fn a_linked_machine_only_names_its_own_services() {
        let mut ailleurs = service("web", 0, None);
        // Son état est connu : l'autre machine le dit.
        ailleurs["machine"] = json!("pc");
        let mut ici = service("db", 0, Some("attend"));
        ici["machine"] = json!("dsm01");
        let v = json!({ "services": [ailleurs, ici] });
        let noms = |noeuds: &[&str]| {
            let l: Vec<_> = noeuds
                .iter()
                .map(|n| json!({ "nom": n, "ici": *n == "dsm01" }))
                .collect();
            let mut v = v.clone();
            d_ici(&mut v, &json!({ "noeuds": l }));
            v["services"].as_array().unwrap().len()
        };
        assert_eq!(noms(&["dsm01", "pc"]), 1);
        // Un service qui part tourne encore ici.
        let mut part = service("web", 0, None);
        (part["machine"], part["quitte"]) = (json!("pc"), json!("dsm01"));
        let mut v = json!({ "services": [part] });
        d_ici(
            &mut v,
            &json!({ "noeuds": [{ "nom": "dsm01", "ici": true }, { "nom": "pc" }] }),
        );
        assert_eq!(v["services"].as_array().unwrap().len(), 1);
        // Seule, un service qu'elle ne prend pas en charge est un problème.
        assert_eq!((noms(&["pc"]), noms(&[])), (2, 2));
    }

    #[test]
    fn services_blocked_by_the_disk_hang_under_it() {
        let mut b = Bilan::default();
        b.constats
            .push(Constat::new("R1601", Theme::Disque, "disque"));
        let eio = Some("error[R0602]: état : Input/output error (os error 5)");
        let v = json!({ "services": [
            service("db", 0, eio),
            service("web", 0, Some("secret « a » absent")),
        ] });
        services(&v, &mut b);
        assert_eq!(codes(&b), ["R1601", "R1620"], "{b:?}");
        assert_eq!(b.constats[0].suites, ["perso/db ne démarre pas"]);
        // Sans cause connue, l'erreur du service se montre.
        let mut b = Bilan::default();
        services(&json!({ "services": [service("db", 0, eio)] }), &mut b);
        assert_eq!(codes(&b), ["R1620"]);
    }

    #[test]
    fn stopped_old_and_starting_services() {
        let mut arrete = service("a", 0, None);
        arrete["arrete"] = json!("uid:0");
        let mut plein = service("p", 1, None);
        plein["avertissements"] = json!(["volume `data` presque plein : 9 Gio sur 10 Gio"]);
        let mut sans = service("q", 1, None);
        sans["avertissements"] = json!([
            "volume `a` : taille non imposée, le disque de Ruche n'a pas de quotas",
            "volume `b` : taille non imposée, le disque de Ruche n'a pas de quotas",
            "aucune sauvegarde : ses données ne sont copiées nulle part"
        ]);
        let v = json!({ "services": [
            arrete, plein, sans, service("n", 0, None), service("v", 1, Some("échec")),
        ] });
        let mut b = Bilan::default();
        services(&v, &mut b);
        assert_eq!(codes(&b), ["W1620", "W1620", "W1620", "W1608"], "{b:?}");
        assert!(b.constats[3].details[0].ends_with(": perso/q."), "{b:?}");
        assert_eq!(b.bien, [(Services, "2 services prêts".into())]);
    }

    /// Une copie qui rétrécit ne se règle pas avec un volume plus grand.
    #[test]
    fn a_backup_warning_never_advises_a_bigger_volume() {
        let mut s = service("db", 1, None);
        s["avertissements"] = json!([
            "sa copie sur « usb » est passée de 9 Gio à 1 Gio : ses vieilles copies ne sont plus effacées ; si c'est voulu : `ruche sauvegarde accepter db -n perso`",
            "pas sauvegardé : « ionos » est un témoin, sans clé de copie ; ses données ne sont copiées nulle part",
        ]);
        let mut b = Bilan::default();
        services(&json!({ "services": [s] }), &mut b);
        assert_eq!(codes(&b), ["W1620", "W1620"], "{b:?}");
        for c in &b.constats {
            assert!(!format!("{c:?}").contains("size"), "{c:?}");
            assert!(format!("{c:?}").contains("`ruche sauvegarde`"), "{c:?}");
            assert!(!c.titre.contains(" ; "), "{c:?}");
        }
        assert!(b.constats[0].details[0].contains("accepter db -n perso"));
    }

    #[test]
    fn backup_problems_come_from_the_daemon() {
        let p = |code: &str, dit: bool| json!({ "code": code, "titre": "t", "detail": "d", "remede": "r", "dit": dit });
        let v = json!({ "copies": [p("R1680", false), p("W1682", true), p("W1699", false)] });
        let mut b = Bilan::default();
        copies(&v, &mut b);
        assert_eq!(codes(&b), ["R1680", "W1682"], "{b:?}");
        assert_eq!((b.constats[0].details[0].as_str()), "d.");
        assert_eq!(b.constats[0].remede, ["r"]);
        // Un Ruche plus ancien n'en dit rien.
        copies(&json!({}), &mut b);
        assert_eq!(b.constats.len(), 2);
    }

    #[test]
    fn refused_certificate_gives_reason_and_next_try() {
        let v = json!({ "certificats": [
            { "hote": "a.test", "expire": 1000 + 41 * JOUR },
            { "hote": "b.test", "erreur": "error[R0721]: connexion refusée", "prochain_essai": 1240 },
            { "hote": "c.test", "expire": 1000 + 5 * JOUR, "erreur": "x" },
            { "hote": "d.test", "expire": 900 },
            { "hote": "e.test" },
        ] });
        let mut b = Bilan::default();
        certificats(&v, 1000, &mut b);
        assert_eq!(codes(&b), ["R1640", "W1640", "R1640"], "{b:?}");
        assert_eq!(
            b.constats[0].details,
            [
                "error[R0721]: connexion refusée",
                "Prochain essai dans 4 min."
            ]
        );
        assert!(b.bien.contains(&(
            Certificats,
            "1 valide, le premier expire dans 41 jours".into()
        )));
    }

    #[test]
    fn absent_machine_and_version_gap() {
        let v = json!({ "noeuds": [
            { "nom": "dsm01", "ici": true, "presente": true, "version": "0.3.0" },
            { "nom": "pc", "presente": false, "vue_il_y_a": 10_900 },
            { "nom": "ionos", "presente": true, "version": "0.2.0", "souci": "demande inconnue : 4" },
            { "nom": "x", "presente": false, "refus": "versions trop éloignées" },
        ] });
        let mut b = Bilan::default();
        machines(&v, &Value::Null, &mut b);
        assert_eq!(codes(&b), ["W1660", "W1660", "R1660"]);
        assert_eq!(b.constats[0].titre, "pc est absent depuis 3 h");
        assert!(b.constats[1].details[1].contains("demande inconnue"));
        machines(&json!({ "noeuds": [] }), &Value::Null, &mut b);
        assert_eq!(b.constats.len(), 3);
    }

    #[test]
    fn backup_mode_and_bad_copy() {
        let v = json!({ "noeuds": [
            { "nom": "ici", "ici": true, "presente": true, "souci": "à refaire" },
            { "nom": "pc", "presente": true },
        ] });
        let mut b = Bilan::default();
        machines(
            &v,
            &json!({ "depuis": 720, "absentes": ["vps", "pc"] }),
            &mut b,
        );
        assert_eq!(codes(&b), ["R1661", "W1661"]);
        assert_eq!(b.constats[0].details[1], "Elle ne joint pas : vps, pc.");
        assert!(b.constats[1].titre.contains("ici"), "{b:?}");
    }
}
