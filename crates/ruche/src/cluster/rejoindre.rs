//! Invitation d'une machine : jeton, secret à usage unique, adresses.

use std::time::Duration;

use data_encoding::BASE64URL_NOPAD;
use ruche_core::Name;
use ruche_lien::{ClePublique, Role};
use ruche_state::Store;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

/// Validité d'une invitation.
pub const VALIDITE: Duration = Duration::from_secs(15 * 60);
/// Jeton donné par la machine qui invite, pour `ruche join`.
pub const INVITE: &str = "ruche1.";
/// Jeton donné par la machine qui attend, pour `ruche node invite --jeton`.
pub const ATTEND: &str = "ruche2.";
/// Octets de contrôle à la fin du jeton : dit « mal recopié » plutôt que
/// « injoignable ».
const CONTROLE: usize = 4;

/// Ce que porte le jeton donné à la nouvelle machine.
#[derive(Clone, Serialize, Deserialize)]
pub struct Jeton {
    /// Où joindre la machine qui invite.
    pub adresses: Vec<String>,
    /// Sa clé : celle qui l'appelle ne parle qu'à elle.
    pub cle: ClePublique,
    /// Preuve d'invitation, à usage unique.
    pub secret: [u8; 32],
}

impl Jeton {
    /// Texte à recopier.
    pub fn texte(&self, prefixe: &str) -> Result<String, String> {
        let mut b = postcard::to_stdvec(self).map_err(|e| e.to_string())?;
        let c = blake3::hash(&b);
        b.extend_from_slice(&c.as_bytes()[..CONTROLE]);
        Ok(format!("{prefixe}{}", BASE64URL_NOPAD.encode(&b)))
    }

    /// Relit un jeton ; `None` s'il est abîmé, ou de l'autre sorte.
    pub fn lire(prefixe: &str, texte: &str) -> Option<Self> {
        // Un terminal coupe les longues lignes : les blancs ne comptent pas.
        let t: String = texte.split_whitespace().collect();
        let b = BASE64URL_NOPAD
            .decode(t.strip_prefix(prefixe)?.as_bytes())
            .ok()?;
        let (corps, controle) = b.split_at_checked(b.len().checked_sub(CONTROLE)?)?;
        (blake3::hash(corps).as_bytes()[..CONTROLE] == *controle)
            .then(|| postcard::from_bytes(corps).ok())?
    }
}

/// Premier échange entre deux machines qui ne se connaissent pas.
#[derive(Serialize, Deserialize)]
pub enum Presentation {
    /// Une nouvelle machine se présente à celle qui l'invite.
    Arrivee(Demande),
    /// Celle qui invite appelle une machine qui attend.
    Accueil {
        /// Secret du jeton de la machine qui attend.
        secret: [u8; 32],
        /// Registre où elle est déjà inscrite, en JSON.
        registre: Vec<u8>,
    },
}

/// Ce que la nouvelle machine envoie.
#[derive(Serialize, Deserialize)]
pub struct Demande {
    pub secret: [u8; 32],
    pub version: String,
    /// Où les autres peuvent la joindre.
    pub adresses: Vec<String>,
}

/// Invitation en attente.
#[derive(Debug)]
pub struct Attendue {
    pub nom: Name,
    pub role: Role,
    pub secret: Secret,
}

/// Secret d'un jeton, gardé en mémoire seulement.
#[derive(Debug)]
pub struct Secret {
    /// Le secret lui-même n'est pas gardé.
    pub hachage: blake3::Hash,
    pub fin: Instant,
    /// Machine qui l'a utilisée : elle seule peut redemander la réponse.
    pub prise: Option<ClePublique>,
}

impl Secret {
    /// Vaut 15 minutes à partir de maintenant.
    pub fn nouveau(secret: &[u8; 32]) -> Self {
        Secret {
            hachage: blake3::hash(secret),
            fin: Instant::now() + VALIDITE,
            prise: None,
        }
    }

    /// Vrai si une machine inconnue peut encore se présenter.
    pub fn libre(&self) -> bool {
        self.prise.is_none() && Instant::now() < self.fin
    }

    /// Vrai si `secret`, présenté par `cle`, ouvre ce jeton. Seule
    /// l'horloge de la machine qui l'a donné compte.
    pub fn ouvre(&self, secret: &[u8; 32], cle: &ClePublique, maintenant: Instant) -> bool {
        self.hachage == blake3::hash(secret)
            && maintenant < self.fin
            && self.prise.is_none_or(|p| p == *cle)
    }
}

/// Adresse complète : le port est le 443 s'il manque.
pub fn completer(adresse: &str) -> Result<String, String> {
    let a = adresse.trim();
    let nue = a.is_empty() || a.contains(['/', ' ', '@']);
    let (hote, port) = match a.rsplit_once(':') {
        // Une IPv6 nue a aussi des deux-points.
        Some((h, p)) if !h.contains(':') || h.ends_with(']') => (h.to_string(), p),
        Some(_) if a.ends_with(']') => (a.to_string(), "443"),
        Some(_) => (format!("[{a}]"), "443"),
        None => (a.to_string(), "443"),
    };
    match port.parse::<u16>() {
        Ok(p) if p > 0 && !nue && !hote.is_empty() => Ok(format!("{hote}:{p}")),
        _ => Err(format!("adresse illisible : « {a} »")),
    }
}

/// Adresses où cette machine est sans doute joignable : les noms de ses
/// portes, publics, puis les adresses de ses cartes réseau.
pub fn devinees(store: &Store, locales: &[std::net::Ipv4Addr], port: u16) -> Vec<String> {
    let mut noms: Vec<String> = crate::edge::hosts(store).into_keys().collect();
    noms.retain(|n| !n.starts_with("*."));
    noms.truncate(4);
    noms.into_iter()
        .map(|n| format!("{n}:443"))
        .chain(locales.iter().map(|a| format!("{a}:{port}")))
        .collect()
}

/// Adresses IPv4 des cartes réseau, sans celles des conteneurs.
pub fn cartes() -> Vec<std::net::Ipv4Addr> {
    const PONTS: [&str; 9] = [
        "rb-", "rv-", "docker", "br-", "veth", "virbr", "cni", "flannel", "lxc",
    ];
    let mut out: Vec<std::net::Ipv4Addr> = nix::ifaddrs::getifaddrs()
        .into_iter()
        .flatten()
        .filter(|i| !PONTS.iter().any(|p| i.interface_name.starts_with(p)))
        .filter_map(|i| Some(i.address?.as_sockaddr_in()?.ip()))
        .filter(|a| !a.is_loopback() && !a.is_link_local() && !a.is_unspecified())
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jeton() -> Jeton {
        Jeton {
            adresses: vec!["maison.test:443".into()],
            cle: ClePublique::depuis([3; 32]),
            secret: [9; 32],
        }
    }

    #[test]
    fn token_survives_line_wrapping_but_not_alteration() {
        let t = jeton().texte(INVITE).unwrap();
        assert!(t.starts_with("ruche1."));
        let coupe = format!("  {}\n{} \n", &t[..40], &t[40..]);
        assert_eq!(Jeton::lire(INVITE, &coupe).unwrap().secret, [9; 32]);
        for i in 0..t.len() {
            let mut b = t.clone().into_bytes();
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            let abime = String::from_utf8(b).unwrap();
            assert!(Jeton::lire(INVITE, &abime).is_none(), "octet {i}");
        }
        assert!(Jeton::lire(ATTEND, &t).is_none(), "autre sorte");
        assert!(Jeton::lire(INVITE, "").is_none() && Jeton::lire(INVITE, "ruche1.").is_none());
    }

    #[test]
    fn invitation_opens_once_for_fifteen_minutes() {
        let debut = Instant::now();
        let mut a = Secret {
            hachage: blake3::hash(&[9; 32]),
            fin: debut + VALIDITE,
            prise: None,
        };
        let (pc, autre) = (ClePublique::depuis([1; 32]), ClePublique::depuis([2; 32]));
        let min = |m: u64| debut + Duration::from_secs(m * 60);
        assert!(a.ouvre(&[9; 32], &pc, min(14)));
        assert!(!a.ouvre(&[8; 32], &pc, min(14)));
        assert!(!a.ouvre(&[9; 32], &pc, min(15)));
        a.prise = Some(pc);
        assert!(!a.ouvre(&[9; 32], &autre, min(1)));
        assert!(a.ouvre(&[9; 32], &pc, min(1)), "réponse perdue");
    }

    #[test]
    fn addresses_get_port_443() {
        for (a, b) in [
            ("maison.test", "maison.test:443"),
            ("maison.test:30001", "maison.test:30001"),
            ("192.168.1.4", "192.168.1.4:443"),
            ("fd00::4", "[fd00::4]:443"),
            ("[fd00::4]", "[fd00::4]:443"),
            ("[fd00::4]:30001", "[fd00::4]:30001"),
        ] {
            assert_eq!(completer(a).as_deref(), Ok(b));
        }
        for a in ["", "https://maison.test", "a:b", "a:0", ":443"] {
            assert!(completer(a).is_err(), "{a}");
        }
    }

    #[test]
    fn invite_default_addresses() {
        let mut s = Store::new(ruche_state::Bus::new(4));
        for (n, h) in [("a", "Site.test"), ("b", "blog.test")] {
            let src = format!(
                "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{n}\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"{h}\"\n[vers]\nservice = \"web\"\nport = 80\n"
            );
            let o = ruche_config::load(std::path::Path::new("t.toml"), &src).unwrap();
            s.apply(ruche_state::Command::Put(Box::new(o.object)));
        }
        let locales = ["192.168.1.4".parse().unwrap()];
        assert_eq!(
            devinees(&s, &locales, 443),
            ["blog.test:443", "site.test:443", "192.168.1.4:443"]
        );
    }
}
