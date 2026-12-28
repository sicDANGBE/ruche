//! Réglage du port d'administration, et ce qu'est une adresse privée.

use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

/// Port d'administration habituel.
pub const PORT_ADMIN: u16 = 30_000;

/// Où écouter l'administration à distance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcouteAdmin {
    /// Nulle part.
    Non,
    /// Sur toutes les adresses privées de la machine.
    Privees(u16),
    /// Sur une seule adresse, privée ou locale.
    Fixe(SocketAddr),
}

/// Vrai pour une adresse de réseau local : IPv4 du RFC 1918, IPv6 `fc00::/7`.
pub fn privee(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_private(),
        IpAddr::V6(a) => a.is_unique_local(),
    }
}

/// Ruche donne les ports 30010 à 30299 aux portes `tls`.
fn libre(port: u16) -> Result<(), String> {
    match port {
        30_010..=30_299 => Err("les ports 30010 à 30299 sont réservés aux portes `tls`".into()),
        _ => Ok(()),
    }
}

/// Comme `--admin` l'écrit.
impl std::fmt::Display for EcouteAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EcouteAdmin::Non => f.write_str("non"),
            EcouteAdmin::Privees(p) => write!(f, "{p}"),
            EcouteAdmin::Fixe(a) => write!(f, "{a}"),
        }
    }
}

impl FromStr for EcouteAdmin {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s == "non" {
            return Ok(EcouteAdmin::Non);
        }
        if let Ok(p) = s.parse::<u16>()
            && p != 0
        {
            return libre(p).map(|()| EcouteAdmin::Privees(p));
        }
        let a: SocketAddr = s
            .parse()
            .map_err(|_| "attendu : un port, `adresse:port` ou `non`".to_owned())?;
        libre(a.port())?;
        if privee(a.ip()) || a.ip().is_loopback() {
            Ok(EcouteAdmin::Fixe(a))
        } else {
            Err("l'administration n'écoute que sur une adresse privée (10.…, 172.16.…, 192.168.…, fd…)".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_listens_on_a_public_address() {
        let p = |s: &str| s.parse::<EcouteAdmin>();
        assert_eq!(p("non"), Ok(EcouteAdmin::Non));
        assert_eq!(p("30000"), Ok(EcouteAdmin::Privees(30000)));
        for s in [
            "10.0.0.1:1",
            "192.168.1.4:30000",
            "127.0.0.1:9",
            "[fd00::1]:9",
        ] {
            assert!(matches!(p(s), Ok(EcouteAdmin::Fixe(_))), "{s}");
        }
        for s in ["non", "30005", "192.168.1.4:30000", "[fd00::1]:9"] {
            assert_eq!(p(s).unwrap().to_string(), s);
        }
        for s in [
            "0.0.0.0:30000",
            "[::]:30000",
            "8.8.8.8:30000",
            "172.32.0.1:1",
            "169.254.0.1:1",
            "100.64.0.1:1",
            "[2001:db8::1]:1",
            "[fe80::1]:1",
            "[::ffff:8.8.8.8]:1",
            "0",
            "70000",
            "30050",
            "10.0.0.1:30299",
            "",
        ] {
            assert!(p(s).is_err(), "{s}");
        }
    }
}
