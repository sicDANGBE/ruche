//! Exploiter un service : son état (dans `/v1/status`), ses journaux
//! (`/v1/logs/…`), sa relance (`/v1/restart/…`) et son arrêt (`/v1/stop/…`,
//! `/v1/start/…`).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Stream, StreamExt};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use hyper::header::HeaderValue;
use hyper::{Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{Diagnostic, Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{EtatTache, Name, NamespacePath, human};
use ruche_journal::Level;
use ruche_state::{Command, Placement, StateError, Store, VolumeKey, quota};
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::mesures::{Historique, MesureMachine, MesureService};
use crate::noeud::{EtatRecu, NoeudError};
use crate::quota::Refus;
use crate::sauvegarde::sans_copie;
use crate::server::{
    ApiContext, Body, NAMESPACES, Who, coded, conflict, error, json_body, note, platform, raw_json,
    record, stored, verb_check,
};
use crate::session::{Live, OpenError};

/// État d'un service sur ce nœud.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceView {
    /// Instances et leur état, en un mot (`prête`, `démarrage`…).
    pub instances: Vec<(String, String)>,
    /// Instances prêtes.
    pub ready: usize,
    /// Ce qui bloque, ou ce qui est attendu.
    pub message: Option<String>,
    /// À corriger, sans que cela empêche le service de marcher.
    pub warnings: Vec<String>,
}

/// Journal d'une instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFile {
    /// Instance.
    pub instance: String,
    /// Fichier.
    pub path: PathBuf,
}

/// Morceaux d'un journal, une valeur JSON par ligne.
pub type Lignes = futures::stream::BoxStream<'static, Vec<u8>>;

/// Réponse d'une machine à qui l'on demande un journal.
pub struct Journal {
    /// Code HTTP ; autre que 200, `suite` dit pourquoi.
    pub statut: u16,
    /// Lignes.
    pub suite: Lignes,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Journal({})", self.statut)
    }
}

/// Certificat du nom d'une porte.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Certificat {
    /// Nom.
    pub hote: String,
    /// Fin de validité, en secondes depuis 1970 ; absente sans certificat.
    pub expire: Option<u64>,
    /// Pourquoi la dernière demande a échoué.
    pub erreur: Option<String>,
    /// Prochaine demande, en secondes depuis 1970.
    pub prochain_essai: Option<u64>,
}

/// Ce que le nœud sait des services qu'il fait tourner.
pub trait Operator: Send + Sync {
    /// État par `namespace/nom` ; `None` si ce serveur ne lance rien.
    fn services(&self) -> Option<BTreeMap<String, ServiceView>>;
    /// Certificats des portes.
    fn certificats(&self) -> Vec<Certificat> {
        vec![]
    }
    /// Ce que consomme la machine ; lit les disques.
    fn machine(&self) -> Option<MesureMachine> {
        None
    }
    /// Ce que consomme un service ; lit les disques.
    fn mesures(&self, _service: &ServiceSpec) -> MesureService {
        MesureService::default()
    }
    /// 24 h d'un service (`namespace/nom`), ou de la machine (chaîne vide).
    fn historique(&self, _cle: &str) -> Option<Historique> {
        None
    }
    /// Qui prévenir quand quelque chose ne va pas.
    fn alertes(&self) -> Option<std::sync::Arc<dyn crate::alerte::Alertes>> {
        None
    }
    /// Journaux des instances présentes d'un service.
    fn logs(&self, ns: &NamespacePath, service: &Name) -> Vec<LogFile>;
    /// Journal de la dernière instance retirée d'un service.
    fn previous_log(&self, ns: &NamespacePath, service: &Name) -> Option<LogFile>;
    /// Demande des instances neuves.
    fn restart(&self, ns: &NamespacePath, service: &Name);
    /// Tâches de cette machine, par `namespace/nom`.
    fn taches(&self) -> BTreeMap<String, EtatTache> {
        BTreeMap::new()
    }
    /// Demande l'exécution immédiate d'une tâche.
    fn lancer(&self, _ns: &NamespacePath, _tache: &Name) {}
    /// Instances prêtes d'un service.
    fn ready(&self, _ns: &NamespacePath, _service: &Name) -> Vec<String> {
        vec![]
    }
    /// Adresses de ces instances.
    fn adresses(&self, _ns: &NamespacePath, _service: &Name) -> Vec<Ipv4Addr> {
        vec![]
    }
    /// Contact avec `ruche-entree` ; `None` si ce serveur s'en passe.
    fn entree(&self) -> Option<bool> {
        None
    }
    /// Mémoire de la machine, en octets ; `None` si elle n'est pas connue.
    fn memory(&self) -> Option<u64> {
        None
    }
    /// Taille du disque des volumes, en octets, si elle est connue.
    fn disque(&self) -> Option<u64> {
        None
    }
    /// Volumes de ce disque que l'état ignore, et leur place.
    fn restes(&self) -> BTreeMap<String, u64> {
        BTreeMap::new()
    }
    /// Place prise par chaque volume de ce disque, `ns/service/volume`, si le
    /// disque la compte.
    fn places(&self) -> BTreeMap<String, u64> {
        BTreeMap::new()
    }
    /// Efface un volume de ce disque, s'il n'est ni déclaré ni utilisé. Rien
    /// s'il n'y est plus.
    fn effacer<'a>(&'a self, _: &'a VolumeKey) -> BoxFuture<'a, Result<(), NoeudError>> {
        let e = NoeudError::new("R0839", "cette machine n'a pas de volumes", "");
        Box::pin(async { Err(e) })
    }
    /// Lance `command` dans une instance. [`Trame::Donnees`] puis
    /// [`Trame::Fin`] forment son entrée ; détruire le résultat avant sa
    /// clôture la tue, sans qu'elle voie de fin de fichier.
    ///
    /// [`Trame::Donnees`]: ruche_debug::trame::Trame::Donnees
    /// [`Trame::Fin`]: ruche_debug::trame::Trame::Fin
    fn load(&self, _instance: &str, _command: &[String]) -> Result<Live, OpenError> {
        Err(OpenError("ce serveur ne lance aucun conteneur".into()))
    }
}

/// Serveur sans conteneurs.
#[derive(Debug, Clone, Copy)]
pub struct NoOperator;

impl Operator for NoOperator {
    fn services(&self) -> Option<BTreeMap<String, ServiceView>> {
        None
    }

    fn logs(&self, _ns: &NamespacePath, _service: &Name) -> Vec<LogFile> {
        vec![]
    }

    fn previous_log(&self, _ns: &NamespacePath, _service: &Name) -> Option<LogFile> {
        None
    }

    fn restart(&self, _ns: &NamespacePath, _service: &Name) {}
}

/// Services que l'appelant peut lire, puis tâches, avec leur état.
pub(crate) async fn overview(ctx: &ApiContext, id: &Identity) -> (Vec<Value>, Vec<Value>) {
    let views = ctx.operator.services();
    // Avant l'état : elles le lisent aussi.
    let mut alertes = ctx.sauvegardes.alertes();
    let ailleurs = ctx.noeuds.etats().await;
    let state = ctx.state.read();
    let placement = ctx.state.placement(&state);
    let lisibles = |kind| {
        let keys = state.list(kind, None).into_iter();
        keys.map(|v| (v.value.key(), &v.value))
            .filter(|(k, _)| verb_check(id, Verb::Read, k).is_ok())
    };
    let ici = ctx.operator.taches();
    let taches = lisibles(Kind::Tache).map(|(k, o)| {
        let (machine, _) = machines(&placement, &state, o);
        let nom = format!("{}/{}", k.namespace, k.name);
        // Seule, ou avant le premier relevé : ce que cette machine en sait.
        let recu = machine.as_ref().and_then(|m| ailleurs.get(m));
        let seule = machine.is_none() || ailleurs.is_empty();
        let etat = match seule {
            true => ici.get(&nom),
            false => recu.and_then(|r| r.etat.taches.get(&nom)),
        };
        json!({
            "namespace": k.namespace,
            "nom": k.name,
            "machine": machine,
            "arrete": state.stopped(&k.namespace, &k.name),
            "etat": etat,
            "vu_il_y_a": recu.and_then(|r| r.il_y_a),
            "invisible": !seule && recu.is_none(),
        })
    });
    let taches = taches.collect();
    let services = lisibles(Kind::Service)
        .map(|(k, o)| {
            let (machine, quitte) = machines(&placement, &state, o);
            let nom = format!("{}/{}", k.namespace, k.name);
            let mut vues = Vues::de(&nom, views.as_ref(), &ailleurs, [&machine, &quitte]);
            let avertissements = &mut vues.avertissements;
            avertissements.extend(alertes.remove(&nom).unwrap_or_default());
            if let Object::Service(s) = o {
                avertissements.extend(sans_copie(&state, &placement, s));
            }
            json!({
                "namespace": k.namespace,
                "nom": k.name,
                "connu": vues.connu,
                "pretes": vues.pretes,
                "copies": copies(o),
                "instances": vues.instances,
                "message": vues.message,
                "arrete": state.stopped(&k.namespace, &k.name),
                "avertissements": vues.avertissements,
                "machine": machine,
                "quitte": quitte,
                "secours": vues.secours,
                "vu_il_y_a": vues.il_y_a,
                "invisible": vues.invisible,
            })
        })
        .collect();
    (services, taches)
}

fn copies(o: &Object) -> u32 {
    match o {
        Object::Service(s) => s.copies,
        _ => 1,
    }
}

/// Un service, tel que le disent les machines qui le font tourner.
#[derive(Default)]
struct Vues {
    connu: bool,
    pretes: usize,
    instances: Vec<Value>,
    message: Option<String>,
    avertissements: Vec<String>,
    /// Secondes depuis que sa machine ne répond plus.
    il_y_a: Option<u64>,
    /// Sa machine n'a rien dit : elle n'a pas répondu, ou n'a pas à le faire.
    invisible: bool,
    /// Machine qui le fait tourner à la place de la sienne, perdue.
    secours: Option<String>,
}

impl Vues {
    fn de(
        nom: &str,
        ici: Option<&BTreeMap<String, ServiceView>>,
        ailleurs: &BTreeMap<String, EtatRecu>,
        machines: [&Option<String>; 2],
    ) -> Vues {
        let mut v = Vues::default();
        let machines: Vec<&String> = machines.into_iter().flatten().collect();
        if machines.is_empty() || ailleurs.is_empty() {
            v.ajouter(ici.and_then(|s| s.get(nom)), None);
            return v;
        }
        // Sa machine ne répond plus, une autre a pris le relais : elle seule compte.
        let perdue = |m: &String| ailleurs.get(m).is_none_or(|r| r.il_y_a.is_some());
        let machines = match machines[..] {
            [m, relais] if perdue(m) && !perdue(relais) => {
                v.secours = Some(relais.clone());
                vec![relais]
            }
            _ => machines,
        };
        v.invisible = !ailleurs.contains_key(machines[0]);
        for (i, m) in machines.into_iter().enumerate() {
            let Some(recu) = ailleurs.get(m) else {
                continue;
            };
            let services = recu.etat.services.as_ref();
            v.ajouter(services.and_then(|s| s.get(nom)), Some(m));
            if i == 0 {
                v.il_y_a = recu.il_y_a;
            }
        }
        v
    }

    fn ajouter(&mut self, vue: Option<&ServiceView>, machine: Option<&String>) {
        let Some(vue) = vue else { return };
        self.connu = true;
        self.pretes += vue.ready;
        for (id, etat) in &vue.instances {
            let mut i = json!({ "id": id, "etat": etat });
            if let Some(m) = machine {
                i["machine"] = json!(m);
            }
            self.instances.push(i);
        }
        if self.message.is_none() {
            self.message.clone_from(&vue.message);
        }
        self.avertissements.extend(vue.warnings.iter().cloned());
    }
}

/// Machine d'un service, et celle qu'il quitte s'il est en train d'en changer.
/// Rien hors d'un cluster.
fn machines(p: &Placement, etat: &Store, o: &Object) -> (Option<String>, Option<String>) {
    let (Placement::Cluster { registre, .. }, Some(s)) = (p, o.programme()) else {
        return (None, None);
    };
    let nom = |id| registre.numero(id).map(|m| m.nom.to_string());
    let place = p.de(etat, s);
    let machine = place.and_then(|p| nom(p.machine?));
    let voulue = || s.node.as_ref().map(ToString::to_string);
    (machine.or_else(voulue), place.and_then(|p| nom(p.quitte?)))
}

/// `GET /v1/sante` : ce que `ruche doctor` ne peut pas voir de l'extérieur.
pub(crate) fn health(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    // Nomme les sites de tous : comme le journal.
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Policy, &platform()) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    json_body(
        StatusCode::OK,
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "certificats": ctx.operator.certificats(),
        }),
    )
}

pub(crate) fn key(ns: &NamespacePath, name: &Name) -> ObjectKey {
    ObjectKey {
        kind: Kind::Service,
        namespace: ns.clone(),
        name: name.clone(),
    }
}

/// Droit d'abord, puis existence : un refus ne dit pas ce qui existe.
pub(crate) async fn allowed(
    ctx: &ApiContext,
    id: &Identity,
    verb: Verb,
    action: &str,
    key: &ObjectKey,
) -> Result<(), Response<Body>> {
    if let Err(r) = verb_check(id, verb, key) {
        note(ctx, id, action, &key.to_string(), Outcome::Refus).await;
        return Err(crate::server::error(StatusCode::FORBIDDEN, r, None));
    }
    if stored(ctx, key).is_none() {
        let homonyme = ctx.state.read().cle_programme(&key.namespace, &key.name);
        let (n, ns) = (&key.name, &key.namespace);
        let aide = match homonyme.map(|k| k.kind) {
            Some(Kind::Tache) => format!("c'est une tâche : `ruche tache {n} -n {ns}`"),
            Some(k) => format!("c'est un {k} : `ruche status -n {ns}`"),
            None => format!("ceux qui sont déclarés : `ruche get {}`", key.kind),
        };
        return Err(coded(
            StatusCode::NOT_FOUND,
            "R1301",
            format!("`{key}` n'existe pas"),
            Some(&aide),
        ));
    }
    Ok(())
}

/// Clé du service ou de la tâche de ce nom.
fn programme(ctx: &ApiContext, ns: &NamespacePath, name: &Name) -> ObjectKey {
    let connue = ctx.state.read().cle_programme(ns, name);
    connue.unwrap_or_else(|| key(ns, name))
}

/// `POST /v1/restart/<namespace>/<service>`, et `POST /v1/lancer/…` pour une
/// tâche.
pub(crate) async fn restart(
    ctx: &ApiContext,
    id: &Identity,
    kind: Kind,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    let key = ObjectKey {
        kind,
        ..key(ns, name)
    };
    let tache = kind == Kind::Tache;
    let action = if tache { "lancer" } else { "restart" };
    if let Err(r) = allowed(ctx, id, Verb::Write, action, &key).await {
        return r;
    }
    if ctx.state.read().stopped(ns, name).is_some() {
        return coded(
            StatusCode::CONFLICT,
            "R1310",
            format!("`{key}` est arrêté"),
            Some(&format!("`ruche start {name} -n {ns}` le relance")),
        );
    }
    let la_bas = match sur(ctx, &key) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let etats = ctx.operator.taches();
    let etat = etats.get(&format!("{ns}/{name}")).filter(|_| tache);
    if la_bas.is_none() && etat.is_some_and(|e| e.en_cours.is_some()) {
        return coded(
            StatusCode::CONFLICT,
            "R1311",
            format!("`{key}` tourne déjà"),
            Some(&format!(
                "attendez sa fin, ou arrêtez-la : `ruche stop {name} -n {ns}`, puis `ruche start`"
            )),
        );
    }
    if let Err(e) = record(ctx, id, action, &key.to_string(), Outcome::Ok).await {
        return unavailable(&e);
    }
    match &la_bas {
        None if tache => ctx.operator.lancer(ns, name),
        None => ctx.operator.restart(ns, name),
        Some(machine) => {
            let par = id.person.as_ref().map_or(id.name.as_str(), Name::as_str);
            if let Err(e) = ctx.noeuds.relancer(machine, ns, name, par).await {
                note(ctx, id, action, &key.to_string(), Outcome::Erreur).await;
                return crate::noeud::refus(&e);
            }
        }
    }
    ruche_journal::info!("{key} : lancement demandé par {}", id.name);
    json_body(
        StatusCode::OK,
        json!({ "key": key.to_string(), "machine": la_bas }),
    )
}

/// Ce que relancer ce service ferait dépasser. Avec `ici`, les ordres retenus
/// par cette machine comptent aussi.
fn trop_relance(ctx: &ApiContext, key: &ObjectKey, ici: bool) -> Option<Diagnostic> {
    let etat = ctx.state.read();
    let avant = match ici {
        true => etat.avec_arrets_ici(),
        false => etat.copie(),
    };
    drop(etat);
    let mut apres = avant.copie();
    apres.essayer(Command::start(&key.namespace, &key.name));
    let par = format!("`{}/{}`", key.namespace, key.name);
    crate::quota::refus(&avant, &apres, &par).into_iter().next()
}

/// `POST /v1/stop/<namespace>/<service>` et `POST /v1/start/…`. L'arrêt est
/// gardé dans l'état : il survit à un redémarrage de Ruche et à `apply`.
pub(crate) async fn stop_or_start(
    ctx: &ApiContext,
    id: &Identity,
    stop: bool,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    let key = programme(ctx, ns, name);
    let (action, done) = match stop {
        true => ("stop", "arrêté"),
        false => ("start", "relancé"),
    };
    if let Err(r) = allowed(ctx, id, Verb::Write, action, &key).await {
        return r;
    }
    let target = key.to_string();
    // Relancer reprend de la mémoire : un `apply` finit d'abord ce qu'il a
    // contrôlé. Arrêter en rend toujours, donc n'attend personne.
    let limite = !stop && crate::quota::concerne(&ctx.state.read(), &key);
    let _namespaces = match limite {
        true => Some(NAMESPACES.lock().await),
        false => None,
    };
    let change = ctx.state.read().stopped(ns, name).is_some() != stop;
    let compte = limite && change;
    // Sans maître, un service d'ici s'arrête et se relance quand même.
    let retenu = change && lance_ici(ctx, &key) && ctx.noeuds.sauvegarde().is_some();
    if compte && let Some(d) = trop_relance(ctx, &key, retenu) {
        note(ctx, id, action, &target, Outcome::Refus).await;
        return conflict(&d);
    }
    if let Err(e) = record(ctx, id, action, &target, Outcome::Ok).await {
        return unavailable(&e);
    }
    let mut ici = false;
    if change {
        let by = id.person.as_ref().map_or(id.name.as_str(), Name::as_str);
        let command = match stop {
            true => Command::stop(ns, name, by),
            false => Command::start(ns, name),
        };
        ici = retenu;
        let fait = match command {
            c if ici => ctx.noeuds.retenir(&c).map_err(StateError::Raft),
            Command::PutBlob { key: cle, value } if compte => {
                match crate::quota::ecrire(ctx, &key, &[(cle, value)]).await {
                    Ok(_) => Ok(()),
                    Err(Refus::Etat(e)) => Err(e),
                    Err(r) => {
                        note(ctx, id, action, &target, Outcome::Refus).await;
                        return r.reponse();
                    }
                }
            }
            c => ctx.state.write(c).await.map(drop),
        };
        if let Err(e) = fait {
            note(ctx, id, action, &target, Outcome::Erreur).await;
            return crate::noeud::ecriture_refusee(&e);
        }
        ruche_journal::info!("{key} : {done} par {}", id.name);
    }
    json_body(
        StatusCode::OK,
        json!({ "key": target, "change": change, "ici": ici }),
    )
}

/// Machine à qui parler de ce service ; `None` : celle-ci.
fn sur(ctx: &ApiContext, key: &ObjectKey) -> Result<Option<String>, Box<Response<Body>>> {
    let etat = ctx.state.read();
    let Placement::Cluster { moi, registre } = ctx.state.placement(&etat) else {
        return Ok(None);
    };
    let Some(s) = etat.get(key).and_then(|v| v.value.programme()) else {
        return Ok(None);
    };
    // Pendant un déménagement ou un secours, celle qui sert.
    let Some(m) = ctx.state.placement(&etat).sert(&etat, Some(s)) else {
        let msg = format!("la machine de `{key}` n'est plus dans le cluster");
        let aide = "choisissez-lui une machine avec `node`, puis `ruche apply`";
        return Err(Box::new(coded(
            StatusCode::CONFLICT,
            "R1526",
            msg,
            Some(aide),
        )));
    };
    let nom = registre.numero(m).map(|m| m.nom.to_string());
    Ok(nom.filter(|_| m != moi))
}

/// Refus de ce qui ne se fait que sur la machine du service ; `commande` est à
/// y lancer.
pub(crate) fn ailleurs(
    ctx: &ApiContext,
    key: &ObjectKey,
    commande: &str,
) -> Option<Response<Body>> {
    if lance_ici(ctx, key) {
        return None;
    }
    let machine = match sur(ctx, key) {
        Ok(m) => m?,
        Err(r) => return Some(*r),
    };
    Some(coded(
        StatusCode::CONFLICT,
        "R1529",
        format!("`{key}` tourne sur {machine}"),
        Some(&format!(
            "lancez cette commande sur {machine} : `{commande} {} -n {}`",
            key.name, key.namespace
        )),
    ))
}

/// Vrai si cette machine fait tourner ce service.
fn lance_ici(ctx: &ApiContext, key: &ObjectKey) -> bool {
    let etat = ctx.state.read();
    let s = etat.get(key).and_then(|v| v.value.programme());
    s.is_some_and(|s| ctx.state.placement(&etat).lance(&etat, s))
}

/// Rappel à qui redéclare un service arrêté.
pub(crate) fn still_stopped(
    ctx: &ApiContext,
    ns: &NamespacePath,
    name: &Name,
) -> Option<Diagnostic> {
    ctx.state.read().stopped(ns, name)?;
    let msg = format!("`{name}` est arrêté : cette déclaration est gardée sans le lancer");
    Some(
        Diagnostic::warning("W0243", msg)
            .help(format!("pour le lancer : `ruche start {name} -n {ns}`")),
    )
}

/// Un dixième de la machine, entre 256 Mio et 1 Gio, pour le système et Ruche.
pub(crate) fn system_share(total: u64) -> u64 {
    (total / 10).clamp(256 << 20, 1 << 30)
}

/// Processeur que ce service peut demander, tous conteneurs et toutes copies compris.
pub(crate) fn cpu_promised_to(s: &ServiceSpec) -> u64 {
    let added = s.containers.values().map(|c| u64::from(c.resources.cpu.0));
    let one = u64::from(s.resources.cpu.0) + added.sum::<u64>();
    one.saturating_mul(s.copies.into())
}

/// Les services lancés peuvent-ils demander ensemble plus que la machine n'a ?
/// `state` a déjà la nouvelle déclaration ; dit seulement quand elle en promet davantage
/// qu'`avant`. Un avertissement et non un refus : une limite n'est pas toujours atteinte.
pub(crate) fn overpromised(
    ctx: &ApiContext,
    avant: &Store,
    state: &Store,
    new: &ServiceSpec,
) -> Option<Diagnostic> {
    let places = ctx.state.placement(state);
    if state.stopped(&new.namespace, &new.name).is_some() {
        return None;
    }
    let sur = places.de(state, new).and_then(|p| p.machine);
    let total = match &places {
        Placement::Cluster { moi, registre } if sur != Some(*moi) => {
            ctx.noeuds.memoire(registre.numero(sur?)?.nom.as_str())?
        }
        _ => ctx.operator.memory()?,
    };
    let before = avant.cle_programme(&new.namespace, &new.name);
    let before = before.and_then(|k| avant.get(&k)?.value.programme());
    let before = before.map_or(0, quota::memoire);
    let mut others = 0u64;
    for s in state.programmes(None) {
        let autre = s.namespace != new.namespace || s.name != new.name;
        if autre
            && places.de(state, s).and_then(|p| p.machine) == sur
            && state.stopped(&s.namespace, &s.name).is_none()
        {
            others = others.saturating_add(quota::memoire(s));
        }
    }
    let wanted = quota::memoire(new);
    let promised = others.saturating_add(wanted);
    let share = system_share(total);
    let room = total.saturating_sub(share);
    if promised <= room || wanted <= before {
        return None;
    }
    let msg = format!(
        "{} promis aux services, pour {} disponibles : la machine a {}, dont {} gardés pour le système",
        human(promised),
        human(room),
        human(total),
        human(share)
    );
    Some(Diagnostic::warning("W0244", msg).help(
        "si tous s'en servent à la fois, le noyau en arrêtera : baissez `memory`, ou arrêtez un service avec `ruche stop`",
    ))
}

/// Une valeur JSON par ligne.
pub(crate) const NDJSON: HeaderValue = HeaderValue::from_static("application/x-ndjson");
/// Lignes renvoyées sans précision, et au plus.
pub(crate) const LINES: usize = 100;
const LINES_MAX: usize = 10_000;
/// Fin de journal relue au plus.
const TAIL_MAX: u64 = 4 << 20;
/// Lu au plus à chaque tour, par instance.
const CHUNK: u64 = 256 << 10;
/// Une ligne plus longue est coupée : une instance qui n'écrit jamais de fin
/// de ligne ne remplit pas la mémoire du démon.
const LINE_MAX: usize = 16 << 10;
/// Dit à qui suit un journal que des lignes lui ont échappé.
const SKIPPED: &str = "[ruche] lignes perdues : le service écrit plus vite que ce suivi";
/// Rythme du suivi : plus court que celui du réconciliateur, qui retire les
/// instances finies.
const POLL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct Query {
    pub(crate) lines: Option<usize>,
    pub(crate) follow: bool,
    pub(crate) previous: bool,
    pub(crate) instance: Option<String>,
    pub(crate) level: Option<Level>,
}

pub(crate) fn query(q: &str) -> Result<Query, String> {
    let mut out = Query::default();
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "lignes" => {
                let n = v.parse().ok().filter(|n| *n <= LINES_MAX);
                out.lines = Some(n.ok_or_else(|| {
                    format!("nombre de lignes `{v}` invalide : de 0 à {LINES_MAX}")
                })?);
            }
            "niveau" => {
                let known = Level::ALL.map(Level::as_str).join(", ");
                let l = Level::parse(v);
                out.level = Some(l.ok_or_else(|| format!("niveau `{v}` inconnu : {known}"))?);
            }
            "suivre" => out.follow = true,
            "precedente" => out.previous = true,
            "instance" => out.instance = Some(v.to_owned()),
            _ => return Err(format!("paramètre inconnu `{k}`")),
        }
    }
    Ok(out)
}

/// Lecture en cours d'un journal. Le fichier reste ouvert : ses dernières
/// lignes se lisent encore quand l'instance vient d'être retirée.
struct Tail {
    instance: String,
    file: File,
    offset: u64,
    /// Début de ligne sans sa fin.
    rest: Vec<u8>,
}

impl Tail {
    fn open(instance: &str, path: &Path) -> std::io::Result<Tail> {
        Ok(Tail {
            instance: instance.to_owned(),
            file: File::open(path)?,
            offset: 0,
            rest: vec![],
        })
    }

    fn read(&mut self, max: u64) -> std::io::Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut b = Vec::new();
        (&mut self.file).take(max).read_to_end(&mut b)?;
        self.offset += b.len() as u64;
        Ok(b)
    }

    /// Les `n` dernières lignes. Avec `keep`, une ligne encore sans fin
    /// attend sa suite au lieu d'être rendue.
    fn last(&mut self, n: usize, keep: bool) -> std::io::Result<Vec<Vec<u8>>> {
        let len = self.file.metadata()?.len();
        self.offset = len.saturating_sub(TAIL_MAX);
        let cut = self.offset > 0;
        let b = self.read(len - self.offset)?;
        let from = match b.iter().position(|c| *c == b'\n') {
            Some(i) if cut => i + 1,
            _ => 0,
        };
        let mut out = self.lines(&b[from..]);
        if !keep && !self.rest.is_empty() {
            out.push(std::mem::take(&mut self.rest));
        }
        Ok(out.split_off(out.len().saturating_sub(n)))
    }

    /// Lignes écrites depuis la dernière lecture.
    fn next(&mut self) -> std::io::Result<Vec<Vec<u8>>> {
        let skipped = self.skip_freed();
        // Journal vidé par l'application ou l'exploitant : on repart du début.
        if self.file.metadata()?.len() < self.offset {
            self.offset = 0;
            self.rest.clear();
        }
        let b = self.read(CHUNK)?;
        if !skipped {
            return Ok(self.lines(&b));
        }
        // La première ligne a perdu son début.
        let from = b
            .iter()
            .position(|c| *c == b'\n')
            .map_or(b.len(), |i| i + 1);
        let mut out = vec![SKIPPED.as_bytes().to_vec()];
        out.extend(self.lines(&b[from..]));
        Ok(out)
    }

    /// Le démon rend au disque le début d'un journal trop long : un suivi en
    /// retard reprend aux premières lignes gardées.
    fn skip_freed(&mut self) -> bool {
        match rustix::fs::seek(&self.file, rustix::fs::SeekFrom::Data(self.offset)) {
            Ok(data) if data > self.offset => {
                self.offset = data;
                self.rest.clear();
                true
            }
            _ => false,
        }
    }

    /// Tout ce qui reste d'une instance retirée.
    fn finish(mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        // Bornée : un journal ne grandit plus, mais peut avoir pris du retard.
        for _ in 0..TAIL_MAX / CHUNK {
            match self.next() {
                Ok(l) if !l.is_empty() => out.extend(l),
                _ => break,
            }
        }
        if !self.rest.is_empty() {
            out.push(self.rest);
        }
        out
    }

    fn lines(&mut self, b: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for part in b.split_inclusive(|c| *c == b'\n') {
            self.rest.extend_from_slice(part);
            if self.rest.last() == Some(&b'\n') {
                self.rest.pop();
                out.push(std::mem::take(&mut self.rest));
            } else if self.rest.len() >= LINE_MAX {
                out.push(std::mem::take(&mut self.rest));
            }
        }
        out
    }
}

/// Une ligne JSON par ligne de journal.
fn events(out: &mut Vec<u8>, instance: &str, previous: bool, lines: Vec<Vec<u8>>) {
    for l in lines {
        let mut e = json!({ "instance": instance, "ligne": String::from_utf8_lossy(&l) });
        if previous {
            e["precedente"] = json!(true);
        }
        out.extend(e.to_string().into_bytes());
        out.push(b'\n');
    }
}

struct Follow {
    operator: Arc<dyn Operator>,
    ns: NamespacePath,
    name: Name,
    only: Option<String>,
    tails: Vec<Tail>,
}

impl Follow {
    fn wants(&self, id: &str) -> bool {
        self.only.as_ref().is_none_or(|o| o == id)
    }

    /// Un tour : nouvelles instances, nouvelles lignes, instances parties.
    fn turn(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let present = self.operator.logs(&self.ns, &self.name);
        for l in &present {
            if self.wants(&l.instance)
                && self.tails.iter().all(|t| t.instance != l.instance)
                && let Ok(t) = Tail::open(&l.instance, &l.path)
            {
                self.tails.push(t);
            }
        }
        for mut t in std::mem::take(&mut self.tails) {
            if present.iter().any(|l| l.instance == t.instance) {
                if let Ok(lines) = t.next() {
                    events(&mut out, &t.instance, false, lines);
                }
                self.tails.push(t);
            } else {
                let id = t.instance.clone();
                events(&mut out, &id, false, t.finish());
                let end = json!({ "instance": id, "fin": true });
                out.extend(format!("{end}\n").into_bytes());
            }
        }
        out
    }
}

/// Premières lignes, puis de quoi suivre. Accès au disque.
fn start(
    operator: Arc<dyn Operator>,
    ns: NamespacePath,
    name: Name,
    q: Query,
) -> Result<(Vec<u8>, Follow), Response<Body>> {
    let n = q.lines.unwrap_or(LINES);
    let present = operator.logs(&ns, &name);
    let previous = operator.previous_log(&ns, &name);
    let wanted = |l: &LogFile| q.instance.as_ref().is_none_or(|i| *i == l.instance);
    let mut chosen: Vec<LogFile> = match q.previous {
        true => vec![],
        false => present.iter().filter(|l| wanted(l)).cloned().collect(),
    };
    // Entre deux redémarrages, la réponse est dans la précédente.
    let old = chosen.is_empty();
    if old {
        chosen.extend(previous.clone().filter(|l| wanted(l)));
    }
    if chosen.is_empty() && (q.previous || q.instance.is_some() || !q.follow) {
        let known: Vec<String> = present
            .into_iter()
            .chain(previous)
            .map(|l| l.instance)
            .collect();
        let (msg, help) = if known.is_empty() {
            (
                format!("aucun journal pour `{name}` : aucune instance n'a encore été lancée"),
                "`ruche status` dit ce qui bloque".to_owned(),
            )
        } else {
            (
                "aucun journal pour cette instance".to_owned(),
                format!("instances connues : {}", known.join(", ")),
            )
        };
        return Err(coded(StatusCode::NOT_FOUND, "R1302", msg, Some(&help)));
    }
    let mut out = Vec::new();
    let mut tails = Vec::new();
    for l in chosen {
        let keep = q.follow && !old;
        let read = Tail::open(&l.instance, &l.path).and_then(|mut t| Ok((t.last(n, keep)?, t)));
        match read {
            Ok((lines, t)) => {
                events(&mut out, &l.instance, old, lines);
                if keep {
                    tails.push(t);
                }
            }
            // Retirée entre-temps.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(coded(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "R1303",
                    format!("journal de `{}` illisible : {e}", l.instance),
                    None,
                ));
            }
        }
    }
    let follow = Follow {
        operator,
        ns,
        name,
        only: q.instance,
        tails,
    };
    Ok((out, follow))
}

/// `GET /v1/logs/<namespace>/<service>?lignes=&suivre&precedente&instance=`
pub(crate) async fn logs(
    ctx: &ApiContext,
    who: Who,
    ns: &NamespacePath,
    name: &Name,
    brute: &str,
) -> Response<Body> {
    let key = programme(ctx, ns, name);
    if let Err(r) = allowed(ctx, &who(), Verb::Read, "logs", &key).await {
        return r;
    }
    let q = match query(brute) {
        Ok(q) if q.level.is_some() => {
            let msg = "`niveau` ne vaut que pour le journal de Ruche";
            return coded(StatusCode::BAD_REQUEST, "R1304", msg, None);
        }
        Ok(q) => q,
        Err(e) => return coded(StatusCode::BAD_REQUEST, "R1304", e, None),
    };
    let la_bas = match sur(ctx, &key) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let lu = match la_bas {
        None => lire(ctx.operator.clone(), ns.clone(), name.clone(), q).await,
        Some(machine) => match ctx.noeuds.journal(&machine, ns, name, brute).await {
            Ok(j) if j.statut == StatusCode::OK.as_u16() => Ok(j.suite),
            Ok(j) => Err(la_bas_non(j).await),
            Err(e) => Err(crate::noeud::refus(&e)),
        },
    };
    let lignes = match lu {
        Ok(l) => l,
        Err(r) => return r,
    };
    // Droit retiré ou service supprimé : le suivi s'arrête.
    let ctx = ctx.clone();
    let permis =
        move || verb_check(&who(), Verb::Read, &key).is_ok() && stored(&ctx, &key).is_some();
    let body = tant_que(lignes, permis).map(|b| Ok::<_, Infallible>(Frame::data(Bytes::from(b))));
    let mut r = Response::new(BodyExt::boxed_unsync(StreamBody::new(body.boxed())));
    r.headers_mut().insert("content-type", NDJSON);
    r
}

/// Refus d'une autre machine : taille et durée au plus.
const REFUS_MAX: usize = 64 << 10;
const REFUS_DELAI: Duration = Duration::from_secs(10);

/// Refus d'une autre machine, rendu tel quel.
async fn la_bas_non(j: Journal) -> Response<Body> {
    // Piratée, elle pourrait en envoyer sans fin.
    let mut corps = Vec::new();
    let mut suite = j.suite;
    let lire = async {
        while let Some(l) = suite.next().await {
            corps.extend(l);
            if corps.len() > REFUS_MAX {
                break;
            }
        }
    };
    let entier = tokio::time::timeout(REFUS_DELAI, lire).await.is_ok();
    if !entier || corps.len() > REFUS_MAX {
        let msg = "l'autre machine a refusé, sans réponse lisible";
        return coded(StatusCode::BAD_GATEWAY, "R1531", msg, None);
    }
    let mut r = raw_json(corps);
    *r.status_mut() = StatusCode::from_u16(j.statut).unwrap_or(StatusCode::BAD_GATEWAY);
    r
}

/// Rend `lignes` tant que `permis` le dit, revu à chaque tour.
fn tant_que(
    lignes: Lignes,
    permis: impl Fn() -> bool + Send + 'static,
) -> impl Stream<Item = Vec<u8>> + Send {
    let etat = (lignes, tokio::time::interval(POLL), permis);
    futures::stream::unfold(etat, |(mut lignes, mut horloge, permis)| async move {
        loop {
            tokio::select! {
                biased;
                _ = horloge.tick() => if !permis() { return None },
                l = lignes.next() => return Some((l?, (lignes, horloge, permis))),
            }
        }
    })
}

/// Journal d'un service de cette machine, pour une autre qui l'a demandé avec
/// la même requête.
pub async fn journal(
    operator: Arc<dyn Operator>,
    ns: NamespacePath,
    name: Name,
    requete: &str,
) -> Journal {
    let q = query(requete).map_err(|e| coded(StatusCode::BAD_REQUEST, "R1304", e, None));
    let lu = match q {
        Ok(q) => lire(operator, ns, name, q).await,
        Err(r) => Err(r),
    };
    match lu {
        Ok(suite) => Journal {
            statut: StatusCode::OK.as_u16(),
            suite,
        },
        Err(r) => {
            let statut = r.status().as_u16();
            let corps = r.into_body().collect().await;
            let corps = corps.map(|c| c.to_bytes().to_vec()).unwrap_or_default();
            Journal {
                statut,
                suite: futures::stream::iter([corps]).boxed(),
            }
        }
    }
}

/// Journal d'un service de cette machine : ce qui est écrit, puis la suite si
/// elle est demandée.
async fn lire(
    op: Arc<dyn Operator>,
    ns: NamespacePath,
    name: Name,
    q: Query,
) -> Result<Lignes, Response<Body>> {
    let follow = q.follow;
    let first = tokio::task::spawn_blocking(move || start(op, ns, name, q)).await;
    let (head, state) = first.unwrap_or_else(|e| {
        Err(coded(
            StatusCode::INTERNAL_SERVER_ERROR,
            "R1303",
            e.to_string(),
            None,
        ))
    })?;
    let head = futures::stream::iter((!head.is_empty()).then_some(head));
    let more = follow.then(|| {
        futures::stream::unfold(state, |mut f| async move {
            loop {
                tokio::time::sleep(POLL).await;
                let (out, next) = tokio::task::spawn_blocking(move || (f.turn(), f))
                    .await
                    .ok()?;
                f = next;
                if !out.is_empty() {
                    return Some((out, f));
                }
            }
        })
    });
    Ok(head.chain(futures::stream::iter(more).flatten()).boxed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn text(l: Vec<Vec<u8>>) -> Vec<String> {
        l.into_iter()
            .map(|l| String::from_utf8(l).unwrap())
            .collect()
    }

    #[test]
    fn tail_keeps_the_last_lines_and_follows() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(f, "un\ndeux\ntrois\nqua").unwrap();
        let mut t = Tail::open("i", f.path()).unwrap();
        assert_eq!(text(t.last(2, false).unwrap()), ["trois", "qua"]);
        assert_eq!(text(t.last(2, true).unwrap()), ["deux", "trois"]);
        write!(f, "tre\ncinq").unwrap();
        assert_eq!(text(t.next().unwrap()), ["quatre"]);
        f.as_file().set_len(0).unwrap();
        f.rewind().unwrap();
        writeln!(f, "vidé").unwrap();
        assert_eq!(text(t.next().unwrap()), ["vidé"], "journal vidé");
        write!(f, "fin").unwrap();
        assert_eq!(text(t.finish()), ["fin"]);
    }

    #[test]
    fn status_merges_what_machines_say() {
        let vue = |id: &str, etat: &str, ready| ServiceView {
            instances: vec![(id.into(), etat.into())],
            ready,
            ..ServiceView::default()
        };
        let sur = |v: ServiceView, il_y_a| EtatRecu {
            etat: crate::noeud::EtatMachine {
                services: Some([("a/web".to_owned(), v)].into()),
                memoire: None,
                ..Default::default()
            },
            il_y_a,
        };
        let ici = BTreeMap::from([("a/web".to_owned(), vue("web-1", "prête", 1))]);
        let nom = |m: &str| Some(m.to_owned());
        // Seule : rien ne nomme de machine.
        let v = Vues::de("a/web", Some(&ici), &BTreeMap::new(), [&None, &None]);
        assert_eq!((v.connu, v.pretes, v.invisible), (true, 1, false));
        assert_eq!(
            v.instances,
            [json!({ "id": "web-1", "etat": "prête" })],
            "comme avant"
        );
        // En déménagement : les deux machines comptent.
        let tous = BTreeMap::from([
            ("dsm01".to_owned(), sur(vue("web-1", "prête", 1), None)),
            ("pc".to_owned(), sur(vue("web-2", "démarrage", 0), None)),
        ]);
        let v = Vues::de("a/web", None, &tous, [&nom("pc"), &nom("dsm01")]);
        assert_eq!((v.pretes, v.instances.len(), v.secours), (1, 2, None));
        // pc perdue, dsm01 a pris le relais : pc ne compte plus.
        let mut tous = tous;
        tous.insert("pc".into(), sur(vue("web-2", "prête", 1), Some(40)));
        let v = Vues::de("a/web", None, &tous, [&nom("pc"), &nom("dsm01")]);
        assert_eq!((v.pretes, v.instances.len(), v.il_y_a), (1, 1, None));
        assert_eq!(v.secours, nom("dsm01"));
        // Sans relais : son dernier état, avec son âge.
        let v = Vues::de("a/web", None, &tous, [&nom("pc"), &None]);
        assert_eq!((v.pretes, v.il_y_a), (1, Some(40)));
        // Rien de reçu : on ne dit pas qu'il est à l'arrêt.
        let v = Vues::de("a/web", None, &tous, [&nom("ionos"), &None]);
        assert!(v.invisible && !v.connu);
    }

    #[test]
    fn late_follow_skips_what_was_freed() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "début").unwrap();
        let mut t = Tail::open("i", f.path()).unwrap();
        assert_eq!(text(t.next().unwrap()), ["début"]);
        while f.as_file().metadata().unwrap().len() < 1 << 20 {
            f.write_all(&[&[b'x'; 99][..], b"\n"].concat()).unwrap();
        }
        writeln!(f, "fin").unwrap();
        f.as_file().sync_all().unwrap();
        use rustix::fs::FallocateFlags as F;
        rustix::fs::fallocate(&f, F::PUNCH_HOLE | F::KEEP_SIZE, 0, 960 << 10).unwrap();
        let got = text(t.finish());
        assert_eq!(got[0], SKIPPED);
        assert_eq!(got.last().unwrap(), "fin");
        assert!(got[1..got.len() - 1].iter().all(|l| l.len() == 99));
        assert!(got.len() > 600, "{}", got.len());
    }

    #[test]
    fn huge_logs_are_bounded() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let line = [b'x'; 1023];
        for _ in 0..6 << 10 {
            f.write_all(&line).unwrap();
            f.write_all(b"\n").unwrap();
        }
        let mut t = Tail::open("i", f.path()).unwrap();
        let all = t.last(LINES_MAX, false).unwrap();
        assert!((4000..=4096).contains(&all.len()), "{}", all.len());
        assert!(all.iter().all(|l| l.len() == 1023), "aucune ligne coupée");

        // Une seule ligne sans fin : gardée en morceaux, jamais entière.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&vec![b'y'; 1 << 20]).unwrap();
        let mut t = Tail::open("i", f.path()).unwrap();
        t.next().unwrap();
        assert!(t.rest.len() < LINE_MAX);
    }

    #[test]
    fn query_is_checked() {
        assert!(query("lignes=20000").is_err());
        assert!(query("lignes=-1").is_err());
        assert!(query("inconnu=1").is_err());
        assert!(query("niveau=fort").is_err());
        assert_eq!(query("niveau=erreur").unwrap().level, Some(Level::Error));
        let q = query("lignes=5&suivre=1&instance=web-1").unwrap();
        assert_eq!((q.lines, q.follow, q.previous), (Some(5), true, false));
        assert_eq!(q.instance.as_deref(), Some("web-1"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_endless_refusal_is_cut() {
        let sans_fin = futures::stream::repeat(vec![b' '; 1024]).boxed();
        let muet = futures::stream::pending().boxed();
        for suite in [sans_fin, muet] {
            let r = la_bas_non(Journal { statut: 404, suite }).await;
            assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        }
        let suite = futures::stream::iter([b"{}".to_vec()]).boxed();
        let r = la_bas_non(Journal { statut: 404, suite }).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
}
