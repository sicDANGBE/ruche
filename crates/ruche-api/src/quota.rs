//! Quotas : refuser ce qui ferait dépasser une équipe, même si deux envois se
//! croisent.

use hyper::{Response, StatusCode};
use ruche_authz::{Identity, Verb};
use ruche_config::{Diagnostic, Kind, NamespaceSpec, Object, ObjectKey};
use ruche_core::{NamespacePath, human};
use ruche_state::quota::{Depassement, Ressource, compter, controler, sous_quota};
use ruche_state::{Applied, Command, Placement, StateError, Store};
use serde_json::{Value, json};

use crate::ensemble::{ESSAIS, attendre};
use crate::server::{ApiContext, Body, coded, conflict, error, json_body, verb_check};

/// Une écriture qui n'a pas eu lieu.
pub(crate) enum Refus {
    /// Elle ferait dépasser un quota.
    Quota(Box<Diagnostic>),
    /// L'état n'a pas pu l'enregistrer.
    Etat(StateError),
    /// D'autres écrivent sans arrêt.
    Occupe,
}

impl Refus {
    pub(crate) fn reponse(&self) -> Response<Body> {
        match self {
            Refus::Quota(d) => conflict(d),
            Refus::Etat(e) => crate::noeud::ecriture_refusee(e),
            Refus::Occupe => coded(
                StatusCode::CONFLICT,
                "R0829",
                "d'autres changements passent sans arrêt : rien n'a été changé",
                Some("réessayez dans un instant"),
            ),
        }
    }
}

/// `l'équipe « b »`, ou `du projet` pour un projet.
fn de_qui(ns: &NamespacePath) -> String {
    match ns.segments().len() {
        1 => format!("de l'équipe `{ns}`"),
        _ => format!("du projet `{ns}`"),
    }
}

/// Un diagnostic par dépassement ; `par` : ce qui le demande.
pub(crate) fn refus(avant: &Store, apres: &Store, par: &str) -> Vec<Diagnostic> {
    let dire = |d: Depassement| {
        let qui = de_qui(&d.ns);
        let (code, msg, aide) = match d.ressource {
            Ressource::Memoire => (
                "R0834",
                format!(
                    "mémoire {qui} dépassée : {} accordés, {} déjà promis, {} de plus demandés par {par}",
                    human(d.accorde),
                    human(d.avant),
                    human(d.apres - d.avant)
                ),
                "baissez `memory`, arrêtez un service avec `ruche stop`, ou demandez un quota plus grand",
            ),
            Ressource::Projets => (
                "R0834",
                format!(
                    "nombre de projets {qui} dépassé : {} accordés, {} déjà créés",
                    d.accorde, d.avant
                ),
                "supprimez un projet, ou demandez un quota plus grand",
            ),
            Ressource::Ports => (
                "R0704",
                format!(
                    "ports dédiés {qui} dépassés : {} accordés, {} déjà pris",
                    d.accorde, d.avant
                ),
                "supprimez une porte `tls`, ou demandez un `ports_tcp` plus grand",
            ),
        };
        Diagnostic::error(code, msg).help(aide)
    };
    controler(avant, apres).into_iter().map(dire).collect()
}

/// Le quota d'un projet reste au plus égal à celui de son équipe. Un quota
/// inchangé passe : celui de l'équipe a pu baisser depuis.
pub(crate) fn plafond(avant: &Store, apres: &Store, o: &Object) -> Option<Diagnostic> {
    let Object::Namespace(n) = o else { return None };
    let voulu = n.quota.as_ref()?.memory?;
    let ancien = avant.chain(&n.path).into_iter().find(|x| x.path == n.path);
    if ancien.is_some_and(|a| a.quota == n.quota) {
        return None;
    }
    let equipe = apres.chain(&n.parent).pop()?;
    let accorde = equipe.quota?.memory.filter(|m| voulu > *m)?;
    let msg = format!(
        "quota de `{}` plus grand que celui {} : {} pour {}",
        n.path,
        de_qui(&equipe.path),
        human(voulu.0),
        human(accorde.0)
    );
    let aide = "baissez `memory` dans `[quota]`, ou demandez un quota plus grand pour l'équipe";
    Some(Diagnostic::error("R0836", msg).help(aide))
}

/// Écrire cet objet peut-il augmenter un total limité ?
pub(crate) fn concerne(s: &Store, k: &ObjectKey) -> bool {
    matches!(k.kind, Kind::Service | Kind::Tache | Kind::Namespace) && sous_quota(s, &k.namespace)
}

/// Ce que cet objet ferait dépasser s'il était écrit maintenant.
pub(crate) fn essayer(s: &Store, o: &Object) -> Vec<Diagnostic> {
    let k = o.key();
    // Un port en trop n'est jamais ouvert, même si deux envois se croisent :
    // pas besoin de `Lot` pour les portes.
    if !concerne(s, &k) && k.kind != Kind::Porte {
        return vec![];
    }
    let mut apres = s.copie();
    apres.essayer(Command::Put(Box::new(o.clone())));
    refus(s, &apres, &demandeur(&k))
}

pub(crate) fn demandeur(k: &ObjectKey) -> String {
    format!("`{}/{}`", k.namespace, k.name)
}

/// Contrôle puis écrit d'un coup ; recommence si l'état a bougé entre-temps.
/// `cle` est ce qui le demande.
pub(crate) async fn ecrire(
    ctx: &ApiContext,
    cle: &ObjectKey,
    blobs: &[(String, Vec<u8>)],
) -> Result<u64, Refus> {
    for _ in 0..ESSAIS {
        let lot = {
            let avant = ctx.state.read();
            let lot = Command::Lot {
                attendu: avant.revision(),
                objets: vec![],
                retires: vec![],
                blobs: blobs.to_vec(),
            };
            let mut apres = avant.copie();
            apres.essayer(lot.clone());
            let trop = refus(&avant, &apres, &demandeur(cle));
            if let Some(d) = trop.into_iter().next() {
                return Err(Refus::Quota(Box::new(d)));
            }
            lot
        };
        match ctx.state.write(lot).await {
            Ok(Applied::Lot { revision }) => return Ok(revision),
            Ok(Applied::Perime { revision }) => attendre(ctx, revision).await,
            Ok(autre) => return Err(inattendue(&autre)),
            Err(e) => return Err(Refus::Etat(e)),
        }
    }
    Err(Refus::Occupe)
}

fn inattendue(a: &Applied) -> Refus {
    Refus::Etat(StateError::Raft(format!("réponse inattendue : {a:?}")))
}

/// Mémoire de toutes les machines, si chacune a dit la sienne.
fn machines(ctx: &ApiContext, etat: &Store) -> Option<u64> {
    let Placement::Cluster { moi, registre } = ctx.state.placement(etat) else {
        return ctx.operator.memory();
    };
    let chacune = registre.machines.iter().map(|m| match m.id == moi {
        true => ctx.operator.memory(),
        false => ctx.noeuds.memoire(m.nom.as_str()),
    });
    chacune.sum()
}

/// Ce qu'il faut savoir d'un quota qui vient d'être fixé, sans le refuser.
pub(crate) fn avertir(ctx: &ApiContext, apres: &Store, n: &NamespaceSpec) -> Vec<Diagnostic> {
    let Some(accorde) = n.quota.and_then(|q| q.memory) else {
        return vec![];
    };
    let mut out = vec![];
    let promis = compter(apres, &n.path).memoire;
    if promis > accorde.0 {
        let msg = format!(
            "quota de `{}` plus petit que ce qui tourne : {} déjà promis pour {}",
            n.path,
            human(promis),
            human(accorde.0)
        );
        let aide = "rien ne s'arrête ; seul ce qui augmente ce total sera refusé";
        out.push(Diagnostic::warning("W0834", msg).help(aide));
    }
    let des_equipes = apres.list(Kind::Namespace, None).into_iter();
    let des_equipes = des_equipes.filter_map(|v| match &v.value {
        Object::Namespace(e) if e.parent.is_platform() => Some(e.quota?.memory?.0),
        _ => None,
    });
    let somme = des_equipes.fold(0, u64::saturating_add);
    if n.parent.is_platform()
        && let Some(total) = machines(ctx, apres).filter(|t| somme > *t)
    {
        let msg = format!(
            "les quotas des équipes font {}, pour {} de mémoire en tout",
            human(somme),
            human(total)
        );
        let aide = "si toutes s'en servent à la fois, le noyau arrêtera des services : baissez un quota, ou ajoutez une machine";
        out.push(Diagnostic::warning("W0835", msg).help(aide));
    }
    out
}

/// Peut lire ce que fait tourner ce namespace.
fn visible(id: &Identity, ns: &NamespacePath) -> bool {
    let cle = ObjectKey {
        kind: Kind::Service,
        namespace: ns.clone(),
        name: ns.segments()[0].clone(),
    };
    verb_check(id, Verb::Read, &cle).is_ok()
}

fn totaux(etat: &Store, n: &NamespaceSpec) -> Value {
    let c = compter(etat, &n.path);
    let q = n.quota.unwrap_or_default();
    let memoire = q.memory.map(|m| m.0);
    json!({
        "namespace": n.path.to_string(),
        "memoire": { "promis": c.memoire, "accorde": memoire },
        "projets": { "promis": c.projets, "accorde": q.projets },
        "ports": { "promis": c.ports, "accorde": n.tcp_port_quota },
    })
}

fn namespaces(etat: &Store) -> impl Iterator<Item = &NamespaceSpec> {
    let tous = etat.list(Kind::Namespace, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Namespace(n) => Some(n),
        _ => None,
    })
}

/// `GET /v1/quota[/<namespace>]` : par équipe, l'accordé et le promis, avec le
/// détail des projets que l'appelant peut lire. Le total de son équipe se
/// montre à chacun de ses membres.
pub(crate) fn montrer(ctx: &ApiContext, id: &Identity, ns: Option<&str>) -> Response<Body> {
    let choisi = match ns.map(str::parse::<NamespacePath>).transpose() {
        Ok(n) => n,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string(), None),
    };
    let etat = ctx.state.read();
    let mut equipes = vec![];
    for e in namespaces(&etat).filter(|n| n.parent.is_platform()) {
        let ici = |n: &NamespacePath| choisi.as_ref().is_none_or(|c| n.is_within(c));
        let projets = namespaces(&etat).filter(|p| p.parent == e.path);
        let lus: Vec<_> = projets
            .filter(|p| ici(&p.path) && visible(id, &p.path))
            .map(|p| totaux(&etat, p))
            .collect();
        let sienne = ici(&e.path) && visible(id, &e.path);
        let membre = choisi
            .as_ref()
            .is_none_or(|c| *c == e.path || !lus.is_empty());
        if sienne || (membre && !lus.is_empty()) {
            let mut v = totaux(&etat, e);
            v["detail"] = lus.into();
            equipes.push(v);
        }
    }
    if let Some(c) = choisi.filter(|_| equipes.is_empty()) {
        return error(
            StatusCode::NOT_FOUND,
            format!("namespace `{c}` inconnu, ou que vous ne pouvez pas lire"),
            Some("ceux que vous pouvez lire : `ruche quota`"),
        );
    }
    json_body(StatusCode::OK, json!({ "equipes": equipes }))
}

/// Équipes et projets qui ont promis 90 % de leur mémoire ou plus. Le membre
/// d'un projet voit aussi son équipe : c'est elle qui l'arrêterait.
pub(crate) fn presque_pleins(ctx: &ApiContext, id: &Identity) -> Vec<Value> {
    let etat = ctx.state.read();
    let dedans =
        |e: &NamespacePath| namespaces(&etat).any(|p| p.parent == *e && visible(id, &p.path));
    let serre = |n: &NamespaceSpec| {
        let accorde = n.quota?.memory?.0;
        let promis = compter(&etat, &n.path).memoire;
        ((visible(id, &n.path) || dedans(&n.path)) && promis >= accorde - accorde / 10).then(
            || json!({ "namespace": n.path.to_string(), "promis": promis, "accorde": accorde }),
        )
    };
    namespaces(&etat).filter_map(serre).collect()
}
