//! `ruche cible` et `--sur` : les machines administrées à distance.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{ApiClient, ClientError, Distant, Tuyau};
use ruche_core::Name;
use ruche_lien::{Carte, Identite, completer_port, tls};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;

use crate::cle::{self, Refus, dossier};
use crate::ecoute::{PORT_ADMIN, privee};
use crate::mfa::saisir;

/// Attente d'une adresse avant d'essayer la suivante.
const ESSAI: Duration = Duration::from_secs(4);

/// Actions sur les cibles.
#[derive(Debug, clap::Subcommand)]
pub enum CibleAction {
    /// Retient une machine, avec la carte donnée par `ruche node carte` sur elle.
    ///
    /// Copiez la carte par un canal sûr (SSH, écran de la machine) : elle dit
    /// à quelle clé se fier. La remplacer en chemin mènerait à une autre machine.
    Add {
        /// Nom à lui donner ici.
        nom: String,
        /// Sa carte (`ruche1.…`).
        carte: String,
        /// Où la joindre, `hôte:port` (30000 par défaut) ; répétable. Sans
        /// elle : les adresses privées de la carte.
        #[arg(long, value_name = "HÔTE:PORT")]
        adresse: Vec<String>,
        /// Remplace la cible de ce nom.
        #[arg(long)]
        remplacer: bool,
    },
    /// Oublie une machine. Rien ne change sur elle.
    Retirer {
        /// Nom.
        #[arg(add = clap_complete::ArgValueCandidates::new(crate::complete::cibles))]
        nom: String,
    },
}

/// Une machine retenue.
struct Cible {
    nom: String,
    carte: Carte,
    adresses: Vec<String>,
}

fn abime(e: impl std::fmt::Display) -> Refus {
    let ou = chemin().map_or_else(|_| "cibles.toml".into(), |p| p.display().to_string());
    Refus::new(
        "R1820",
        format!("{ou} illisible : {e}"),
        "corrigez-le, ou effacez-le puis refaites `ruche cible add`",
    )
}

fn chemin() -> Result<PathBuf, Refus> {
    Ok(dossier()?.join("cibles.toml"))
}

fn document() -> Result<toml_edit::DocumentMut, Refus> {
    match std::fs::read_to_string(chemin()?) {
        Ok(s) => s.parse().map_err(abime),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(toml_edit::DocumentMut::new()),
        Err(e) => Err(abime(e)),
    }
}

fn cibles() -> Result<Vec<Cible>, Refus> {
    let doc = document()?;
    let Some(t) = doc.get("cibles") else {
        return Ok(vec![]);
    };
    let t = t
        .as_table_like()
        .ok_or_else(|| abime("`cibles` n'est pas une table"))?;
    t.iter()
        .map(|(nom, c)| {
            let texte = |k: &str| c.get(k).and_then(|v| v.as_str());
            let carte = texte("carte").and_then(Carte::lire);
            let a = c.get("adresses").and_then(|a| a.as_array());
            let a = a.into_iter().flatten().filter_map(|a| a.as_str());
            Ok(Cible {
                nom: nom.to_owned(),
                carte: carte.ok_or_else(|| abime(format!("carte de « {nom} » abîmée")))?,
                adresses: a.map(str::to_owned).collect(),
            })
        })
        .collect()
}

fn ranger(doc: &toml_edit::DocumentMut) -> Result<(), Refus> {
    use std::os::unix::fs::DirBuilderExt;
    let f = chemin()?;
    let neuf = f.with_extension("neuf");
    let mut d = std::fs::DirBuilder::new();
    let r = d.recursive(true).mode(0o700).create(dossier()?);
    r.and_then(|()| std::fs::write(&neuf, doc.to_string()))
        .and_then(|()| std::fs::rename(&neuf, &f))
        .map_err(|e| {
            Refus::new(
                "R1820",
                format!("{} : {e}", f.display()),
                "vérifiez ses droits",
            )
        })
}

/// Noms des machines retenues.
pub(crate) fn noms() -> Vec<String> {
    let c = cibles().unwrap_or_default();
    c.into_iter().map(|c| c.nom).collect()
}

pub(crate) fn run(action: Option<&CibleAction>) -> ExitCode {
    let r = match action {
        None => lister(),
        Some(CibleAction::Add {
            nom,
            carte,
            adresse,
            remplacer,
        }) => ajouter(nom, carte, adresse, *remplacer),
        Some(CibleAction::Retirer { nom }) => retirer(nom),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => e.dire(),
    }
}

fn lister() -> Result<(), Refus> {
    let c = cibles()?;
    if c.is_empty() {
        eprintln!("(aucune machine ; `ruche cible add <nom> <carte>` en retient une)");
    }
    for c in c {
        println!(
            "{}  {}  {}",
            c.nom,
            c.adresses.join(", "),
            c.carte.cle.empreinte()
        );
    }
    Ok(())
}

/// Adresses privées d'une carte, sur le port d'administration.
fn privees(c: &Carte) -> Vec<String> {
    let ips = c
        .adresses
        .iter()
        .filter_map(|a| a.parse::<SocketAddr>().ok());
    let mut out: Vec<String> = ips
        .filter(|a| privee(a.ip()))
        .map(|a| SocketAddr::new(a.ip(), PORT_ADMIN).to_string())
        .collect();
    out.dedup();
    out
}

fn ajouter(nom: &str, carte: &str, adresses: &[String], remplacer: bool) -> Result<(), Refus> {
    nom.parse::<Name>().map_err(|e| {
        Refus::new(
            "R1820",
            format!("nom invalide : {e}"),
            "par exemple `dsm01`",
        )
    })?;
    let c = Carte::lire(carte).ok_or_else(|| {
        Refus::new(
            "R1820",
            "carte abîmée ou incomplète",
            "recopiez-la en entier : `ruche node carte` la donne sur la machine",
        )
    })?;
    let mut a = Vec::new();
    for x in adresses {
        a.push(
            completer_port(x, PORT_ADMIN)
                .map_err(|e| Refus::new("R1820", e, "attendu `hôte` ou `hôte:port`"))?,
        );
    }
    if a.is_empty() {
        a = privees(&c);
    }
    if a.is_empty() {
        return Err(Refus::new(
            "R1820",
            "cette carte ne porte aucune adresse du réseau local",
            "donnez-la : `--adresse 192.168.…`",
        ));
    }
    let mut doc = document()?;
    let deja = cibles()?.into_iter().find(|x| x.nom == nom);
    if let Some(d) = deja
        && !remplacer
        && (d.carte.cle != c.cle || d.adresses != a)
    {
        return Err(Refus::new(
            "R1820",
            format!("« {nom} » est déjà retenue, avec une autre clé ou d'autres adresses"),
            "si la machine a vraiment changé : `--remplacer`",
        ));
    }
    let mut t = toml_edit::Table::new();
    let texte: String = carte.split_whitespace().collect();
    t["carte"] = toml_edit::value(texte);
    t["adresses"] = toml_edit::value(a.iter().collect::<toml_edit::Array>());
    let tous = doc.entry("cibles").or_insert_with(|| {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        t.into()
    });
    tous[nom] = t.into();
    ranger(&doc)?;
    println!("✓ {nom} : {}", a.join(", "));
    eprintln!("Empreinte : {}", c.cle.empreinte());
    eprintln!("Essayez : ruche --sur {nom} status");
    Ok(())
}

fn inconnue(nom: &str) -> Refus {
    let noms = noms().join(", ");
    Refus::new(
        "R1820",
        format!("machine inconnue : « {nom} »"),
        if noms.is_empty() {
            "`ruche cible add <nom> <carte>` en retient une".to_owned()
        } else {
            format!("connues : {noms}")
        },
    )
}

fn retirer(nom: &str) -> Result<(), Refus> {
    let mut doc = document()?;
    let t = doc.get_mut("cibles").and_then(|t| t.as_table_like_mut());
    if t.and_then(|t| t.remove(nom)).is_none() {
        return Err(inconnue(nom));
    }
    ranger(&doc)?;
    println!("✓ {nom} oubliée");
    Ok(())
}

/// Client de la machine `nom`. `muet` : échoue au lieu de poser une question.
pub(crate) async fn client(
    nom: &str,
    choisie: Option<&Path>,
    muet: bool,
) -> Result<ApiClient, Refus> {
    let c = cibles()?.into_iter().find(|c| c.nom == nom);
    let cible = c.ok_or_else(|| inconnue(nom))?;
    let moi = cle::prete(choisie, muet).await?;
    let tls = config(&moi, &cible)?;
    Ok(ApiClient::distant(Arc::new(Lointaine { cible, tls })))
}

fn config(moi: &Identite, c: &Cible) -> Result<TlsConnector, Refus> {
    let tls = tls::client_admin(moi, c.carte.cle).map_err(|e| {
        Refus::new(
            "R1810",
            e.to_string(),
            "clé inutilisable : créez-en une autre",
        )
    })?;
    Ok(TlsConnector::from(tls))
}

struct Lointaine {
    cible: Cible,
    tls: TlsConnector,
}

impl std::fmt::Debug for Lointaine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Lointaine({})", self.cible.nom)
    }
}

/// Ce qu'a donné une adresse, du moins au plus parlant.
#[derive(PartialEq, PartialOrd)]
enum Echec {
    Muette(String),
    Autre,
    Refusee,
}

/// Vrai si l'autre côté n'a pas la clé de la carte.
fn autre_machine(e: &std::io::Error) -> bool {
    let e = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>());
    matches!(e, Some(rustls::Error::InvalidCertificate(_)))
}

impl Lointaine {
    async fn essayer(&self, a: &str) -> Result<Box<dyn Tuyau>, Echec> {
        let muette = |e: std::io::Error| Echec::Muette(format!("{a} : {e}"));
        let tcp = TcpStream::connect(a).await.map_err(muette)?;
        let _ = tcp.set_nodelay(true);
        let mut s = self.tls.connect(tls::nom(), tcp).await.map_err(|e| {
            if autre_machine(&e) {
                Echec::Autre
            } else {
                Echec::Muette(format!("{a} : pas de Ruche ici ({e})"))
            }
        })?;
        // La machine ne dit bienvenue qu'à une clé qu'elle connaît.
        let mut b = [0u8; 1];
        match s.read_exact(&mut b).await {
            Ok(_) => Ok(Box::new(s)),
            Err(_) => Err(Echec::Refusee),
        }
    }

    fn dire(&self, e: Echec) -> ClientError {
        let nom = &self.cible.nom;
        let r = match e {
            Echec::Muette(e) => Refus::new(
                "R1821",
                format!("« {nom} » ne répond pas ({e})"),
                "il faut être sur son réseau local, y avoir déclaré une clé, et ouvrir le port 30000 à ce réseau dans son pare-feu",
            ),
            Echec::Autre => Refus::new(
                "R1822",
                format!(
                    "la machine qui répond n'est pas « {nom} » : elle n'a pas la clé de la carte"
                ),
                "rien ne lui a été envoyé. Adresse reprise par une autre machine, Ruche réinstallé, ou interception : comparez l'empreinte donnée par `ruche node carte` sur place",
            ),
            Echec::Refusee => Refus::new(
                "R1823",
                format!("« {nom} » refuse cette clé"),
                "déclarez-la dans `cles` de votre `personne` ; `ruche cle` l'affiche",
            ),
        };
        ClientError::Distant(r.to_string())
    }
}

impl Distant for Lointaine {
    fn joindre(&self) -> BoxFuture<'_, Result<Box<dyn Tuyau>, ClientError>> {
        Box::pin(async {
            let mut pire = Echec::Muette("aucune adresse".into());
            for a in &self.cible.adresses {
                let r = tokio::time::timeout(ESSAI, self.essayer(a)).await;
                let e = match r {
                    Ok(Ok(s)) => return Ok(s),
                    Ok(Err(e)) => e,
                    Err(_) => Echec::Muette(format!("{a} : sans réponse")),
                };
                if e > pire || pire == Echec::Muette("aucune adresse".into()) {
                    pire = e;
                }
            }
            Err(self.dire(pire))
        })
    }

    fn code(&self, refus: Option<&str>) -> BoxFuture<'_, Option<String>> {
        if let Some(r) = refus {
            eprintln!("{}", crate::debug::printable(r));
        }
        Box::pin(async {
            let demande = format!("Code du téléphone pour « {} » : ", self.cible.nom);
            saisir(&demande).await.filter(|c| !c.is_empty())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_addresses_of_a_card_are_used() {
        let c = Carte {
            cle: ruche_lien::ClePublique::depuis([1; 32]),
            adresses: [
                "maison.test:443",
                "203.0.113.4:443",
                "192.168.1.4:443",
                "[fd00::4]:443",
                "[2001:db8::4]:443",
            ]
            .map(String::from)
            .to_vec(),
        };
        assert_eq!(privees(&c), ["192.168.1.4:30000", "[fd00::4]:30000"]);
    }
}
