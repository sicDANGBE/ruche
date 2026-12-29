//! Volumes : où ils sont, ceux qu'un service a laissés, et les effacer.

use std::collections::BTreeMap;
use std::time::SystemTime;

use hyper::{Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Verb};
use ruche_config::{Kind, ObjectKey};
use ruche_core::{Name, NamespacePath};
use ruche_state::restes::{self, nom};
use ruche_state::{Applied, Command, Placement, Registre, Store, VolumeKey};
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::ensemble::{ESSAIS, attendre};
use crate::quota::{Refus, visible};
use crate::server::{ApiContext, Body, coded, error, json_body, note, record, verb_check};

/// `GET /v1/volumes[/<namespace>]` : ceux que l'appelant peut lire. Un volume
/// laissé dit depuis quand.
pub(crate) fn montrer(ctx: &ApiContext, id: &Identity, ns: Option<&str>) -> Response<Body> {
    let ns = match ns.map(str::parse::<NamespacePath>).transpose() {
        Ok(n) => n,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string(), None),
    };
    let etat = ctx.state.read();
    let registre = Registre::lire(&etat);
    let moi = moi(ctx, &etat);
    // Demandées une fois par machine.
    let mut places: BTreeMap<Option<u64>, BTreeMap<String, u64>> = BTreeMap::new();
    let mut ligne = |v: &VolumeKey, m: Option<u64>, taille: Option<u64>, depuis: Option<u64>| {
        let machine = m.and_then(|m| Some(registre.as_ref()?.numero(m)?.nom.to_string()));
        let siennes = places.entry(m).or_insert_with(|| match &machine {
            Some(n) if m != moi => ctx.noeuds.places(n),
            _ => ctx.operator.places(),
        });
        json!({
            "namespace": v.namespace.to_string(),
            "service": v.service.to_string(),
            "volume": v.volume.to_string(),
            "machine": machine,
            "taille": taille,
            "occupe": siennes.get(&nom(v)),
            "laisse": depuis,
            "effacement": depuis.is_some() && restes::en_effacement(&etat, m, v),
        })
    };
    let mut out: Vec<Value> = vec![];
    for s in etat.programmes(ns.as_ref()) {
        if !visible(id, &s.namespace) {
            continue;
        }
        let machine = registre.as_ref().and_then(|r| r.place(s.node.as_ref()));
        for (volume, spec) in &s.volumes {
            let v = VolumeKey {
                namespace: s.namespace.clone(),
                service: s.name.clone(),
                volume: volume.clone(),
            };
            out.push(ligne(&v, machine, spec.size.map(|t| t.0), None));
        }
    }
    let laisses = restes::restes(&etat, ns.as_ref()).into_iter();
    for (v, r) in laisses.filter(|(v, _)| visible(id, &v.namespace)) {
        let depuis = r.depuis.duration_since(SystemTime::UNIX_EPOCH);
        let depuis = depuis.map_or(0, |d| d.as_secs());
        let taille = Some(r.taille).filter(|t| *t > 0);
        out.push(ligne(&v, r.machine, taille, Some(depuis)));
    }
    json_body(StatusCode::OK, json!({ "volumes": out }))
}

/// Numéro de cette machine, dans un cluster.
fn moi(ctx: &ApiContext, etat: &Store) -> Option<u64> {
    match ctx.state.placement(etat) {
        Placement::Cluster { moi, .. } => Some(moi),
        _ => None,
    }
}

/// Refus d'effacer un volume qu'un service déclare.
pub fn declare(v: &VolumeKey) -> crate::NoeudError {
    let (ns, service, volume) = (&v.namespace, &v.service, &v.volume);
    crate::NoeudError::new(
        "R0837",
        format!(
            "volume `{volume}` encore déclaré par `{ns}/{service}`, même s'il est arrêté : rien n'est effacé"
        ),
        format!(
            "retirez-le de son fichier, ou supprimez-le : `ruche delete service {service} -n {ns}`"
        ),
    )
}

/// L'autre machine n'a pas répondu à temps.
pub fn inconnu(machine: &str) -> crate::NoeudError {
    crate::NoeudError::new(
        "R0842",
        format!("{machine} n'a pas répondu à temps : on ne sait pas si le volume est effacé"),
        "relancez la même commande pour le confirmer ; d'ici là, aucun service ne peut le reprendre",
    )
}

/// Le reste à effacer : sa machine, par numéro et par nom si ce n'est pas
/// celle-ci.
type Ou = (Option<u64>, Option<String>);

fn trouver(
    ctx: &ApiContext,
    etat: &Store,
    v: &VolumeKey,
    voulue: Option<&str>,
) -> Result<Ou, Response<Body>> {
    let registre = Registre::lire(etat);
    let moi = moi(ctx, etat);
    let voulue = match voulue {
        Some(n) => {
            let m = registre.as_ref().and_then(|r| r.nommee(n));
            let Some(m) = m else {
                let msg = format!("machine `{n}` inconnue");
                let aide = "leurs noms : `ruche node`";
                return Err(coded(StatusCode::NOT_FOUND, "R1526", msg, Some(aide)));
            };
            Some(m.id)
        }
        None => None,
    };
    let siens = restes::restes(etat, Some(&v.namespace)).into_iter();
    let siens = siens.filter(|(w, r)| w == v && (voulue.is_none() || r.machine == voulue));
    let machines: Vec<_> = siens.map(|(_, r)| r.machine).collect();
    let nom_de = |m: Option<u64>| Some(registre.as_ref()?.numero(m?)?.nom.to_string());
    match machines[..] {
        [m] => Ok((m, nom_de(m).filter(|_| m != moi))),
        [] => {
            let declare_ici = etat.programmes(Some(&v.namespace)).any(|s| {
                s.namespace == v.namespace
                    && s.name == v.service
                    && s.volumes.contains_key(&v.volume)
            });
            Err(match declare_ici {
                true => crate::noeud::refus(&declare(v)),
                false => coded(
                    StatusCode::NOT_FOUND,
                    "R0839",
                    format!("aucun volume laissé ne s'appelle `{}`", nom(v)),
                    Some(&format!(
                        "ceux qui restent : `ruche volume -n {}`",
                        v.namespace
                    )),
                ),
            })
        }
        _ => {
            let noms: Vec<_> = machines.into_iter().filter_map(nom_de).collect();
            let msg = format!(
                "`{}` est resté sur plusieurs machines : {}",
                nom(v),
                noms.join(", ")
            );
            let aide = "dites laquelle avec `--machine`";
            Err(coded(StatusCode::CONFLICT, "R0840", msg, Some(aide)))
        }
    }
}

/// Écrit que l'effacement commence, si le volume est toujours laissé : une
/// machine isolée ou en retard n'y arrive pas, et n'efface donc rien.
async fn commencer(
    ctx: &ApiContext,
    v: &VolumeKey,
    machine: Option<&str>,
) -> Result<(Ou, u64), Response<Body>> {
    for _ in 0..ESSAIS {
        let (ou, lot) = {
            let etat = ctx.state.read();
            let ou = trouver(ctx, &etat, v, machine)?;
            let lot = Command::Lot {
                attendu: etat.revision(),
                objets: vec![],
                retires: vec![],
                blobs: vec![restes::marquer(ou.0, v, false)],
            };
            (ou, lot)
        };
        match ctx.state.write(lot).await {
            Ok(Applied::Lot { revision }) => return Ok((ou, revision)),
            Ok(Applied::Perime { revision }) => attendre(ctx, revision).await,
            Ok(autre) => return Err(crate::quota::inattendue(&autre).reponse()),
            Err(e) => return Err(crate::noeud::ecriture_refusee(&e)),
        }
    }
    Err(Refus::Occupe.reponse())
}

/// `DELETE /v1/volumes/<namespace>/<service>/<volume>[?machine=<nom>]`. La
/// machine qui le porte contrôle encore qu'aucun service ne le déclare. L'état
/// l'oublie en dernier : coupé avant, il se redemande.
pub(crate) async fn effacer(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    service: &Name,
    volume: &Name,
    machine: Option<&str>,
) -> Response<Body> {
    const ACTION: &str = "volume-delete";
    let v = VolumeKey {
        namespace: ns.clone(),
        service: service.clone(),
        volume: volume.clone(),
    };
    let cle = ObjectKey {
        kind: Kind::Service,
        namespace: ns.clone(),
        name: service.clone(),
    };
    let cible = format!("volume/{}", nom(&v));
    if let Err(r) = verb_check(id, Verb::Delete, &cle) {
        note(ctx, id, ACTION, &cible, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let trouve = trouver(ctx, &ctx.state.read(), &v, machine);
    if let Err(r) = trouve {
        note(ctx, id, ACTION, &cible, Outcome::Refus).await;
        return r;
    }
    if let Err(e) = record(ctx, id, ACTION, &cible, Outcome::Ok).await {
        return unavailable(&e);
    }
    let ((numero, la_bas), revision) = match commencer(ctx, &v, machine).await {
        Ok(c) => c,
        Err(r) => {
            note(ctx, id, ACTION, &cible, Outcome::Erreur).await;
            return r;
        }
    };
    let par = id.person.as_ref().map_or(id.name.as_str(), Name::as_str);
    let fait = match &la_bas {
        None => {
            attendre(ctx, revision).await;
            let a_jour = ctx.state.read().revision() >= revision;
            match a_jour {
                true => ctx.operator.effacer(&v).await,
                false => Err(inconnu("cette machine")),
            }
        }
        Some(m) => ctx.noeuds.effacer(m, &v, revision, par).await,
    };
    if let Err(e) = fait {
        note(ctx, id, ACTION, &cible, Outcome::Erreur).await;
        // Le disque a pu changer : la marque reste, et la même commande reprend.
        if !matches!(e.code, "R0842" | "R0901") {
            let retrait = Command::PutBlobs(vec![restes::marquer(numero, &v, true)]);
            if let Err(e) = ctx.state.write(retrait).await {
                ruche_journal::warn!("{cible} : effacement resté commencé : {e}");
            }
        }
        return crate::noeud::refus(&e);
    }
    let blobs = restes::oublier(&ctx.state.read(), numero, &v);
    if let Err(e) = ctx.state.write(Command::PutBlobs(blobs)).await {
        note(ctx, id, ACTION, &cible, Outcome::Erreur).await;
        return crate::noeud::ecriture_refusee(&e);
    }
    ruche_journal::info!("{cible} effacé par {}", id.name);
    json_body(
        StatusCode::OK,
        json!({ "volume": nom(&v), "machine": la_bas }),
    )
}
