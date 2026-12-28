//! Demandes à distance : ce que la clé permet seule, ce qui demande en plus
//! un code du téléphone, et la trace de l'origine dans l'audit.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ruche_audit::Outcome;
use ruche_authz::Identity;
use ruche_config::Kind;
use ruche_core::{CleAdmin, Name};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::audit::unavailable;
use crate::mfa::{Clock, MfaRefusal, Telephone, system_clock};
use crate::server::{
    ApiContext, Body, HEADERS, Who, coded, commit, json_body, logged, note, platform, read_json,
};

/// Durée pendant laquelle un code permet de modifier.
const SESSION: u64 = 8 * 3600;
/// Âge maximal du code pour une action grave.
const GRAVE: u64 = 5 * 60;

/// Heure du dernier code accepté, par personne et par clé. En mémoire : un
/// redémarrage de Ruche redemande un code.
pub struct Acces {
    clock: Clock,
    codes: Mutex<HashMap<(Name, String), Accepte>>,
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
        Acces {
            clock: system_clock(),
            codes: Mutex::default(),
        }
    }
}

impl Acces {
    /// Avec une horloge choisie.
    pub fn with_clock(clock: Clock) -> Arc<Self> {
        Arc::new(Acces {
            clock,
            codes: Mutex::default(),
        })
    }

    fn codes(&self) -> std::sync::MutexGuard<'_, HashMap<(Name, String), Accepte>> {
        self.codes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Retient un code accepté.
    pub(crate) fn ouvrir(&self, personne: &Name, cle: &str, telephone: Telephone) {
        let a = (self.clock)();
        let mut c = self.codes();
        c.retain(|_, x| recent(x.a, a, SESSION));
        c.insert((personne.clone(), cle.to_owned()), Accepte { a, telephone });
    }

    /// Vrai si le dernier code de cette clé, donné par ce téléphone, a moins
    /// de `max` secondes.
    fn ouvert(&self, personne: &Name, cle: &str, telephone: &Telephone, max: u64) -> bool {
        let c = self.codes();
        c.get(&(personne.clone(), cle.to_owned()))
            .is_some_and(|x| x.telephone == *telephone && recent(x.a, (self.clock)(), max))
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
        // Lire.
        (
            "GET",
            ["status" | "sante" | "sauvegarde" | "disques" | "noeuds" | "journal" | "watch"]
            | ["audit"]
            | ["audit", "verify"]
            | ["sauvegarde", "copies", ..]
            | ["logs" | "objects", ..]
            | ["debug", "sessions"]
            | ["debug", .., "env" | "ps"],
        )
        // Preuves à part : 2 parts, une invitation, ou un code du téléphone.
        | ("POST", ["unlock" | "acces"] | ["mfa", "enrolement" | "confirmation"])
        | ("POST", ["debug", .., "cle"])
        // Ne changent rien.
        | ("POST", ["images", "check" | "sbom"]) => Exige::Cle,
        // Donner une adresse à la carte demande plus : voir `noeud::card`.
        ("POST", ["noeuds", "carte"]) => Exige::Code(SESSION),
        // Clés, parts, machines.
        ("POST" | "PUT" | "DELETE", ["rekey" | "mfa" | "noeuds" | "rejoindre", ..]) => {
            Exige::Code(GRAVE)
        }
        ("DELETE", ["objects", kind, ..]) => {
            let grave = Kind::parse(kind).is_some_and(grave);
            Exige::Code(if grave { GRAVE } else { SESSION })
        }
        // Modifier. `apply` ou ensemble avec une personne ou un droit : voir
        // `garde_objet`.
        (
            "POST",
            ["apply" | "ensemble"]
            | ["restart" | "stop" | "start" | "load" | "secrets" | "restaurer", ..]
            | ["images", "harden"]
            | ["debug", .., "signal" | "session" | "capture" | "revocation"]
            | ["sauvegarde", "lancer"]
            | ["sauvegarde", "accepter", ..]
            | ["disques", _, "mesurer" | "accepter"],
        ) => Exige::Code(SESSION),
        _ => Exige::Inconnue,
    }
}

fn grave(kind: Kind) -> bool {
    matches!(kind, Kind::Personne | Kind::Droit)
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
        (&Method::GET, ["status"]) | (&Method::POST, ["unlock"])
    );
    // Un témoin n'attend pas la clé maître : on y lit, sans plus, car il ne
    // peut vérifier aucun code.
    if ctx.sealer.is_locked() && !ctx.sealer.temoin() && !toujours {
        return Err(coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "R1801",
            "Ruche est verrouillé : à distance, seuls `status` et `unlock` répondent",
            Some("déverrouillez avec `ruche --sur <machine> unlock` (2 parts sur 3)"),
        ));
    }
    let refus = |msg, aide| Err(coded(StatusCode::FORBIDDEN, "R1804", msg, Some(aide)));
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
    let r = code_recent(ctx, id, GRAVE);
    if r.is_err() {
        inscrire(ctx, id, demande).await;
    }
    r
}

fn code_recent(ctx: &ApiContext, id: &Identity, max: u64) -> Result<(), Response<Body>> {
    let Some(d) = &id.distance else {
        return Ok(());
    };
    if id
        .person
        .as_ref()
        .and_then(|p| Some((p, ctx.mfa.telephone(p)?)))
        .is_some_and(|(p, t)| ctx.acces.ouvert(p, &d.cle, &t, max))
    {
        return Ok(());
    }
    let msg = if max == GRAVE {
        "cette action demande un code du téléphone de moins de 5 minutes"
    } else {
        "modifier à distance demande un code du téléphone, valable 8 heures"
    };
    Err(coded(StatusCode::UNAUTHORIZED, "R1800", msg, None))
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
