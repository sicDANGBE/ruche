//! Sert les visiteurs, le DNS et les sorties d'après la dernière [`Vue`].

use std::collections::{BTreeMap, HashMap};
use std::io::{Error, Result as IoResult};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream as Fil;
use std::sync::Arc;
use std::time::Duration;

use ruche_dns::{DnsServer, Zone};
use ruche_proxy::certs::{Certificat, StaticCerts};
use ruche_proxy::egress::{EGRESS_PORT, Egress};
use ruche_proxy::{
    Arrivee, Entree, EntreeNoeuds, IngressConfig, Octets, Origine, Ouverture, Porche, Relais,
    RouteTable, Tete, Visite, https,
};
use ruche_reprise::Reserve;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use super::vue::{Projet, Vue};

/// Rythme des nouveaux essais d'un port occupé.
const ESSAI: Duration = Duration::from_millis(500);
/// Après ce temps, les ports gardés que personne n'a repris ne servent plus.
const PORTS_REPRIS: Duration = Duration::from_secs(15);

/// Attente d'une autre machine, `ruche` compris s'il redémarre.
const PASSAGE: Duration = Duration::from_secs(15);
/// À l'arrêt, temps laissé aux visiteurs venus des autres machines.
const REPONSES: Duration = Duration::from_secs(1);

/// Visiteur dont le site est sur une autre machine : `ruche`, qui tient le lien,
/// le lui passe. Il écrit [`OUVERT`] dans `fil` une fois la machine jointe, ou le
/// ferme ; ensuite, `fil` porte les octets du visiteur, toujours chiffrés.
#[derive(Debug)]
pub struct Passage {
    /// Machine voulue.
    pub machine: u64,
    /// Qui la demande.
    pub tete: Tete,
    /// Notre bout de la liaison.
    pub fil: OwnedFd,
}

/// Premier octet d'un [`Passage`] réussi.
pub const OUVERT: u8 = 1;

/// Visiteur arrivé par une autre machine, à servir ici.
#[derive(Debug)]
pub struct Relayee {
    /// Qui, et sur quel port.
    pub tete: Tete,
    /// Faux si un témoin l'annonce : son adresse n'est pas crue.
    pub sure: bool,
    /// Ses octets, encore chiffrés.
    pub fil: Fil,
}

/// Demande à `ruche` de passer un visiteur.
#[derive(Debug)]
struct Passeur {
    passages: mpsc::Sender<Passage>,
    exposition: watch::Receiver<Entree>,
}

impl Passeur {
    async fn passer(&self, machine: u64, tete: Tete) -> IoResult<UnixStream> {
        let (mut ici, la) = UnixStream::pair()?;
        let fil = la.into_std()?.into();
        let p = Passage { machine, tete, fil };
        self.passages.send(p).await.map_err(Error::other)?;
        match ici.read_u8().await? {
            OUVERT => Ok(ici),
            _ => Err(Error::other("réponse inattendue de `ruche`")),
        }
    }
}

impl Relais for Passeur {
    fn ouvrir(&self, machine: u64, tete: Tete) -> Ouverture<'_> {
        Box::pin(async move {
            let passe = tokio::time::timeout(PASSAGE, self.passer(machine, tete));
            let refus = |e| Error::other(format!("machine {machine} injoignable : {e}"));
            Ok(Box::new(passe.await?.map_err(refus)?) as Box<dyn Octets>)
        })
    }

    fn entree(&self) -> Entree {
        self.exposition.borrow().clone()
    }
}

/// Ce que le moteur rend à `ruche`.
#[derive(Debug, Clone)]
pub struct Retours {
    /// Numéro de la dernière vue servie.
    pub servie: watch::Sender<u64>,
    /// Connexions des autres machines.
    pub machines: mpsc::Sender<Arrivee>,
    /// Visiteurs à passer aux autres machines.
    pub passages: mpsc::Sender<Passage>,
}

/// DNS et sortie d'un projet.
struct Reseau {
    zone: watch::Sender<Arc<Zone>>,
    dns: Option<JoinHandle<()>>,
    sortie: Option<JoinHandle<()>>,
}

/// Écoute principale en marche.
struct Portail {
    cfg: IngressConfig,
    arret: watch::Sender<bool>,
    tache: JoinHandle<()>,
    porche: Arc<Porche>,
    sortie: Arc<Egress>,
}

struct Moteur {
    reserve: Arc<Reserve>,
    certs: Arc<StaticCerts>,
    table: watch::Sender<Arc<RouteTable>>,
    noeuds: watch::Sender<Option<EntreeNoeuds>>,
    exposition: watch::Sender<Entree>,
    relais: Arc<Passeur>,
    reseaux: BTreeMap<Ipv4Addr, Reseau>,
    portail: Option<Portail>,
    port_machines: Option<(SocketAddr, JoinHandle<()>)>,
    /// Pannes déjà dites, pour ne pas les répéter à chaque essai.
    dites: BTreeMap<String, String>,
}

/// Sert jusqu'à ce que `shutdown` passe à vrai, puis laisse finir les réponses
/// en cours. N'ouvre rien avant la première vue : les visiteurs patientent dans
/// les ports gardés.
pub async fn servir(
    mut vues: watch::Receiver<Option<Arc<Vue>>>,
    mut relayees: mpsc::Receiver<Relayee>,
    retours: Retours,
    reserve: Arc<Reserve>,
    mut shutdown: watch::Receiver<bool>,
) {
    let table = watch::Sender::new(Arc::new(RouteTable::default()));
    let exposition = watch::Sender::default();
    let relais = Arc::new(Passeur {
        passages: retours.passages.clone(),
        exposition: exposition.subscribe(),
    });
    let mut m = Moteur {
        exposition,
        relais,
        certs: Arc::default(),
        noeuds: watch::Sender::new(None),
        reseaux: BTreeMap::new(),
        portail: None,
        port_machines: None,
        dites: BTreeMap::new(),
        table,
        reserve,
    };
    let mut visites = JoinSet::new();
    let mut derniere: Option<Arc<Vue>> = None;
    // Celle qu'a gardée systemd, s'il y en a une.
    vues.mark_changed();
    let menage = tokio::time::sleep(PORTS_REPRIS);
    tokio::pin!(menage);
    let mut menage_fait = false;
    loop {
        tokio::select! {
            () = arrete(&mut shutdown) => break,
            Ok(()) = vues.changed() => {}
            // Avant la première vue, ils patientent.
            Some(r) = relayees.recv(), if m.portail.is_some() => {
                m.recevoir(r, &mut visites);
                continue;
            }
            Some(_) = visites.join_next() => continue,
            () = tokio::time::sleep(ESSAI), if !m.dites.is_empty() => {}
            () = &mut menage, if !menage_fait && derniere.is_some() => {
                menage_fait = true;
                m.reserve.fermer_le_reste();
            }
        }
        let Some(vue) = vues.borrow_and_update().clone() else {
            continue;
        };
        let neuve = !derniere.as_ref().is_some_and(|d| Arc::ptr_eq(d, &vue));
        if neuve {
            m.apprendre(derniere.as_deref(), &vue, &retours.machines);
            derniere = Some(vue.clone());
        }
        m.ouvrir(&vue).await;
        if neuve {
            retours.servie.send_replace(vue.numero);
        }
    }
    if let Some(p) = m.portail.take() {
        p.arret.send_replace(true);
        let finir = async { while visites.join_next().await.is_some() {} };
        let _ = tokio::join!(p.tache, tokio::time::timeout(REPONSES, finir));
    }
}

/// Attend l'ordre d'arrêt ; jamais s'il ne peut plus venir.
async fn arrete(shutdown: &mut watch::Receiver<bool>) {
    if shutdown.wait_for(|s| *s).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn ouverts(
    certs: &BTreeMap<String, Certificat>,
) -> HashMap<String, Arc<rustls::sign::CertifiedKey>> {
    let ouvrir = |(hote, c): (&String, &Certificat)| match c.ouvrir() {
        Ok(k) => Some((hote.clone(), k)),
        Err(e) => {
            ruche_journal::error!("certificat de {hote} illisible : {e}");
            None
        }
    };
    certs.iter().filter_map(ouvrir).collect()
}

impl Moteur {
    /// Ce qui change pour les visiteurs déjà là. Les certificats d'abord : une
    /// route n'apparaît pas sans le sien.
    fn apprendre(&mut self, avant: Option<&Vue>, vue: &Vue, machines: &mpsc::Sender<Arrivee>) {
        if avant.is_none_or(|a| a.certs != vue.certs || a.defis != vue.defis) {
            self.certs
                .remplacer(ouverts(&vue.certs), ouverts(&vue.defis));
        }
        self.table.send_if_modified(|t| {
            let change = **t != vue.table;
            if change {
                *t = Arc::new(vue.table.clone());
            }
            change
        });
        self.exposition.send_if_modified(|e| {
            let change = *e != vue.exposition;
            e.clone_from(&vue.exposition);
            change
        });
        self.noeuds
            .send_replace((!vue.machines.is_empty()).then(|| EntreeNoeuds {
                alpn: vue.machines.clone(),
                tx: machines.clone(),
            }));
        let garde = |ip: &Ipv4Addr| vue.projets.iter().any(|p| p.passerelle == *ip);
        let reserve = &self.reserve;
        self.reseaux.retain(|ip, r| {
            let garde = garde(ip);
            if !garde {
                if let Some(t) = &r.dns {
                    t.abort();
                    reserve.fermer_udp((*ip, 53).into());
                    reserve.fermer_tcp((*ip, 53).into());
                }
                if let Some(t) = &r.sortie {
                    t.abort();
                    reserve.fermer_tcp((*ip, EGRESS_PORT).into());
                }
            }
            garde
        });
        for p in &vue.projets {
            let Some(r) = self.reseaux.get(&p.passerelle) else {
                self.reseaux.insert(
                    p.passerelle,
                    Reseau {
                        zone: watch::Sender::new(Arc::new(p.zone.clone())),
                        dns: None,
                        sortie: None,
                    },
                );
                continue;
            };
            r.zone.send_if_modified(|z| {
                let change = **z != p.zone;
                if change {
                    *z = Arc::new(p.zone.clone());
                }
                change
            });
        }
    }

    /// Ouvre ce qui manque encore.
    async fn ouvrir(&mut self, vue: &Vue) {
        self.ouvrir_portail(vue).await;
        for p in &vue.projets {
            self.ouvrir_projet(p).await;
        }
        self.ouvrir_machines(vue);
    }

    /// Sert un visiteur venu d'une autre machine.
    fn recevoir(&self, r: Relayee, visites: &mut JoinSet<()>) {
        let Some(p) = &self.portail else { return };
        let porche = p.porche.clone();
        let Ok(fil) = UnixStream::from_std(r.fil) else {
            return;
        };
        let visite = Visite {
            visiteur: r.tete.visiteur,
            fd: fil.as_raw_fd(),
            origine: Origine::Relayee { sure: r.sure },
        };
        visites.spawn(async move { porche.recevoir(r.tete.port, fil, visite).await });
    }

    async fn ouvrir_projet(&mut self, p: &Projet) {
        let Some(r) = self.reseaux.get_mut(&p.passerelle) else {
            return;
        };
        if r.dns.is_none() {
            let addr = (p.passerelle, 53).into();
            let essai = DnsServer::bind(addr, r.zone.subscribe(), upstream_dns(), &self.reserve);
            let essai = essai.await.map(|s| r.dns = Some(tokio::spawn(s.run())));
            dire(&mut self.dites, format!("DNS du projet {}", p.nom), essai);
        }
        if let (None, Some(portail)) = (&r.sortie, &self.portail) {
            let addr = SocketAddr::from((p.passerelle, EGRESS_PORT));
            let essai = self.reserve.tcp(addr).and_then(TcpListener::from_std);
            let servir = portail.sortie.clone();
            let essai = essai.map(|l| {
                r.sortie = Some(tokio::spawn(async move {
                    let _ = servir.serve(l).await;
                }));
            });
            dire(
                &mut self.dites,
                format!("sortie du projet {}", p.nom),
                essai,
            );
        }
    }

    /// Port réservé aux autres machines : aucun site n'y répond.
    fn ouvrir_machines(&mut self, vue: &Vue) {
        let voulu = vue
            .port_machines
            .map(|p| SocketAddr::new(vue.https.ip(), p));
        if self.port_machines.as_ref().map(|(a, _)| *a) == voulu {
            return;
        }
        if let Some((a, t)) = self.port_machines.take() {
            t.abort();
            self.reserve.fermer_tcp(a);
        }
        let Some(a) = voulu else { return };
        let essai = self.reserve.tcp(a).and_then(TcpListener::from_std);
        let noeuds = self.noeuds.subscribe();
        let essai = essai.map(|l| {
            let servir = async move {
                // Gardés en vie avec l'écoute.
                let (_table, table) = watch::channel(Arc::default());
                let (_arret, arret) = watch::channel(false);
                let certs = Arc::new(StaticCerts::default());
                let _ = https::serve_https(l, table, certs, noeuds, arret).await;
            };
            self.port_machines = Some((a, tokio::spawn(servir)));
        });
        dire(&mut self.dites, format!("port des machines {a}"), essai);
    }

    async fn ouvrir_portail(&mut self, vue: &Vue) {
        let cfg = IngressConfig {
            https: vue.https,
            http: vue.http,
            tls_bind: IpAddr::from([0, 0, 0, 0]),
        };
        if self.portail.as_ref().is_some_and(|p| p.cfg == cfg) {
            return;
        }
        if let Some(p) = self.portail.take() {
            p.arret.send_replace(true);
            let _ = p.tache.await;
            for a in [p.cfg.https, p.cfg.http] {
                self.reserve.fermer_tcp(a);
            }
            // Les sorties mènent aussi au porche : elles suivent le nouveau.
            for t in self.reseaux.values_mut().filter_map(|r| r.sortie.take()) {
                t.abort();
                let _ = t.await;
            }
        }
        let (arret, srx) = watch::channel(false);
        let (table, certs) = (self.table.subscribe(), self.certs.clone());
        let porche = Porche::new(table, certs, Some(self.relais.clone()), srx.clone());
        let porche = porche.map(|porche| {
            let (noeuds, reserve) = (self.noeuds.subscribe(), self.reserve.clone());
            let servir = ruche_proxy::ouvrir(cfg, porche.clone(), noeuds, srx, reserve);
            self.portail = Some(Portail {
                cfg,
                arret,
                tache: tokio::spawn(servir),
                sortie: Egress::par(porche.clone()),
                porche,
            });
        });
        dire(&mut self.dites, "entrée des visiteurs".into(), porche);
    }
}

impl Drop for Moteur {
    fn drop(&mut self) {
        for r in self.reseaux.values() {
            for t in [&r.dns, &r.sortie].into_iter().flatten() {
                t.abort();
            }
        }
        if let Some((_, t)) = &self.port_machines {
            t.abort();
        }
    }
}

/// Dit une panne une fois, puis quand elle change ou finit.
fn dire<T, E: std::fmt::Display>(
    dites: &mut BTreeMap<String, String>,
    quoi: String,
    essai: Result<T, E>,
) {
    match essai.map_err(|e| e.to_string()) {
        Ok(_) => {
            if dites.remove(&quoi).is_some() {
                ruche_journal::info!("{quoi} : ouvert");
            }
        }
        Err(e) => {
            if dites.get(&quoi) != Some(&e) {
                ruche_journal::error!("error[R0706]: {quoi} indisponible : {e}");
                dites.insert(quoi, e);
            }
        }
    }
}

/// Premier serveur DNS de l'hôte (relais des domaines permis par une `envol`).
pub(crate) fn upstream_dns() -> SocketAddr {
    let conf = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let mut serveurs = conf.lines().filter_map(|l| {
        let mut mots = l.split_whitespace();
        (mots.next() == Some("nameserver")).then(|| mots.next()?.parse::<IpAddr>().ok())?
    });
    let ip = serveurs.next();
    ip.map_or(SocketAddr::from(([127, 0, 0, 53], 53)), |ip| {
        SocketAddr::new(ip, 53)
    })
}
