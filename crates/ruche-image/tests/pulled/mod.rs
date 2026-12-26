//! Image de test publiée puis tirée dans un magasin neuf.
#![allow(dead_code)]

use ruche_config::ImageRef;
use ruche_image::{ImageStore, LayerFacts, Puller, RootfsLayers, ensure, ensure_facts};

use crate::support::{E, TestRegistry, layer};

pub struct Pulled {
    pub reg: TestRegistry,
    pub dir: tempfile::TempDir,
    pub store: ImageStore,
    pub puller: Puller,
    pub image: ImageRef,
    pub layers: RootfsLayers,
}

pub async fn pull(layers: &[&[E<'_>]]) -> Pulled {
    pull_with(serde_json::json!({"Cmd": ["sh"], "User": "999"}), layers).await
}

/// Image dont la section `config` est donnée.
pub async fn pull_with(config: serde_json::Value, layers: &[&[E<'_>]]) -> Pulled {
    let reg = TestRegistry::start().await;
    let l: Vec<_> = layers.iter().map(|e| reg.put_layer(layer(e))).collect();
    let m = reg.put_manifest(reg.raw_config(config), &l);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let puller = Puller::new()
        .unwrap()
        .with_endpoint(&reg.registry(), &format!("http://{}", reg.addr))
        .unwrap();
    let image = reg.image("app", &m);
    let layers = ensure(&image, &[reg.registry()], &store, &puller)
        .await
        .unwrap();
    Pulled {
        reg,
        dir,
        store,
        puller,
        image,
        layers,
    }
}

impl Pulled {
    /// Faits, couche du haut d'abord, comme `lower_dirs`.
    pub async fn facts(&self) -> Vec<LayerFacts> {
        ensure_facts(
            &self.image,
            &[self.reg.registry()],
            &self.store,
            &self.puller,
        )
        .await
        .unwrap()
    }
}
