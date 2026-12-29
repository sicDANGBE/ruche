//! Un disque rangé dans un stockage S3.
//!
//! `ruche __coffre` reste sans réseau : il n'a que les connexions que ce démon lui donne,
//! une par une, et toutes vers l'adresse du disque. Le démon ne voit que des octets
//! chiffrés : le TLS se fait dans le processus. La clé d'accès y arrive par le canal, une
//! fois le processus enfermé.
//!
//! ```text
//! processus                 démon
//!  1                    →   résout le nom, écarte les adresses privées, se connecte
//!                       ←   0, et la connexion
//!                       ←   ou 1 (refus) ou 2 (panne), une taille, et la raison
//! ```

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ruche_coffre::Support;
use ruche_coffre::s3::{Acces, Hote, Reseau, S3, Seau, Versions};
use ruche_config::{DisqueSpec, Lieu};
use ruche_core::{Name, NamespacePath};
use ruche_reconcile::SecretError;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::ClientConfig;
use zeroize::{Zeroize, Zeroizing};

use super::loin::{Porte, Porteur};
use super::mesure::{BLOC, Garanties, Mesure, milieu};
use super::processus::{
    But, Disque, GENERATION, Marque, Mission, Nouvelle, Usage, Vu, lire, passer_prise, recevoir_fd,
};
use super::service::{Coffre, interne, nom_depot, refus};
use super::veille::Battement;
use super::{Echec, cle, generation};

/// Plus longue raison donnée au processus.
const RAISON: usize = 500;
/// Place libre sans laquelle rien n'est gardé ici.
const ASSEZ: u64 = 2 << 30;
/// Écritures et lectures par mesure : chacune est facturée.
const ESSAIS: usize = 3;
/// Objet écrit puis effacé par une mesure. restic ne lit rien dans `tmp`.
const ESSAI: &str = "tmp/ruche.mesure";

/// Un stockage S3, sans sa clé.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheminS3 {
    /// `https://hôte[:port]`.
    pub adresse: String,
    /// Région.
    pub region: String,
    /// Seau.
    pub seau: String,
    /// Dossier des copies dans le seau ; vide : sa racine.
    pub prefixe: String,
    /// Une adresse privée est permise.
    pub reseau_local: bool,
}

impl CheminS3 {
    /// Celui de ce lieu, et le secret qui l'ouvre.
    pub(super) fn de(lieu: &Lieu) -> Option<(CheminS3, &Name)> {
        let Lieu::S3 {
            adresse,
            region,
            seau,
            prefixe,
            secret,
            reseau_local,
        } = lieu
        else {
            return None;
        };
        let chemin = CheminS3 {
            adresse: adresse.clone(),
            region: region.clone(),
            seau: seau.clone(),
            prefixe: prefixe.clone(),
            reseau_local: *reseau_local,
        };
        Some((chemin, secret))
    }

    /// Vrai si c'est le même endroit, quelle que soit la façon d'y aller. Deux noms d'un
    /// même serveur ne se reconnaissent pas.
    pub(super) fn meme(&self, autre: &CheminS3) -> bool {
        let lieu = |c: &CheminS3| (adresse_nue(&c.adresse), c.seau.clone(), c.prefixe.clone());
        lieu(self) == lieu(autre)
    }
}

/// Une adresse sans ce qui ne change rien : la casse, et le port d'usage.
pub(crate) fn adresse_nue(adresse: &str) -> String {
    let a = adresse.to_ascii_lowercase();
    let port = match a.starts_with("https://") {
        true => ":443",
        false => ":80",
    };
    a.strip_suffix(port).unwrap_or(&a).to_owned()
}

impl std::fmt::Display for CheminS3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.adresse, self.seau)?;
        match self.prefixe.as_str() {
            "" => Ok(()),
            p => write!(f, "/{p}"),
        }
    }
}

/// Clé d'accès à un stockage S3. Effacée de la mémoire après usage.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleS3 {
    id: String,
    secret: String,
}

impl Drop for CleS3 {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl std::fmt::Debug for CleS3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CleS3")
    }
}

impl CleS3 {
    /// Telle qu'un secret la garde.
    pub(super) fn texte(&self) -> Zeroizing<String> {
        Zeroizing::new(format!("{}:{}", self.id, self.secret))
    }

    /// Lit `identifiant:clé`, sur une ligne. L'erreur ne la répète pas.
    pub fn comprendre(texte: &[u8]) -> Result<CleS3, String> {
        let texte = std::str::from_utf8(texte).unwrap_or_default().trim();
        let propre = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic());
        match texte.split_once(':') {
            Some((id, secret)) if propre(id) && propre(secret) => Ok(CleS3 {
                id: id.to_owned(),
                secret: secret.to_owned(),
            }),
            _ => Err("attendu une seule ligne, `identifiant:clé`".into()),
        }
    }
}

/// Le stockage ne s'ouvre pas.
fn cle_absente(disque: &str, quoi: &str) -> Echec {
    Echec::new("R1743", format!("disque « {disque} » : {quoi}"))
}

impl Coffre {
    /// La clé d'accès d'un disque, lue dans les secrets de la plateforme.
    pub(super) fn cle_s3(&self, disque: &Name, secret: &Name) -> Result<CleS3, Echec> {
        let ns: NamespacePath = "plateforme".parse().map_err(interne)?;
        let non = |quoi: &str| cle_absente(disque.as_str(), quoi);
        let lu = self.keyring.lire_secret(&ns, secret);
        let lu = lu.map_err(|e| match e {
            SecretError::Locked | SecretError::Awaited => {
                Echec::new("R1400", "Ruche est verrouillé")
            }
            _ => non(&format!("le secret `{secret}` manque dans `plateforme`")),
        })?;
        CleS3::comprendre(&lu).map_err(|e| non(&format!("secret `{secret}` illisible : {e}")))
    }

    /// Efface les caches des disques S3 qui ne sont plus déclarés.
    pub fn balayer_caches(&self) {
        let racine = self.ici.data.join("cache-copies");
        // Lus avant les noms : un dossier créé entre-temps est d'un disque que l'état connaît.
        let Ok(la) = dossiers(&racine) else {
            return;
        };
        let connus: BTreeSet<String> = {
            let state = self.state.read();
            let s3 = super::service::disques(&state).filter(|d| CheminS3::de(&d.lieu).is_some());
            s3.map(|d| d.name.to_string()).collect()
        };
        // Le verrou est rendu : effacer peut durer.
        for nom in la.iter().filter(|n| !connus.contains(*n)) {
            if let Err(e) = std::fs::remove_dir_all(racine.join(nom)) {
                ruche_journal::warn!("cache de « {nom} » pas effacé : {e}");
            }
        }
    }

    /// Dossier où garder ce que chaque copie vers ce dépôt relit. Rien si ce n'est pas un
    /// stockage S3, ou si la place manque :
    /// les copies marchent sans lui.
    pub(super) fn cache_s3(&self, d: &DisqueSpec, depot: &str) -> Option<PathBuf> {
        CheminS3::de(&d.lieu)?;
        let racine = self.ici.data.join("cache-copies");
        let siens = racine.join(d.name.as_str());
        let dossier = siens.join(depot);
        let creer = || {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true).mode(0o700).create(&dossier)?;
            // Dépôts d'avant un changement de clé.
            for ancien in dossiers(&siens)?.iter().filter(|n| *n != depot) {
                std::fs::remove_dir_all(siens.join(ancien))?;
            }
            self.balayer_caches();
            let place = rustix::fs::statvfs(&dossier)?;
            let assez = assez(place.f_bavail * place.f_frsize);
            if !assez {
                // Il rend sa place à ce qui en manque.
                std::fs::remove_dir_all(&siens)?;
            }
            Ok(assez)
        };
        match creer() {
            Ok(true) => Some(dossier),
            Ok(false) => None,
            Err(e) => {
                let e: io::Error = e;
                ruche_journal::warn!("« {} » : copies sans cache : {e}", d.name);
                None
            }
        }
    }
}

/// Vrai si un cache peut rester avec cette place libre.
fn assez(libre: u64) -> bool {
    libre >= ASSEZ
}

/// Noms des dossiers de `racine`.
fn dossiers(racine: &Path) -> io::Result<Vec<String>> {
    let mut noms = Vec::new();
    for e in std::fs::read_dir(racine)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            noms.extend(e.file_name().into_string());
        }
    }
    Ok(noms)
}

/// Ouvre les connexions que le processus demande, tant qu'on garde le porteur. Rien
/// d'autre que l'adresse de ce disque ne lui est ouvert.
pub(super) fn porte(disque: &str, c: &CheminS3, cle: CleS3) -> Result<Porte, Echec> {
    let hote = Hote::lire(&c.adresse);
    let hote =
        hote.map_err(|e| Echec::new("R1720", format!("disque « {disque} » : {e}")).fixe(true))?;
    let permise = match c.reseau_local {
        true => |_| true,
        false => ruche_proxy::egress::is_public,
    };
    let (nous, prise) = UnixStream::pair().map_err(interne)?;
    nous.set_nonblocking(true).map_err(interne)?;
    let mut nous = tokio::net::UnixStream::from_std(nous).map_err(interne)?;
    let tache = tokio::spawn(async move {
        let mut octet = [0];
        while nous.read_exact(&mut octet).await.is_ok() {
            // Résolu à chaque fois : c'est l'adresse jugée qui est jointe, et aucune autre.
            let fait = match hote.joindre(permise).await {
                Ok(tcp) => {
                    let ecrire = tokio::io::Interest::WRITABLE;
                    nous.async_io(ecrire, || passer_prise(&nous, &tcp)).await
                }
                Err(e) => nous.write_all(&refuser(&e)).await,
            };
            if fait.is_err() {
                return;
            }
        }
    });
    Ok(Porte {
        prise,
        loin: None,
        porteur: Porteur::de(&tache),
        cle: Some(cle),
    })
}

fn refuser(e: &io::Error) -> Vec<u8> {
    let mut raison = e.to_string().into_bytes();
    raison.truncate(RAISON);
    let mut t = vec![match e.kind() {
        io::ErrorKind::PermissionDenied => 1,
        _ => 2,
    }];
    t.extend_from_slice(&(raison.len() as u16).to_be_bytes());
    t.extend_from_slice(&raison);
    t
}

/// Le réseau du processus : ce que [`porte`] lui donne.
fn connexions(prise: UnixStream) -> Reseau {
    let prise = Mutex::new(prise);
    Reseau::Donne(Arc::new(move || {
        let prise = prise.lock().unwrap_or_else(PoisonError::into_inner);
        let mut canal = &*prise;
        canal.write_all(&[1])?;
        let genre = match recevoir_fd(&prise)? {
            (0, Some(fd)) => return Ok(std::net::TcpStream::from(fd)),
            (1, _) => io::ErrorKind::PermissionDenied,
            _ => io::ErrorKind::ConnectionAborted,
        };
        let mut taille = [0; 2];
        canal.read_exact(&mut taille)?;
        let mut raison = vec![0; usize::from(u16::from_be_bytes(taille))];
        canal.read_exact(&mut raison)?;
        Err(io::Error::new(genre, String::from_utf8_lossy(&raison)))
    }))
}

/// Un stockage que le processus n'a pas encore joint.
pub struct Attente {
    chemin: CheminS3,
    disque: Disque,
    prise: UnixStream,
    cache: Option<PathBuf>,
    tls: Arc<ClientConfig>,
}

/// Ce que le stockage a donné.
pub(super) enum Ouvert {
    /// Le dépôt, vérifié.
    Depot(Box<S3>),
    /// La réponse à la mission : il n'y a rien d'autre à faire.
    Reponse(Nouvelle),
}

impl Attente {
    /// Réunit ce qui ne se lira plus une fois enfermé. `cache` : là où il le verra.
    pub fn preparer(
        m: &Mission,
        c: CheminS3,
        prise: UnixStream,
        cache: Option<PathBuf>,
    ) -> Result<Self, Echec> {
        let tls = ruche_proxy::certs::client_tls(&[]);
        let tls =
            tls.map_err(|e| Echec::new("R1720", format!("disque « {} » : {e}", m.disque.nom)))?;
        Ok(Attente {
            chemin: c,
            disque: m.disque.clone(),
            prise,
            cache,
            tls: Arc::new(tls),
        })
    }

    /// Lit la clé, joint le stockage, et vérifie que c'est le bon avant d'y rien écrire.
    pub(super) fn ouvrir(
        self,
        canal: &UnixStream,
        usage: Usage,
        b: &Battement,
    ) -> Result<Ouvert, Echec> {
        let cle: CleS3 = lire(canal).map_err(super::processus::interne)?;
        let c = self.chemin;
        let seau = Seau {
            adresse: c.adresse,
            region: c.region,
            nom: c.seau,
            prefixe: c.prefixe,
            cle: cle.id.clone(),
            secret: cle.secret.clone().into(),
        };
        drop(cle);
        let acces = Acces {
            tls: self.tls,
            reseau: connexions(self.prise),
            en_clair: c.reseau_local,
            delais: Default::default(),
        };
        let (d, cache) = (self.disque, self.cache);
        b.compter(|| {
            let r = Racine {
                s3: S3::ouvrir(seau, acces, b.avance()).map_err(|e| injoignable(&d.nom, &e))?,
                disque: &d,
            };
            match usage {
                Usage::Copier => r.accueillir()?,
                Usage::Menage | Usage::Soigner => {
                    r.a_nous()?;
                    r.relire()?;
                }
                Usage::Lire
                | Usage::Essayer
                | Usage::Rendre
                | Usage::RendreAPart
                | Usage::Suivre => r.relire()?,
                Usage::Chercher(machine) => {
                    let siens = r.presents(machine)?;
                    return Ok(Ouvert::Reponse(Nouvelle::Depots(siens)));
                }
                Usage::Sonder => {
                    let m = r.mesurer()?;
                    return Ok(Ouvert::Reponse(Nouvelle::Mesure(Box::new(m))));
                }
                Usage::Voir => return r.voir().map(|v| Ouvert::Reponse(Nouvelle::Vus(v))),
                Usage::Marquer(m) => {
                    return r.marquer(m).map(|n| Ouvert::Reponse(Nouvelle::Marques(n)));
                }
                // Tout relire coûterait cher : `Soigner` en prend une petite part.
                Usage::Relire | Usage::Recevoir(_) => {
                    let quoi = "un stockage S3 ne se relit pas en entier, et ne se tient pas pour une autre machine";
                    return Err(super::processus::interne(quoi));
                }
            }
            let depot = r.s3.sous(&d.depot).map_err(|e| r.rate(&e))?;
            Ok(Ouvert::Depot(Box::new(match &cache {
                // Sans lui, la copie coûte plus de requêtes, et c'est tout.
                Some(ou) if ou.exists() => depot.avec_cache(ou).map_err(|e| r.rate(&e))?,
                _ => depot,
            })))
        })
    }
}

fn injoignable(disque: &str, e: &io::Error) -> Echec {
    Echec::new("R1720", format!("disque « {disque} » injoignable : {e}"))
        .fixe(e.kind() == io::ErrorKind::PermissionDenied)
}

/// Les mêmes contrôles que sur un dossier : voir [`Disque::ouvrir`].
struct Racine<'a> {
    s3: S3,
    disque: &'a Disque,
}

impl Racine<'_> {
    fn rate(&self, e: &io::Error) -> Echec {
        injoignable(&self.disque.nom, e)
    }

    /// Vrai si ce dossier contient un dépôt.
    fn present(&self, depot: &str) -> Result<bool, Echec> {
        let lu = self.s3.sous(depot).and_then(|d| d.lire("config", 0, 1));
        match lu {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(self.rate(&e)),
        }
    }

    /// Numéros des dépôts d'une machine, du plus récent au plus ancien.
    fn presents(&self, machine: u64) -> Result<Vec<u64>, Echec> {
        let noms = self.s3.dossiers(&format!("machine-{machine}-"));
        let noms = noms.map_err(|e| self.rate(&e))?;
        let mut siens = Vec::new();
        for n in super::processus::numeros(noms.iter().map(String::as_str), machine) {
            if self.present(&nom_depot(machine, n))? {
                siens.push(n);
            }
        }
        Ok(siens)
    }

    fn generation(&self, depot: &str) -> Result<generation::Lue, Echec> {
        let lu = self
            .s3
            .sous(depot)
            .and_then(|d| d.lire_tout(GENERATION, 4 << 10));
        match lu {
            Ok(b) => Ok(generation::comprendre(&b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(generation::Lue::Absente),
            Err(e) => Err(self.rate(&e)),
        }
    }

    /// Voir [`Disque::a_nous`]. Rend les numéros des dépôts de cette machine.
    fn a_nous(&self) -> Result<Vec<u64>, Echec> {
        let Some(machine) = self.disque.machine() else {
            return Ok(vec![]);
        };
        let noms = self.s3.dossiers(&format!("machine-{machine}-"));
        let noms = noms.map_err(|e| self.rate(&e))?;
        let siens = super::processus::numeros(noms.iter().map(String::as_str), machine);
        for n in siens.iter().copied() {
            let nom = nom_depot(machine, n);
            if nom != self.disque.depot
                && let generation::Lue::Numero(n) = self.generation(&nom)?
                && n > self.disque.generation
            {
                return Err(self.disque.remplacee(n));
            }
        }
        Ok(siens)
    }

    /// Avant une copie : le dépôt peut manquer, si rien ne dit qu'il devrait être là.
    fn accueillir(&self) -> Result<(), Echec> {
        let siens = self.a_nous()?;
        let d = self.disque;
        // Connu, l'ouvrir dira s'il manque : une requête de moins à chaque copie.
        if d.connu || self.present(&d.depot)? {
            return Ok(());
        }
        d.sans_voisin(siens.first())?;
        let precedent = match &d.precedent {
            Some(p) => self.present(p)?,
            None => true,
        };
        match precedent {
            true => Ok(()),
            false => Err(d.mauvais()),
        }
    }

    fn relire(&self) -> Result<(), Echec> {
        match self.present(&self.disque.depot)? {
            true => Ok(()),
            false => Err(self.disque.mauvais()),
        }
    }

    /// Tous les dépôts, du plus récent au plus ancien pour chaque machine.
    fn voir(&self) -> Result<Vec<Vu>, Echec> {
        let noms = self.s3.dossiers("machine-").map_err(|e| self.rate(&e))?;
        let machine = |n: &String| n.strip_prefix("machine-")?.split_once('-')?.0.parse().ok();
        let machines: BTreeSet<u64> = noms.iter().filter_map(machine).collect();
        let mut vus = Vec::new();
        for machine in machines {
            for numero in self.presents(machine)? {
                let nom = nom_depot(machine, numero);
                let date = self.s3.sous(&nom).and_then(|d| d.date(cle::FICHIER));
                vus.push(Vu {
                    machine,
                    numero,
                    servait: date.ok().map(super::etat::secondes),
                    generation: self.generation(&nom)?,
                });
            }
        }
        Ok(vus)
    }

    /// Rend les dépôts qu'un autre serveur a repris.
    fn marquer(&self, m: Marque) -> Result<Vec<u64>, Echec> {
        let mut pris = Vec::new();
        for n in self.presents(m.machine)? {
            let nom = nom_depot(m.machine, n);
            let ecrire = m.ecrire(self.generation(&nom)?);
            if ecrire.is_none() {
                pris.push(n);
            }
            if ecrire == Some(true) {
                let texte = format!("{}\n", m.vers);
                let fait = self
                    .s3
                    .sous(&nom)
                    .and_then(|d| d.ecrire(GENERATION, texte.as_bytes()));
                fait.map_err(|e| self.rate(&e))?;
            }
        }
        Ok(pris)
    }

    /// Latence, et ce que le seau garantit.
    fn mesurer(&self) -> Result<Mesure, Echec> {
        let rate = |e: io::Error| self.rate(&e);
        self.relire()?;
        let depot = self.s3.sous(&self.disque.depot).map_err(rate)?;
        // La connexion est ouverte : son prix n'est pas compté.
        let bloc = [0; BLOC];
        let (mut ecrits, mut lus) = (Vec::new(), Vec::new());
        for _ in 0..ESSAIS {
            let debut = Instant::now();
            depot.ecrire(ESSAI, &bloc).map_err(rate)?;
            ecrits.push(debut.elapsed());
        }
        for _ in 0..ESSAIS {
            let debut = Instant::now();
            depot.lire(ESSAI, 0, BLOC).map_err(rate)?;
            lus.push(debut.elapsed());
        }
        depot.effacer(ESSAI).map_err(rate)?;
        let generation = match self.generation(&self.disque.depot)? {
            generation::Lue::Numero(n) => Some(n),
            _ => None,
        };
        let cle = depot.lire_tout(cle::FICHIER, 4 << 10).ok();
        Ok(Mesure {
            pire: ecrits.iter().max().copied().unwrap_or(Duration::ZERO),
            ecriture: milieu(ecrits),
            lecture: milieu(lus),
            directe: true,
            libre: None,
            occupe: None,
            cle: cle.and_then(|c| String::from_utf8(c).ok()),
            generation,
            garanties: Some(Garanties {
                versions: match self.s3.versions().map_err(rate)? {
                    Versions::Gardees => Some(true),
                    Versions::Absentes => Some(false),
                    Versions::Inconnues => None,
                },
                efface: depot.efface_les_versions().map_err(|e| e.to_string()),
            }),
            a: SystemTime::now(),
        })
    }
}

impl Coffre {
    /// Une mission sans suite sur ce disque : tout est dans la réponse.
    async fn questionner(&self, d: &DisqueSpec, usage: Usage) -> Result<Nouvelle, Echec> {
        let porte = self.porte(d, 0, But::Lire, self.delais.muet).await?;
        let depot = match usage {
            Usage::Sonder => {
                let ici = self.ici_id()?;
                super::service::depot_ecrit(&self.state.read(), d, ici).unwrap_or_default()
            }
            _ => String::new(),
        };
        let (dossier, distant) = super::service::lieu(d);
        let mission = Mission::seule(usage, d.name.as_str(), dossier, distant, depot);
        let file = self.file(&format!("question {}", d.name));
        let tour = file.lock_owned().await;
        let mut e = self.lancer_vers(porte, mission, None, tour).await?;
        let r = e.lire().await;
        e.sortir().await;
        r
    }

    /// Mesure un disque du réseau.
    pub async fn sonder_distant(&self, nom: &Name) -> Result<Mesure, Echec> {
        let d = {
            let state = self.state.read();
            super::service::disques(&state)
                .find(|d| d.name == *nom)
                .cloned()
        };
        let d = d.ok_or_else(|| Echec::new("R1720", "il n'est plus déclaré"))?;
        match self.questionner(&d, Usage::Sonder).await {
            Ok(Nouvelle::Mesure(m)) => Ok(*m),
            r => Err(refus(r)),
        }
    }

    /// Dit à l'ancien serveur, par ses dépôts sur ce disque du réseau, qu'il a été remonté.
    pub(super) async fn marquer_distant(&self, d: &DisqueSpec, m: Marque) -> Result<(), Echec> {
        match self.questionner(d, Usage::Marquer(m)).await {
            Ok(Nouvelle::Marques(pris)) if pris.is_empty() => Ok(()),
            Ok(Nouvelle::Marques(_)) => Err(Echec::new(
                "R1713",
                format!(
                    "disque « {} » : un autre serveur a repris ces copies",
                    d.name
                ),
            )),
            r => Err(refus(r)),
        }
    }
}
