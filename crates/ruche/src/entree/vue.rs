//! Tout ce que l'entrée doit savoir pour servir, en une seule fois.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};

use ruche_dns::Zone;
use ruche_proxy::certs::Certificat;
use ruche_proxy::{Entree, RouteTable};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// À augmenter dès que l'encodage d'une [`Vue`] change : une entrée d'une autre
/// version garde alors ce qu'elle sert, au lieu de lire de travers.
pub const FORMAT: u32 = 1;

/// Réseau d'un projet : son DNS et sa sortie écoutent sur la passerelle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projet {
    /// Nom, pour le journal.
    pub nom: String,
    /// Adresse de l'hôte sur ce réseau.
    pub passerelle: Ipv4Addr,
    /// Noms connus du projet.
    pub zone: Zone,
}

/// État complet de l'entrée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vue {
    /// Distingue deux vues, même entre deux démarrages de `ruche`.
    pub numero: u64,
    /// Écoute HTTPS.
    pub https: SocketAddr,
    /// Écoute HTTP, ouverte si une porte le demande.
    pub http: SocketAddr,
    /// Routes, portes TLS et sorties.
    pub table: RouteTable,
    /// Projets de cette machine.
    pub projets: Vec<Projet>,
    /// Certificats servis.
    pub certs: BTreeMap<String, Certificat>,
    /// Faux tant que `ruche` ne peut pas tous les ouvrir : verrouillé.
    pub certs_complets: bool,
    /// Défis ACME en cours.
    pub defis: BTreeMap<String, Certificat>,
    /// Protocoles (ALPN) des autres machines ; vide hors d'un cluster.
    pub machines: Vec<Vec<u8>>,
    /// Port réservé aux autres machines, en plus du 443.
    pub port_machines: Option<u16>,
    /// Ce que cette machine accepte de l'extérieur.
    pub exposition: Entree,
}

/// Vue refusée.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VueError {
    /// Écrite par une autre version.
    #[error("format {0} inconnu, celui de cette version est le {FORMAT}")]
    Format(u32),
    /// Abîmée.
    #[error("illisible")]
    Illisible,
}

impl Vue {
    /// Forme envoyée et gardée.
    pub fn octets(&self) -> Zeroizing<Vec<u8>> {
        let debut = FORMAT.to_le_bytes().to_vec();
        Zeroizing::new(postcard::to_extend(self, debut).unwrap_or_default())
    }

    /// Relit [`Vue::octets`].
    pub fn lire(octets: &[u8]) -> Result<Vue, VueError> {
        let (format, reste) = octets.split_first_chunk().ok_or(VueError::Illisible)?;
        match u32::from_le_bytes(*format) {
            FORMAT => postcard::from_bytes(reste).map_err(|_| VueError::Illisible),
            autre => Err(VueError::Format(autre)),
        }
    }

    /// `ruche` verrouillé n'ouvre pas les certificats : garde ceux de
    /// l'ancienne vue, et les sites restent ouverts.
    pub fn completer(&mut self, ancienne: &Vue) {
        if !self.certs_complets {
            for (hote, c) in &ancienne.certs {
                self.certs.entry(hote.clone()).or_insert_with(|| c.clone());
            }
        }
    }

    /// Identique, au numéro près.
    pub fn pareille(&self, autre: &Vue) -> bool {
        let Vue {
            numero: _,
            https,
            http,
            table,
            projets,
            certs,
            certs_complets,
            defis,
            machines,
            port_machines,
            exposition,
        } = self;
        *https == autre.https
            && *http == autre.http
            && *table == autre.table
            && *projets == autre.projets
            && *certs == autre.certs
            && *certs_complets == autre.certs_complets
            && *defis == autre.defis
            && *machines == autre.machines
            && *port_machines == autre.port_machines
            && *exposition == autre.exposition
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ruche_config::HttpMode;
    use ruche_proxy::table::{EgressNamespace, EgressRule, HttpsRoute, TlsRoute};

    pub(crate) fn certificat(hote: &str) -> Certificat {
        let c = rcgen::generate_simple_self_signed(vec![hote.to_owned()]).unwrap();
        Certificat {
            chaine: vec![c.cert.der().to_vec()],
            cle: c.signing_key.serialize_der(),
        }
    }

    /// Vue qui remplit tous les champs.
    fn temoin() -> Vue {
        let cert = |n: u8| Certificat {
            chaine: vec![vec![n], vec![n, n]],
            cle: vec![n; 3],
        };
        let upstreams = vec!["10.88.0.2:80".parse().unwrap()];
        Vue {
            numero: 1_800_000_000_000_000,
            https: "0.0.0.0:443".parse().unwrap(),
            http: "[::]:80".parse().unwrap(),
            table: RouteTable {
                https: vec![HttpsRoute {
                    namespace: "a/x".into(),
                    host: "a.test".into(),
                    path: "/".into(),
                    http: HttpMode::Redirect,
                    upstreams: upstreams.clone(),
                    machines: vec![2],
                }],
                tls: vec![TlsRoute {
                    namespace: "a/x".into(),
                    port: 30010,
                    host: "pg.test".into(),
                    sources: vec!["203.0.113.0/24".parse().unwrap()],
                    client_cert: true,
                    upstreams,
                    machines: vec![],
                }],
                egress: vec![EgressNamespace {
                    namespace: "a/x".into(),
                    subnet: "10.88.0.0/24".parse().unwrap(),
                    rules: vec![EgressRule {
                        domains: vec!["*.exemple.org".into()],
                        ports: vec![443],
                    }],
                }],
                ..RouteTable::default()
            },
            projets: vec![Projet {
                nom: "a/x".into(),
                passerelle: Ipv4Addr::new(10, 88, 0, 1),
                zone: Zone::default(),
            }],
            certs: [("a.test".into(), cert(1))].into(),
            certs_complets: true,
            defis: [("b.test".into(), cert(2))].into(),
            machines: vec![b"m/1".to_vec()],
            port_machines: Some(30000),
            exposition: Entree {
                exposee: false,
                repartiteurs: vec!["203.0.113.9".parse().unwrap()],
            },
        }
    }

    /// Si cet essai échoue, l'encodage a changé : augmentez `FORMAT`, puis
    /// recopiez la nouvelle empreinte.
    #[test]
    fn encoding_changes_only_with_its_number() {
        let v = temoin();
        let octets = v.octets();
        let empreinte = blake3::hash(&octets).to_hex();
        assert_eq!((FORMAT, &empreinte[..16]), (1, "71bd145b7b5bf4ae"));
        assert_eq!(Vue::lire(&octets), Ok(v));
    }

    #[test]
    fn odd_bytes_are_refused() {
        let mut octets = temoin().octets().to_vec();
        assert_eq!(Vue::lire(&octets[..9]), Err(VueError::Illisible));
        assert_eq!(Vue::lire(b""), Err(VueError::Illisible));
        octets[0] += 1;
        assert_eq!(Vue::lire(&octets), Err(VueError::Format(FORMAT + 1)));
    }

    #[test]
    fn a_locked_ruche_does_not_take_certificates_away() {
        let ancienne = temoin();
        let mut neuve = temoin();
        neuve.certs = [("c.test".into(), certificat("c.test"))].into();
        let mut verrouillee = neuve.clone();
        verrouillee.certs_complets = false;
        verrouillee.completer(&ancienne);
        assert!(verrouillee.certs.keys().eq(["a.test", "c.test"]));
        neuve.completer(&ancienne);
        assert!(neuve.certs.keys().eq(["c.test"]), "retiré pour de bon");
    }
}
