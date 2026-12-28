//! Second facteur : enregistrement dans l'état et chemins `/v1/mfa/…`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{Kind, ObjectKey};
use ruche_core::Name;
use ruche_debug::mfa::{self, MfaError, MfaState};
use ruche_debug::totp;
use ruche_state::{Command, StateNode};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::audit::unavailable;
use crate::server::{
    ApiContext, Body, Locked, Sealer, coded, commit, json_body, note, platform, read_json,
};

/// Heure courante en secondes Unix, remplaçable dans les tests.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Horloge du système.
pub(crate) fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    })
}

/// Refus ou panne du second facteur.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MfaRefusal {
    /// Refus.
    #[error("{0}")]
    Refused(#[from] MfaError),
    /// Clé maître absente.
    #[error("Ruche est verrouillé : second facteur invérifiable")]
    Locked,
    /// État illisible ou non enregistré.
    #[error("second facteur : {0}")]
    State(String),
}

impl MfaRefusal {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            MfaRefusal::Refused(e) => match e {
                MfaError::Invitation => "R1110",
                MfaError::AlreadyEnrolled => "R1111",
                MfaError::NotEnrolled => "R1112",
                MfaError::Wrong { .. } => "R1113",
                MfaError::Blocked { .. } => "R1114",
                MfaError::Random => "R1116",
            },
            MfaRefusal::Locked => "R1020",
            MfaRefusal::State(_) => "R1116",
        }
    }

    pub(crate) fn response(&self) -> Response<Body> {
        let (status, help) = match self {
            MfaRefusal::Locked => (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("déverrouillez avec `ruche unlock` (2 parts sur 3), puis recommencez"),
            ),
            MfaRefusal::State(_) | MfaRefusal::Refused(MfaError::Random) => {
                (StatusCode::SERVICE_UNAVAILABLE, None)
            }
            MfaRefusal::Refused(e) => (
                StatusCode::FORBIDDEN,
                match e {
                    MfaError::Invitation => Some(
                        "demandez une invitation à l'administrateur : `ruche mfa inviter <personne>`",
                    ),
                    MfaError::AlreadyEnrolled => {
                        Some("appareil perdu ? `ruche mfa reinitialiser <personne>` d'abord")
                    }
                    MfaError::NotEnrolled => {
                        Some("`ruche mfa inviter <personne>` puis `ruche mfa enroler`")
                    }
                    MfaError::Wrong { .. } => {
                        Some("attendez le code suivant ; vérifiez l'heure de l'appareil et du nœud")
                    }
                    _ => None,
                },
            ),
        };
        coded(status, self.code(), self.to_string(), help)
    }
}

impl From<Locked> for MfaRefusal {
    fn from(_: Locked) -> Self {
        MfaRefusal::State("secret illisible : réinitialisez-le".into())
    }
}

/// Seconds facteurs des personnes, gardés dans l'état (secrets scellés).
pub struct Mfa {
    state: Arc<StateNode>,
    sealer: Arc<dyn Sealer>,
    clock: Clock,
    /// Une vérification à la fois : un code ne passe pas deux fois en parallèle.
    lock: Mutex<()>,
}

impl std::fmt::Debug for Mfa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mfa").finish_non_exhaustive()
    }
}

/// Un téléphone inscrit, reconnu à son secret scellé.
#[derive(PartialEq, Eq)]
pub struct Telephone(Vec<u8>);

impl Telephone {
    #[cfg(test)]
    pub(crate) fn essai(n: u8) -> Self {
        Telephone(vec![n])
    }

    /// Le désigne sans rien dire de son secret, même scellé.
    pub(crate) fn empreinte(&self) -> String {
        let d = ring::digest::digest(&ring::digest::SHA256, &self.0);
        d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl std::fmt::Debug for Telephone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Telephone")
    }
}

fn blob(person: &Name) -> String {
    format!("mfa/{person}")
}

/// Invite la première personne d'une machine neuve : rien n'y est encore
/// ouvert, et une invitation ne demande pas la clé maître.
pub async fn inviter_premier(state: &StateNode, person: &Name) -> Result<String, String> {
    let mut s = MfaState::default();
    let code = mfa::invite(&mut s, system_clock()()).map_err(|e| e.to_string())?;
    let value = serde_json::to_vec(&s).map_err(|e| e.to_string())?;
    let key = blob(person);
    let r = state.write(Command::PutBlob { key, value }).await;
    r.map(|_| code).map_err(|e| e.to_string())
}

/// Ce qui oublie le second facteur d'une personne, à écrire dans l'état.
pub(crate) fn forget(person: &Name) -> (String, Vec<u8>) {
    let vide = serde_json::to_vec(&MfaState::default());
    (blob(person), vide.unwrap_or_default())
}

impl Mfa {
    /// Avec l'horloge du système.
    pub fn new(state: Arc<StateNode>, sealer: Arc<dyn Sealer>) -> Arc<Self> {
        Self::with_clock(state, sealer, system_clock())
    }

    /// Avec une horloge choisie.
    pub fn with_clock(state: Arc<StateNode>, sealer: Arc<dyn Sealer>, clock: Clock) -> Arc<Self> {
        Arc::new(Mfa {
            state,
            sealer,
            clock,
            lock: Mutex::new(()),
        })
    }

    fn load(&self, person: &Name) -> Result<MfaState, MfaRefusal> {
        match self.state.read().blob(&blob(person)) {
            Some(b) => serde_json::from_slice(b).map_err(|e| MfaRefusal::State(e.to_string())),
            None => Ok(MfaState::default()),
        }
    }

    async fn save(&self, person: &Name, s: &MfaState) -> Result<(), MfaRefusal> {
        let value = serde_json::to_vec(s).map_err(|e| MfaRefusal::State(e.to_string()))?;
        let key = blob(person);
        self.state
            .write(Command::PutBlob { key, value })
            .await
            .map(|_| ())
            .map_err(|e| MfaRefusal::State(e.to_string()))
    }

    fn open(&self, person: &Name, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, MfaRefusal> {
        if self.sealer.is_locked() {
            return Err(MfaRefusal::Locked);
        }
        let plain = self.sealer.open_label(&platform(), &blob(person), sealed)?;
        Ok(Zeroizing::new(plain))
    }

    async fn invite(&self, person: &Name) -> Result<String, MfaRefusal> {
        let _g = self.lock.lock().await;
        let mut s = self.load(person)?;
        let code = mfa::invite(&mut s, (self.clock)())?;
        self.save(person, &s).await?;
        Ok(code)
    }

    async fn enrol(&self, person: &Name, code: &str) -> Result<Zeroizing<[u8; 20]>, MfaRefusal> {
        let _g = self.lock.lock().await;
        if self.sealer.is_locked() {
            return Err(MfaRefusal::Locked);
        }
        let mut s = self.load(person)?;
        let secret = mfa::begin(&mut s, code, (self.clock)())?;
        s.pending = Some(
            self.sealer
                .seal_label(&platform(), &blob(person), &*secret)?,
        );
        self.save(person, &s).await?;
        Ok(secret)
    }

    async fn confirm(&self, person: &Name, code: &str) -> Result<(), MfaRefusal> {
        let _g = self.lock.lock().await;
        let mut s = self.load(person)?;
        let pending = s.pending.clone().ok_or(MfaError::NotEnrolled)?;
        let secret = self.open(person, &pending)?;
        let r = mfa::check(&mut s, &secret, code, (self.clock)());
        if r.is_ok() {
            s.secret = s.pending.take();
        }
        self.save(person, &s).await?;
        Ok(r?)
    }

    /// Vérifie un code. Le nouvel état (code consommé, échec compté) est
    /// enregistré avant de répondre.
    pub async fn verify(&self, person: &Name, code: &str) -> Result<Telephone, MfaRefusal> {
        let _g = self.lock.lock().await;
        let mut s = self.load(person)?;
        let sealed = s.secret.clone().ok_or(MfaError::NotEnrolled)?;
        let secret = self.open(person, &sealed)?;
        let r = mfa::check(&mut s, &secret, code, (self.clock)());
        self.save(person, &s).await?;
        r?;
        Ok(Telephone(sealed))
    }

    /// Téléphone inscrit en ce moment.
    pub(crate) fn telephone(&self, person: &Name) -> Option<Telephone> {
        self.load(person).ok()?.secret.map(Telephone)
    }

    /// Oublie le second facteur d'une personne.
    pub(crate) async fn reset(&self, person: &Name) -> Result<(), MfaRefusal> {
        let _g = self.lock.lock().await;
        self.save(person, &MfaState::default()).await
    }
}

fn target(person: &Name) -> String {
    format!("{}/{}/{person}", Kind::Personne.as_str(), platform())
}

/// Actions de l'administrateur : `inviter` et `reinitialiser`.
pub(crate) async fn admin(
    ctx: &ApiContext,
    id: &Identity,
    person: &str,
    invite: bool,
) -> Response<Body> {
    let action = if invite {
        "mfa-inviter"
    } else {
        "mfa-reinitialiser"
    };
    let Ok(person) = person.parse::<Name>() else {
        return coded(StatusCode::BAD_REQUEST, "R1104", "nom invalide", None);
    };
    let t = target(&person);
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Personne, &platform()) {
        note(ctx, id, action, &t, Outcome::Refus).await;
        return coded(StatusCode::FORBIDDEN, "R1100", r, None);
    }
    let key = ObjectKey {
        kind: Kind::Personne,
        namespace: platform(),
        name: person.clone(),
    };
    if ctx.state.read().get(&key).is_none() {
        return coded(
            StatusCode::NOT_FOUND,
            "R1104",
            format!("personne inconnue : `{person}`"),
            Some("créez d'abord l'objet `personne` dans le namespace `plateforme`"),
        );
    }
    if let Err(e) = commit(ctx, id, action, &t, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    let r = if invite {
        ctx.mfa.invite(&person).await.map(
            |code| json!({ "personne": person, "code": code, "valable_s": mfa::INVITATION_TTL }),
        )
    } else {
        ctx.mfa
            .reset(&person)
            .await
            .map(|()| json!({ "personne": person }))
    };
    match r {
        Ok(v) => json_body(StatusCode::OK, v),
        Err(e) => {
            note(ctx, id, action, &t, Outcome::Erreur).await;
            e.response()
        }
    }
}

/// L'appelant en tant que personne déclarée.
pub(crate) fn person_of(id: &Identity) -> Result<&Name, Response<Body>> {
    id.person.as_ref().ok_or_else(|| {
        coded(
            StatusCode::FORBIDDEN,
            "R1115",
            format!("{} n'est pas une personne déclarée", id.name),
            Some("utilisez le compte Unix d'une `personne`, pas root"),
        )
    })
}

/// Actions de la personne : `enroler` puis `confirmer`.
pub(crate) async fn own(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
    confirm: bool,
) -> Response<Body> {
    let body: Value = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let person = match person_of(id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let t = target(person);
    let field = |k: &str| body[k].as_str().unwrap_or("").to_owned();
    let (action, r) = if confirm {
        let r = ctx.mfa.confirm(person, &field("code")).await;
        ("mfa-confirmer", r.map(|()| json!({ "personne": person })))
    } else {
        let r = ctx.mfa.enrol(person, &field("invitation")).await;
        let r = r.map(|s| {
            json!({
                "personne": person,
                "secret": totp::base32(&*s),
                "adresse": totp::otpauth(person.as_str(), &*s),
            })
        });
        ("mfa-enroler", r)
    };
    match r {
        // Si la trace échoue, le secret n'est pas remis : l'enrôlement est à refaire.
        Ok(v) => match commit(ctx, id, action, &t, Outcome::Ok, None).await {
            Ok(_) => json_body(StatusCode::OK, v),
            Err(e) => {
                let _ = ctx.mfa.reset(person).await;
                unavailable(&e)
            }
        },
        Err(e) => {
            note(ctx, id, action, &t, Outcome::Refus).await;
            e.response()
        }
    }
}
