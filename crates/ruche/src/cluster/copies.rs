//! Copies d'une machine sur le disque d'une autre : ce fichier ne fait que porter. Les
//! règles sont chez celle qui a le disque ([`Receveur`]).

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::Tuyau;
use ruche_lien::{Flux, Machine};

use super::{Cluster, DEPOT_COPIES, PRESENTS};
use crate::coffre::loin::{Receveur, Route};

/// Un disque qui dort met du temps à dire ce qu'il porte.
const DISQUE: Duration = Duration::from_secs(60);

impl Cluster {
    /// Confie les copies des autres machines à `r`, tant qu'il existe.
    pub fn confier_copies(&self, r: Weak<dyn Receveur>) {
        let _ = self.receveur.set(r);
    }

    fn receveur(&self) -> Option<Arc<dyn Receveur>> {
        self.receveur.get().and_then(Weak::upgrade)
    }

    /// Ce qu'un arrêt de Ruche couperait ici : `copie` ou `restauration`.
    pub(super) fn occupation(&self) -> Option<&'static str> {
        self.receveur()?.occupation()
    }

    pub(super) async fn copies_ici(&self, de: Machine, demande: Vec<u8>, flux: Flux) {
        if let Some(r) = self.receveur() {
            r.tenir(de, demande, Box::new(flux)).await;
        }
    }

    pub(super) async fn copies_presentes(
        &self,
        de: Machine,
        disque: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        let r = self.receveur().ok_or("elle démarre encore")?;
        r.presents(de, disque).await
    }
}

impl Route for Cluster {
    fn ouvrir(
        &self,
        machine: u64,
        demande: Vec<u8>,
    ) -> BoxFuture<'_, Result<Box<dyn Tuyau>, String>> {
        Box::pin(async move {
            let lien = self.lien_vers(machine).await;
            let lien = lien.map_err(|_| "machine injoignable")?;
            let ouverture = [vec![DEPOT_COPIES], demande].concat();
            let flux = lien.flux(machine, ouverture).await;
            Ok(Box::new(flux.map_err(|e| e.to_string())?) as Box<dyn Tuyau>)
        })
    }

    fn presents(&self, machine: u64, disque: Vec<u8>) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let lien = self.lien_vers(machine).await;
            let lien = lien.map_err(|_| "machine injoignable")?;
            let r = lien.appeler(machine, PRESENTS, disque, DISQUE).await;
            r.map_err(|e| e.to_string())
        })
    }

    fn partie(&self, machine: u64) -> bool {
        Cluster::partie(self, machine)
    }
}
