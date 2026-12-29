//! Un disque rangé sur un serveur NFS.
//!
//! Ruche ne monte rien : chaque `ruche __coffre` monte l'export pour lui seul, puis
//! s'enferme avec. Un serveur muet ne peut donc bloquer que lui, et le démon l'abandonne
//! comme pour un disque figé. Le serveur ne reçoit que des données chiffrées.

use std::collections::BTreeSet;
use std::io;
use std::net::ToSocketAddrs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use ruche_config::Lieu;
use rustix::fs::AtFlags;
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::generation::{self, Lue};
use super::mesure::mesurer;
use super::processus::{Disque, Marque, Mission, Nouvelle, Usage, Vu, dire, presents};
use super::s3::CheminS3;
use super::service::nom_depot;
use super::{Echec, cle};

/// Port de NFS 4 : il n'y en a pas d'autre à demander au serveur.
const PORT: u16 = 2049;

/// Un export NFS.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheminNfs {
    /// Nom ou adresse du serveur.
    pub serveur: String,
    /// Chemin qu'il exporte.
    pub export: String,
}

impl std::fmt::Display for CheminNfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.serveur.contains(':') {
            true => write!(f, "nfs://[{}]{}", self.serveur, self.export),
            false => write!(f, "nfs://{}{}", self.serveur, self.export),
        }
    }
}

impl CheminNfs {
    /// Vrai si c'est le même endroit. Une adresse et un nom du même serveur ne se
    /// reconnaissent pas : l'écriture seule est comparée.
    pub(super) fn meme(&self, autre: &CheminNfs) -> bool {
        self.serveur.eq_ignore_ascii_case(&autre.serveur) && self.export == autre.export
    }

    /// Comprend ce qui suit `nfs://`.
    pub(super) fn comprendre(reste: &str) -> Option<CheminNfs> {
        let (serveur, export) = reste.split_at(reste.find('/')?);
        let bon = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
        let (serveur, nomme) = match serveur.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            Some(ip) => (ip.parse::<std::net::Ipv6Addr>().ok()?.to_string(), true),
            // Sans crochets, un `:` annoncerait un port : NFS 4 n'en a qu'un.
            None => (
                serveur.to_owned(),
                !serveur.is_empty() && serveur.bytes().all(bon),
            ),
        };
        let export = match export.trim_end_matches('/') {
            "" => "/",
            e => e,
        };
        let detour = export.split('/').skip(1).any(|p| matches!(p, "." | ".."));
        (nomme && !detour && !export.contains(char::is_control)).then(|| CheminNfs {
            serveur,
            export: export.to_owned(),
        })
    }
}

/// Un disque que ce serveur joint par le réseau.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Distant {
    /// Stockage S3.
    S3(CheminS3),
    /// Export NFS.
    Nfs(CheminNfs),
}

impl Distant {
    /// Celui de ce lieu ; rien pour un dossier.
    pub(super) fn de(lieu: &Lieu) -> Option<Distant> {
        match lieu {
            Lieu::Vm { .. } => None,
            Lieu::S3 { .. } => CheminS3::de(lieu).map(|(c, _)| Distant::S3(c)),
            Lieu::Nfs { serveur, export } => Some(Distant::Nfs(CheminNfs {
                serveur: serveur.clone(),
                export: export.clone(),
            })),
        }
    }

    /// Le stockage S3, si c'en est un.
    pub(super) fn s3(&self) -> Option<&CheminS3> {
        match self {
            Distant::S3(c) => Some(c),
            Distant::Nfs(_) => None,
        }
    }
}

impl std::fmt::Display for Distant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Distant::S3(c) => write!(f, "{c}"),
            Distant::Nfs(c) => write!(f, "{c}"),
        }
    }
}

/// Monte l'export dans l'espace de ce processus, et rend le dossier où il est.
pub(super) fn monter(disque: &str, c: &CheminNfs) -> Result<PathBuf, Echec> {
    let non = |quoi: &str| {
        let texte = format!("disque « {disque} » injoignable : {c} : {quoi}");
        Echec::new("R1720", texte)
    };
    let adresse = (c.serveur.as_str(), PORT).to_socket_addrs();
    let adresse = adresse.map_err(|e| non(&format!("nom introuvable ({e})")))?;
    let (mut rate, mut fixe) = ("nom sans adresse".to_owned(), false);
    for a in adresse {
        match ruche_runtime::coffre::monter_nfs(a.ip(), &c.export) {
            Ok(ou) => return Ok(ou),
            Err(e) => {
                rate = pourquoi(&e);
                fixe = Errno::from_io_error(&e).is_some_and(super::processus::refuse);
            }
        }
    }
    Err(non(&rate).fixe(fixe))
}

fn pourquoi(e: &io::Error) -> String {
    let quoi = match Errno::from_io_error(e) {
        Some(Errno::NODEV) => "le noyau de cette machine n'a pas NFS",
        Some(Errno::NOENT | Errno::NOTDIR) => "cet export n'existe pas",
        Some(Errno::ACCESS | Errno::PERM) => "le serveur refuse cette machine",
        Some(Errno::PROTONOSUPPORT | Errno::OPNOTSUPP | Errno::INVAL) => {
            "le serveur ne sait ni NFS 4.2 ni NFS 4.1"
        }
        Some(Errno::CONNREFUSED) => "le serveur n'a pas de NFS en marche",
        Some(Errno::TIMEDOUT | Errno::HOSTUNREACH | Errno::NETUNREACH) => {
            "le serveur ne répond pas"
        }
        _ => return e.to_string(),
    };
    format!("{quoi} ({e})")
}

/// Répond à une question sur ce disque, monté dans `m.disque.dossier`. Faux si la mission
/// demande plus.
pub fn repondre(canal: &UnixStream, m: &Mission) -> Result<bool, Echec> {
    let d = &m.disque;
    let n = match m.usage {
        Usage::Sonder => {
            let lu = mesurer(&d.dossier, Some(&d.depot));
            // Là où il est monté ne dit rien à personne.
            let ici = d.dossier.display().to_string();
            let lu = lu.map_err(|e| Echec::new("R1720", e.replacen(&ici, &d.ou(), 1)))?;
            Nouvelle::Mesure(Box::new(lu))
        }
        Usage::Voir => Nouvelle::Vus(voir(d)?),
        Usage::Marquer(marque) => Nouvelle::Marques(marquer(d, marque)?),
        _ => return Ok(false),
    };
    dire(canal, &n)?;
    Ok(true)
}

fn racine(d: &Disque) -> Result<OwnedFd, Echec> {
    d.racine().map_err(|e| d.injoignable(e))
}

/// Tous les dépôts, du plus récent au plus ancien pour chaque machine.
fn voir(d: &Disque) -> Result<Vec<Vu>, Echec> {
    let rate = |e: Errno| d.injoignable(e);
    let racine = racine(d)?;
    let mut machines = BTreeSet::new();
    for e in rustix::fs::Dir::read_from(&racine).map_err(rate)? {
        let e = e.map_err(rate)?;
        let nom = e.file_name().to_str().ok();
        let nom = nom.and_then(|n| n.strip_prefix("machine-")?.split_once('-'));
        machines.extend(nom.and_then(|(m, _)| m.parse::<u64>().ok()));
    }
    let mut vus = Vec::new();
    for machine in machines {
        for numero in presents(&racine, machine).map_err(rate)? {
            let nom = nom_depot(machine, numero);
            let depot = generation::depot(&d.dossier, &nom);
            let date = depot.ok().and_then(|x| {
                let s = rustix::fs::statat(&x, cle::FICHIER, AtFlags::SYMLINK_NOFOLLOW);
                u64::try_from(s.ok()?.st_mtime).ok()
            });
            vus.push(Vu {
                machine,
                numero,
                servait: date,
                generation: lue(d, &nom)?,
            });
        }
    }
    Ok(vus)
}

fn lue(d: &Disque, depot: &str) -> Result<Lue, Echec> {
    let lu = generation::lire_dans(&d.dossier, depot);
    lu.map_err(|e| Echec::new("R1720", format!("disque « {} » : {e}", d.nom)))
}

/// Écrit ce numéro dans les dépôts d'une machine, et rend ceux qu'un autre serveur a repris.
fn marquer(d: &Disque, m: Marque) -> Result<Vec<u64>, Echec> {
    let mut pris = Vec::new();
    let siens = presents(&racine(d)?, m.machine).map_err(|e| d.injoignable(e))?;
    for n in siens {
        let nom = nom_depot(m.machine, n);
        match m.ecrire(lue(d, &nom)?) {
            None => pris.push(n),
            Some(false) => {}
            Some(true) => {
                let fait = generation::ecrire_dans(&d.dossier, &nom, m.vers);
                fait.map_err(|e| Echec::new("R1720", format!("disque « {} » : {e}", d.nom)))?;
            }
        }
    }
    Ok(pris)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_is_read_as_it_is_shown() {
        for (ecrit, serveur, export) in [
            ("nas/volume1/copies/", "nas", "/volume1/copies"),
            ("192.168.1.9/", "192.168.1.9", "/"),
            ("[fd00::9]/a", "fd00::9", "/a"),
        ] {
            let c = CheminNfs::comprendre(ecrit).unwrap();
            assert_eq!((&*c.serveur, &*c.export), (serveur, export));
            let montre = c.to_string();
            let reste = montre.strip_prefix("nfs://").unwrap();
            assert_eq!(CheminNfs::comprendre(reste), Some(c));
        }
        for faux in [
            "nas",
            "",
            "/a",
            "nas/a/../b",
            "moi@nas/a",
            "[nas]/a",
            "nas:2049/a",
        ] {
            assert_eq!(CheminNfs::comprendre(faux), None, "{faux}");
        }
    }

    /// Avec `softerr`, le noyau rend une erreur : c'est le disque, pas le dépôt.
    #[test]
    fn a_timeout_is_the_disk_not_the_copy() {
        use super::super::processus::coupure;
        let e = |n: Errno| ruche_coffre::CoffreError::Support {
            fichier: "data/x".into(),
            cause: n.into(),
        };
        for n in [Errno::TIMEDOUT, Errno::STALE] {
            assert_eq!(coupure(&e(n)).unwrap().code, "R1720");
        }
        assert!(coupure(&e(Errno::NOSPC)).is_none());
    }
}
