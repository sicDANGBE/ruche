//! Quotas : refuser ce qui ferait dépasser une équipe, même si deux envois se
//! croisent.

use hyper::{Response, StatusCode};
use ruche_authz::{Identity, Verb};
use ruche_config::{Diagnostic, Kind, NamespaceSpec, Object, ObjectKey, Quota, ServiceSpec};
use ruche_core::{Memory, NamespacePath, cores, human};
use ruche_state::quota::{
    Depassement, Ressource, compter, controler, disque_limite, limites, sous_quota,
};
use ruche_state::restes;
use ruche_state::{Applied, Command, Placement, StateError, Store};
use serde_json::{Value, json};

use crate::ensemble::{ESSAIS, attendre};
use crate::server::{ApiContext, Body, coded, conflict, error, json_body, verb_check};

/// Ce qui s'écrit dans l'état à côté des objets.
type Blobs = Vec<(String, Vec<u8>)>;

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
            Ressource::Disque => (
                "R0834",
                format!(
                    "disque {qui} dépassé : {} accordés, {} déjà promis, {} de plus demandés par {par}",
                    human(d.accorde),
                    human(d.avant),
                    human(d.apres - d.avant)
                ),
                "baissez `size`, effacez un volume laissé par un ancien service (`ruche volume`), ou demandez un quota plus grand",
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
    let pris = restes::repris(avant, apres).into_iter().map(|v| {
        let msg = format!(
            "volume `{}` de `{}/{}` en cours d'effacement",
            v.volume, v.namespace, v.service
        );
        let aide = format!(
            "finissez-le : `ruche volume delete {}/{} -n {}`, puis recommencez",
            v.service, v.volume, v.namespace
        );
        Diagnostic::error("R0841", msg).help(aide)
    });
    pris.chain(controler(avant, apres).into_iter().map(dire))
        .collect()
}

/// Une taille plus petite que ce que le volume occupe sortirait cette place du
/// compte de l'équipe. Une machine absente ne l'a pas dite : le noyau y tient
/// quand même le volume à ce qu'il occupe.
pub(crate) fn trop_petit(
    ctx: &ApiContext,
    avant: &Store,
    apres: &Store,
    o: &Object,
) -> Vec<Diagnostic> {
    let Some(s) = o.programme().filter(|s| disque_limite(apres, &s.namespace)) else {
        return vec![];
    };
    let ancien = avant.get(&o.key()).and_then(|v| v.value.programme());
    let taille = |s: &ServiceSpec, n| s.volumes.get(n).and_then(|v| v.size);
    let places = match ctx.state.placement(apres) {
        Placement::Cluster { moi, registre } => match registre.place(s.node.as_ref()) {
            Some(m) if m == moi => ctx.operator.places(),
            Some(m) => registre
                .numero(m)
                .map(|m| ctx.noeuds.places(m.nom.as_str()))
                .unwrap_or_default(),
            None => return vec![],
        },
        _ => ctx.operator.places(),
    };
    let mut out = vec![];
    for (nom, v) in &s.volumes {
        let Some(voulue) = v
            .size
            .filter(|t| ancien.and_then(|a| taille(a, nom)) != Some(*t))
        else {
            continue;
        };
        let occupe = places.get(&format!("{}/{}/{nom}", s.namespace, s.name));
        if let Some(n) = occupe.filter(|n| **n > voulue.0) {
            let msg = format!(
                "volume `{nom}` : {} demandés, alors qu'il occupe déjà {}",
                human(voulue.0),
                human(*n)
            );
            let aide = "augmentez `size`, ou libérez de la place d'abord";
            out.push(Diagnostic::error("R0843", msg).help(aide));
        }
    }
    out
}

/// Écrire ce programme peut-il reprendre un volume laissé ? Alors il s'écrit
/// d'un coup, pour ne pas croiser un effacement.
pub(crate) fn reprend(s: &Store, o: &Object) -> bool {
    // Avant ce niveau, aucun effacement ne commence.
    let Some(p) = o.programme().filter(|_| s.niveau() >= 2) else {
        return false;
    };
    let laisses = restes::restes(s, Some(&p.namespace)).into_iter();
    let mut siens = laisses.filter(|(v, _)| v.namespace == p.namespace && v.service == p.name);
    siens.any(|(v, _)| p.volumes.contains_key(&v.volume))
}

/// Le quota d'un projet reste au plus égal à celui de son équipe. Un quota
/// inchangé passe : celui de l'équipe a pu baisser depuis.
pub(crate) fn plafond(avant: &Store, apres: &Store, o: &Object) -> Option<Diagnostic> {
    let Object::Namespace(n) = o else { return None };
    let voulu = n.quota.as_ref()?;
    let ancien = avant.chain(&n.path).into_iter().find(|x| x.path == n.path);
    if ancien.is_some_and(|a| a.quota == n.quota) {
        return None;
    }
    let equipe = apres.chain(&n.parent).pop()?;
    let accorde = equipe.quota?;
    let taille = |v: Option<Memory>, a: Option<Memory>| {
        let (v, a) = (v?, a?);
        (v > a).then(|| (human(v.0), human(a.0)))
    };
    let coeurs = || {
        let (v, a) = (voulu.cpu?, accorde.cpu?);
        (v > a).then(|| (cores(v), cores(a)))
    };
    let trop = [
        ("cpu", coeurs()),
        ("memory", taille(voulu.memory, accorde.memory)),
        ("disque", taille(voulu.disque, accorde.disque)),
    ];
    let (champ, (voulu, accorde)) = trop.into_iter().find_map(|(c, t)| Some((c, t?)))?;
    let msg = format!(
        "quota de `{}` plus grand que celui {} : {voulu} pour {accorde}",
        n.path,
        de_qui(&equipe.path),
    );
    let aide =
        format!("baissez `{champ}` dans `[quota]`, ou demandez un quota plus grand pour l'équipe");
    Some(Diagnostic::error("R0836", msg).help(aide))
}

/// Sous un quota de disque, tout volume a une taille. Un service déjà déclaré
/// sans elle continue : elle est demandée quand on l'envoie changé.
pub(crate) fn sans_taille(avant: &Store, apres: &Store, o: &Object) -> Vec<Diagnostic> {
    let Some(s) = o.programme() else {
        return vec![];
    };
    let inchange = avant.get(&o.key()).is_some_and(|v| v.value == *o);
    if inchange || !disque_limite(apres, &s.namespace) {
        return vec![];
    }
    let nus = s.volumes.iter().filter(|(_, v)| v.size.is_none());
    nus.map(|(nom, _)| {
        let msg = format!("volume `{nom}` sans taille, alors que le disque de l'équipe est limité");
        let aide = format!("ajoutez `size = \"5Gi\"` dans `[volumes.{nom}]`, avec la place voulue");
        Diagnostic::error("R0835", msg).help(aide)
    })
    .collect()
}

/// Note dans `apres` les volumes que ce changement laisse ; rend de quoi les
/// écrire dans l'état.
pub(crate) fn laisser(avant: &Store, apres: &mut Store) -> Blobs {
    let laisses = restes::laisses(avant, apres).into_iter();
    let blobs: Blobs = laisses.map(|(v, r)| restes::noter(&v, &r)).collect();
    if !blobs.is_empty() {
        apres.essayer(Command::PutBlobs(blobs.clone()));
    }
    blobs
}

/// Note les volumes que `ordre` va laisser, avant de le donner : interrompu
/// entre les deux, rien n'est faux, car un volume déclaré n'est pas un reste.
pub(crate) async fn prevoir(ctx: &ApiContext, ordre: Command) -> Result<(), StateError> {
    let blobs = {
        let avant = ctx.state.read();
        let mut apres = avant.copie();
        apres.essayer(ordre);
        laisser(&avant, &mut apres)
    };
    match blobs.is_empty() {
        true => Ok(()),
        false => ctx.state.write(Command::PutBlobs(blobs)).await.map(drop),
    }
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
    if !concerne(s, &k) && k.kind != Kind::Porte && !reprend(s, o) {
        return vec![];
    }
    let mut apres = s.copie();
    apres.essayer(Command::Put(Box::new(o.clone())));
    laisser(s, &mut apres);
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

pub(crate) fn inattendue(a: &Applied) -> Refus {
    Refus::Etat(StateError::Raft(format!("réponse inattendue : {a:?}")))
}

/// Mémoire, puis disque, de toutes les machines ; `None` si l'une ne les a pas
/// dits.
fn machines(ctx: &ApiContext, etat: &Store) -> [Option<u64>; 2] {
    let ici = [ctx.operator.memory(), ctx.operator.disque()];
    let Placement::Cluster { moi, registre } = ctx.state.placement(etat) else {
        return ici;
    };
    let chacune = registre.machines.iter().map(|m| match m.id == moi {
        true => ici,
        false => {
            let nom = m.nom.as_str();
            [ctx.noeuds.memoire(nom), ctx.noeuds.disque(nom)]
        }
    });
    let chacune: Vec<_> = chacune.collect();
    [0, 1].map(|i| chacune.iter().map(|m| m[i]).sum())
}

/// Ce qu'il faut savoir d'un quota qui vient d'être fixé, sans le refuser.
pub(crate) fn avertir(ctx: &ApiContext, apres: &Store, n: &NamespaceSpec) -> Vec<Diagnostic> {
    let Some(quota) = &n.quota else {
        return vec![];
    };
    let mut out = vec![];
    let [memoire, disque] = machines(ctx, apres);
    for (ressource, accorde, promis) in limites(quota, &compter(apres, &n.path)) {
        let (nom, champ, total, aide) = match ressource {
            Ressource::Memoire => (
                "mémoire",
                (|q| q.memory) as fn(&Quota) -> Option<Memory>,
                memoire,
                "si toutes s'en servent à la fois, le noyau arrêtera des services : baissez un quota, ou ajoutez une machine",
            ),
            Ressource::Disque => (
                "disque",
                (|q| q.disque) as fn(&Quota) -> Option<Memory>,
                disque,
                "si toutes s'en servent à la fois, plus personne ne pourra écrire : baissez un quota, ou agrandissez le disque",
            ),
            Ressource::Projets | Ressource::Ports => continue,
        };
        if promis > accorde {
            let msg = format!(
                "quota de `{}` plus petit que ce qui existe : {nom}, {} déjà promis pour {}",
                n.path,
                human(promis),
                human(accorde)
            );
            let aide = "rien ne s'arrête ; seul ce qui augmente ce total sera refusé";
            out.push(Diagnostic::warning("W0834", msg).help(aide));
        }
        let equipes = namespaces(apres).filter(|e| e.parent.is_platform());
        let siens = equipes.filter_map(|e| Some(champ(e.quota.as_ref()?)?.0));
        let somme = siens.fold(0, u64::saturating_add);
        if n.parent.is_platform()
            && let Some(total) = total.filter(|t| somme > *t)
        {
            let msg = format!(
                "les quotas des équipes font {}, pour {} de {nom} en tout",
                human(somme),
                human(total)
            );
            out.push(Diagnostic::warning("W0835", msg).help(aide));
        }
    }
    out
}

/// Peut lire ce que fait tourner ce namespace.
pub(crate) fn visible(id: &Identity, ns: &NamespacePath) -> bool {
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
    let [memoire, disque] = [q.memory, q.disque].map(|m| m.map(|m| m.0));
    json!({
        "namespace": n.path.to_string(),
        "processeur": { "accorde": q.cpu.map(|c| c.0) },
        "memoire": { "promis": c.memoire, "accorde": memoire },
        "disque": { "promis": c.disque, "accorde": disque },
        "debit_disque": { "accorde": q.debit_disque.map(|d| d.0) },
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

/// Volumes sans `size` que l'appelant peut voir : ils ne comptent pas.
fn non_comptes(etat: &Store, id: &Identity, ns: &NamespacePath) -> Vec<String> {
    let siens = etat.programmes(Some(ns));
    let siens = siens.filter(|s| visible(id, &s.namespace));
    let nus = siens.flat_map(|s| {
        let nus = s.volumes.iter().filter(|(_, v)| v.size.is_none());
        nus.map(move |(nom, _)| format!("{}/{}/{nom}", s.namespace, s.name))
    });
    nus.collect()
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
            v["non_comptes"] = non_comptes(&etat, id, choisi.as_ref().unwrap_or(&e.path)).into();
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

/// Équipes et projets qui ont promis 90 % de leur mémoire ou de leur disque, ou
/// plus. Le membre d'un projet voit aussi son équipe : c'est elle qui
/// l'arrêterait.
pub(crate) fn presque_pleins(ctx: &ApiContext, id: &Identity) -> Vec<Value> {
    let etat = ctx.state.read();
    let dedans =
        |e: &NamespacePath| namespaces(&etat).any(|p| p.parent == *e && visible(id, &p.path));
    let siens = namespaces(&etat).filter(|n| visible(id, &n.path) || dedans(&n.path));
    let serres = siens.flat_map(|n| {
        let q = n.quota.unwrap_or_default();
        let limites = match n.quota {
            Some(_) => limites(&q, &compter(&etat, &n.path)),
            None => vec![],
        };
        limites.into_iter().filter_map(|(ressource, accorde, promis)| {
            let ressource = match ressource {
                Ressource::Memoire => "mémoire",
                Ressource::Disque => "disque",
                Ressource::Projets | Ressource::Ports => return None,
            };
            (promis >= accorde - accorde / 10).then(|| {
                json!({ "namespace": n.path.to_string(), "ressource": ressource, "promis": promis, "accorde": accorde })
            })
        })
    });
    serres.collect()
}
