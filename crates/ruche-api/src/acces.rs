//! Demandes à distance : ce que la clé permet seule, ce qui demande en plus
//! un code du téléphone, et la trace de l'origine dans l'audit.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ring::hmac;
use ring::rand::SystemRandom;
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use ruche_core::{CleAdmin, Name};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::audit::unavailable;
use crate::mfa::{Clock, MfaRefusal, Telephone, system_clock};
use crate::server::{
    ApiContext, Body, HEADERS, Who, coded, commit, error, json_body, logged, note, platform,
    read_json,
};

/// Durée pendant laquelle un code permet de modifier.
const SESSION: u64 = 8 * 3600;
/// Âge maximal du code pour une action grave.
const GRAVE: u64 = 5 * 60;
/// Pour une attestation : le temps qu'elle arrive au témoin.
const GRAVE_ATTESTE: u64 = GRAVE - 60;
/// Défi sans son sceau : l'heure, puis du hasard.
const DEFI: usize = 32;
/// Passages ouverts à la fois par une personne vers les autres machines.
const PASSAGES: usize = 32;

/// Heure du dernier code accepté, par personne et par clé. En mémoire : un
/// redémarrage de Ruche redemande un code.
pub struct Acces {
    clock: Clock,
    codes: Mutex<HashMap<(Name, String), Accepte>>,
    /// Scelle les défis, jusqu'au redémarrage.
    sceau: Option<hmac::Key>,
    passages: Mutex<HashMap<Name, usize>>,
    /// Sa présence sur le disque ouvre l'accès par le 443.
    dehors: Option<PathBuf>,
    /// Faux : aucune administration à distance ici, quel que soit le fichier.
    distance: bool,
    exterieur: watch::Sender<bool>,
}

/// Passage ouvert vers une autre machine, compté tant qu'il vit.
pub(crate) struct Passage {
    acces: Arc<Acces>,
    personne: Name,
}

impl Drop for Passage {
    fn drop(&mut self) {
        let mut p = self.acces.passages();
        if let Some(n) = p.get_mut(&self.personne) {
            *n -= 1;
            if *n == 0 {
                p.remove(&self.personne);
            }
        }
    }
}

struct Accepte {
    a: u64,
    /// Téléphone qui l'a donné. Le réinitialiser, d'ici ou d'une autre machine
    /// du cluster, annule donc le code.
    telephone: Telephone,
}

impl std::fmt::Debug for Acces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Acces").finish_non_exhaustive()
    }
}

impl Default for Acces {
    fn default() -> Self {
        Acces::a_l_heure(system_clock())
    }
}

impl Acces {
    /// Avec une horloge choisie.
    pub fn with_clock(clock: Clock) -> Arc<Self> {
        Arc::new(Acces::a_l_heure(clock))
    }

    fn a_l_heure(clock: Clock) -> Self {
        let sceau = hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new());
        Acces {
            clock,
            codes: Mutex::default(),
            sceau: sceau.ok(),
            passages: Mutex::default(),
            dehors: None,
            distance: true,
            exterieur: watch::Sender::new(false),
        }
    }

    /// Avec un accès de l'extérieur réglé par la présence de `fichier`. Sans
    /// `distance`, il ne peut plus que se fermer.
    pub fn avec_exterieur(fichier: PathBuf, distance: bool) -> Arc<Self> {
        Arc::new(Acces {
            exterieur: watch::Sender::new(distance && fichier.exists()),
            distance,
            dehors: Some(fichier),
            ..Acces::default()
        })
    }

    /// Vrai quand l'administration passe aussi par le 443.
    pub fn exterieur(&self) -> watch::Receiver<bool> {
        self.exterieur.subscribe()
    }

    /// Dans le doute, fermé : ici comme après un redémarrage.
    fn regler(&self, fichier: &Path, oui: bool) -> std::io::Result<()> {
        static UN: Mutex<()> = Mutex::new(());
        let _un = UN.lock().unwrap_or_else(PoisonError::into_inner);
        let ranger = || match fichier.parent() {
            Some(d) => std::fs::File::open(d)?.sync_all(),
            None => Ok(()),
        };
        if oui {
            let r = std::fs::File::create(fichier).and_then(|f| f.sync_all());
            if let Err(e) = r.and_then(|()| ranger()) {
                let _ = std::fs::remove_file(fichier);
                return Err(e);
            }
            self.exterieur.send_replace(true);
            return Ok(());
        }
        self.exterieur.send_replace(false);
        match std::fs::remove_file(fichier) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => ranger(),
        }
    }

    fn codes(&self) -> std::sync::MutexGuard<'_, HashMap<(Name, String), Accepte>> {
        self.codes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Retient un code accepté.
    pub(crate) fn ouvrir(&self, personne: &Name, cle: &str, telephone: Telephone) {
        self.ouvrir_a(personne, cle, telephone, (self.clock)());
    }

    /// Comme [`Self::ouvrir`], pour un code donné à l'heure `a`.
    fn ouvrir_a(&self, personne: &Name, cle: &str, telephone: Telephone, a: u64) {
        let ici = (self.clock)();
        let mut c = self.codes();
        c.retain(|_, x| recent(x.a, ici, SESSION));
        let k = (personne.clone(), cle.to_owned());
        // Une réponse en retard ne vieillit pas un code plus récent.
        let garde = |x: &Accepte| x.telephone == telephone && x.a > a;
        if !c.get(&k).is_some_and(garde) {
            c.insert(k, Accepte { a, telephone });
        }
    }

    /// Vrai si le dernier code de cette clé, donné par ce téléphone, a moins
    /// de `max` secondes.
    fn ouvert(&self, personne: &Name, cle: &str, telephone: &Telephone, max: u64) -> bool {
        let c = self.codes();
        c.get(&(personne.clone(), cle.to_owned()))
            .is_some_and(|x| x.telephone == *telephone && recent(x.a, (self.clock)(), max))
    }

    /// Âge du dernier code de cette clé, donné par ce téléphone.
    fn age(&self, personne: &Name, cle: &str, telephone: &Telephone) -> Option<u64> {
        let c = self.codes();
        let x = c.get(&(personne.clone(), cle.to_owned()))?;
        let age = (self.clock)().checked_sub(x.a)?;
        (x.telephone == *telephone).then_some(age)
    }

    /// Tire un défi pour cette clé. Rien n'est retenu : redemander ne remplit
    /// rien, et n'annule pas le défi d'une autre commande.
    fn defier(&self, personne: &Name, cle: &str) -> Option<String> {
        let mut d = (self.clock)().to_be_bytes().to_vec();
        d.resize(DEFI, 0);
        getrandom::fill(&mut d[8..]).ok()?;
        let sceau = hmac::sign(self.sceau.as_ref()?, &scelle(&d, personne, cle));
        d.extend(sceau.as_ref());
        Some(hexa(&d))
    }

    /// Heure d'un défi tiré ici, pour cette clé, il y a moins de 5 minutes.
    fn relever(&self, defi: &str, personne: &Name, cle: &str) -> Option<u64> {
        let d = octets(defi)?;
        let (d, sceau) = d.split_at_checked(DEFI)?;
        hmac::verify(self.sceau.as_ref()?, &scelle(d, personne, cle), sceau).ok()?;
        let a = u64::from_be_bytes(d.first_chunk().copied()?);
        recent(a, (self.clock)(), GRAVE).then_some(a)
    }

    /// Compte un passage de plus pour cette personne ; `None` : trop déjà.
    pub(crate) fn passer(self: &Arc<Self>, personne: &Name) -> Option<Passage> {
        let mut p = self.passages();
        let n = p.entry(personne.clone()).or_default();
        if *n >= PASSAGES {
            return None;
        }
        *n += 1;
        Some(Passage {
            acces: self.clone(),
            personne: personne.clone(),
        })
    }

    fn passages(&self) -> std::sync::MutexGuard<'_, HashMap<Name, usize>> {
        self.passages.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Oublie les codes donnés avec une clé retirée depuis : la remettre en
    /// redemande un.
    pub fn garder(&self, declarees: &HashSet<CleAdmin>) {
        let gardees: HashSet<String> = declarees.iter().map(CleAdmin::empreinte).collect();
        self.codes().retain(|(_, cle), _| gardees.contains(cle));
    }

    /// Comme [`Self::garder`], pour les clés d'une seule personne.
    pub(crate) fn oublier(&self, personne: &Name, gardees: &[CleAdmin]) {
        let gardees: Vec<String> = gardees.iter().map(CleAdmin::empreinte).collect();
        self.codes()
            .retain(|(p, cle), _| p != personne || gardees.contains(cle));
    }
}

/// Une horloge revenue en arrière ne prolonge rien.
fn recent(t: u64, now: u64, max: u64) -> bool {
    now.checked_sub(t).is_some_and(|age| age < max)
}

/// Ce que couvre le sceau d'un défi ; la partie de tête a une taille fixe, et
/// un nom ne contient pas de saut de ligne.
fn scelle(defi: &[u8], personne: &Name, cle: &str) -> Vec<u8> {
    [defi, personne.as_str().as_bytes(), b"\n", cle.as_bytes()].concat()
}

fn hexa(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn octets(h: &str) -> Option<Vec<u8>> {
    let paires = h.as_bytes().chunks(2);
    let lire = |p: &[u8]| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok();
    paires.map(|p| (p.len() == 2).then(|| lire(p))?).collect()
}

/// De qui parle une attestation, et à quelle machine elle est destinée. Le
/// téléphone n'est pas transmis : chaque côté lit le sien dans l'état.
struct Vise<'a> {
    pour: &'a str,
    personne: &'a Name,
    cle: &'a str,
    telephone: &'a Telephone,
}

impl Vise<'_> {
    /// Ce que signe la machine de confiance : cette clé a donné son code il y
    /// a `age` secondes. Un champ par ligne, et aucun n'en contient.
    fn message(&self, defi: &str, age: u64) -> Vec<u8> {
        let t = self.telephone.empreinte();
        let Vise {
            pour,
            personne,
            cle,
            ..
        } = self;
        format!("ruche-attestation-1\n{pour}\n{defi}\n{personne}\n{cle}\n{t}\n{age}").into_bytes()
    }
}

/// Contrôle une attestation reçue : qui l'a signée, et l'heure du code.
fn attestee(
    acces: &Acces,
    vise: &Vise<'_>,
    v: &Value,
    signe: impl Fn(&str, &[u8], &[u8]) -> bool,
) -> Option<(String, u64)> {
    let par = v["par"].as_str()?;
    let age = v["age"].as_u64()?;
    let signature = octets(v["signature"].as_str()?)?;
    let defi = v["defi"].as_str()?;
    let tire = acces.relever(defi, vise.personne, vise.cle)?;
    // L'âge a été compté après le tirage du défi : partir de celui-ci vieillit
    // le code, sans horloges à accorder.
    let donne = tire.checked_sub(age)?;
    signe(par, &vise.message(defi, age), &signature).then(|| (par.to_owned(), donne))
}

/// Sert l'API sur une connexion à distance déjà authentifiée. `who` est
/// appelée à chaque requête et doit rendre une identité avec son origine.
pub async fn serve_remote<S>(ctx: ApiContext, io: S, who: Arc<dyn Fn() -> Identity + Send + Sync>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req| {
        let (ctx, who): (_, Who) = (ctx.clone(), who.clone());
        async move { Ok::<_, std::convert::Infallible>(logged(&ctx, who, req).await) }
    });
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADERS)
        .serve_connection(TokioIo::new(io), svc)
        .with_upgrades()
        .await;
}

/// Ajoute aux détails d'une entrée d'audit l'origine d'une demande à distance.
pub(crate) fn origine(id: &Identity, details: Option<Value>) -> Option<Value> {
    let Some(d) = &id.distance else {
        return details;
    };
    let mut v = details.unwrap_or_else(|| json!({}));
    if !v.is_object() {
        v = json!({ "details": v });
    }
    v["distance"] = json!({ "cle": d.cle, "adresse": d.adresse });
    Some(v)
}

/// Ce qu'une demande à distance exige.
#[derive(Clone, Copy)]
enum Exige {
    /// La clé suffit.
    Cle,
    /// Aussi un code du téléphone, de moins de tant de secondes.
    Code(u64),
    /// Ne se fait que sur la machine même.
    SurPlace,
    /// Route que cette liste ne connaît pas.
    Inconnue,
}

/// Toute route s'inscrit ici : une route oubliée est refusée à distance.
fn exige(method: &Method, segs: &[&str]) -> Exige {
    match (method.as_str(), segs) {
        // 2 parts tapées sur un autre poste, un mot de passe qui ouvre toutes les
        // copies, un serveur entier remplacé : jamais par le réseau.
        (_, ["restaurer-machine"] | ["sauvegarde", "cle", ..]) => Exige::SurPlace,
        // Dit où les autres machines peuvent écrire : l'une d'elles, piratée, saurait se
        // donner une clé d'administration.
        ("POST", ["disques", _, "accepter"]) => Exige::SurPlace,
        // Lire.
        (
            "GET",
            ["status" | "sante" | "mesures" | "alerte" | "journal" | "watch"]
            | ["sauvegarde" | "disques" | "noeuds" | "depots"]
            | ["acces", "exterieur"]
            | ["audit"]
            | ["audit", "verify"]
            | ["sauvegarde", "copies", ..]
            | ["logs" | "historique" | "objects" | "quota" | "volumes", ..]
            | ["debug", "sessions"]
            | ["maj"]
            | ["maj", "publiee"]
            | ["debug", .., "env" | "ps"],
        )
        // Preuves à part : 2 parts, une invitation, ou un code du téléphone.
        | ("POST", ["unlock" | "acces"] | ["mfa", "enrolement" | "confirmation"])
        | ("POST", ["debug", .., "cle"])
        // Ne changent rien.
        | ("POST", ["images", "check" | "sbom" | "empreinte"] | ["noeuds", "sante"])
        // Porte des octets, sans donner aucun droit : l'autre bout contrôle.
        | ("POST", ["noeuds", _, "passage"]) => Exige::Cle,
        // Selon ce que l'autre machine demande : voir `attester`.
        ("POST", ["noeuds", _, "attestation"])
        // Donner une adresse à la carte demande plus : voir `noeud::card`.
        | ("POST", ["noeuds", "carte"]) => Exige::Code(SESSION),
        // Commits, clés, parts, machines, et l'accès par le 443.
        ("POST", ["depots", _, "accepter"])
        | ("POST" | "PUT" | "DELETE", ["rekey" | "mfa" | "noeuds" | "rejoindre", ..])
        | ("PUT", ["acces", "exterieur"])
        // Des données effacées pour de bon.
        | ("DELETE", ["volumes", ..])
        // Remplacer Ruche lui-même.
        | ("POST", ["maj"]) => Exige::Code(GRAVE),
        ("DELETE", ["objects", kind, ..]) => {
            let grave = Kind::parse(kind).is_some_and(grave);
            Exige::Code(if grave { GRAVE } else { SESSION })
        }
        // Modifier. `apply` ou ensemble avec une personne ou un droit : voir
        // `garde_objet`.
        (
            "POST",
            ["apply" | "ensemble"]
            | ["restart" | "stop" | "start" | "lancer" | "revenir", ..]
            | ["load" | "secrets" | "restaurer", ..]
            | ["images", "harden"]
            | ["debug", .., "signal" | "session" | "capture" | "revocation"]
            | ["sauvegarde", "lancer"]
            | ["sauvegarde", "accepter" | "essayer" | "essayer-projet", ..]
            | ["disques", _, "mesurer"]
            | ["depots", _, "pause" | "reprendre"]
            | ["alerte", "essai"],
        )
        // Où partent les alertes de cette machine.
        | ("PUT" | "DELETE", ["alerte"]) => Exige::Code(SESSION),
        _ => Exige::Inconnue,
    }
}

fn grave(kind: Kind) -> bool {
    matches!(kind, Kind::Personne | Kind::Droit | Kind::Depot)
}

/// Contrôle une demande avant de la servir. Sans effet sur la machine même.
/// Un refus s'inscrit : une clé volée sans le téléphone laisse des traces.
pub(crate) async fn garde(
    ctx: &ApiContext,
    id: &Identity,
    method: &Method,
    segs: &[&str],
) -> Result<(), Response<Body>> {
    let r = controle(ctx, id, method, segs);
    if r.is_err() {
        inscrire(ctx, id, &format!("{method} /v1/{}", segs.join("/"))).await;
    }
    r
}

async fn inscrire(ctx: &ApiContext, id: &Identity, demande: &str) {
    let demande: String = demande.chars().take(200).collect();
    let details = json!({ "demande": demande });
    crate::debug::refused(ctx, id, "distance", "plateforme", details).await;
}

fn controle(
    ctx: &ApiContext,
    id: &Identity,
    method: &Method,
    segs: &[&str],
) -> Result<(), Response<Body>> {
    if id.distance.is_none() {
        return Ok(());
    }
    if id.person.is_none() {
        return Err(coded(
            StatusCode::FORBIDDEN,
            "R1802",
            "cette clé n'est plus déclarée",
            Some("un administrateur doit l'ajouter à `cles` dans votre `personne`"),
        ));
    }
    let toujours = matches!(
        (method, segs),
        (&Method::GET, ["status"]) | (&Method::POST, ["unlock"] | ["noeuds", _, "passage"])
    );
    // Un témoin n'a jamais la clé maître : rien n'attend un `unlock`.
    if ctx.sealer.is_locked() && !toujours && !ctx.sealer.temoin() {
        return Err(coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "R1801",
            "Ruche est verrouillé : à distance, seuls `status` et `unlock` répondent",
            Some("déverrouillez avec `ruche --sur <machine> unlock` (2 parts sur 3)"),
        ));
    }
    let refus = |msg, aide| Err(coded(StatusCode::FORBIDDEN, "R1814", msg, Some(aide)));
    match exige(method, segs) {
        Exige::Cle => Ok(()),
        Exige::Code(max) => code_recent(ctx, id, max),
        Exige::SurPlace => refus(
            "cette demande ne se fait pas à distance",
            "connectez-vous à la machine, et lancez la commande sans `--sur`",
        ),
        Exige::Inconnue => refus(
            "ce Ruche ne connaît pas cette demande à distance",
            "mettez Ruche à jour sur la machine, ou lancez-y la commande sans `--sur`",
        ),
    }
}

/// Contrôle de plus, une fois l'objet lu : personnes et droits.
pub(crate) async fn garde_objet(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    kind: Kind,
) -> Result<(), Response<Body>> {
    if !grave(kind) {
        return Ok(());
    }
    garde_grave(ctx, id, &format!("{action} {}", kind.as_str())).await
}

/// Exige un code tout récent, quand seule la demande lue dit qu'il en faut un.
pub(crate) async fn garde_grave(
    ctx: &ApiContext,
    id: &Identity,
    demande: &str,
) -> Result<(), Response<Body>> {
    exiger(ctx, id, demande, GRAVE).await
}

async fn exiger(
    ctx: &ApiContext,
    id: &Identity,
    demande: &str,
    max: u64,
) -> Result<(), Response<Body>> {
    let r = code_recent(ctx, id, max);
    if r.is_err() {
        inscrire(ctx, id, demande).await;
    }
    r
}

fn code_recent(ctx: &ApiContext, id: &Identity, max: u64) -> Result<(), Response<Body>> {
    let Some(d) = &id.distance else {
        return Ok(());
    };
    if id.robot {
        if max > GRAVE {
            return Ok(());
        }
        return Err(coded(
            StatusCode::FORBIDDEN,
            "R1809",
            "un robot ne touche ni aux personnes, ni aux droits, ni aux dépôts, ni aux machines, ni aux volumes, ni à Ruche",
            Some("faites-le avec votre propre clé"),
        ));
    }
    if id
        .person
        .as_ref()
        .and_then(|p| Some((p, ctx.mfa.telephone(p)?)))
        .is_some_and(|(p, t)| ctx.acces.ouvert(p, &d.cle, &t, max))
    {
        return Ok(());
    }
    let msg = if max <= GRAVE {
        "cette action demande un code du téléphone de moins de 5 minutes"
    } else {
        "modifier à distance demande un code du téléphone, valable 8 heures"
    };
    let mut v = json!({ "code": "R1800", "erreur": msg });
    // Venu à travers une autre machine, on ne donne le code qu'à elle : elle
    // l'atteste en signant ce défi.
    if let Some(defi) = id.person.as_ref().and_then(|p| ctx.acces.defier(p, &d.cle)) {
        v["defi"] = json!(defi);
        v["grave"] = json!(max == GRAVE);
    }
    if ctx.sealer.temoin() {
        v["temoin"] = json!(true);
        v["aide"] = json!(PASSER);
    }
    Err(json_body(StatusCode::UNAUTHORIZED, v))
}

const PASSER: &str = "cette machine est un témoin, elle ne vérifie pas les codes : passez par une machine de confiance, `ruche cible add <témoin> --par <machine> --remplacer`";

/// `/v1/acces/exterieur` : l'administration passe-t-elle aussi par le 443 ?
pub(crate) async fn dehors(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Policy, &platform()) {
        note(ctx, id, "exterieur", "plateforme", Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    if req.method() == Method::GET {
        let ouvert = *ctx.acces.exterieur.borrow();
        return json_body(StatusCode::OK, json!({ "exterieur": ouvert }));
    }
    let voulu = match read_json(req).await {
        Ok(v) => v["exterieur"].as_bool(),
        Err(r) => return r,
    };
    let Some(voulu) = voulu else {
        return error(StatusCode::BAD_REQUEST, "`exterieur` : vrai ou faux", None);
    };
    let permis = |_: &&PathBuf| ctx.acces.distance || !voulu;
    let Some(fichier) = ctx.acces.dehors.as_ref().filter(permis) else {
        return coded(
            StatusCode::CONFLICT,
            "R1813",
            "l'administration à distance est fermée sur cette machine",
            Some("retirez `--admin non` des réglages de Ruche"),
        );
    };
    let details = json!({ "ouvert": voulu });
    let trace = commit(
        ctx,
        id,
        "exterieur",
        "plateforme",
        Outcome::Ok,
        Some(details),
    );
    if let Err(e) = trace.await {
        return unavailable(&e);
    }
    if let Err(e) = ctx.acces.regler(fichier, voulu) {
        note(ctx, id, "exterieur", "plateforme", Outcome::Erreur).await;
        let m = format!("{} : {e}", fichier.display());
        return error(StatusCode::INTERNAL_SERVER_ERROR, m, None);
    }
    json_body(StatusCode::OK, json!({ "exterieur": voulu }))
}

/// `POST /v1/acces` : donne un code du téléphone, qui permet de modifier.
pub(crate) async fn ouvrir(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let (Some(d), Some(person)) = (&id.distance, &id.person) else {
        return coded(
            StatusCode::BAD_REQUEST,
            "R1803",
            "aucun code n'est demandé sur la machine même",
            None,
        );
    };
    let body = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let t = format!("{}/{}/{person}", Kind::Personne.as_str(), platform());
    if body["attestation"].is_object() {
        return croire(ctx, id, person, &d.cle, &t, &body["attestation"]).await;
    }
    if ctx.sealer.temoin() {
        note(ctx, id, "acces", &t, Outcome::Refus).await;
        return coded(
            StatusCode::FORBIDDEN,
            "R1804",
            "un témoin ne vérifie pas les codes du téléphone",
            Some(PASSER),
        );
    }
    let code = body["code"].as_str().unwrap_or("");
    let telephone = match ctx.mfa.verify(person, code).await {
        Ok(t) => t,
        Err(e) => {
            note(ctx, id, "acces", &t, Outcome::Refus).await;
            return match e {
                MfaRefusal::Refused(ruche_debug::mfa::MfaError::NotEnrolled) => coded(
                    StatusCode::FORBIDDEN,
                    e.code(),
                    e.to_string(),
                    Some(
                        "sur la machine : `sudo ruche mfa inviter <personne>` ; puis ici : `ruche --sur <machine> mfa enroler`",
                    ),
                ),
                e => e.response(),
            };
        }
    };
    if let Err(e) = commit(ctx, id, "acces", &t, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    ctx.acces.ouvrir(person, &d.cle, telephone);
    json_body(StatusCode::OK, json!({ "valable_s": SESSION }))
}

/// Croit la machine de confiance qui a vérifié le code.
async fn croire(
    ctx: &ApiContext,
    id: &Identity,
    person: &Name,
    cle: &str,
    cible: &str,
    v: &Value,
) -> Response<Body> {
    let vise = ctx.noeuds.nom().zip(ctx.mfa.telephone(person));
    let lue = vise.and_then(|(pour, telephone)| {
        let vise = Vise {
            pour: &pour,
            personne: person,
            cle,
            telephone: &telephone,
        };
        let signe = |par: &str, m: &[u8], s: &[u8]| ctx.noeuds.signe(par, m, s);
        let (par, donne) = attestee(&ctx.acces, &vise, v, signe)?;
        Some((par, donne, telephone))
    });
    let Some((par, donne, telephone)) = lue else {
        note(ctx, id, "acces", cible, Outcome::Refus).await;
        return coded(
            StatusCode::FORBIDDEN,
            "R1804",
            "attestation du code refusée : trop ancienne, ou d'une machine qui n'est pas de confiance ici",
            Some(
                "relancez la commande ; si cela dure, vérifiez avec `ruche node` que les deux machines ont le même état",
            ),
        );
    };
    let details = json!({ "atteste": par });
    if let Err(e) = commit(ctx, id, "acces", cible, Outcome::Ok, Some(details)).await {
        return unavailable(&e);
    }
    ctx.acces.ouvrir_a(person, cle, telephone, donne);
    json_body(StatusCode::OK, json!({ "valable_s": SESSION }))
}

/// `POST /v1/noeuds/<machine>/attestation` : signe que cette personne vient de
/// donner son code ici, en réponse au défi de cette machine.
pub(crate) async fn attester(
    ctx: &ApiContext,
    id: &Identity,
    pour: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "attestation";
    let body = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (Some(d), Some(person)) = (&id.distance, &id.person) else {
        return coded(
            StatusCode::BAD_REQUEST,
            "R1803",
            "une attestation ne se demande qu'à distance, avec sa clé",
            None,
        );
    };
    let defi = body["defi"].as_str().unwrap_or("");
    if octets(defi).is_none_or(|o| o.len() != 2 * DEFI) || pour.parse::<Name>().is_err() {
        return coded(StatusCode::BAD_REQUEST, "R1804", "défi illisible", None);
    }
    if body["grave"] == true
        && let Err(r) = exiger(ctx, id, ACTION, GRAVE_ATTESTE).await
    {
        return r;
    }
    let atteste = ctx.mfa.telephone(person).and_then(|telephone| {
        let age = ctx.acces.age(person, &d.cle, &telephone)?;
        let vise = Vise {
            pour,
            personne: person,
            cle: &d.cle,
            telephone: &telephone,
        };
        Some((age, vise.message(defi, age)))
    });
    let Some((age, message)) = atteste else {
        // Téléphone réinitialisé à l'instant.
        return code_recent(ctx, id, 0).err().unwrap_or_default();
    };
    let (par, signature) = match ctx.noeuds.signer(&message) {
        Ok(s) => s,
        Err(e) => return crate::noeud::refus(&e),
    };
    let cible = format!("noeud/{pour}");
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    json_body(
        StatusCode::OK,
        json!({ "par": par, "age": age, "signature": hexa(&signature) }),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

    use super::*;

    const T: u64 = 1_800_000_000;

    /// La machine de confiance « dsm01 », dont la signature est le message.
    fn dsm01(par: &str, message: &[u8], signature: &[u8]) -> bool {
        par == "dsm01" && message == signature
    }

    #[test]
    fn quotas_are_read_from_afar_with_the_key_alone() {
        for segs in [
            &["quota"][..],
            &["quota", "boutique", "site"],
            &["volumes"],
            &["volumes", "boutique", "site"],
        ] {
            assert!(matches!(exige(&Method::GET, segs), Exige::Cle), "{segs:?}");
        }
    }

    /// Des données effacées ne reviennent pas : un robot n'y touche pas non plus.
    #[test]
    fn deleting_a_volume_from_afar_takes_a_fresh_code() {
        let segs = ["volumes", "boutique", "site", "base", "data"];
        assert!(matches!(exige(&Method::DELETE, &segs), Exige::Code(GRAVE)));
    }

    #[test]
    fn an_attestation_is_worth_one_key_one_machine_and_five_minutes() {
        let heure = Arc::new(AtomicU64::new(T));
        let h = heure.clone();
        let acces = Acces::with_clock(Arc::new(move || h.load(SeqCst)));
        let (romeo, alice): (Name, Name) = ("romeo".parse().unwrap(), "alice".parse().unwrap());
        let (tel, autre) = (Telephone::essai(1), Telephone::essai(2));
        let vise = |pour, personne, cle, telephone| Vise {
            pour,
            personne,
            cle,
            telephone,
        };
        let bon = vise("ionos", &romeo, "k1", &tel);
        let faire = |defi: &str, pour: &Vise<'_>, par: &str, age| json!({ "defi": defi, "par": par, "age": age, "signature": hexa(&pour.message(defi, age)) });
        let defi = || acces.defier(&romeo, "k1").unwrap();

        // Le code date d'au plus tard le défi, même si l'on a tardé.
        let v = faire(&defi(), &bon, "dsm01", 40);
        heure.store(T + 100, SeqCst);
        let lue = attestee(&acces, &bon, &v, dsm01);
        assert_eq!(lue, Some(("dsm01".into(), T - 40)));
        // D'autres demandes, même en nombre, ne l'annulent pas.
        for _ in 0..1000 {
            defi();
        }
        assert_eq!(attestee(&acces, &bon, &v, dsm01), lue);
        // Rejouée, elle ne rajeunit rien, et ne vieillit pas un code récent.
        acces.ouvrir(&romeo, "k1", Telephone::essai(1));
        acces.ouvrir_a(&romeo, "k1", Telephone::essai(1), T - 40);
        assert_eq!(acces.age(&romeo, "k1", &tel), Some(0));
        // Défi d'un autre Ruche, ou rajeuni en route.
        let ailleurs = Acces::with_clock(Arc::new(|| T + 100));
        let v = faire(&ailleurs.defier(&romeo, "k1").unwrap(), &bon, "dsm01", 1);
        assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        let jeune = format!("{}{}", hexa(&(T + 99).to_be_bytes()), &defi()[16..]);
        let v = faire(&jeune, &bon, "dsm01", 1);
        assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        // Signée par une autre machine.
        let v = faire(&defi(), &bon, "vps", 1);
        assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        // Faite pour autre chose que ce qui est contrôlé ici.
        for faux in [
            vise("vps", &romeo, "k1", &tel),
            vise("ionos", &alice, "k1", &tel),
            vise("ionos", &romeo, "k2", &tel),
            vise("ionos", &romeo, "k1", &autre),
        ] {
            let v = faire(&defi(), &faux, "dsm01", 1);
            assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        }
        // Un âge changé en route.
        let mut v = faire(&defi(), &bon, "dsm01", 4000);
        v["age"] = json!(1);
        assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        // Défi trop vieux, et réponses abîmées.
        let v = faire(&defi(), &bon, "dsm01", 1);
        heure.store(T + 100 + GRAVE, SeqCst);
        assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        for v in [
            json!(null),
            json!({ "par": "dsm01", "age": 1, "signature": "é", "defi": defi() }),
            json!({ "par": "dsm01", "age": 1, "signature": "00", "defi": "00" }),
        ] {
            assert_eq!(attestee(&acces, &bon, &v, dsm01), None);
        }
    }
    #[test]
    fn one_person_cannot_hold_every_passage() {
        let acces = Arc::new(Acces::default());
        let (romeo, alice): (Name, Name) = ("romeo".parse().unwrap(), "alice".parse().unwrap());
        let mut tenus: Vec<_> = (0..PASSAGES)
            .map(|_| acces.passer(&romeo).unwrap())
            .collect();
        assert!(acces.passer(&romeo).is_none());
        assert!(acces.passer(&alice).is_some());
        tenus.pop();
        assert!(acces.passer(&romeo).is_some());
        tenus.clear();
        assert!(acces.passages().is_empty());
    }
}

#[cfg(test)]
mod exterieur {
    use super::*;

    #[test]
    fn a_leftover_setting_can_always_be_closed() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("admin-exterieur");
        let a = Acces::avec_exterieur(f.clone(), true);
        assert!(!*a.exterieur().borrow());
        a.regler(&f, true).unwrap();
        assert!(*a.exterieur().borrow());
        assert!(*Acces::avec_exterieur(f.clone(), true).exterieur().borrow());
        let ferme = Acces::avec_exterieur(f.clone(), false);
        assert!(!*ferme.exterieur().borrow(), "administration fermée ici");
        ferme.regler(&f, false).unwrap();
        ferme.regler(&f, false).unwrap();
        assert!(!f.exists());
        let nulle_part = d.path().join("absent/admin-exterieur");
        assert!(a.regler(&nulle_part, false).is_err());
        assert!(!*a.exterieur().borrow(), "dans le doute, fermé");
    }
}
