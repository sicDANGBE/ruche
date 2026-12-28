//! La santé des autres machines, demandée par le lien.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ruche_api::{DemandeSante, SanteRecue};
use ruche_lien::{Machine, Role};
use serde_json::{Value, json};

use super::{Cluster, SANTE};
use crate::sante::{distant, ronde};

/// Plus que ne dure un examen, disque muet compris.
const EXAMEN: Duration = Duration::from_secs(25);
const REPONSE: Duration = Duration::from_secs(3);

/// Un examen à la fois, qui que ce soit qui le demande.
static OCCUPEE: AtomicBool = AtomicBool::new(false);

struct Place;

impl Place {
    fn prendre() -> Result<Self, String> {
        match OCCUPEE.swap(true, Ordering::AcqRel) {
            true => Err("un autre examen y est en cours, réessayez dans une minute".into()),
            false => Ok(Place),
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        OCCUPEE.store(false, Ordering::Release);
    }
}

/// Adresse que tout Internet peut appeler.
fn publique(adresse: &str) -> bool {
    let hote = adresse.rsplit_once(':').map_or(adresse, |(h, _)| h);
    match hote.trim_matches(['[', ']']).parse() {
        Ok(IpAddr::V4(a)) => {
            let [x, y, ..] = a.octets();
            // 100.64/10 : l'opérateur partage l'adresse entre ses clients.
            let partagee = x == 100 && (64..128).contains(&y);
            !(a.is_private() || a.is_loopback() || a.is_link_local() || partagee)
        }
        Ok(IpAddr::V6(a)) => a.segments()[0] & 0xe000 == 0x2000,
        Err(_) => false,
    }
}

impl Cluster {
    /// Toutes les autres à la fois. Une machine absente répond tout de suite.
    pub(super) async fn santes(&self, d: DemandeSante) -> Vec<SanteRecue> {
        let corps = serde_json::to_vec(&d).unwrap_or_default();
        let delai = match d {
            DemandeSante::Mesure => REPONSE,
            _ => EXAMEN,
        };
        let autres = self.vues().into_iter().filter(|m| !m.ici);
        let demandes = autres.map(|m| {
            let corps = corps.clone();
            async move {
                let r = async {
                    let (marche, id) = self
                        .vers(&m.nom)
                        .map_err(|_| "elle n'est pas reliée en ce moment".to_owned())?;
                    let r = marche.lien.appeler(id, SANTE, corps, delai).await;
                    let r = r.map_err(|e| match e.to_string() {
                        e if e.contains("demande inconnue") => {
                            "sa version de Ruche est trop ancienne pour répondre".to_owned()
                        }
                        e => e,
                    })?;
                    serde_json::from_slice::<Value>(&r).map_err(|_| "réponse illisible".to_owned())
                };
                let r = r.await;
                SanteRecue {
                    dehors: m.adresses.iter().any(|a| publique(a)),
                    nom: m.nom,
                    erreur: r.as_ref().err().cloned(),
                    reponse: r.ok(),
                }
            }
        });
        futures::future::join_all(demandes).await
    }

    /// Réponse à une autre machine. Un témoin n'apprend qu'un mot, et ne fait
    /// rien faire.
    pub(super) async fn dire_sante(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        let d: DemandeSante = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        if de.role != Role::Confiance {
            return match d {
                DemandeSante::Sites(_) => {
                    Err("un témoin ne commande pas les autres machines".into())
                }
                _ => Ok(json!({ "etat": etat(&ronde::soucis()) }).to_string().into()),
            };
        }
        let args = match d {
            DemandeSante::Mesure => {
                let o = self.operateur.get().ok_or("démarrage en cours")?;
                let m = o.machine().unwrap_or_else(|| ruche_api::MesureMachine {
                    soucis: ronde::soucis(),
                    ..crate::mesures::machine()
                });
                return serde_json::to_vec(&m).map_err(|e| e.to_string());
            }
            DemandeSante::Doctor => {
                let api = self.api.get().ok_or("démarrage en cours")?;
                distant::examen(&self.data, api)
            }
            DemandeSante::Sites(l) => distant::essai(l),
        };
        let place = Place::prendre()?;
        let r = tokio::task::spawn_blocking(move || {
            let _place = place;
            distant::lancer(&args)
        });
        r.await.map_err(|e| e.to_string())?.map(String::into_bytes)
    }
}

/// `bien`, `avertissement` ou `probleme`.
fn etat(soucis: &[(String, String)]) -> &'static str {
    match soucis.iter().any(|(c, _)| c.starts_with('R')) {
        true => "probleme",
        false if soucis.is_empty() => "bien",
        false => "avertissement",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_public_address_sees_like_a_visitor() {
        for a in ["203.0.113.10:443", "[2001:db8::1]:443", "198.51.100.7"] {
            assert!(publique(a), "{a}");
        }
        for a in [
            "192.168.1.2:443",
            "100.70.0.1:443",
            "[fd00::1]:443",
            "maison.lan:443",
        ] {
            assert!(!publique(a), "{a}");
        }
    }

    #[test]
    fn a_witness_learns_one_word() {
        let s = |c: &str| (c.to_owned(), "sdb".to_owned());
        assert_eq!(etat(&[]), "bien");
        assert_eq!(etat(&[s("W1602")]), "avertissement");
        assert_eq!(etat(&[s("W1602"), s("R1601")]), "probleme");
    }

    #[test]
    fn one_exam_at_a_time() {
        let p = Place::prendre().unwrap();
        assert!(Place::prendre().is_err());
        drop(p);
        assert!(Place::prendre().is_ok());
    }
}
