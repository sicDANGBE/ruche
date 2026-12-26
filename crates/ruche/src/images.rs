//! Magasin d'images du nœud, et contrôle des images avant usage.

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use ruche_api::{Admitted, Images};
use ruche_authz::effective_level;
use ruche_config::{Diagnostic, ImageRef, Kind, Level, NamespaceSpec, Object, ServiceSpec};
use ruche_core::NamespacePath;
use ruche_image::{ImageConfig, ImageError, ImageStore, Puller, Verdict};
use ruche_state::StateNode;

use crate::admission;

/// Magasin, client de registre et règles des namespaces.
#[derive(Debug, Clone)]
pub struct NodeImages {
    /// Magasin.
    pub store: ImageStore,
    /// Client de registre.
    pub puller: Puller,
    state: Arc<StateNode>,
}

/// Registres permis à un namespace.
pub fn allowed_registries(state: &StateNode, ns: &NamespacePath) -> Vec<String> {
    let chain = state.read().chain(ns);
    let refs: Vec<&NamespaceSpec> = chain.iter().collect();
    ruche_authz::effective_registries(&refs)
}

impl NodeImages {
    /// Ouvre le magasin ; `mirrors` : `registre=url`.
    pub fn open(dir: &Path, mirrors: &[String], state: Arc<StateNode>) -> Result<Self, String> {
        let text = |e: ImageError| format!("error[{}]: {e}", e.code());
        let store = ImageStore::open(dir).map_err(text)?;
        let mut puller = Puller::new().map_err(text)?;
        for m in mirrors {
            let (registry, base) = m.split_once('=').ok_or_else(|| {
                format!("error[R0902]: miroir « {m} » : forme attendue registre=https://adresse")
            })?;
            puller = puller.with_endpoint(registry, base).map_err(text)?;
        }
        Ok(NodeImages {
            store,
            puller,
            state,
        })
    }
}

/// Lit des couches sans arrêter les autres requêtes.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ImageError> + Send + 'static,
) -> Result<T, ImageError> {
    let r = tokio::task::spawn_blocking(f).await;
    r.unwrap_or_else(|e| {
        Err(ImageError::Unsupported(format!(
            "lecture interrompue : {e}"
        )))
    })
}

impl NodeImages {
    fn allowed(&self, ns: Option<&NamespacePath>, image: &ImageRef) -> Vec<String> {
        match ns {
            Some(ns) => allowed_registries(&self.state, ns),
            None => vec![image.registry.clone()],
        }
    }

    /// Tire l'image au besoin et la compare au profil.
    async fn inspect(
        &self,
        ns: Option<&NamespacePath>,
        image: &ImageRef,
    ) -> Result<(ImageConfig, Vec<Verdict>), ImageError> {
        let allowed = self.allowed(ns, image);
        let layers = ruche_image::ensure(image, &allowed, &self.store, &self.puller).await?;
        let facts = ruche_image::ensure_facts(image, &allowed, &self.store, &self.puller).await?;
        let (store, digest) = (self.store.clone(), image.digest.clone());
        blocking(move || {
            store.ensure_sbom(&digest, &layers)?;
            let verdicts = ruche_image::check(&layers, &facts, true);
            Ok((layers.config, verdicts))
        })
        .await
    }

    async fn judge(&self, s: &ServiceSpec) -> Result<Admitted, Vec<Diagnostic>> {
        match self.inspect(Some(&s.namespace), &s.image).await {
            Ok((config, verdicts)) => admission::judge(s, &config, &verdicts),
            Err(e) => Err(vec![admission::unreadable(&e)]),
        }
    }
}

impl Images for NodeImages {
    fn check<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>> {
        Box::pin(async move { Ok(self.inspect(ns, image).await?.1) })
    }

    fn sbom<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<u8>, ImageError>> {
        Box::pin(async move {
            let allowed = self.allowed(ns, image);
            let layers = ruche_image::ensure(image, &allowed, &self.store, &self.puller).await?;
            let (store, digest) = (self.store.clone(), image.digest.clone());
            blocking(move || store.ensure_sbom(&digest, &layers)).await
        })
    }

    fn admit<'a>(&'a self, s: &'a ServiceSpec) -> BoxFuture<'a, Result<Admitted, Vec<Diagnostic>>> {
        Box::pin(async move {
            let chain = self.state.read().chain(&s.namespace);
            if chain.is_empty() {
                let mut d = Diagnostic::error(
                    "R0823",
                    format!("le namespace `{}` n'existe pas", s.namespace),
                );
                d.help = Some("appliquez d'abord l'objet `namespace`".into());
                return Err(vec![d]);
            }
            if effective_level(&chain.iter().collect::<Vec<_>>()) == Level::Compat {
                return Ok(Admitted::default());
            }
            self.judge(s).await
        })
    }

    fn review<'a>(&'a self, n: &'a NamespaceSpec) -> BoxFuture<'a, Vec<Diagnostic>> {
        Box::pin(async move {
            let services: Vec<ServiceSpec> = {
                let state = self.state.read();
                let all = state.list(Kind::Service, Some(&n.path)).into_iter();
                all.filter_map(|v| match &v.value {
                    Object::Service(s) => Some(s.clone()),
                    _ => None,
                })
                .collect()
            };
            let mut out = Vec::new();
            for s in services {
                let Err(why) = self.judge(&s).await else {
                    continue;
                };
                let why: Vec<String> = why.into_iter().map(|d| d.message).collect();
                let mut d = Diagnostic::warning(
                    "W0821",
                    format!(
                        "`{}/{}` continue de tourner, mais ne passerait plus : {}",
                        s.namespace,
                        s.name,
                        why.join(" ; ")
                    ),
                );
                d.help = Some(format!(
                    "`ruche harden {} -t {} -n {}`, puis `ruche apply`",
                    s.image.reference, s.name, s.namespace
                ));
                out.push(d);
            }
            out
        })
    }
}
