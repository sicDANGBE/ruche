//! Magasin d'images du nœud, et contrôle des images avant usage.

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use ruche_api::Images;
use ruche_config::{ImageRef, NamespaceSpec};
use ruche_core::NamespacePath;
use ruche_image::{ImageError, ImageStore, Puller, Verdict};
use ruche_state::StateNode;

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
    let chain = crate::routes::chain(&state.read(), ns);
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

impl Images for NodeImages {
    fn check<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>> {
        Box::pin(async move {
            let allowed = match ns {
                Some(ns) => allowed_registries(&self.state, ns),
                None => vec![image.registry.clone()],
            };
            let layers = ruche_image::ensure(image, &allowed, &self.store, &self.puller).await?;
            let facts =
                ruche_image::ensure_facts(image, &allowed, &self.store, &self.puller).await?;
            Ok(ruche_image::check(&layers, &facts, false))
        })
    }
}
