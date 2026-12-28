//! Visiteurs arrivés par une machine, et servis par une autre : leurs octets,
//! toujours chiffrés, passent par le lien.

use std::io::{Error, Result};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use ruche_lien::{Annuaire, Flux, Lien, Machine, Role};
use ruche_proxy::{Entree, Octets, Origine, Ouverture, Porche, Relais, Tete, Visite};
use ruche_state::Command;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;

use super::{Cluster, VISITE, verrou};
use crate::alloc::Alloc;
use crate::edge::ROUTES_WAIT;

/// Visiteurs transmis en même temps. En dessous de ce que le lien accepte
/// d'une machine : il reste de la place pour les échanges du cluster.
pub(super) const VISITEURS: usize = 7000;
/// Une machine partie depuis moins longtemps redémarre peut-être : ses
/// visiteurs l'attendent.
const RELANCE: Duration = Duration::from_secs(10);
/// Ouverture d'un flux, rappel d'une machine cachée compris.
const OUVERTURE: Duration = Duration::from_secs(10);

/// Flux qui tient sa place parmi ceux d'une même sorte.
#[derive(Debug)]
pub(super) struct Transmis {
    flux: Flux,
    _place: OwnedSemaphorePermit,
}

impl Transmis {
    pub(super) fn nouveau(flux: Flux, place: OwnedSemaphorePermit) -> Self {
        Transmis {
            flux,
            _place: place,
        }
    }
}

impl AsyncRead for Transmis {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<()>> {
        Pin::new(&mut self.flux).poll_read(cx, buf)
    }
}

impl AsyncWrite for Transmis {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize>> {
        Pin::new(&mut self.flux).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.flux).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.flux).poll_shutdown(cx)
    }
}

/// Passe les visiteurs aux autres machines.
#[derive(Debug)]
struct Passeur(Weak<Cluster>);

impl Relais for Passeur {
    fn ouvrir(&self, machine: u64, tete: Tete) -> Ouverture<'_> {
        Box::pin(async move {
            let c = self.0.upgrade();
            let c = c.ok_or_else(|| Error::other("arrêt en cours"))?;
            c.transmettre(machine, tete).await
        })
    }

    fn entree(&self) -> Entree {
        let cluster = self.0.upgrade();
        cluster.map(|c| c.entree_ici()).unwrap_or_default()
    }
}

impl Cluster {
    /// De quoi passer des visiteurs aux autres machines.
    pub fn relais(&self) -> Arc<dyn Relais> {
        Arc::new(Passeur(self.moi.clone()))
    }

    /// Ce que cette machine accepte d'Internet. Seule, ou pas encore inscrite :
    /// tout.
    fn entree_ici(&self) -> Entree {
        let choix = || {
            let r = self.registre.lire().filter(|r| !r.attend())?;
            Some(r.entree(r.par_cle(&verrou(&self.marche).as_ref()?.cle)?.id))
        };
        match choix() {
            None => Entree::default(),
            Some(e) => Entree {
                exposee: e.is_some(),
                repartiteurs: e.unwrap_or_default(),
            },
        }
    }

    /// Donne l'entrée où servir les visiteurs que les autres transmettent, une
    /// fois les routes connues.
    pub fn accueillir(&self, porche: Arc<Porche>) {
        self.porche.send_replace(Some(porche));
    }

    async fn transmettre(&self, machine: u64, tete: Tete) -> Result<Box<dyn Octets>> {
        let place = self.visiteurs.clone().try_acquire_owned();
        let place = place.map_err(|_| Error::other("trop de visiteurs transmis"))?;
        let lien = self.lien_vers(machine).await?;
        let mut corps = vec![VISITE];
        corps.extend(serde_json::to_vec(&tete)?);
        let flux = tokio::time::timeout(OUVERTURE, lien.flux(machine, corps));
        let flux = flux.await?.map_err(Error::other)?;
        Ok(Box::new(Transmis::nouveau(flux, place)))
    }

    /// Le lien, une fois cette machine reliée. Celle partie depuis longtemps
    /// n'est pas attendue.
    pub(super) async fn lien_vers(&self, machine: u64) -> Result<Arc<Lien>> {
        let marche = verrou(&self.marche).clone();
        let lien = marche
            .ok_or_else(|| Error::other("lien arrêté"))?
            .lien
            .clone();
        let mut presences = lien.presences();
        let vue = presences.borrow().get(&machine).and_then(|p| p.vu);
        let reste = vue.map_or(Duration::ZERO, |v| RELANCE.saturating_sub(v.elapsed()));
        let reliee = presences.wait_for(|p| p.get(&machine).is_some_and(|p| p.reliee));
        if !matches!(tokio::time::timeout(reste, reliee).await, Ok(Ok(_))) {
            return Err(Error::other(format!("machine {machine} injoignable")));
        }
        Ok(lien)
    }

    /// Sert un visiteur arrivé par la machine `de`.
    pub(super) async fn visiteur(&self, de: &Machine, tete: &[u8], flux: Flux) {
        let Ok(tete) = serde_json::from_slice::<Tete>(tete) else {
            return;
        };
        // Au démarrage, il patiente comme ceux qui entrent par ici.
        let mut porche = self.porche.subscribe();
        let porche = tokio::time::timeout(ROUTES_WAIT, porche.wait_for(Option::is_some)).await;
        let Some(porche) = porche.ok().and_then(|p| p.ok()?.clone()) else {
            return;
        };
        let visite = Visite {
            visiteur: tete.visiteur,
            fd: flux.descripteur(),
            origine: Origine::Relayee {
                sure: de.role == Role::Confiance,
            },
        };
        porche.recevoir(tete.port, flux, visite).await;
    }

    /// Chez le maître : donne aux portes `tls` leur port, le même sur toutes
    /// les machines. Celles d'avant le cluster gardent le leur.
    pub(super) async fn attribuer_ports(&self) -> std::result::Result<(), String> {
        if !self.mene() {
            return Ok(());
        }
        // Des services arrivent avec leurs ports : au prochain tour.
        let Ok(_tour) = self.tour.try_lock() else {
            return Ok(());
        };
        let nouveaux = {
            let etat = self.state.read();
            let connus = match crate::routes::ports_communs(&etat) {
                Some(p) => p,
                None => Alloc::load(&self.local).map_err(|e| e.to_string())?.ports,
            };
            crate::routes::attribuer(&etat, connus)
        };
        let Some(ports) = nouveaux else {
            return Ok(());
        };
        let ecrit = Command::PutBlob {
            key: crate::routes::PORTS.into(),
            value: serde_json::to_vec(&ports).map_err(|e| e.to_string())?,
        };
        let r = self.state.write(ecrit).await;
        r.map(drop).map_err(|e| e.to_string())
    }
}
