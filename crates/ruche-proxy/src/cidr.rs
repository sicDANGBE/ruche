//! Réseaux IP (`203.0.113.0/24`, `2001:db8::/32`, ou une adresse seule).

use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

/// Réseau IP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

/// Réseau mal écrit.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("réseau invalide « {0} » (attendu : 203.0.113.0/24 ou une adresse)")]
pub struct CidrError(pub String);

fn canon(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn bits(ip: IpAddr) -> (u128, u8) {
    match ip {
        IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32),
        IpAddr::V6(v6) => (u128::from(v6), 128),
    }
}

fn masked(v: u128, width: u8, prefix: u8) -> u128 {
    if prefix == 0 {
        return 0;
    }
    let shift = u32::from(width - prefix);
    (v >> shift) << shift
}

impl Cidr {
    /// Tout l'espace IPv4.
    pub const ANY_V4: Cidr = Cidr {
        addr: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        prefix: 0,
    };

    /// Vrai si toutes les adresses y sont.
    pub fn tout(&self) -> bool {
        self.prefix == 0
    }

    /// Vrai si `ip` est dans le réseau.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = canon(ip);
        if ip.is_ipv4() != self.addr.is_ipv4() {
            return false;
        }
        let (a, w) = bits(self.addr);
        let (b, _) = bits(ip);
        masked(a, w, self.prefix) == masked(b, w, self.prefix)
    }

    /// Vrai si `other` est entièrement inclus dans ce réseau.
    pub fn covers(&self, other: &Cidr) -> bool {
        other.prefix >= self.prefix && self.contains(other.addr)
    }
}

impl FromStr for Cidr {
    type Err = CidrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || CidrError(s.to_string());
        let (ip, prefix) = match s.split_once('/') {
            Some((ip, p)) => (ip, Some(p.parse::<u8>().map_err(|_| err())?)),
            None => (s, None),
        };
        let addr = canon(ip.parse::<IpAddr>().map_err(|_| err())?);
        let width = bits(addr).1;
        let prefix = prefix.unwrap_or(width);
        if prefix > width {
            return Err(err());
        }
        Ok(Cidr { addr, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}
