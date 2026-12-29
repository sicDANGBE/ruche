//! Ensembles (`POST /v1/ensemble`) : tout un dossier d'objets, ou rien.
//!
//! Tout est contrôlé sur l'état final, puis écrit d'un coup si l'état n'a pas
//! bougé depuis. Sinon on recommence : deux envois passent l'un après l'autre.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Verb};
use ruche_config::{DepotSpec, Diagnostic, Kind, Object, ObjectKey, SecretSource, SourceMap, load};
use ruche_core::Name;
use ruche_state::depot::{self, Applique};
use ruche_state::{Applied, Command, Store, ensemble};
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::server::{
    ApiContext, Body, NAMESPACES, backup_check, coded, complete, conflict, diag_json, error,
    forbidden, grant_check, json_body, kept_secret, may_write, no_key, note, read_json, record,
    record_change, still_needed, verb_check,
};

/// Envois d'affilée, si d'autres écrivent en même temps.
pub(crate) const ESSAIS: u32 = 10;
/// Temps laissé à cette machine pour recevoir ce que les autres ont écrit.
const RETARD: Duration = Duration::from_secs(5);

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Demande {
    pub(crate) nom: Name,
    pub(crate) fichiers: Vec<Fichier>,
    /// Supprimer ce qui n'est plus dans le dossier.
    #[serde(default)]
    pub(crate) retirer: bool,
    /// Prendre ce qui est à un autre ensemble, ou à aucun.
    #[serde(default)]
    pub(crate) prendre: bool,
    /// Montrer sans rien changer.
    #[serde(default)]
    pub(crate) essai: bool,
}

/// Commit qu'un envoi met en service, écrit avec ses objets.
pub(crate) struct Commit {
    /// Dépôt, tel que déclaré quand ce commit a été lu.
    pub(crate) depot: DepotSpec,
    /// Commit qu'il remplace.
    pub(crate) avant: Option<Applique>,
    pub(crate) nouveau: Applique,
}

impl Commit {
    /// Rien n'a changé depuis la décision d'appliquer ce commit.
    fn tient(&self, etat: &Store, essai: bool) -> bool {
        let cle = Object::Depot(self.depot.clone()).key();
        let declare = etat.get(&cle).map(|v| &v.value);
        matches!(declare, Some(Object::Depot(d)) if *d == self.depot)
            && depot::applique(etat, &self.depot.name) == self.avant
            && (essai || depot::pause(etat, &self.depot.name).is_none())
    }

    /// Ce commit est déjà en service : ses objets sont remis comme lui, même si
    /// quelqu'un les a pris. Sauf à un autre dépôt : ils se les reprendraient
    /// sans fin.
    fn corrige(&self) -> bool {
        self.avant.as_ref() == Some(&self.nouveau)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fichier {
    pub(crate) nom: String,
    pub(crate) texte: String,
}

/// Fichier lu, et son texte pour y montrer les erreurs.
struct Lu {
    map: SourceMap,
    nom: String,
    objet: Object,
    avertissements: Vec<Diagnostic>,
}

impl Lu {
    fn montrer(&self, mut d: Diagnostic) -> Value {
        if d.file.as_os_str().is_empty() {
            d.file = Path::new(&self.nom).to_path_buf();
        }
        diag_json(&d, &self.map)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum Action {
    Cree,
    Change,
    Inchange,
    Retire,
    EnTrop,
}

/// Ce qui arrive à un objet.
struct Effet {
    cle: ObjectKey,
    action: Action,
    /// L'objet écrit, ou celui qui est supprimé.
    objet: Option<Object>,
    exceptions: Vec<String>,
    /// Ensemble auquel il est pris.
    de: Option<Name>,
}

struct Plan {
    effets: Vec<Effet>,
    /// Appartenance, trajets, seconds facteurs oubliés.
    blobs: Vec<(String, Vec<u8>)>,
    avertissements: Vec<Value>,
}

impl Plan {
    fn faits(&self) -> impl Iterator<Item = &Effet> {
        let sans_effet = [Action::Inchange, Action::EnTrop];
        self.effets
            .iter()
            .filter(move |e| !sans_effet.contains(&e.action))
    }

    fn reponse(&self, nom: &Name, revision: u64) -> Response<Body> {
        let objets = self.effets.iter().map(|e| {
            let mut v = json!({ "key": e.cle.to_string(), "action": e.action });
            if let Some(de) = &e.de {
                v["de"] = json!(de);
            }
            v
        });
        json_body(
            StatusCode::OK,
            json!({
                "ensemble": nom,
                "revision": revision,
                "objets": objets.collect::<Vec<_>>(),
                "avertissements": self.avertissements,
            }),
        )
    }
}

fn refuses(diagnostics: Vec<Value>) -> Response<Body> {
    json_body(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({ "erreur": "rien n'a été changé", "diagnostics": diagnostics }),
    )
}

pub(crate) async fn apply(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let d = match read_json(req).await {
        Ok(v) => serde_json::from_value::<Demande>(v),
        Err(r) => return r,
    };
    let d = match d {
        Ok(d) => d,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("demande illisible : {e}"),
                None,
            );
        }
    };
    envoyer(ctx, id, &d, None).await
}

/// L'envoi lui-même ; `commit` : celui dont viennent les fichiers.
pub(crate) async fn envoyer(
    ctx: &ApiContext,
    id: &Identity,
    d: &Demande,
    commit: Option<&Commit>,
) -> Response<Body> {
    let cible = format!("ensemble/{}", d.nom);
    let lus = match lire(&d.fichiers) {
        Ok(l) => l,
        Err(list) => return refuses(list),
    };
    let en_clair: Vec<Value> = (lus.iter())
        .filter(|l| commit.is_some() && ecrit_en_clair(&l.objet))
        .map(|l| {
            let m = "mot de passe écrit dans le dépôt : il reste dans son historique";
            let aide = "changez-le, retirez `valeur`, et donnez-le avec `ruche secret set`";
            l.montrer(Diagnostic::error("R1903", m).help(aide))
        })
        .collect();
    if !en_clair.is_empty() {
        return refuses(en_clair);
    }
    if lus.is_empty() {
        return coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "R0827",
            "aucun objet dans ce dossier : un ensemble ne se vide pas ainsi",
            Some("vérifiez le chemin ; pour tout supprimer, `ruche delete` objet par objet"),
        );
    }
    // Un nouvel essai ne réécrit pas la même ligne à l'audit.
    let mut inscrits = BTreeSet::new();
    for _ in 0..ESSAIS {
        crate::server::etat_recu(ctx).await;
        let avant = ctx.state.read().copie();
        if commit.is_some_and(|c| !c.tient(&avant, d.essai)) {
            return error(
                StatusCode::CONFLICT,
                "le dépôt a changé pendant l'envoi : rien n'a été changé",
                None,
            );
        }
        let corrige = commit.is_some_and(Commit::corrige);
        let plan = match planifier(ctx, id, d, corrige, &lus, &avant).await {
            Ok(mut p) => {
                if let Some(c) = commit.filter(|_| !corrige) {
                    p.blobs.extend(depot::noter_applique(&d.nom, &c.nouveau));
                }
                p
            }
            Err(r) => {
                note(ctx, id, "apply", &cible, Outcome::Refus).await;
                return r;
            }
        };
        if d.essai || (plan.faits().next().is_none() && plan.blobs.is_empty()) {
            return plan.reponse(&d.nom, avant.revision());
        }
        // À distance, comme `apply` et `delete` d'une personne ou d'un droit.
        for e in plan.faits() {
            if let Err(r) = crate::acces::garde_objet(ctx, id, "ensemble", e.cle.kind).await {
                return r;
            }
        }
        match ecrire(ctx, id, &d.nom, commit, plan, &avant, &mut inscrits).await {
            Ok(r) => return r,
            Err(revision) => attendre(ctx, revision).await,
        }
    }
    coded(
        StatusCode::CONFLICT,
        "R0829",
        "d'autres changements passent sans arrêt : rien n'a été changé",
        Some("réessayez dans un instant"),
    )
}

fn ecrit_en_clair(o: &Object) -> bool {
    matches!(o, Object::Secret(s) if matches!(s.source, SecretSource::Value(_)))
}

/// Lit tous les fichiers, ou rend toutes les erreurs de tous les fichiers.
fn lire(fichiers: &[Fichier]) -> Result<Vec<Lu>, Vec<Value>> {
    let (mut lus, mut erreurs) = (Vec::<Lu>::new(), Vec::new());
    for f in fichiers {
        let chemin = Path::new(&f.nom);
        let map = SourceMap::new(chemin, &f.texte);
        let l = match load(chemin, &f.texte) {
            Ok(l) => l,
            Err(diags) => {
                erreurs.extend(diags.iter().map(|d| diag_json(d, &map)));
                continue;
            }
        };
        let lu = Lu {
            map,
            nom: f.nom.clone(),
            objet: l.object,
            avertissements: l.warnings,
        };
        let cle = lu.objet.key();
        if let Some(autre) = lus.iter().find(|a| a.objet.key() == cle) {
            let msg = format!("`{cle}` est déjà dans {}", autre.nom);
            let d = Diagnostic::error("R0828", msg).help("gardez un seul des deux fichiers");
            erreurs.push(lu.montrer(d));
        }
        lus.push(lu);
    }
    if erreurs.is_empty() {
        Ok(lus)
    } else {
        Err(erreurs)
    }
}

/// L'appelant peut-il toucher à tout ce que contient l'envoi et l'ensemble ?
fn droits(
    id: &Identity,
    d: &Demande,
    lus: &[Lu],
    membres: &[ObjectKey],
    avant: &Store,
) -> Result<(), String> {
    let ancien = |k: &ObjectKey| avant.get(k).map(|v| &v.value);
    for l in lus {
        may_write(id, &l.objet, ancien(&l.objet.key()))?;
    }
    for k in membres {
        // Sans les nommer : il n'a peut-être pas le droit de les lire.
        let touche = verb_check(id, Verb::Write, k).and_then(|()| grant_check(id, ancien(k)));
        touche.map_err(|_| {
            format!(
                "l'ensemble « {} » contient des objets que vous ne pouvez pas changer : prenez un autre nom",
                d.nom
            )
        })?;
        if d.retirer && !lus.iter().any(|l| l.objet.key() == *k) {
            verb_check(id, Verb::Delete, k)?;
        }
    }
    Ok(())
}

/// Ce que l'envoi changerait, contrôlé sur l'état qu'il donnerait.
async fn planifier(
    ctx: &ApiContext,
    id: &Identity,
    d: &Demande,
    corrige: bool,
    lus: &[Lu],
    avant: &Store,
) -> Result<Plan, Response<Body>> {
    let membres = ensemble::membres(avant, &d.nom);
    if let Err(raison) = droits(id, d, lus, &membres, avant) {
        return Err(error(StatusCode::FORBIDDEN, raison, None));
    }
    for l in lus {
        let ancien = avant.get(&l.objet.key()).map(|v| &v.value);
        if let Some(d) = backup_check(id, &l.objet, ancien) {
            return Err(forbidden(&d));
        }
    }
    let mut refus: Vec<Value> = vec![];
    let mut avertis: Vec<Value> = vec![];
    let mut blobs = vec![];
    let mut objets: Vec<Object> = lus.iter().map(|l| l.objet.clone()).collect();
    for l in lus {
        avertis.extend(l.avertissements.iter().map(|w| l.montrer(w.clone())));
    }

    // L'état final. Les namespaces d'abord, parents avant enfants : le niveau
    // d'images de chacun dépend de celui de son parent. Les services dont la
    // machine est dite avant ceux que Ruche place : ils prennent leur place, et
    // attirent ceux de leur projet. Puis les plus gros.
    let services = objets.iter().any(|o| matches!(o, Object::Service(_)));
    let offres = match services {
        true => crate::server::offres(ctx).await,
        false => None,
    };
    let mut apres = avant.copie();
    let mut ordre: Vec<usize> = (0..lus.len()).collect();
    ordre.sort_by_key(|i| match &objets[*i] {
        Object::Namespace(n) => (0, n.path.segments().len() as u64),
        Object::Service(s) if s.se_place() => (3, u64::MAX - ruche_state::quota::memoire(s)),
        Object::Service(_) | Object::Tache(_) => (2, 0),
        _ => (1, 0),
    });
    for i in ordre {
        let (o, l) = (&mut objets[i], &lus[i]);
        match regler(ctx, avant, &apres, offres.as_deref(), o).await {
            Ok((w, b)) => {
                avertis.extend(w.into_iter().map(|w| l.montrer(w)));
                for (key, value) in &b {
                    let (key, value) = (key.clone(), value.clone());
                    apres.essayer(Command::PutBlob { key, value });
                }
                blobs.extend(b);
            }
            Err(e) => refus.push(l.montrer(*e)),
        }
        apres.essayer(Command::Put(Box::new(o.clone())));
    }

    let du_dossier: BTreeSet<ObjectKey> = objets.iter().map(Object::key).collect();
    let mut absents = membres;
    absents.retain(|k| !du_dossier.contains(k));
    absents.sort();
    let retires = match d.retirer {
        true => retirer(id, &absents, &du_dossier, &mut apres, &mut blobs)?,
        false => vec![],
    };
    for (o, l) in objets.iter().zip(lus) {
        refus.extend(crate::quota::plafond(avant, &apres, o).map(|e| l.montrer(e)));
    }
    blobs.extend(crate::quota::laisser(avant, &mut apres));
    for (_, o) in &retires {
        if let Some(Object::Namespace(n)) = o
            && let Some(d) = crate::server::content(&apres, id, n)
        {
            return Err(conflict(&d));
        }
    }
    for (o, l) in objets.iter().zip(lus) {
        let nus = crate::quota::sans_taille(avant, &apres, o);
        refus.extend(nus.into_iter().map(|e| l.montrer(e)));
        let petits = crate::quota::trop_petit(ctx, avant, &apres, o);
        refus.extend(petits.into_iter().map(|e| l.montrer(e)));
    }
    let trop = crate::quota::refus(avant, &apres, "ce dossier");
    // C'est l'ensemble qui dépasse, pas l'un de ses fichiers.
    refus.extend(trop.into_iter().map(|mut e| {
        e.file = format!("ensemble {}", d.nom).into();
        diag_json(&e, &lus[0].map)
    }));

    let mut effets = vec![];
    for (o, l) in objets.into_iter().zip(lus) {
        refus.extend((ctx.validate)(&apres, &o).into_iter().map(|e| l.montrer(e)));
        refus.extend(crate::placer::homonyme(&apres, &o).map(|e| l.montrer(e)));
        let cle = o.key();
        let ancien = avant.get(&cle).map(|v| &v.value);
        let action = match ancien {
            None => Action::Cree,
            Some(a) if *a == o => Action::Inchange,
            Some(a) if corrige && valeur_donnee(a, &o) => Action::Inchange,
            Some(_) => Action::Change,
        };
        let proprietaire = ensemble::de(avant, &cle);
        let pris = proprietaire.clone().filter(|p| *p != d.nom);
        let etranger = pris.is_some() || (proprietaire.is_none() && action == Action::Change);
        let a_un_depot = |n: &Name| avant.get(&crate::depot::cle(n)).is_some();
        let rendre = corrige && !pris.as_ref().is_some_and(a_un_depot);
        if etranger && !d.prendre && !rendre {
            refus.push(l.montrer(pas_a_vous(&cle, pris.as_ref())));
        }
        if proprietaire.as_ref() != Some(&d.nom) {
            blobs.push(ensemble::donner(&cle, &d.nom));
        }
        avertis.extend(crate::restaurer::a_confirmer(avant, &o).map(|w| l.montrer(w)));
        // Même inchangé : le disque où il se copiait peut partir avec ce dossier.
        if let Object::Service(s) = &o {
            let mut w = crate::restaurer::unsaved(ctx, &apres, s);
            w.extend(crate::restaurer::a_accepter(ctx, avant, &apres, s));
            avertis.extend(w.into_iter().map(|w| l.montrer(w)));
        }
        avertis.extend(no_key(&apres, &o).map(|w| l.montrer(w)));
        if let Object::Namespace(n) = &o
            && action != Action::Inchange
        {
            let w = crate::quota::avertir(ctx, &apres, n);
            avertis.extend(w.into_iter().map(|w| l.montrer(w)));
        }
        let mut exceptions = vec![];
        if let Some(s) = o.programme()
            && action != Action::Inchange
            && refus.is_empty()
        {
            match ctx.images.admit(s, &apres.chain(&s.namespace)).await {
                Ok(a) => {
                    exceptions = a.exceptions;
                    let mut w = a.warnings;
                    w.extend(crate::services::still_stopped(ctx, &s.namespace, &s.name));
                    w.extend(crate::placer::sans_machine(&apres, s));
                    w.extend(crate::placer::nom_coupe(&apres, s));
                    w.extend(crate::services::overpromised(ctx, avant, &apres, s));
                    avertis.extend(w.into_iter().map(|w| l.montrer(w)));
                }
                Err(e) => refus.extend(e.into_iter().map(|e| l.montrer(e))),
            }
        }
        effets.push(Effet {
            cle,
            action,
            objet: Some(o),
            exceptions,
            de: pris,
        });
    }
    if !refus.is_empty() {
        return Err(refuses(refus));
    }
    let en_trop = absents.into_iter().map(|cle| (cle, None));
    let partent = match d.retirer {
        true => retires,
        false => en_trop.collect(),
    };
    effets.extend(partent.into_iter().map(|(cle, objet)| Effet {
        cle,
        action: match objet {
            Some(_) => Action::Retire,
            None => Action::EnTrop,
        },
        objet,
        exceptions: vec![],
        de: None,
    }));
    Ok(Plan {
        effets,
        blobs,
        avertissements: avertis,
    })
}

/// Le dépôt demande une valeur tirée au hasard, et `ruche secret set` en a donné
/// une autre : elle reste, ce n'est pas un écart.
fn valeur_donnee(ancien: &Object, nouveau: &Object) -> bool {
    let (Object::Secret(a), Object::Secret(n)) = (ancien, nouveau) else {
        return false;
    };
    let mut a = a.clone();
    a.generated = n.generated;
    a == *n
}

fn pas_a_vous(cle: &ObjectKey, a: Option<&Name>) -> Diagnostic {
    let (msg, aide) = match a {
        Some(n) => (
            format!("`{cle}` est dans l'ensemble « {n} »"),
            "laissez-le dans un seul des deux dossiers, ou prenez-le avec `--prendre`",
        ),
        None => (
            format!("`{cle}` existe déjà, différent, et n'est dans aucun ensemble"),
            "pour le remplacer par celui de ce dossier : `--prendre`",
        ),
    };
    Diagnostic::error("R0826", msg).help(aide)
}

type Reglage = (Vec<Diagnostic>, Vec<(String, Vec<u8>)>);

/// Complète un objet avec ce que l'état garde pour lui, comme `ruche apply` :
/// machine d'un service, niveau d'un namespace, valeur d'un secret.
async fn regler(
    ctx: &ApiContext,
    avant: &Store,
    apres: &Store,
    offres: Option<&[crate::Offre]>,
    o: &mut Object,
) -> Result<Reglage, Box<Diagnostic>> {
    let cle = o.key();
    let ancien = avant.get(&cle).map(|v| &v.value);
    match (o, ancien) {
        (Object::Namespace(n), _) => {
            let (mut w, monte) = crate::images::settle_level(apres, n)?;
            if monte {
                w.extend(ctx.images.review(n).await);
            }
            Ok((w, vec![]))
        }
        (o @ (Object::Service(_) | Object::Tache(_)), _) => {
            let place = ctx.state.placement(apres);
            let Some(s) = o.programme_mut() else {
                return Ok(Reglage::default());
            };
            let ordres = crate::placer::placer(apres, &place, cle.kind, offres, s)?;
            Ok((vec![], crate::placer::blobs(ordres)))
        }
        (Object::Secret(s), Some(Object::Secret(vieux))) => {
            let w = crate::secret::keep_value(s, vieux.clone());
            Ok((w.into_iter().collect(), vec![]))
        }
        (Object::Droit(x), Some(Object::Droit(vieux)))
            if x.person == vieux.person && x.rights == vieux.rights =>
        {
            x.granted_by.clone_from(&vieux.granted_by);
            x.granted_at = vieux.granted_at;
            Ok(Reglage::default())
        }
        _ => Ok(Reglage::default()),
    }
}

type Retires = Vec<(ObjectKey, Option<Object>)>;

/// Retire de l'état final ce qui n'est plus dans le dossier, et les droits des
/// personnes retirées : une autre du même nom n'en hérite pas.
fn retirer(
    id: &Identity,
    absents: &[ObjectKey],
    du_dossier: &BTreeSet<ObjectKey>,
    apres: &mut Store,
    blobs: &mut Vec<(String, Vec<u8>)>,
) -> Result<Retires, Response<Body>> {
    let mut cles: BTreeSet<ObjectKey> = absents.iter().cloned().collect();
    for k in absents.iter().filter(|k| k.kind == Kind::Personne) {
        blobs.push(crate::mfa::forget(&k.name));
        let droits = apres.list(Kind::Droit, None).into_iter();
        let siens = droits.filter(|v| matches!(&v.value, Object::Droit(x) if x.person == k.name));
        cles.extend(
            siens
                .map(|v| v.value.key())
                .filter(|k| !du_dossier.contains(k)),
        );
    }
    let lire = |k: &ObjectKey| apres.get(k).map(|v| v.value.clone());
    let retires: Vec<(ObjectKey, Option<Object>)> =
        cles.into_iter().map(|k| (k.clone(), lire(&k))).collect();
    for (k, _) in &retires {
        apres.essayer(Command::Delete(k.clone()));
    }
    let mut objets = retires.iter().filter_map(|(_, o)| o.as_ref());
    match objets.find_map(|o| still_needed(apres, id, o)) {
        Some(d) => Err(conflict(&d)),
        None => Ok(retires),
    }
}

/// Écrit tout, ou rend la révision de l'état s'il a changé entre-temps.
async fn ecrire(
    ctx: &ApiContext,
    id: &Identity,
    nom: &Name,
    commit: Option<&Commit>,
    mut plan: Plan,
    avant: &Store,
    inscrits: &mut BTreeSet<(ObjectKey, &'static str)>,
) -> Result<Response<Body>, u64> {
    // Un `apply` seul, sur cette machine, finit d'abord ce qu'il a contrôlé.
    let _secrets = crate::secret::CHANGES.lock().await;
    let _namespaces = NAMESPACES.lock().await;
    if let Some(c) = commit
        && inscrits.insert((Object::Depot(c.depot.clone()).key(), "commit"))
    {
        let n = &c.nouveau;
        let details = json!({ "commit": n.commit, "titre": n.titre, "par": n.par });
        let cible = format!("depot/{nom}");
        let action = match c.corrige() {
            true => "ecart",
            false => "commit",
        };
        let trace = crate::server::commit(ctx, id, action, &cible, Outcome::Ok, Some(details));
        if let Err(e) = trace.await {
            return Ok(unavailable(&e));
        }
    }
    let mut gardes = vec![];
    for e in &mut plan.effets {
        let faire = match e.action {
            Action::Cree | Action::Change => "apply",
            Action::Retire => "delete",
            Action::Inchange | Action::EnTrop => continue,
        };
        let Some(o) = &mut e.objet else { continue };
        if e.action != Action::Retire {
            if kept_secret(o) {
                gardes.push(e.cle.clone());
            }
            if let Err(r) = complete(ctx, id, o).await {
                return Ok(r);
            }
        }
        if inscrits.contains(&(e.cle.clone(), faire)) {
            continue;
        }
        let trace = record_change(ctx, id, faire, &e.cle, Some(o), &e.exceptions).await;
        if let Err(e) = trace {
            return Ok(unavailable(&e));
        }
        inscrits.insert((e.cle.clone(), faire));
    }
    for e in plan.effets.iter().filter(|e| e.de.is_some()) {
        if inscrits.insert((e.cle.clone(), "prendre")) {
            let trace = record(ctx, id, "prendre", &e.cle.to_string(), Outcome::Ok).await;
            if let Err(e) = trace {
                return Ok(unavailable(&e));
            }
        }
    }

    let de = |a: &[Action]| {
        let effets = plan.effets.iter().filter(|e| a.contains(&e.action));
        effets.collect::<Vec<_>>()
    };
    let ecrits = de(&[Action::Cree, Action::Change]);
    let retires = de(&[Action::Retire]);
    let bilan = format!("{} écrits, {} retirés", ecrits.len(), retires.len());
    let services = ecrits.iter().filter_map(|e| match &e.objet {
        Some(Object::Service(s)) => crate::historique::noter(avant, s, id),
        _ => None,
    });
    let oublies = retires.iter().filter(|e| e.cle.kind == Kind::Service);
    let oublies = oublies.map(|e| ruche_state::historique::oublier(&e.cle));
    let blobs = plan.blobs.iter().cloned().chain(services).chain(oublies);
    let lot = Command::Lot {
        attendu: avant.revision(),
        objets: ecrits.iter().filter_map(|e| e.objet.clone()).collect(),
        retires: retires.iter().map(|e| e.cle.clone()).collect(),
        blobs: blobs.collect(),
    };
    match ctx.state.write(lot).await {
        Ok(Applied::Lot { revision }) => {
            // Une clé retirée puis remise redemande un code.
            for e in plan.faits() {
                let cles = match &e.objet {
                    Some(Object::Personne(p)) if e.action != Action::Retire => &p.cles[..],
                    _ => &[],
                };
                if e.cle.kind == Kind::Personne {
                    ctx.acces.oublier(&e.cle.name, cles);
                }
            }
            for k in gardes {
                let vieux = avant.get(&k).map_or(0, |v| v.revision);
                let suivi = crate::secret::still_exposed(ctx, &k, vieux, revision).await;
                if let Err(e) = suivi {
                    ruche_journal::error!("{k} : {e}");
                }
            }
            ruche_journal::info!(
                "ensemble {nom} : {bilan} par {} (révision {revision})",
                id.name
            );
            Ok(plan.reponse(nom, revision))
        }
        Ok(Applied::Perime { revision }) => Err(revision),
        Ok(other) => Ok(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("réponse inattendue : {other:?}"),
            None,
        )),
        Err(e) => {
            let cible = format!("ensemble/{nom}");
            note(ctx, id, "apply", &cible, Outcome::Erreur).await;
            Ok(crate::noeud::ecriture_refusee(&e))
        }
    }
}

/// Attend que cette machine ait reçu la révision qui a devancé la nôtre.
pub(crate) async fn attendre(ctx: &ApiContext, revision: u64) {
    let recue = async {
        while ctx.state.read().revision() < revision {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _ = tokio::time::timeout(RETARD, recue).await;
}
