//! Contrôle des images (`/v1/images/…`).

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Verb, effective_level};
use ruche_config::{Diagnostic, ImageRef, Kind, Level, NamespaceSpec, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_image::{Change, Etiquette, HardenOptions, ImageError, Status, Verdict};
use ruche_state::Store;
use serde_json::{Value, json};

use crate::server::{
    ApiContext, Body, coded, error, json_body, note, platform, raw_json, read_json, verb_check,
};

/// Ce que le nœud sait faire des images.
pub trait Images: Send + Sync {
    /// Compare une image au profil Ruche, en la tirant au besoin. Sans
    /// namespace, tout registre convient.
    fn check<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>>;

    /// Liste des paquets de l'image, en CycloneDX.
    fn sbom<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<u8>, ImageError>>;

    /// Référence par empreinte de ce que désigne une étiquette, sans la tirer.
    fn empreinte<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a Etiquette,
    ) -> BoxFuture<'a, Result<String, ImageError>>;

    /// Corrige une image pour ce namespace.
    fn harden<'a>(
        &'a self,
        ns: &'a NamespacePath,
        image: &'a ImageRef,
        ask: &'a Harden,
    ) -> BoxFuture<'a, Result<Hardened, Box<Diagnostic>>>;

    /// Un service peut-il entrer dans son namespace avec cette image ? Posée
    /// à l'`apply` seulement : un service admis redémarre toujours. `chain` :
    /// ses namespaces déclarés, depuis le niveau 2.
    fn admit<'a>(
        &'a self,
        s: &'a ServiceSpec,
        chain: &'a [NamespaceSpec],
    ) -> BoxFuture<'a, Result<Admitted, Vec<Diagnostic>>>;

    /// Services en place que `n`, devenu plus strict, n'admettrait plus.
    fn review<'a>(&'a self, n: &'a NamespaceSpec) -> BoxFuture<'a, Vec<Diagnostic>>;
}

/// Image admise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Admitted {
    /// Exceptions qui ont servi : elles s'inscrivent à l'audit.
    pub exceptions: Vec<String>,
    /// À savoir.
    pub warnings: Vec<Diagnostic>,
}

/// Demande de durcissement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harden {
    /// Nom donné à l'image.
    pub name: Name,
    /// Utilisateur et dossiers en mémoire.
    pub options: HardenOptions,
    /// Secrets connus et sans danger (`P10:/chemin`).
    pub exceptions: Vec<String>,
}

/// Image durcie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hardened {
    /// À mettre dans `[image] ref`.
    pub reference: String,
    /// Ce qui a été corrigé ; vide si l'image était déjà conforme.
    pub changes: Vec<Change>,
    /// Avis sur l'image obtenue.
    pub verdicts: Vec<Verdict>,
    /// Ce qui empêchera de la copier entière, s'il y a.
    pub alerte: Option<String>,
}

/// Serveur sans magasin d'images.
#[derive(Debug, Clone, Copy)]
pub struct NoImages;

fn no_store() -> ImageError {
    ImageError::Unsupported("ce serveur n'a pas de magasin d'images".into())
}

impl Images for NoImages {
    fn check<'a>(
        &'a self,
        _: Option<&'a NamespacePath>,
        _: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>> {
        Box::pin(async { Err(no_store()) })
    }

    fn sbom<'a>(
        &'a self,
        _: Option<&'a NamespacePath>,
        _: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<u8>, ImageError>> {
        Box::pin(async { Err(no_store()) })
    }

    fn empreinte<'a>(
        &'a self,
        _: Option<&'a NamespacePath>,
        _: &'a Etiquette,
    ) -> BoxFuture<'a, Result<String, ImageError>> {
        Box::pin(async { Err(no_store()) })
    }

    fn harden<'a>(
        &'a self,
        _: &'a NamespacePath,
        _: &'a ImageRef,
        _: &'a Harden,
    ) -> BoxFuture<'a, Result<Hardened, Box<Diagnostic>>> {
        let e = no_store();
        Box::pin(async move { Err(Box::new(Diagnostic::error(e.code(), e.to_string()))) })
    }

    fn admit<'a>(
        &'a self,
        _: &'a ServiceSpec,
        _: &'a [NamespaceSpec],
    ) -> BoxFuture<'a, Result<Admitted, Vec<Diagnostic>>> {
        Box::pin(async { Ok(Admitted::default()) })
    }

    fn review<'a>(&'a self, _: &'a NamespaceSpec) -> BoxFuture<'a, Vec<Diagnostic>> {
        Box::pin(async { vec![] })
    }
}

/// Fixe le niveau d'un namespace avant de l'enregistrer.
///
/// Un namespace neuf de niveau 2 est `durci`. Un fichier qui ne dit rien garde
/// le niveau en place : le relancer ne doit ni durcir ni assouplir en silence.
/// Rend les avertissements, et vrai si le niveau effectif monte.
pub(crate) fn settle_level(
    store: &Store,
    n: &mut NamespaceSpec,
) -> Result<(Vec<Diagnostic>, bool), Box<Diagnostic>> {
    let parents = match n.path.parent() {
        Some(p) => store.chain(&p),
        None => vec![],
    };
    let old = store.chain(&n.path).into_iter().find(|x| x.path == n.path);
    let level = |own: Option<Level>| {
        let own = NamespaceSpec {
            image_level: own,
            ..n.clone()
        };
        effective_level(&parents.iter().chain([&own]).collect::<Vec<_>>())
    };
    let before = old.as_ref().map(|o| level(o.image_level));
    let mut warnings = vec![];
    let said = n.image_level;
    match (said, &old) {
        (Some(Level::Compat), _) if level(None) == Level::Durci => {
            let mut d = Diagnostic::error(
                "R0821",
                format!(
                    "`{}` ne peut pas assouplir le niveau `durci` de son parent",
                    n.path
                ),
            );
            d.help = Some("retirez `niveau`, ou changez celui du parent".into());
            return Err(Box::new(d));
        }
        (Some(_), _) => {
            if before.is_some_and(|b| level(said) < b) {
                let mut d = Diagnostic::warning(
                    "W0824",
                    format!(
                        "`{}` quitte le niveau `durci` : ses images ne sont plus contrôlées",
                        n.path
                    ),
                );
                d.help = Some("ce changement est inscrit à l'audit".into());
                warnings.push(d);
            }
        }
        (None, Some(old)) => {
            let kept = old.image_level;
            let own = kept.is_some() || parents.is_empty();
            if own && level(kept) == Level::Compat {
                let mut d = Diagnostic::warning(
                    "W0820",
                    format!(
                        "`{}` reste au niveau `compat` : ses images ne sont pas contrôlées",
                        n.path
                    ),
                );
                d.help = Some(
                    "écrivez `[images]` avec `niveau = \"durci\"`, ou `niveau = \"compat\"` pour confirmer"
                        .into(),
                );
                warnings.push(d);
            }
            n.image_level = kept;
            return Ok((warnings, false));
        }
        (None, None) if parents.is_empty() => {
            n.image_level = Some(Level::Durci);
            return Ok((warnings, false));
        }
        (None, None) => return Ok((warnings, false)),
    }
    Ok((warnings, before.is_some_and(|b| level(said) > b)))
}

/// Erreur d'image : le registre ou l'image est en cause, pas la requête.
pub(crate) fn refused(e: &ImageError) -> Response<Body> {
    coded(
        StatusCode::UNPROCESSABLE_ENTITY,
        e.code(),
        e.to_string(),
        e.help(),
    )
}

/// Image et namespace demandés, si l'appelant peut y déployer : le contrôle
/// tire l'image, donc occupe le réseau et le disque du nœud.
async fn target(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    v: &Value,
) -> Result<(Option<NamespacePath>, ImageRef), Response<Body>> {
    let text = v["image"].as_str().unwrap_or_default();
    let image: ImageRef = text.parse().map_err(|e| {
        coded(
            StatusCode::BAD_REQUEST,
            "R0210",
            format!("{e}"),
            Some("donnez l'empreinte : `docker.io/library/nginx@sha256:…`"),
        )
    })?;
    let ns = demandeur(ctx, id, action, v, &image.reference).await?;
    Ok((ns, image))
}

/// Namespace demandé, si l'appelant peut y déployer.
async fn demandeur(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    v: &Value,
    image: &str,
) -> Result<Option<NamespacePath>, Response<Body>> {
    let ns = match v["namespace"].as_str() {
        None => None,
        Some(s) => Some(s.parse().map_err(|e| {
            error(
                StatusCode::BAD_REQUEST,
                format!("namespace `{s}` : {e}"),
                None,
            )
        })?),
    };
    let key = ObjectKey {
        kind: Kind::Service,
        namespace: ns.clone().unwrap_or_else(platform),
        name: "image".parse().expect("nom valide"),
    };
    if let Err(r) = verb_check(id, Verb::Write, &key) {
        note(ctx, id, action, image, Outcome::Refus).await;
        return Err(error(StatusCode::FORBIDDEN, r, None));
    }
    Ok(ns)
}

/// `POST /v1/images/empreinte` : `{ "image": "nom:étiquette", "namespace": … }`
pub(crate) async fn empreinte(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let texte = v["image"].as_str().unwrap_or_default();
    let image: Etiquette = match texte.parse() {
        Ok(i) => i,
        Err(e) => return refused(&e),
    };
    let ns = match demandeur(ctx, id, "image-empreinte", &v, texte).await {
        Ok(ns) => ns,
        Err(r) => return r,
    };
    match ctx.images.empreinte(ns.as_ref(), &image).await {
        Ok(r) => json_body(StatusCode::OK, json!({ "image": texte, "reference": r })),
        Err(e) => refused(&e),
    }
}

pub(crate) fn verdict_json(v: &Verdict) -> Value {
    json!({
        "regle": v.rule,
        "code": v.rule.code(),
        "titre": v.rule.title(),
        "etat": v.status,
        "bloquante": v.rule.blocking(),
        "details": v.details,
        "aide": v.fix,
    })
}

/// `POST /v1/images/check` : `{ "image": …, "namespace": … }`
pub(crate) async fn check(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (ns, image) = match target(ctx, id, "image-check", &v).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    match ctx.images.check(ns.as_ref(), &image).await {
        Ok(list) => json_body(
            StatusCode::OK,
            json!({
                "image": image.reference,
                "conforme": list.iter().all(|v| v.status != Status::Manque),
                "regles": list.iter().map(verdict_json).collect::<Vec<_>>(),
            }),
        ),
        Err(e) => refused(&e),
    }
}

/// `POST /v1/images/sbom` : `{ "image": …, "namespace": … }`, rend le document.
pub(crate) async fn sbom(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (ns, image) = match target(ctx, id, "image-sbom", &v).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    match ctx.images.sbom(ns.as_ref(), &image).await {
        Ok(doc) => raw_json(doc),
        Err(e) => refused(&e),
    }
}

/// Options de `POST /v1/images/harden`.
fn harden_options(v: &Value) -> Result<Harden, Box<Diagnostic>> {
    let list = |k: &str| -> Vec<String> {
        let l = v[k].as_array().into_iter().flatten();
        l.filter_map(|s| s.as_str().map(str::to_owned)).collect()
    };
    let name = v["name"].as_str().unwrap_or_default();
    let name = name.parse().map_err(|e| {
        Box::new(Diagnostic::error(
            "R0832",
            format!("nom d'image `{name}` : {e}"),
        ))
    })?;
    let user = match &v["user"] {
        Value::Null => None,
        u => match u.as_u64().and_then(|u| u32::try_from(u).ok()) {
            Some(u) if u != 0 => Some(u),
            _ => {
                let mut d = Diagnostic::error("R0832", format!("utilisateur `{u}` refusé"));
                d.help = Some("donnez un numéro différent de 0, qui est root".into());
                return Err(Box::new(d));
            }
        },
    };
    let tmpfs = list("tmpfs");
    // La virgule sépare les dossiers dans l'étiquette de l'image.
    let bad = |p: &&String| !ruche_config::tmpfs_path(p) || p.contains([',', ' ', '\n']);
    if let Some(p) = tmpfs.iter().find(bad) {
        let mut d = Diagnostic::error("R0212", format!("chemin tmpfs `{p}` invalide"));
        d.help = Some("un chemin absolu par `--tmpfs`, sans `..` ni virgule".into());
        return Err(Box::new(d));
    }
    let exceptions = list("exceptions");
    if let Some(e) = exceptions.iter().find(|e| !e.starts_with("P10:")) {
        let mut d = Diagnostic::error("R0822", format!("exception `{e}` refusée ici"));
        d.help = Some("`ruche harden` corrige les autres règles : seul `P10:…` a un sens".into());
        return Err(Box::new(d));
    }
    Ok(Harden {
        name,
        options: HardenOptions { user, tmpfs },
        exceptions,
    })
}

/// `POST /v1/images/harden` : `{ "image", "namespace", "name", "user", "tmpfs", "exceptions" }`
pub(crate) async fn harden(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "image-harden";
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (ns, image) = match target(ctx, id, ACTION, &v).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Some(ns) = ns else {
        return error(StatusCode::BAD_REQUEST, "namespace manquant", None);
    };
    let ask = match harden_options(&v) {
        Ok(a) => a,
        Err(d) => {
            return coded(
                StatusCode::BAD_REQUEST,
                d.code,
                d.message,
                d.help.as_deref(),
            );
        }
    };
    let done = match ctx.images.harden(&ns, &image, &ask).await {
        Ok(h) => h,
        Err(d) => {
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            return coded(status, d.code, d.message, d.help.as_deref());
        }
    };
    let mut what = format!("{ns} {} : {}", done.reference, image.reference);
    if !ask.exceptions.is_empty() {
        what += &format!(" ; exceptions : {}", ask.exceptions.join(", "));
    }
    note(ctx, id, ACTION, &what, Outcome::Ok).await;
    let changes = done.changes.iter();
    json_body(
        StatusCode::OK,
        json!({
            "image": done.reference,
            "corrections": changes.map(Change::to_string).collect::<Vec<_>>(),
            "utilisateur_change": done.changes.iter().any(|c| matches!(c, Change::User { .. })),
            "regles": done.verdicts.iter().map(verdict_json).collect::<Vec<_>>(),
            "alerte": done.alerte,
        }),
    )
}
