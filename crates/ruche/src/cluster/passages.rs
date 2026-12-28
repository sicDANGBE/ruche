//! Un service en appelle un autre, sur une autre machine : la connexion passe
//! par le lien, et la machine du service vérifie qui demande.

use std::io::{Error, ErrorKind, Result};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ruche_lien::{Flux, Machine};
use ruche_proxy::Octets;
use ruche_state::Placement;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::TcpStream;

use super::{Cluster, PASSAGE, verrou};
use crate::passages::{Cible, permis};

/// Passages ouverts en même temps vers les autres machines. Avec les
/// visiteurs, en dessous de ce que le lien accepte d'une machine.
pub(super) const PASSAGES: usize = 1000;
/// Une instance locale répond vite ou pas du tout.
const INSTANCE: Duration = Duration::from_secs(3);
/// Ouverture par le lien, rappel d'une machine cachée compris.
const OUVERTURE: Duration = Duration::from_secs(10);
/// Un service qui redémarre ou change de machine est attendu ce temps-là.
const PATIENCE: Duration = Duration::from_secs(5);
/// Avant le deuxième essai ; doublé à chaque fois.
const REPRISE: Duration = Duration::from_millis(250);
/// Un droit retiré coupe les connexions ouvertes dans ce délai.
const REGARD: Duration = Duration::from_secs(10);
/// Sans nouvelles d'une machine depuis ce temps-là, ses connexions sont coupées :
/// des octets en route, jamais reçus, les garderaient ouvertes un quart d'heure.
const PARTIE: Duration = Duration::from_secs(30);
/// Silence après avoir dit qu'un service ne se joint pas.
const REDITE: Duration = Duration::from_secs(60);
/// Premier octet de la réponse : le service a pris la connexion.
const PRIS: u8 = 0;
/// Longueur d'un refus.
const REFUS: u64 = 512;

#[derive(Debug, Serialize, Deserialize)]
struct Demande {
    #[serde(flatten)]
    cible: Cible,
    port: u16,
}

/// Une instance prise à tour de rôle ; les suivantes si elle ne répond pas.
async fn instance(adresses: Vec<Ipv4Addr>, port: u16) -> Result<TcpStream> {
    static TOUR: AtomicUsize = AtomicUsize::new(0);
    if adresses.is_empty() {
        return Err(Error::other("aucune instance prête"));
    }
    let debut = TOUR.fetch_add(1, Ordering::Relaxed) % adresses.len();
    let mut echec = Error::other("aucune instance ne répond");
    for a in adresses.iter().cycle().skip(debut).take(adresses.len()) {
        match tokio::time::timeout(INSTANCE, TcpStream::connect((*a, port))).await {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Ok(Err(e)) => echec = e,
            Err(_) => {}
        }
    }
    Err(echec)
}

impl Cluster {
    /// Relie `client`, un conteneur de cette machine, au service `c`.
    pub async fn passer(&self, c: &Cible, port: u16, mut client: TcpStream) {
        ruche_lien::surveiller(&client);
        let (debut, mut reprise) = (Instant::now(), REPRISE);
        let (la_bas, mut service) = loop {
            match self.ouvrir_passage(c, port).await {
                Ok(s) => break s,
                Err(e)
                    if e.kind() == ErrorKind::PermissionDenied || debut.elapsed() >= PATIENCE =>
                {
                    self.dire_passage(c, port, &e);
                    return;
                }
                Err(_) => {
                    tokio::time::sleep(reprise).await;
                    reprise *= 2;
                }
            }
        };
        let _ = client.set_nodelay(true);
        tokio::select! {
            _ = copy_bidirectional(&mut client, &mut service) => {}
            () = self.retrait(la_bas, None, c, port) => {}
        }
    }

    fn dire_passage(&self, c: &Cible, port: u16, e: &Error) {
        let mut dits = verrou(&self.injoignables);
        dits.retain(|_, t: &mut Instant| t.elapsed() < REDITE);
        if dits.insert((c.clone(), port), Instant::now()).is_none() {
            ruche_journal::warn!("{c}, port {port} : {e}");
        }
    }

    async fn ouvrir_passage(&self, c: &Cible, port: u16) -> Result<(Option<u64>, Box<dyn Octets>)> {
        // `None` : le service répond ici.
        let machine = {
            let etat = self.state.read();
            let place = self.state.placement(&etat);
            let s = permis(&etat, &place, None, c, port);
            let s = s.map_err(|e| Error::new(ErrorKind::PermissionDenied, e))?;
            match place.repond(&etat, s) {
                true => None,
                false => {
                    let m = place.sert(&etat, Some(s));
                    Some(m.ok_or_else(|| Error::other("sa machine n'est plus dans le cluster"))?)
                }
            }
        };
        let Some(machine) = machine else {
            let s = instance(self.instances_de(c), port).await?;
            return Ok((None, Box::new(s)));
        };
        let place = self.passages.clone().try_acquire_owned();
        let place = place.map_err(|_| Error::other("trop de connexions vers d'autres machines"))?;
        let d = Demande {
            cible: c.clone(),
            port,
        };
        let mut corps = vec![PASSAGE];
        corps.extend(serde_json::to_vec(&d)?);
        let ouvrir = async {
            let mut flux = self.lien_vers(machine).await?.flux(machine, corps).await;
            let flux_ouvert = flux.as_mut().map_err(|e| Error::other(e.to_string()))?;
            let reponse = flux_ouvert.read_u8().await.map_err(|e| match e.kind() {
                ErrorKind::UnexpectedEof => {
                    Error::other("sa machine a coupé sans répondre : est-elle à jour ?")
                }
                _ => e,
            });
            if reponse? != PRIS {
                let mut raison = String::new();
                flux_ouvert.take(REFUS).read_to_string(&mut raison).await?;
                // Venu d'une autre machine : rien qui fausse le journal.
                return Err(Error::other(raison.escape_debug().to_string()));
            }
            flux.map_err(Error::other)
        };
        let flux = tokio::time::timeout(OUVERTURE, ouvrir).await??;
        let flux = super::visites::Transmis::nouveau(flux, place);
        Ok((Some(machine), Box::new(flux)))
    }

    fn instances_de(&self, c: &Cible) -> Vec<Ipv4Addr> {
        let o = self.operateur.get();
        o.map(|o| o.adresses(&c.ns, &c.nom)).unwrap_or_default()
    }

    /// Vrai si l'autre machine ne donne plus signe de vie.
    pub(super) fn partie(&self, machine: u64) -> bool {
        let marche = verrou(&self.marche);
        let Some(m) = marche.as_ref() else {
            return true;
        };
        let presences = m.lien.presences();
        let p = presences.borrow().get(&machine).cloned();
        p.is_none_or(|p| !p.reliee && p.vu.is_none_or(|v| v.elapsed() >= PARTIE))
    }

    /// Rend la main quand `c` n'a plus droit au service, demandé par `de`, ou
    /// que l'autre machine a disparu.
    async fn retrait(&self, autre: Option<u64>, de: Option<u64>, c: &Cible, port: u16) {
        loop {
            tokio::time::sleep(REGARD).await;
            if autre.is_some_and(|m| self.partie(m)) {
                return;
            }
            let etat = self.state.read();
            let place = self.state.placement(&etat);
            // Une copie incomplète ne dit rien : ne pas couper sur sa foi.
            if !matches!(place, Placement::Inconnu) && permis(&etat, &place, de, c, port).is_err() {
                return;
            }
        }
    }

    /// Sert une connexion demandée par un service de la machine `de`.
    pub(super) async fn service_ici(&self, de: &Machine, corps: &[u8], mut flux: Flux) {
        let Ok(d) = serde_json::from_slice::<Demande>(corps) else {
            return;
        };
        let admis = {
            let etat = self.state.read();
            let place = self.state.placement(&etat);
            match permis(&etat, &place, Some(de.id), &d.cible, d.port) {
                Ok(s) if !place.lance(&etat, s) => Err("ce service n'est pas ici".to_owned()),
                r => r.map(drop),
            }
        };
        let service = match admis {
            Ok(()) => {
                let s = instance(self.instances_de(&d.cible), d.port).await;
                s.map_err(|e| e.to_string())
            }
            Err(e) => Err(e),
        };
        let mut service = match service {
            Ok(s) => s,
            Err(e) => {
                ruche_journal::detail!("{}, demandé par {} : {e}", d.cible, de.nom);
                let mut refus = vec![1];
                refus.extend(e.bytes());
                let _ = flux.write_all(&refus).await;
                let _ = flux.shutdown().await;
                return;
            }
        };
        let relais = async {
            flux.write_u8(PRIS).await?;
            flux.flush().await?;
            copy_bidirectional(&mut flux, &mut service).await
        };
        tokio::select! {
            r = relais => if let Err(e) = r {
                ruche_journal::detail!("{}, demandé par {} : {e}", d.cible, de.nom);
            },
            () = self.retrait(Some(de.id), Some(de.id), &d.cible, d.port) => {}
        }
    }
}
