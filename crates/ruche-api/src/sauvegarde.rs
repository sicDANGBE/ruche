//! Sauvegardes : clé des copies, donnée contre 2 parts de la clé maître, et
//! ordres d'administrateur (copier, reconnaître un disque, changer de clé).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{DisqueSpec, Genre, Kind, Object, ObjectKey, ServiceSpec, UsageDisque};
use ruche_core::{Name, NameError, NamespacePath};
use ruche_debug::trame::Trame;
use ruche_state::{Placement, Store};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::audit::unavailable;
use crate::server::{
    ApiContext, Body, coded, commit, error, json_body, note, platform, read_json, shares,
};
use crate::services::ailleurs;
use crate::session::Live;

pub(crate) const TARGET: &str = "plateforme";

/// Mot de passe des copies d'une machine : effacé de la mémoire après usage,
/// jamais montré par `{:?}`.
#[derive(Clone, PartialEq, Eq)]
pub struct MotDePasse(Zeroizing<String>);

impl From<String> for MotDePasse {
    fn from(s: String) -> Self {
        MotDePasse(s.into())
    }
}

impl std::ops::Deref for MotDePasse {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MotDePasse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MotDePasse(***)")
    }
}

/// Pourquoi le mot de passe des copies n'a pas été donné.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleCopieError {
    /// La clé reste à créer, et Ruche est verrouillé.
    Verrouille,
    /// Parts illisibles ou fausses.
    Parts(String),
    /// Un témoin n'ouvre aucun secret.
    Temoin,
    /// Ni clé, ni disque de sauvegarde : il n'y a pas de copies.
    SansDisque,
    /// Autre machine inconnue, ou sans clé de copie ; son nom ou son numéro.
    Machine(String),
    /// Clé absente, abîmée ou impossible à enregistrer.
    Echec(String),
}

impl CleCopieError {
    fn response(self) -> Response<Body> {
        use StatusCode as S;
        let (status, code, msg, help) = match self {
            CleCopieError::Verrouille => (
                S::SERVICE_UNAVAILABLE,
                "R1400",
                "Ruche est verrouillé".into(),
                "déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez",
            ),
            CleCopieError::Parts(e) => (
                S::UNPROCESSABLE_ENTITY,
                "R1401",
                e,
                "donnez 2 parts différentes, une par ligne ; après un `ruche rekey`, seules les nouvelles servent",
            ),
            CleCopieError::SansDisque => (
                S::CONFLICT,
                "R1714",
                "aucun disque de sauvegarde n'est déclaré : il n'y a pas de copies à ouvrir".into(),
                "déclarez-en un (`ruche explain disque`) ; pour un disque venu d'ailleurs : `ruche sauvegarde cle --depuis <dossier du dépôt>`",
            ),
            CleCopieError::Temoin => (
                S::CONFLICT,
                "R1717",
                "cette machine est témoin : elle n'ouvre pas les copies".into(),
                "sur une machine de confiance : `ruche sauvegarde cle --machine <nom de la machine copiée>`",
            ),
            CleCopieError::Machine(nom) => (
                S::NOT_FOUND,
                "R1719",
                format!("aucune clé de copie connue pour la machine « {nom} »"),
                "noms : `ruche node` ; chaque machine crée sa clé elle-même, à sa première copie ; pour une machine sortie du cluster, donnez son numéro, ou `--depuis <dossier du dépôt>`",
            ),
            CleCopieError::Echec(e) => (
                S::INTERNAL_SERVER_ERROR,
                "R1718",
                format!("clé des copies indisponible : {e}"),
                "relancez ; si l'erreur reste, `ruche.cle` dans le dépôt donne aussi le mot de passe : `ruche sauvegarde cle --depuis <dossier du dépôt>`",
            ),
        };
        coded(status, code, msg, Some(help))
    }
}

/// Le nom dans `machine=<nom>`, `None` sans paramètre.
fn machine(query: &str) -> Result<Option<Name>, String> {
    match query.split_once('=') {
        None if query.is_empty() => Ok(None),
        Some(("machine", nom)) => nom.parse().map(Some).map_err(|e: NameError| e.to_string()),
        _ => Err("paramètre inconnu : seul `machine` est permis".into()),
    }
}

/// `POST /v1/sauvegarde/cle`, et `?machine=<nom>` pour une autre machine.
pub(crate) async fn key(
    ctx: &ApiContext,
    id: &Identity,
    query: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "sauvegarde-cle";
    let given = match shares(ctx, id, ACTION, req).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let autre = match machine(query) {
        Ok(m) => m,
        Err(e) => {
            note(ctx, id, ACTION, TARGET, Outcome::Refus).await;
            return error(StatusCode::BAD_REQUEST, e, None);
        }
    };
    let machine = match ctx.sealer.copy_machine(&given, autre.as_ref()) {
        Ok(n) => n,
        Err(e) => return refused(ctx, id, e).await,
    };
    // Sans trace possible, aucune clé n'est créée et rien ne sort.
    let details = Some(json!({ "machine": machine }));
    if let Err(e) = commit(ctx, id, ACTION, TARGET, Outcome::Ok, details).await {
        return unavailable(&e);
    }
    match ctx.sealer.copy_password(&given, machine).await {
        Ok(mot) => {
            let v = json!({ "machine": machine, "mot_de_passe": &*mot });
            json_body(StatusCode::OK, v)
        }
        Err(e) => refused(ctx, id, e).await,
    }
}

async fn refused(ctx: &ApiContext, id: &Identity, e: CleCopieError) -> Response<Body> {
    let outcome = match e {
        CleCopieError::Echec(_) => Outcome::Erreur,
        _ => Outcome::Refus,
    };
    note(ctx, id, "sauvegarde-cle", TARGET, outcome).await;
    e.response()
}

/// Copies des services et de l'état de cette machine.
pub trait Sauvegardes: Send + Sync {
    /// Services qui ont un disque où aller, dans l'ordre où les copier.
    fn a_copier(&self, projet: Option<&NamespacePath>) -> Vec<ObjectKey>;
    /// Copie un service, et rend un objet JSON par disque.
    fn copier<'a>(&'a self, service: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>>;
    /// Vrai si l'état de Ruche se copie d'ici.
    fn etat_a_copier(&self) -> bool;
    /// Copie l'état de Ruche, ces services, puis l'état encore s'il a changé.
    fn tout<'a>(&'a self, services: &'a [ObjectKey]) -> BoxFuture<'a, Vec<Value>>;
    /// Reconnaît un disque neuf ; rien s'il n'est pas déclaré. S'il est ici : `dossier` et
    /// `part`, ouverts aux autres machines. L'erreur : `code`, `erreur` et `aide`.
    fn accepter<'a>(&'a self, disque: &'a Name) -> BoxFuture<'a, Result<Option<Value>, Value>>;
    /// Accepte que la copie d'un service ait rétréci de plus de moitié, ou renonce à ses
    /// données abîmées : le ménage de ses vieilles copies reprend. `vues` : les
    /// `a_accepter` du tableau, tels que montrés ; autre chose est refusé. L'erreur :
    /// `code`, `erreur` et `aide`.
    fn accepter_petite(&self, service: &ObjectKey, vues: &[String]) -> Result<(), Value>;
    /// Ce que `ruche status` doit dire du ménage : disques en panne, état de Ruche.
    fn menage(&self) -> Vec<String>;
    /// Ce qui ne va pas dans les copies de cette machine, un objet JSON par problème :
    /// `code`, `titre`, `detail`, `remede`, et `dit` si la ligne du service le dit déjà. Le
    /// titre ne change pas tant que le problème est le même.
    fn problemes(&self) -> Vec<Value>;
    /// Ce qu'un arrêt de Ruche couperait en ce moment : `copie` ou `restauration`.
    fn occupation(&self) -> Option<&'static str>;
    /// Change la clé des copies de cette machine ; rend le nom du dépôt neuf.
    fn renouveler(&self) -> BoxFuture<'_, Result<String, String>>;
    /// Où en sont les copies de chaque service, sans toucher aux disques.
    fn tableau(&self) -> Vec<Value>;
    /// Les copies d'un service, lues sur ses disques : un objet JSON par disque.
    fn lister<'a>(&'a self, service: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>>;
    /// Remet un service comme il était. La suite se fait par des trames :
    ///
    /// - [`Trame::Avis`] : ce qui avance ;
    /// - [`Trame::Donnees`] : un objet JSON, `proposition` (à accepter par
    ///   `Ligne("oui")`), `fait`, ou une erreur ;
    /// - [`Trame::Interruption`], ou la fermeture d'`input`, arrête tout tant que
    ///   l'accord n'est pas donné ;
    /// - [`Trame::Cloture`] vient toujours, en dernier.
    fn restaurer(self: Arc<Self>, r: Restauration) -> Live;
    /// Recharge la dernière copie d'une base dans une instance à part, l'exporte à nouveau
    /// et compare, sans toucher au service ; `depuis` : la copie de ce disque. Rend
    /// `resultat` (`identique`, `different`, `incomparable`, `echec` ou `reporte`), `mauvais`,
    /// `raison`, `disque`, `copie`, `prise`, `octets` et `secondes`. L'erreur, rien à essayer :
    /// `code`, `erreur` et `aide`.
    fn mettre_a_l_essai(
        self: Arc<Self>,
        service: ObjectKey,
        depuis: Option<Name>,
    ) -> BoxFuture<'static, Result<Value, Value>>;
    /// Relance à part tout un projet, avec ses dernières copies, sans réseau vers l'extérieur.
    /// Rend `resultat` (`pret`, `echec` ou `reporte`), `mauvais`, `raison` et `services`. Rien
    /// de ce que les services écrivent n'y est. L'erreur, rien à essayer : `code`, `erreur` et
    /// `aide`.
    fn mettre_un_projet_a_l_essai(
        self: Arc<Self>,
        projet: NamespacePath,
    ) -> BoxFuture<'static, Result<Value, Value>>;
    /// Le dernier essai de chaque projet.
    fn projets(&self) -> Vec<Value>;
    /// Ce que `ruche status` doit dire des volumes d'un service, par `projet/service`.
    fn alertes(&self) -> BTreeMap<String, Vec<String>>;
    /// Vrai si un disque de sauvegarde dit que ce serveur a été remonté ailleurs.
    fn remplacee(&self) -> bool;
    /// Ce que `ruche restaurer --machine` doit savoir de ce serveur.
    fn serveur(&self) -> Value;
    /// Rend leurs volumes aux services d'un serveur remonté d'une copie. Mêmes trames
    /// que [`Sauvegardes::restaurer`], sans accord : il a été donné avant.
    fn remonter(self: Arc<Self>, demande: Value) -> Live;
}

fn sans_copies() -> Live {
    let (input, _) = mpsc::channel(1);
    let (tx, output) = mpsc::channel(1);
    let fin = Trame::Cloture {
        raison: "pas de copies sur ce serveur".into(),
        code: 1,
    };
    let _ = tx.try_send(fin);
    Live { input, output }
}

/// Ce qu'on demande à `ruche restaurer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restauration {
    /// Service.
    pub service: ObjectKey,
    /// Début du numéro d'une copie ; la dernière sinon.
    pub copie: Option<String>,
    /// Disque à lire, et lui seul.
    pub depuis: Option<Name>,
    /// Revenir au volume d'avant la dernière restauration, ou arrêter celle en
    /// cours.
    pub annuler: bool,
    /// Ne plus attendre les fichiers qui arrivent encore (`demarrer_apres`).
    pub renoncer: bool,
    /// La dernière copie d'avant cette heure, en secondes Unix. Sur le disque d'une autre
    /// machine, tout ce qui y est arrivé depuis est ignoré, et ce qui en a été jeté revient.
    pub avant: Option<u64>,
}

/// La machine qui a les volumes d'un service, et donc le copie.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Porteur {
    /// Son nom ; `None` hors d'un cluster, ou si on ne le sait pas encore.
    pub nom: Option<String>,
    /// C'est cette machine.
    pub ici: bool,
    /// Un témoin n'a pas de clé de copie.
    pub temoin: bool,
    /// Elle n'est plus dans le cluster.
    pub perdue: bool,
}

impl Porteur {
    /// Celle de ce service.
    pub fn de(state: &Store, p: &Placement, s: &ServiceSpec) -> Porteur {
        let Placement::Cluster { moi, registre } = p else {
            return Porteur {
                ici: matches!(p, Placement::Seule),
                ..Porteur::default()
            };
        };
        let id = p.de(state, s).and_then(|p| p.machine);
        match id.and_then(|i| registre.numero(i)) {
            Some(m) => Porteur {
                nom: Some(m.nom.to_string()),
                ici: m.id == *moi,
                temoin: registre.temoin(m.id),
                perdue: false,
            },
            None => Porteur {
                nom: s.node.as_ref().map(ToString::to_string),
                perdue: true,
                ..Porteur::default()
            },
        }
    }

    /// Vrai si elle copie sur ce disque sans passer par une autre. Seule, une machine peut
    /// avoir changé de nom : le disque est le sien.
    pub fn a(&self, d: &DisqueSpec) -> bool {
        !self.perdue && self.nom.as_ref().is_none_or(|n| d.lieu.joint_de(n))
    }
}

fn disques(state: &Store) -> impl Iterator<Item = &DisqueSpec> {
    let tous = state.list(Kind::Disque, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Disque(d) if d.usage == UsageDisque::Sauvegarde => Some(d),
        _ => None,
    })
}

fn a_garder(s: &ServiceSpec) -> bool {
    s.sauvegarde.is_some() || s.genre() == Genre::Stateful
}

/// Pourquoi les données d'un service ne sont copiées nulle part ; `None` si elles
/// ont un disque où aller, ou s'il n'y en a pas. Un disque par défaut ne sert qu'à sa
/// machine ; un disque nommé, à toutes celles du cluster.
pub fn sans_copie(state: &Store, p: &Placement, s: &ServiceSpec) -> Option<String> {
    let porteur = Porteur::de(state, p, s);
    // Sa machine est perdue : c'est dit autrement.
    if !a_garder(s) || porteur.perdue {
        return None;
    }
    if porteur.temoin {
        return Some(format!(
            "pas sauvegardé : « {} » est un témoin, sans clé de copie ; ses données ne sont copiées nulle part",
            porteur.nom.unwrap_or_default()
        ));
    }
    let choisi = |d: &DisqueSpec| match &s.sauvegarde {
        Some(r) => r.vers.contains(&d.name) && (porteur.a(d) || dans_le_cluster(p, d)),
        None => d.defaut && porteur.a(d),
    };
    let un = disques(state).any(choisi);
    (!un).then(|| "aucune sauvegarde : ses données ne sont copiées nulle part".into())
}

/// Vrai si la machine de ce disque se joint d'ici.
fn dans_le_cluster(p: &Placement, d: &DisqueSpec) -> bool {
    let Some(machine) = d.lieu.machine() else {
        return true;
    };
    matches!(p, Placement::Cluster { registre, .. } if registre.nommee(machine.as_str()).is_some())
}

/// Disques que `vers` nomme et dont la machine n'est pas dans le cluster, avec leur
/// machine ; et celle du service.
pub(crate) fn vers_ailleurs(
    state: &Store,
    p: &Placement,
    s: &ServiceSpec,
) -> Option<(String, Vec<(Name, Name)>)> {
    let porteur = Porteur::de(state, p, s);
    let r = s.sauvegarde.as_ref()?;
    if porteur.temoin || porteur.perdue {
        return None;
    }
    let loin = disques(state)
        .filter(|d| r.vers.contains(&d.name) && !porteur.a(d) && !dans_le_cluster(p, d));
    let loin = loin.filter_map(|d| Some((d.name.clone(), d.lieu.machine()?.clone())));
    let loin: Vec<_> = loin.collect();
    (!loin.is_empty()).then(|| (porteur.nom.unwrap_or_default(), loin))
}

/// Ceux de [`chez_les_autres`] que ce service n'avait pas avant.
pub(crate) fn nouveaux_ailleurs(
    (avant, p_avant): (&Store, &Placement),
    (apres, p_apres): (&Store, &Placement),
    s: &ServiceSpec,
) -> BTreeMap<Name, Name> {
    let mut chez = chez_les_autres(apres, p_apres, s);
    let k = ObjectKey {
        kind: Kind::Service,
        namespace: s.namespace.clone(),
        name: s.name.clone(),
    };
    if let Some(Object::Service(a)) = avant.get(&k).map(|v| &v.value) {
        let deja = chez_les_autres(avant, p_avant, a);
        chez.retain(|d, _| !deja.contains_key(d));
    }
    chez
}

/// Disques d'autres machines du cluster où ce service se copie, avec leur machine : elles
/// n'y ouvrent rien sans `ruche disque accepter`.
fn chez_les_autres(state: &Store, p: &Placement, s: &ServiceSpec) -> BTreeMap<Name, Name> {
    let porteur = Porteur::de(state, p, s);
    let Some(r) = s.sauvegarde.as_ref().filter(|_| !porteur.temoin) else {
        return BTreeMap::new();
    };
    if porteur.perdue {
        return BTreeMap::new();
    }
    let loin = disques(state)
        .filter(|d| r.vers.contains(&d.name) && !porteur.a(d) && dans_le_cluster(p, d));
    let loin = loin.filter_map(|d| Some((d.name.clone(), d.lieu.machine()?.clone())));
    loin.collect()
}

/// Ce qui ne se copie pas d'ici, par machine : `machine`, `services`, et `temoin` ou
/// `perdue` si rien ne le copie.
fn pas_d_ici(ctx: &ApiContext, projet: Option<&NamespacePath>) -> Vec<Value> {
    let state = ctx.state.read();
    let placement = ctx.state.placement(&state);
    let mut par: BTreeMap<String, (Porteur, Vec<String>)> = BTreeMap::new();
    for v in state.list(Kind::Service, projet) {
        let Object::Service(s) = &v.value else {
            continue;
        };
        let p = Porteur::de(&state, &placement, s);
        if let Some(nom) = p
            .nom
            .clone()
            .filter(|_| a_garder(s) && (!p.ici || p.temoin))
        {
            let siens = &mut par.entry(nom).or_insert((p, vec![])).1;
            siens.push(format!("{}/{}", s.namespace, s.name));
        }
    }
    let ligne = |(machine, (p, services)): (String, (Porteur, Vec<String>))| {
        json!({
            "machine": machine,
            "services": services,
            "temoin": p.temoin,
            "perdue": p.perdue,
        })
    };
    par.into_iter().map(ligne).collect()
}

/// Refus de ce qui touche aux copies d'un service d'une autre machine : elles sont
/// sur ses disques, sous sa clé. `commande` est à y lancer.
pub(crate) fn pas_ici(ctx: &ApiContext, k: &ObjectKey, commande: &str) -> Option<Response<Body>> {
    let porteur = {
        let state = ctx.state.read();
        match state.get(k).map(|v| &v.value) {
            Some(Object::Service(s)) => Porteur::de(&state, &ctx.state.placement(&state), s),
            _ => return None,
        }
    };
    match porteur.temoin {
        true => Some(sans_cle(
            format!("`{k}` n'est pas sauvegardé"),
            &porteur.nom.unwrap_or_default(),
        )),
        false => ailleurs(ctx, k, commande),
    }
}

fn sans_cle(quoi: String, machine: &str) -> Response<Body> {
    coded(
        StatusCode::CONFLICT,
        "R1724",
        format!("{quoi} : « {machine} » est un témoin, sans clé de copie"),
        Some(
            "gardez les services à données sur une machine de confiance ; `ruche node` les montre",
        ),
    )
}

/// Serveur sans copies.
#[derive(Debug)]
pub struct SansSauvegardes;

impl Sauvegardes for SansSauvegardes {
    fn a_copier(&self, _: Option<&NamespacePath>) -> Vec<ObjectKey> {
        vec![]
    }
    fn copier<'a>(&'a self, _: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { vec![] })
    }
    fn etat_a_copier(&self) -> bool {
        false
    }
    fn tout<'a>(&'a self, _: &'a [ObjectKey]) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { vec![] })
    }
    fn accepter<'a>(&'a self, _: &'a Name) -> BoxFuture<'a, Result<Option<Value>, Value>> {
        Box::pin(async { Ok(None) })
    }
    fn accepter_petite(&self, _: &ObjectKey, _: &[String]) -> Result<(), Value> {
        Err(json!({ "code": "R1724", "erreur": "pas de copies sur ce serveur" }))
    }
    fn menage(&self) -> Vec<String> {
        vec![]
    }
    fn problemes(&self) -> Vec<Value> {
        vec![]
    }
    fn occupation(&self) -> Option<&'static str> {
        None
    }
    fn renouveler(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async { Err("pas de copies sur ce serveur".into()) })
    }
    fn tableau(&self) -> Vec<Value> {
        vec![]
    }
    fn lister<'a>(&'a self, _: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { vec![] })
    }
    fn restaurer(self: Arc<Self>, _: Restauration) -> Live {
        sans_copies()
    }
    fn mettre_a_l_essai(
        self: Arc<Self>,
        _: ObjectKey,
        _: Option<Name>,
    ) -> BoxFuture<'static, Result<Value, Value>> {
        let e = json!({ "code": "R1724", "erreur": "pas de copies sur ce serveur" });
        Box::pin(async { Err(e) })
    }
    fn mettre_un_projet_a_l_essai(
        self: Arc<Self>,
        _: NamespacePath,
    ) -> BoxFuture<'static, Result<Value, Value>> {
        let e = json!({ "code": "R1724", "erreur": "pas de copies sur ce serveur" });
        Box::pin(async { Err(e) })
    }
    fn projets(&self) -> Vec<Value> {
        vec![]
    }
    fn alertes(&self) -> BTreeMap<String, Vec<String>> {
        BTreeMap::new()
    }
    fn remplacee(&self) -> bool {
        false
    }
    fn serveur(&self) -> Value {
        Value::Null
    }
    fn remonter(self: Arc<Self>, _: Value) -> Live {
        sans_copies()
    }
}

/// Copies demandées, par contenu. Une demande identique à une qui attend encore
/// prend son résultat : répéter la commande n'empile pas les copies. Celle qui
/// tourne déjà ne compte pas, elle a pu lire avant le dernier changement.
#[derive(Debug, Default)]
pub struct Demandees(Mutex<BTreeMap<String, Place>>);

#[derive(Debug, Default)]
struct Place {
    /// Tenu par celle qui tourne.
    tour: Arc<tokio::sync::Mutex<()>>,
    attente: Option<Resultat>,
}

type Resultat = Shared<BoxFuture<'static, Result<Vec<Value>, String>>>;

impl Demandees {
    fn places(&self) -> MutexGuard<'_, BTreeMap<String, Place>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lance `copie` dans sa propre tâche, qu'un client qui coupe n'arrête pas,
    /// ou rejoint la demande `quoi` qui attend.
    fn lancer(
        self: &Arc<Self>,
        quoi: String,
        copie: impl Future<Output = Vec<Value>> + Send + 'static,
    ) -> Resultat {
        let mut places = self.places();
        let place = places.entry(quoi.clone()).or_default();
        if let Some(a) = &place.attente {
            return a.clone();
        }
        let (moi, tour) = (self.clone(), place.tour.clone());
        let tache = tokio::spawn(async move {
            let _tour = tour.lock_owned().await;
            if let Some(p) = moi.places().get_mut(&quoi) {
                p.attente = None;
            }
            let faits = copie.await;
            let mut places = moi.places();
            if places.get(&quoi).is_some_and(|p| p.attente.is_none()) {
                places.remove(&quoi);
            }
            faits
        });
        let r = async move { tache.await.map_err(|e| e.to_string()) };
        let r = r.boxed().shared();
        place.attente = Some(r.clone());
        r
    }
}

/// Seuls les administrateurs de la plateforme touchent aux copies.
pub(crate) async fn admin(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
) -> Result<(), Response<Body>> {
    match authorize(id, Verb::Write, Kind::Disque, &platform()) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => {
            note(ctx, id, action, TARGET, Outcome::Refus).await;
            Err(error(StatusCode::FORBIDDEN, r, None))
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Demande {
    namespace: Option<NamespacePath>,
    service: Option<Name>,
}

/// `POST /v1/sauvegarde/lancer` : copie un service, ceux d'un projet, ou
/// tout, avec l'état de Ruche.
pub(crate) async fn run(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    const ACTION: &str = "sauvegarde-lancer";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let invalide = |e: String| error(StatusCode::BAD_REQUEST, e, None);
    let d: Demande = match v {
        Value::Null => Demande::default(),
        v => match serde_json::from_value(v) {
            Ok(d) => d,
            Err(e) => return invalide(e.to_string()),
        },
    };
    let etat = d.namespace.is_none() && d.service.is_none() && ctx.sauvegardes.etat_a_copier();
    let mut autres = vec![];
    let services = match (d.namespace, d.service) {
        (Some(namespace), Some(name)) => {
            let k = ObjectKey {
                kind: Kind::Service,
                namespace,
                name,
            };
            if let Some(r) = pas_ici(ctx, &k, "ruche sauvegarde lancer") {
                note(ctx, id, ACTION, &k.to_string(), Outcome::Refus).await;
                return r;
            }
            vec![k]
        }
        (None, Some(_)) => return invalide("`service` demande `namespace`".into()),
        (ns, None) => {
            autres = pas_d_ici(ctx, ns.as_ref());
            ctx.sauvegardes.a_copier(ns.as_ref())
        }
    };
    if services.is_empty() && !etat {
        // Rien ici, mais une autre machine copie les siens : ce n'est pas un échec.
        if autres
            .iter()
            .any(|a| a["temoin"] == false && a["perdue"] == false)
        {
            return json_body(StatusCode::OK, json!({ "copies": [], "ailleurs": autres }));
        }
        if let Some(t) = autres.iter().find(|a| a["temoin"] == true) {
            let nom = t["machine"].as_str().unwrap_or_default();
            return sans_cle("rien à copier".into(), nom);
        }
        return coded(
            StatusCode::CONFLICT,
            "R1724",
            "rien à copier : aucun service n'a de disque de sauvegarde",
            Some("voyez `ruche explain disque`, et `ruche explain service` pour `[sauvegarde]`"),
        );
    }
    let cible = match &services[..] {
        [seul] if !etat => seul.to_string(),
        _ => TARGET.to_owned(),
    };
    let details = json!({ "services": services.len(), "etat": etat });
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, Some(details)).await {
        return unavailable(&e);
    }
    let copies = ctx.sauvegardes.clone();
    let noms = services.iter().map(|s| format!(" {s}"));
    let quoi = format!("{etat}{}", noms.collect::<String>());
    let fait = ctx.copies.lancer(quoi, async move {
        if etat {
            return copies.tout(&services).await;
        }
        let mut faits = Vec::new();
        for s in &services {
            faits.extend(copies.copier(s).await);
        }
        faits
    });
    match fait.await {
        Ok(faits) => json_body(
            StatusCode::OK,
            json!({ "copies": faits, "ailleurs": autres }),
        ),
        Err(e) => echec(format!("copie interrompue : {e}")),
    }
}

fn echec(e: String) -> Response<Body> {
    coded(
        StatusCode::INTERNAL_SERVER_ERROR,
        "R1723",
        e,
        Some("rien n'a changé ; voyez `ruche logs`, puis relancez"),
    )
}

/// `POST /v1/disques/<nom>/accepter`
pub(crate) async fn accept(ctx: &ApiContext, id: &Identity, nom: &str) -> Response<Body> {
    const ACTION: &str = "disque-accepter";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let nom: Name = match nom.parse() {
        Ok(n) => n,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("{e}"), None),
    };
    let cible = format!("disque/{nom}");
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    match ctx.sauvegardes.accepter(&nom).await {
        Ok(Some(mut v)) => {
            v["disque"] = json!(nom);
            json_body(StatusCode::OK, v)
        }
        Ok(None) => error(
            StatusCode::NOT_FOUND,
            format!("aucun disque de sauvegarde « {nom} »"),
            Some("les disques déclarés : `ruche get disque`"),
        ),
        Err(e) => json_body(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acceptees {
    vues: Vec<String>,
}

/// `POST /v1/sauvegarde/accepter/<namespace>/<service>` : la copie a rétréci, et c'est
/// voulu ; ou ses données abîmées ne reviendront pas.
pub(crate) async fn accept_smaller(
    ctx: &ApiContext,
    id: &Identity,
    namespace: NamespacePath,
    name: Name,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "sauvegarde-accepter";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Acceptees { vues } = match serde_json::from_value(v) {
        Ok(d) => d,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string(), None),
    };
    let k = ObjectKey {
        kind: Kind::Service,
        namespace,
        name,
    };
    if let Some(r) = pas_ici(ctx, &k, "ruche sauvegarde accepter") {
        note(ctx, id, ACTION, &k.to_string(), Outcome::Refus).await;
        return r;
    }
    if let Err(e) = commit(ctx, id, ACTION, &k.to_string(), Outcome::Ok, None).await {
        return unavailable(&e);
    }
    match ctx.sauvegardes.accepter_petite(&k, &vues) {
        Ok(()) => json_body(StatusCode::OK, json!({ "service": k.to_string() })),
        Err(e) => json_body(StatusCode::CONFLICT, e),
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AEssayer {
    depuis: Option<Name>,
}

/// `POST /v1/sauvegarde/essayer/<namespace>/<service>` : recharge à part la dernière copie
/// d'une base, et compare. Un client qui coupe n'arrête pas l'essai.
pub(crate) async fn essayer(
    ctx: &ApiContext,
    id: &Identity,
    namespace: NamespacePath,
    name: Name,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "sauvegarde-essayer";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let AEssayer { depuis } = match v {
        Value::Null => AEssayer::default(),
        v => match serde_json::from_value(v) {
            Ok(d) => d,
            Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string(), None),
        },
    };
    let k = ObjectKey {
        kind: Kind::Service,
        namespace,
        name,
    };
    if let Some(r) = pas_ici(ctx, &k, "ruche sauvegarde essayer") {
        note(ctx, id, ACTION, &k.to_string(), Outcome::Refus).await;
        return r;
    }
    let details = depuis.as_ref().map(|d| json!({ "disque": d }));
    if let Err(e) = commit(ctx, id, ACTION, &k.to_string(), Outcome::Ok, details).await {
        return unavailable(&e);
    }
    let essai = ctx.sauvegardes.clone().mettre_a_l_essai(k, depuis);
    match tokio::spawn(essai).await {
        Ok(Ok(v)) => json_body(StatusCode::OK, v),
        Ok(Err(e)) => json_body(StatusCode::CONFLICT, e),
        Err(e) => echec(format!("essai interrompu : {e}")),
    }
}

/// `POST /v1/sauvegarde/essayer-projet/<namespace>` : relance à part tout un projet, avec ses
/// copies. Un client qui coupe n'arrête pas l'essai.
pub(crate) async fn essayer_projet(
    ctx: &ApiContext,
    id: &Identity,
    projet: NamespacePath,
) -> Response<Body> {
    const ACTION: &str = "sauvegarde-essayer-projet";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let cible = format!("projet/{projet}");
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    let essai = ctx.sauvegardes.clone().mettre_un_projet_a_l_essai(projet);
    match tokio::spawn(essai).await {
        Ok(Ok(v)) => json_body(StatusCode::OK, v),
        Ok(Err(e)) => json_body(StatusCode::CONFLICT, e),
        Err(e) => echec(format!("essai interrompu : {e}")),
    }
}

/// `POST /v1/sauvegarde/cle/renouveler`
pub(crate) async fn renew(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    const ACTION: &str = "sauvegarde-cle-renouveler";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    if ctx.sealer.is_locked() {
        note(ctx, id, ACTION, TARGET, Outcome::Refus).await;
        return CleCopieError::Verrouille.response();
    }
    let sans_disque = {
        let state = ctx.state.read();
        let disques = state.list(Kind::Disque, None);
        !disques
            .iter()
            .any(|v| matches!(&v.value, Object::Disque(d) if d.usage == UsageDisque::Sauvegarde))
    };
    if sans_disque {
        note(ctx, id, ACTION, TARGET, Outcome::Refus).await;
        return CleCopieError::SansDisque.response();
    }
    if let Err(e) = commit(ctx, id, ACTION, TARGET, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    let copies = ctx.sauvegardes.clone();
    let fait = tokio::spawn(async move { copies.renouveler().await }).await;
    match fait.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(depot) => json_body(StatusCode::OK, json!({ "depot": depot })),
        Err(e) => {
            note(ctx, id, ACTION, TARGET, Outcome::Erreur).await;
            CleCopieError::Echec(e).response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_never_shows_in_debug() {
        let mot = MotDePasse::from("tres-secret".to_owned());
        assert_eq!(&*mot, "tres-secret");
        let texte = format!("{:?}", Ok::<_, ()>(mot));
        assert_eq!(texte, "Ok(MotDePasse(***))");
    }

    /// Dit une fois, quand le service commence à s'y copier.
    #[test]
    fn a_disk_of_another_machine_is_new_only_once() {
        use ruche_lien::{ClePublique, Role};
        use ruche_state::{Bus, Command, Registre};
        let k = |n: u8| ClePublique::depuis([n; 32]);
        let mut registre = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        registre.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        let p = Placement::Cluster { moi: 1, registre };
        let mettre = |etat: &mut Store, toml: &str| {
            let o = ruche_config::load("t.toml".as_ref(), toml).unwrap().object;
            etat.apply(Command::Put(Box::new(o.clone())));
            o
        };
        let mut etat = Store::new(Bus::new(4));
        for (nom, machine) in [("coffre", "dsm01"), ("chez-pc", "pc"), ("parti", "vieux")] {
            mettre(
                &mut etat,
                &format!(
                    "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"/mnt/{nom}\"\nusage = \"sauvegarde\"\n"
                ),
            );
        }
        let mut poser = |vers: &str| {
            let avant = etat.copie();
            let toml = format!(
                "api = \"ruche/v1\"\nkind = \"service\"\nname = \"base\"\nnamespace = \"a/x\"\nnode = \"dsm01\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n[volumes.data]\npath = \"/data\"\n[sauvegarde]\nvers = [{vers}]\n",
                "a".repeat(64)
            );
            let Object::Service(s) = mettre(&mut etat, &toml) else {
                panic!("un service");
            };
            etat.apply(Command::choisir(&s.namespace, &s.name, Some(1)));
            let neufs = nouveaux_ailleurs((&avant, &p), (&etat, &p), &s).into_iter();
            neufs
                .map(|(d, m)| format!("{d} {m}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        for (vers, attendu) in [
            ("\"coffre\"", ""),
            ("\"coffre\", \"chez-pc\", \"parti\"", "chez-pc pc"),
            ("\"coffre\", \"chez-pc\"", ""),
            ("\"coffre\"", ""),
            ("\"chez-pc\"", "chez-pc pc"),
        ] {
            assert_eq!(poser(vers), attendu, "{vers}");
        }
    }

    #[test]
    fn machine_query_is_checked() {
        assert_eq!(machine(""), Ok(None));
        assert_eq!(machine("machine=pc"), Ok(Some("pc".parse().unwrap())));
        for q in [
            "machine=",
            "machine=P%20C",
            "autre=pc",
            "machine",
            "machine=a&machine=b",
        ] {
            machine(q).unwrap_err();
        }
    }
}
