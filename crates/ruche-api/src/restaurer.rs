//! `ruche restaurer` (`POST /v1/restaurer/<namespace>/<service>`), et ce qu'on
//! lit des copies.
//!
//! Tout est inscrit avant d'agir : la demande avant de préparer quoi que ce soit,
//! l'accord avant d'échanger les volumes. L'audit garde qui, quelle copie, quel
//! disque et la fin ; jamais un nom de fichier, ni ce que la recharge affiche.

use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::header::{HeaderValue, UPGRADE};
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{Diagnostic, Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_debug::trame::{Decodeur, Trame, encode};
use ruche_state::{Registre, Store};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;

use crate::audit::unavailable;
use crate::load::switch;
use crate::sauvegarde::{
    Porteur, Restauration, nouveaux_ailleurs, pas_ici, sans_copie, vers_ailleurs,
};
use crate::server::{
    ApiContext, Body, Who, coded, commit, error, json_body, note, platform, read_json, verb_check,
};
use crate::services::{allowed, key};
use crate::session::{Live, PROTOCOL};

/// Rythme des contrôles : poste toujours là, droit toujours accordé.
const CHECK: Duration = Duration::from_secs(5);
const ACTION: &str = "restaurer";

/// Restaurer remplace des données : administrateur de la plateforme, comme pour
/// tout ce qui touche aux copies, et droit de modifier ce service.
fn permis(id: &Identity, k: &ObjectKey) -> Result<(), String> {
    let disques = ObjectKey {
        kind: Kind::Disque,
        namespace: platform(),
        name: k.name.clone(),
    };
    verb_check(id, Verb::Write, &disques)?;
    verb_check(id, Verb::Write, k)
}

async fn admis(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    k: &ObjectKey,
) -> Result<(), Response<Body>> {
    if let Err(r) = permis(id, k) {
        note(ctx, id, action, &k.to_string(), Outcome::Refus).await;
        return Err(error(StatusCode::FORBIDDEN, r, None));
    }
    allowed(ctx, id, Verb::Write, action, k).await
}

/// `GET /v1/sauvegarde` : où en sont les copies des services qu'on peut lire.
pub(crate) fn table(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    let mut lignes = ctx.sauvegardes.tableau();
    lignes.retain_mut(|l| {
        let nom = l["service"].as_str().unwrap_or_default();
        let (ns, nom) = nom.rsplit_once('/').unwrap_or_default();
        let (Ok(ns), Ok(nom)) = (ns.parse(), nom.parse()) else {
            return false;
        };
        let k = key(&ns, &nom);
        // Des noms de fichiers : pour qui peut déjà lister les copies.
        if permis(id, &k).is_err() && l["manques"].is_object() {
            l["manques"]["fichiers"] = json!([]);
        }
        // `ruche` n'est pas un projet : cette ligne est l'état de la machine.
        match ns.to_string() == "ruche" {
            true => permis(id, &k).is_ok(),
            false => verb_check(id, Verb::Read, &k).is_ok(),
        }
    });
    let problemes = match authorize(id, Verb::Read, Kind::Disque, &platform()) {
        Decision::Allow => ctx.sauvegardes.problemes(),
        Decision::Deny(_) => vec![],
    };
    // Qui lit tous les services d'un projet voit son essai.
    let mut projets = ctx.sauvegardes.projets();
    projets.retain(|p| {
        let ns = p["projet"].as_str().unwrap_or_default().parse();
        ns.is_ok_and(|ns| {
            let lu = authorize(id, Verb::Read, Kind::Service, &ns);
            matches!(lu, Decision::Allow)
        })
    });
    json_body(
        StatusCode::OK,
        json!({ "services": lignes, "projets": projets, "problemes": problemes }),
    )
}

/// `GET /v1/sauvegarde/copies/<namespace>/<service>`
pub(crate) async fn copies(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    let k = key(ns, name);
    if let Err(r) = admis(ctx, id, "sauvegarde-lister", &k).await {
        return r;
    }
    if let Some(r) = pas_ici(ctx, &k, "ruche sauvegarde lister") {
        return r;
    }
    let disques = ctx.sauvegardes.lister(&k).await;
    json_body(StatusCode::OK, json!({ "disques": disques }))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Demande {
    copie: Option<String>,
    depuis: Option<Name>,
    annuler: bool,
    renoncer: bool,
    avant: Option<u64>,
}

impl Demande {
    fn lire(v: Value) -> Result<Self, String> {
        if v.is_null() {
            return Ok(Demande::default());
        }
        let d: Demande = serde_json::from_value(v).map_err(|e| e.to_string())?;
        let numero = |c: &String| {
            (1..=64).contains(&c.len()) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        if !d.copie.iter().all(numero) {
            return Err(
                "`copie` : le début d'un numéro de copie, en chiffres et lettres de a à f".into(),
            );
        }
        let choix = d.copie.is_some() || d.depuis.is_some() || d.avant.is_some();
        if d.annuler && (choix || d.renoncer) {
            return Err("`annuler` va seul : il remet le volume d'avant".into());
        }
        if d.renoncer && choix {
            return Err("`renoncer` va seul : il n'attend plus les fichiers qui manquent".into());
        }
        Ok(d)
    }
}

/// `POST /v1/restaurer/<namespace>/<service>`
pub(crate) async fn open(
    ctx: &ApiContext,
    who: Who,
    ns: &NamespacePath,
    name: &Name,
    mut req: Request<Incoming>,
) -> Response<Body> {
    let id = who();
    let k = key(ns, name);
    if let Err(r) = admis(ctx, &id, ACTION, &k).await {
        return r;
    }
    if let Some(r) = pas_ici(ctx, &k, "ruche restaurer") {
        note(ctx, &id, ACTION, &k.to_string(), Outcome::Refus).await;
        return r;
    }
    if req.headers().get(UPGRADE).map(HeaderValue::as_bytes) != Some(PROTOCOL.as_bytes()) {
        return coded(
            StatusCode::UPGRADE_REQUIRED,
            "R1309",
            format!("cette route demande `Upgrade: {PROTOCOL}`"),
            Some("restaurez avec `ruche restaurer`"),
        );
    }
    let upgrade = hyper::upgrade::on(&mut req);
    let d = match read_json(req).await {
        Ok(v) => match Demande::lire(v) {
            Ok(d) => d,
            Err(e) => return error(StatusCode::BAD_REQUEST, e, None),
        },
        Err(r) => return r,
    };
    let r = Restauration {
        service: k,
        copie: d.copie,
        depuis: d.depuis,
        annuler: d.annuler,
        renoncer: d.renoncer,
        avant: d.avant,
    };
    let (reply, answer) = oneshot::channel();
    // Hors de cette requête : même si le poste part, la fin est inscrite.
    tokio::spawn(run(ctx.clone(), who, id, r, upgrade, reply));
    answer.await.unwrap_or_else(|_| {
        let msg = "restauration interrompue";
        error(StatusCode::INTERNAL_SERVER_ERROR, msg, None)
    })
}

/// Trace d'ouverture, relais, trace de fin.
async fn run(
    ctx: ApiContext,
    who: Who,
    id: Identity,
    r: Restauration,
    upgrade: OnUpgrade,
    reply: oneshot::Sender<Response<Body>>,
) {
    let k = r.service.clone();
    let cible = k.to_string();
    let details = json!({
        "copie": r.copie, "depuis": r.depuis, "annuler": r.annuler, "renoncer": r.renoncer,
        "avant": r.avant,
    });
    if let Err(e) = commit(&ctx, &id, ACTION, &cible, Outcome::Ok, Some(details)).await {
        let _ = reply.send(unavailable(&e));
        return;
    }
    let debut = Instant::now();
    let _ = reply.send(switch());
    let mut fin = Fin::default();
    match upgrade.await {
        Ok(io) => {
            let live = ctx.sauvegardes.clone().restaurer(r);
            let encore = || {
                let now = who();
                now.name == id.name && permis(&now, &k).is_ok()
            };
            relay(TokioIo::new(io), live, &ctx, &id, &cible, &encore, &mut fin).await;
        }
        Err(_) => fin.code = Some("R1730".into()),
    }
    let outcome = match fin.reussie {
        true => Outcome::Ok,
        false => Outcome::Erreur,
    };
    let details = json!({ "code": fin.code, "duree": debut.elapsed().as_secs() });
    if let Err(e) = commit(&ctx, &id, "restaurer-fin", &cible, outcome, Some(details)).await {
        ruche_journal::error!("{e} (restaurer-fin {cible}, {})", id.name);
    }
}

/// Ce qu'il reste d'une restauration.
#[derive(Default)]
pub(crate) struct Fin {
    /// Ce qui est demandé en ce moment à la personne, pour l'audit.
    proposition: Option<Value>,
    /// Code de l'erreur.
    pub(crate) code: Option<String>,
    pub(crate) reussie: bool,
}

impl Fin {
    fn noter(&mut self, donnees: &[u8]) {
        let v: Value = serde_json::from_slice(donnees).unwrap_or_default();
        if v["proposition"].is_string() {
            self.proposition = Some(match v["proposition"].as_str().unwrap_or_default() {
                "annuler" => json!({ "annuler": v["date"] }),
                "renoncer" => json!({ "renoncer": v["copie"], "fichiers": v["fichiers"],
                    "manquants": v["manquants_total"] }),
                _ => json!({
                    "copie": v["copie"],
                    "disque": v["disque"],
                    "complet": v["complet"],
                    "manquants": v["manquants_total"],
                }),
            });
        }
        if let Some(c) = v["code"].as_str() {
            self.code = Some(c.to_owned());
        }
    }
}

/// Relaie jusqu'à la clôture. Un poste perdu ou un droit retiré arrête tout avant
/// l'accord ; après, la restauration va au bout, et sa fin s'inscrit quand même.
pub(crate) async fn relay(
    io: impl AsyncRead + AsyncWrite,
    live: Live,
    ctx: &ApiContext,
    id: &Identity,
    cible: &str,
    encore: &(impl Fn() -> bool + Sync),
    fin: &mut Fin,
) {
    let Live { input, mut output } = live;
    let mut input = Some(input);
    let (mut rx, mut tx) = tokio::io::split(io);
    let (mut d, mut buf) = (Decodeur::default(), vec![0u8; 4096]);
    let mut check = tokio::time::interval(CHECK);
    let mut parti = false;
    loop {
        // Une trame à envoyer au poste, ou rien. Vers la restauration, jamais
        // d'attente : occupée à échanger, elle ne lit plus.
        let t = tokio::select! {
            t = output.recv() => match t {
                Some(t) => Some(t),
                None => return,
            },
            _ = check.tick() => {
                if !encore() {
                    input = None;
                }
                // Vide, elle ne s'affiche pas ; elle échoue si le poste est parti.
                Some(Trame::Avis(String::new()))
            }
            n = rx.read(&mut buf), if !parti => {
                match n {
                    Ok(n) if n > 0 => d.push(&buf[..n]),
                    _ => parti = true,
                }
                None
            }
        };
        if let Some(t) = t {
            if let Trame::Donnees(b) = &t {
                fin.noter(b);
            }
            // Un poste figé ne retient pas la suite.
            if !parti {
                let envoi = async {
                    tx.write_all(&encode(&t)).await?;
                    tx.flush().await
                };
                let envoi = tokio::time::timeout(CHECK, envoi).await;
                parti = !matches!(envoi, Ok(Ok(())));
            }
            if let Trame::Cloture { code, .. } = t {
                fin.reussie = code == 0;
                let _ = tokio::time::timeout(CHECK, tx.shutdown()).await;
                return;
            }
        }
        while !parti {
            match d.suivante() {
                Ok(None) => break,
                Ok(Some(Trame::Ligne(l))) if l == "oui" => {
                    // Un seul accord, pour ce qui a été montré.
                    let Some(p) = fin.proposition.take() else {
                        continue;
                    };
                    let inscrit = match encore() {
                        true => commit(ctx, id, "restaurer-accord", cible, Outcome::Ok, Some(p))
                            .await
                            .is_ok(),
                        false => false,
                    };
                    match &input {
                        Some(i) if inscrit => {
                            let _ = i.try_send(Trame::Ligne(l));
                        }
                        _ => input = None,
                    }
                }
                Ok(Some(Trame::Interruption)) => {
                    if let Some(i) = &input {
                        let _ = i.try_send(Trame::Interruption);
                    }
                }
                Ok(Some(_)) => {}
                Err(_) => parti = true,
            }
        }
        if parti {
            input = None;
        }
    }
}

/// Prévient quand le disque `o` change de place ou de part : sa machine n'en ouvre plus
/// rien aux autres tant que personne ne l'y a confirmé. `state` : avant ce changement.
pub(crate) fn a_confirmer(state: &Store, o: &Object) -> Option<Diagnostic> {
    let ancien = state.get(&o.key()).map(|v| &v.value);
    let (Object::Disque(d), Some(Object::Disque(avant))) = (o, ancien) else {
        return None;
    };
    let machine = d.lieu.machine()?;
    let meme = d.lieu == avant.lieu && d.part() == avant.part();
    let seule = Registre::lire(state).is_none_or(|r| r.machines.len() < 2);
    if meme || seule {
        return None;
    }
    let nom = &d.name;
    let texte = format!(
        "disque « {nom} » : les autres machines n'y copient plus tant que personne n'a confirmé sur « {machine} » son dossier et sa part"
    );
    let aide = format!("sur « {machine} » : `sudo ruche disque accepter {nom}`");
    Some(Diagnostic::warning("W0252", texte).help(aide))
}

/// Prévient quand un service commence à se copier chez une autre machine, entre ces deux
/// états : rien n'y part tant que personne ne l'y a accepté.
pub(crate) fn a_accepter(
    ctx: &ApiContext,
    avant: &Store,
    apres: &Store,
    s: &ServiceSpec,
) -> Vec<Diagnostic> {
    let (p_avant, p_apres) = (ctx.state.placement(avant), ctx.state.placement(apres));
    let neufs = nouveaux_ailleurs((avant, &p_avant), (apres, &p_apres), s).into_iter();
    let dits = neufs.map(|(disque, machine)| {
        let texte = format!(
            "`{}` : le disque « {disque} » est sur « {machine} », qui n'en ouvre rien aux autres machines tant que personne ne l'y a accepté",
            s.name
        );
        let aide = format!(
            "si ce n'est pas déjà fait, sur « {machine} » : `sudo ruche disque accepter {disque}`"
        );
        Diagnostic::warning("W0252", texte).help(aide)
    });
    dits.collect()
}

/// Prévient pour un service dont les données n'ont aucun disque où aller, ou pas
/// celui qu'il nomme, dans l'état `state`. Sa machine doit déjà être choisie.
pub(crate) fn unsaved(ctx: &ApiContext, state: &Store, s: &ServiceSpec) -> Vec<Diagnostic> {
    let placement = ctx.state.placement(state);
    let mut dits = vec![];
    if let Some(e) = sans_copie(state, &placement, s) {
        let aide = match Porteur::de(state, &placement, s).temoin {
            true => {
                "gardez les services à données sur une machine de confiance ; `ruche node` les montre"
            }
            false => {
                "déclarez un disque de sauvegarde sur la machine du service (`ruche explain disque`), avec `defaut = true` ou cité dans `[sauvegarde] vers`"
            }
        };
        dits.push(Diagnostic::warning("W0245", format!("`{}` : {e}", s.name)).help(aide));
    }
    if let Some((machine, loin)) = vers_ailleurs(state, &placement, s) {
        dits.extend(loin.into_iter().map(|(disque, la)| {
            let msg = format!(
                "`vers` : le disque « {disque} » est sur « {la} », qui n'est pas dans le cluster : `{}` n'y sera pas copié",
                s.name
            );
            let aide = format!(
                "citez un disque de « {machine} » ou d'une machine que `ruche node` montre ; `ruche disque` les montre"
            );
            Diagnostic::warning("W0248", msg).help(aide)
        }));
    }
    dits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_keeps_neither_file_names_nor_messages() {
        let mut fin = Fin::default();
        let p = json!({ "proposition": "restaurer", "copie": "ab", "disque": "coffre",
            "complet": false, "manquants_total": 1, "manquants": ["prive"] });
        fin.noter(p.to_string().as_bytes());
        fin.noter(br#"{"code":"R1729","erreur":"prive"}"#);
        fin.noter(b"illisible");
        assert_eq!(fin.code.as_deref(), Some("R1729"));
        let p = fin.proposition.unwrap().to_string();
        assert!(p.contains("coffre") && !p.contains("prive"), "{p}");
    }
}
