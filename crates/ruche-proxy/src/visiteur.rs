//! Qui se présente à cette machine : un visiteur direct, ou celui qu'annonce
//! un répartiteur de charge (protocole PROXY, version 2).

use std::io::{Error, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

/// Un répartiteur envoie son en-tête avec le premier paquet.
const ATTENTE: Duration = Duration::from_secs(1);
const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// En-tête entier, avec les ajouts du répartiteur.
const TAILLE: usize = 536;

/// Ce qu'une machine accepte de l'extérieur.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Entree {
    /// Faux : cachée, elle ne sert que le réseau privé et les autres machines.
    pub exposee: bool,
    /// Répartiteurs devant elle : eux seuls disent qui est le visiteur, et ils
    /// doivent le dire.
    pub repartiteurs: Vec<IpAddr>,
}

impl Default for Entree {
    fn default() -> Self {
        Entree {
            exposee: true,
            repartiteurs: Vec::new(),
        }
    }
}

/// Adresse d'un réseau privé, ou de cette machine : elle ne vient pas
/// d'Internet.
fn privee(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => a.is_unique_local() || a.is_loopback() || a.is_unicast_link_local(),
    }
}

impl Entree {
    /// Vrai si un visiteur arrivé ici depuis cette adresse est servi.
    pub(crate) fn admet(&self, ip: IpAddr) -> bool {
        self.exposee || privee(ip)
    }

    /// Le vrai visiteur d'une connexion venue de `de`.
    pub(crate) async fn visiteur(
        &self,
        io: &mut (impl AsyncRead + Unpin),
        de: SocketAddr,
    ) -> Result<SocketAddr> {
        if !self.repartiteurs.contains(&de.ip().to_canonical()) {
            return Ok(de);
        }
        let lu = tokio::time::timeout(ATTENTE, entete(io)).await?;
        Ok(lu?.unwrap_or(de))
    }
}

/// Lit l'en-tête, et pas un octet de plus ; `None` : le répartiteur parle pour
/// lui-même (contrôle de santé).
async fn entete(io: &mut (impl AsyncRead + Unpin)) -> Result<Option<SocketAddr>> {
    let mut debut = [0u8; 16];
    io.read_exact(&mut debut).await?;
    let taille = usize::from(u16::from_be_bytes([debut[14], debut[15]]));
    if debut[..12] != SIGNATURE || debut.len() + taille > TAILLE {
        return Err(Error::other("en-tête PROXY v2 attendu du répartiteur"));
    }
    let mut suite = [0u8; TAILLE];
    let suite = &mut suite[..taille];
    io.read_exact(suite).await?;
    let port = |i: usize| u16::from_be_bytes([suite[i], suite[i + 1]]);
    match (debut[12], debut[13]) {
        (0x20, _) => Ok(None),
        (0x21, 0x11) if taille >= 12 => {
            let ip: [u8; 4] = suite[..4].try_into().map_err(Error::other)?;
            Ok(Some((Ipv4Addr::from(ip), port(8)).into()))
        }
        (0x21, 0x21) if taille >= 36 => {
            let ip: [u8; 16] = suite[..16].try_into().map_err(Error::other)?;
            Ok(Some((Ipv6Addr::from(ip).to_canonical(), port(32)).into()))
        }
        _ => Err(Error::other("en-tête PROXY v2 sans visiteur TCP")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entete_v4(commande: u8, ajouts: usize) -> Vec<u8> {
        let mut e = SIGNATURE.to_vec();
        e.extend([commande, 0x11]);
        e.extend(u16::try_from(12 + ajouts).unwrap().to_be_bytes());
        e.extend([198, 51, 100, 7, 10, 0, 0, 1, 0x9c, 0x40, 0x01, 0xbb]);
        e.extend(vec![4; ajouts]);
        e
    }

    async fn lire(octets: &[u8]) -> Result<SocketAddr> {
        let entree = Entree {
            exposee: true,
            repartiteurs: vec!["10.0.0.1".parse().unwrap()],
        };
        let mut io = octets;
        let v = entree
            .visiteur(&mut io, "10.0.0.1:5000".parse().unwrap())
            .await?;
        assert_eq!(io, b"suite", "rien de plus n'est lu");
        Ok(v)
    }

    #[tokio::test]
    async fn balancer_header_gives_the_visitor() {
        let avec = |e: Vec<u8>| [e, b"suite".to_vec()].concat();
        let vu = lire(&avec(entete_v4(0x21, 0))).await.unwrap();
        assert_eq!(vu, "198.51.100.7:40000".parse().unwrap());
        // Les ajouts (TLV) sont sautés, jusqu'à 536 octets en tout.
        assert_eq!(lire(&avec(entete_v4(0x21, 508))).await.unwrap(), vu);
        assert!(lire(&avec(entete_v4(0x21, 509))).await.is_err());
        // Contrôle de santé.
        let sante = lire(&avec(entete_v4(0x20, 0))).await.unwrap();
        assert_eq!(sante, "10.0.0.1:5000".parse().unwrap());

        let mut v6 = SIGNATURE.to_vec();
        v6.extend([0x21, 0x21, 0, 36]);
        v6.extend("2001:db8::7".parse::<Ipv6Addr>().unwrap().octets());
        v6.extend([0; 16]);
        v6.extend([0x9c, 0x40, 0x01, 0xbb]);
        let vu = lire(&avec(v6)).await.unwrap();
        assert_eq!(vu, "[2001:db8::7]:40000".parse().unwrap());

        // Un répartiteur déclaré doit dire qui vient : ni TLS nu, ni UDP, ni
        // en-tête trop court pour l'adresse annoncée.
        assert!(lire(&[&[22, 3, 1][..], &[0; 40]].concat()).await.is_err());
        let mut udp = entete_v4(0x21, 0);
        udp[13] = 0x12;
        assert!(lire(&avec(udp)).await.is_err());
        let mut court = SIGNATURE.to_vec();
        court.extend([0x21, 0x11, 0, 4, 1, 2, 3, 4]);
        assert!(lire(&avec(court)).await.is_err());
    }

    #[test]
    fn only_private_addresses_reach_a_hidden_machine() {
        let cachee = Entree {
            exposee: false,
            repartiteurs: vec![],
        };
        for (ip, oui) in [
            ("192.168.1.7", true),
            ("10.88.1.2", true),
            ("127.0.0.1", true),
            ("::ffff:192.168.1.7", true),
            ("fd00::7", true),
            ("203.0.113.9", false),
            ("::ffff:203.0.113.9", false),
            ("2001:db8::7", false),
            ("172.32.0.1", false),
        ] {
            assert_eq!(cachee.admet(ip.parse().unwrap()), oui, "{ip}");
            assert!(Entree::default().admet(ip.parse().unwrap()));
        }
    }
}
