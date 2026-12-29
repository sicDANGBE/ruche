//! Magasin d'images du nœud, et contrôle des images avant usage.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use ruche_api::{Admitted, Harden, Hardened, Images};
use ruche_authz::effective_level;
use ruche_config::{Diagnostic, ImageRef, Level, NamespaceSpec, ServiceSpec};
use ruche_core::NamespacePath;
use ruche_image::{
    Change, Etiquette, ImageConfig, ImageError, ImageStore, LOCAL, Place, Puller, RootfsLayers,
    Verdict,
};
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
    garde: Arc<OnceLock<Garde>>,
}

/// Ce que le nœud sait de son disque, une fois ses sous-systèmes lancés.
pub struct Garde {
    /// Ce que les images peuvent prendre.
    pub place: Place,
    /// Efface les images dont plus rien ne se sert ; vrai s'il y en avait.
    pub menage: Box<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
}

impl std::fmt::Debug for Garde {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Garde")
    }
}

/// Registres permis à un namespace.
pub fn allowed_registries(state: &StateNode, ns: &NamespacePath) -> Vec<String> {
    registries(&state.read().chain(ns), ns)
}

fn registries(chain: &[NamespaceSpec], ns: &NamespacePath) -> Vec<String> {
    let refs: Vec<&NamespaceSpec> = chain.iter().collect();
    let mut list = ruche_authz::effective_registries(&refs);
    // Écrire `local` dans `registres` n'ouvre pas les images des autres.
    list.retain(|r| r.split('/').next() != Some(LOCAL));
    list.push(format!("{LOCAL}/{ns}"));
    list
}

fn unknown_namespace(ns: &NamespacePath) -> Diagnostic {
    let mut d = Diagnostic::error("R0823", format!("le namespace `{ns}` n'existe pas"));
    d.help = Some("appliquez d'abord l'objet `namespace`".into());
    d
}

/// Client de registre ; `mirrors` : `registre=url`.
pub fn tireur(mirrors: &[String]) -> Result<Puller, String> {
    let text = |e: ImageError| format!("error[{}]: {e}", e.code());
    let mut puller = Puller::new().map_err(text)?;
    for m in mirrors {
        let (registry, base) = m.split_once('=').ok_or_else(|| {
            format!("error[R0902]: miroir « {m} » : forme attendue registre=https://adresse")
        })?;
        puller = puller.with_endpoint(registry, base).map_err(text)?;
    }
    Ok(puller)
}

impl NodeImages {
    /// Ouvre le magasin ; `mirrors` : `registre=url`.
    pub fn open(dir: &Path, mirrors: &[String], state: Arc<StateNode>) -> Result<Self, String> {
        let text = |e: ImageError| format!("error[{}]: {e}", e.code());
        let garde: Arc<OnceLock<Garde>> = Arc::default();
        let limite = garde.clone();
        let place: Place = Arc::new(move || limite.get().and_then(|g| (g.place)()));
        let store = ImageStore::open(dir).map_err(text)?.with_place(place);
        let puller = tireur(mirrors)?;
        Ok(NodeImages {
            store,
            puller,
            state,
            garde,
        })
    }

    /// Fait respecter la place promise aux volumes. Une seule fois.
    pub fn garder(&self, garde: Garde) {
        let _ = self.garde.set(garde);
    }

    /// Couches d'une image, tirée au besoin. Si la place manque, les images qui
    /// ne servent plus partent d'abord.
    pub async fn tirer(
        &self,
        image: &ImageRef,
        allowed: &[String],
    ) -> Result<RootfsLayers, ImageError> {
        let essai = || ruche_image::ensure(image, allowed, &self.store, &self.puller);
        let refus = match essai().await {
            Err(e @ ImageError::NoRoom { .. }) => e,
            r => return r,
        };
        match self.garde.get() {
            Some(g) if (g.menage)().await => essai().await,
            _ => Err(refus),
        }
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
        allowed: Vec<String>,
        image: &ImageRef,
    ) -> Result<(ImageConfig, Vec<Verdict>), ImageError> {
        let layers = self.tirer(image, &allowed).await?;
        let facts = ruche_image::ensure_facts(image, &allowed, &self.store, &self.puller).await?;
        let (store, digest) = (self.store.clone(), image.digest.clone());
        blocking(move || {
            store.ensure_sbom(&digest, &layers)?;
            let verdicts = ruche_image::check(&layers, &facts, true);
            Ok((layers.config, verdicts))
        })
        .await
    }

    /// Image corrigée et permise à `ns`, avec les corrections faites.
    async fn fix(
        &self,
        ns: &NamespacePath,
        image: &ImageRef,
        ask: &Harden,
    ) -> Result<(String, Vec<Change>, Option<String>), ImageError> {
        let allowed = self.allowed(Some(ns), image);
        let layers = self.tirer(image, &allowed).await?;
        let facts = ruche_image::ensure_facts(image, &allowed, &self.store, &self.puller).await?;
        let options = ask.options.clone();
        let prevoir = move || Ok(ruche_image::plan(&layers, &facts, &options));
        let changes = blocking(prevoir).await?;
        if changes.is_empty() {
            return Ok((image.reference.clone(), changes, None));
        }
        let gardees = ruche_image::garder_archives(image, &allowed, &self.store, &self.puller);
        // L'image marche sans : seule sa copie en a besoin.
        let alerte = gardees.await.err().map(|e| {
            format!(
                "le registre n'a pas redonné les couches de {} ({e}) : l'image durcie marche, mais les sauvegardes ne l'auront pas entière ; relancez le même `ruche harden` quand il répondra",
                image.reference
            )
        });
        if let Some(a) = &alerte {
            ruche_journal::warn!("{a}");
        }
        let (store, image) = (self.store.clone(), image.clone());
        let (name, ns) = (ask.name.clone(), ns.to_string());
        blocking(move || {
            let digest = ruche_image::harden(&store, &image, &changes)?;
            store.grant(&digest, &ns)?;
            Ok((format!("{LOCAL}/{name}@{digest}"), changes, alerte))
        })
        .await
    }

    async fn judge(
        &self,
        s: &ServiceSpec,
        chain: &[NamespaceSpec],
    ) -> Result<Admitted, Vec<Diagnostic>> {
        let allowed = registries(chain, &s.namespace);
        let judged = match self.inspect(allowed.clone(), &s.image).await {
            Ok((config, verdicts)) => admission::judge(s, None, &config, &verdicts),
            Err(e) => Err(vec![admission::unreadable(&e)]),
        };
        let (mut admitted, mut refused) = match judged {
            Ok(a) => (a, vec![]),
            Err(why) => (Admitted::default(), why),
        };
        for name in s.containers.keys() {
            let Some(own) = s.container(name) else {
                continue;
            };
            let judged = match self.inspect(allowed.clone(), &own.image).await {
                Ok((config, verdicts)) => admission::judge(&own, Some(name), &config, &verdicts),
                Err(e) => Err(vec![admission::unreadable(&e)]),
            };
            let named = |mut d: Diagnostic| {
                d.message = format!("conteneur `{name}` : {}", d.message);
                d
            };
            match judged {
                Ok(a) => {
                    let used = a.exceptions.into_iter();
                    admitted
                        .exceptions
                        .extend(used.map(|e| format!("{name}:{e}")));
                    admitted.warnings.extend(a.warnings.into_iter().map(named));
                }
                Err(why) => refused.extend(why.into_iter().map(named)),
            }
        }
        match refused.is_empty() {
            true => Ok(admitted),
            false => Err(refused),
        }
    }
}

impl Images for NodeImages {
    fn check<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>> {
        Box::pin(async move { Ok(self.inspect(self.allowed(ns, image), image).await?.1) })
    }

    fn sbom<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<u8>, ImageError>> {
        Box::pin(async move {
            let allowed = self.allowed(ns, image);
            let layers = self.tirer(image, &allowed).await?;
            let (store, digest) = (self.store.clone(), image.digest.clone());
            blocking(move || store.ensure_sbom(&digest, &layers)).await
        })
    }

    fn empreinte<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a Etiquette,
    ) -> BoxFuture<'a, Result<String, ImageError>> {
        Box::pin(async move {
            let allowed = match ns {
                Some(ns) => allowed_registries(&self.state, ns),
                None => vec![image.registry.clone()],
            };
            ruche_image::empreinte(image, &allowed, &self.puller).await
        })
    }

    fn harden<'a>(
        &'a self,
        ns: &'a NamespacePath,
        image: &'a ImageRef,
        ask: &'a Harden,
    ) -> BoxFuture<'a, Result<Hardened, Box<Diagnostic>>> {
        let failed = |e: ImageError| {
            let mut d = Diagnostic::error(e.code(), e.to_string());
            d.help = e.help().map(str::to_owned);
            Box::new(d)
        };
        Box::pin(async move {
            if self.state.read().chain(ns).is_empty() {
                return Err(Box::new(unknown_namespace(ns)));
            }
            let allowed = self.allowed(Some(ns), image);
            let (_, before) = self.inspect(allowed, image).await.map_err(failed)?;
            if let Some(d) = admission::secrets(&before, &ask.exceptions) {
                return Err(Box::new(d));
            }
            let (reference, changes, alerte) = self.fix(ns, image, ask).await.map_err(failed)?;
            let made: ImageRef = reference.parse().expect("référence bien formée");
            let allowed = self.allowed(Some(ns), &made);
            let (_, mut verdicts) = self.inspect(allowed, &made).await.map_err(failed)?;
            admission::excuse(&mut verdicts, &ask.exceptions);
            Ok(Hardened {
                reference,
                changes,
                verdicts,
                alerte,
            })
        })
    }

    fn admit<'a>(
        &'a self,
        s: &'a ServiceSpec,
        chain: &'a [NamespaceSpec],
    ) -> BoxFuture<'a, Result<Admitted, Vec<Diagnostic>>> {
        Box::pin(async move {
            if chain.is_empty() {
                return Err(vec![unknown_namespace(&s.namespace)]);
            }
            if effective_level(&chain.iter().collect::<Vec<_>>()) == Level::Compat {
                return Ok(Admitted::default());
            }
            self.judge(s, chain).await
        })
    }

    fn review<'a>(&'a self, n: &'a NamespaceSpec) -> BoxFuture<'a, Vec<Diagnostic>> {
        Box::pin(async move {
            let services: Vec<ServiceSpec> = {
                let state = self.state.read();
                state.programmes(Some(&n.path)).cloned().collect()
            };
            let mut out = Vec::new();
            for s in services {
                let chain = self.state.read().chain(&s.namespace);
                let Err(why) = self.judge(&s, &chain).await else {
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
                    "`ruche harden {} -t {} -n {}`, puis `ruche apply` ; si le service a déjà des données, ajoutez `--user` avec le numéro de leur propriétaire",
                    s.image.reference, s.name, s.namespace
                ));
                out.push(d);
            }
            out
        })
    }
}
