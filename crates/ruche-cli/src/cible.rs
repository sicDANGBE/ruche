//! `ruche cible` et `--sur` : les machines administrées à distance.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{ApiClient, Brute, ClientError, Distant, Tuyau};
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
/// Poignée de main à travers une autre machine.
const TRAVERSEE: Duration = Duration::from_secs(10);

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
        /// Sa carte (`ruche1.…`). Avec `--par`, celle que l'autre machine
        /// connaît suffit.
        #[arg(required_unless_present = "par")]
        carte: Option<String>,
        /// Où la joindre, `hôte:port` (30000 par défaut) ; répétable. Sans
        /// elle : les adresses privées de la carte.
        #[arg(long, value_name = "HÔTE:PORT")]
        adresse: Vec<String>,
        /// Y aller à travers cette machine déjà retenue, reliée à elle dans le
        /// cluster. `nom` est alors son nom dans le cluster. La machine du milieu ne
        /// peut ni lire ni changer ce qui passe.
        #[arg(long, value_name = "MACHINE", conflicts_with = "adresse",
              add = clap_complete::ArgValueCandidates::new(crate::complete::cibles))]
        par: Option<String>,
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
    /// Machine à traverser.
    par: Option<String>,
}

impl Cible {
    fn ou(&self) -> String {
        match &self.par {
            Some(p) => format!("par {p}"),
            None => self.adresses.join(", "),
        }
    }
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
                par: texte("par").map(str::to_owned),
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

pub(crate) async fn run(cle: Option<&Path>, action: Option<&CibleAction>) -> ExitCode {
    let r = match action {
        None => lister(),
        Some(CibleAction::Add {
            nom,
            carte,
            adresse,
            par,
            remplacer,
        }) => match par {
            None => ajouter(nom, carte.as_deref().unwrap_or(""), adresse, *remplacer),
            Some(par) => ajouter_par(nom, carte.as_deref(), par, cle, *remplacer).await,
        },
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
        println!("{}  {}  {}", c.nom, c.ou(), c.carte.cle.empreinte());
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
    nommer(nom)?;
    let c = lire_carte(carte)?;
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
    let neuve = Cible {
        nom: nom.to_owned(),
        carte: c,
        adresses: a,
        par: None,
    };
    retenir(&neuve, carte, remplacer)
}

fn nommer(nom: &str) -> Result<(), Refus> {
    let r = nom.parse::<Name>().map(drop);
    r.map_err(|e| {
        Refus::new(
            "R1820",
            format!("nom invalide : {e}"),
            "par exemple `dsm01`",
        )
    })
}

fn lire_carte(carte: &str) -> Result<Carte, Refus> {
    Carte::lire(carte).ok_or_else(|| {
        Refus::new(
            "R1820",
            "carte abîmée ou incomplète",
            "recopiez-la en entier : `ruche node carte` la donne sur la machine",
        )
    })
}

/// Machine du cluster, administrée à travers `par`.
async fn ajouter_par(
    nom: &str,
    carte: Option<&str>,
    par: &str,
    cle: Option<&Path>,
    remplacer: bool,
) -> Result<(), Refus> {
    nommer(nom)?;
    let texte = match carte {
        Some(c) => c.to_owned(),
        None => carte_par(nom, &client(par, cle, false).await?, par).await?,
    };
    let neuve = Cible {
        nom: nom.to_owned(),
        carte: lire_carte(&texte)?,
        adresses: vec![],
        par: Some(directe(par)?.nom),
    };
    retenir(&neuve, &texte, remplacer)
}

/// Carte de `nom` selon le registre de la machine `par`.
async fn carte_par(nom: &str, api: &ApiClient, par: &str) -> Result<String, Refus> {
    let r = api.request("GET", "/v1/noeuds", None, &[]).await;
    let (statut, corps) =
        r.map_err(|e| Refus::new("R1820", e.to_string(), "donnez sa carte à la main"))?;
    let v: serde_json::Value = serde_json::from_slice(&corps).unwrap_or_default();
    if statut != 200 {
        let dit = v["erreur"].as_str().unwrap_or("refus");
        return Err(Refus::new(
            "R1820",
            format!(
                "« {par} » ne donne pas la liste des machines : {}",
                crate::debug::printable(dit)
            ),
            format!("donnez la carte à la main : `ruche cible add {nom} <carte> --par {par}`"),
        ));
    }
    let noeuds = v["noeuds"].as_array().into_iter().flatten();
    let trouvee = noeuds
        .filter(|n| n["nom"] == nom)
        .find_map(|n| n["carte"].as_str());
    trouvee.map(str::to_owned).ok_or_else(|| {
        Refus::new(
            "R1820",
            format!("« {par} » ne connaît pas de machine « {nom} »"),
            format!("les noms du cluster : `ruche --sur {par} node`"),
        )
    })
}

/// Une cible jointe sans intermédiaire.
fn directe(nom: &str) -> Result<Cible, Refus> {
    let c = cibles()?.into_iter().find(|c| c.nom == nom);
    let c = c.ok_or_else(|| inconnue(nom))?;
    if let Some(p) = &c.par {
        return Err(Refus::new(
            "R1820",
            format!("« {nom} » passe déjà par « {p} » : un seul intermédiaire à la fois"),
            format!("donnez `--par {p}`"),
        ));
    }
    Ok(c)
}

fn retenir(neuve: &Cible, carte: &str, remplacer: bool) -> Result<(), Refus> {
    let nom = &neuve.nom;
    let mut doc = document()?;
    let deja = cibles()?.into_iter().find(|x| x.nom == *nom);
    if let Some(d) = deja
        && !remplacer
        && (d.carte.cle != neuve.carte.cle || d.adresses != neuve.adresses || d.par != neuve.par)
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
    match &neuve.par {
        Some(p) => t["par"] = toml_edit::value(p),
        None => {
            t["adresses"] = toml_edit::value(neuve.adresses.iter().collect::<toml_edit::Array>())
        }
    }
    let tous = doc.entry("cibles").or_insert_with(|| {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        t.into()
    });
    tous[nom] = t.into();
    ranger(&doc)?;
    println!("✓ {nom} : {}", neuve.ou());
    eprintln!("Empreinte : {}", neuve.carte.cle.empreinte());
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
    let par = match &cible.par {
        Some(p) => {
            let p = directe(p)?;
            let tls = config(&moi, &p)?;
            let p = Lointaine {
                cible: p,
                tls,
                par: None,
            };
            Some(ApiClient::distant(Arc::new(p)))
        }
        None => None,
    };
    let tls = config(&moi, &cible)?;
    Ok(ApiClient::distant(Arc::new(Lointaine { cible, tls, par })))
}

/// Rôle de `nom` d'après `par`, où elle doit avoir cette clé.
async fn temoin(par: &ApiClient, c: &Cible) -> Option<bool> {
    let (_, b) = par.request("GET", "/v1/noeuds", None, &[]).await.ok()?;
    let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
    let mut n = v["noeuds"].as_array()?.iter();
    let n = n.find(|n| n["nom"] == c.nom.as_str())?;
    (n["empreinte"] == c.carte.cle.empreinte()).then(|| n["role"] == "temoin")
}

/// Refuse d'envoyer des parts de la clé maître à une machine qui n'en a pas
/// l'usage : piratée, elle peut se dire verrouillée pour les obtenir.
pub(crate) async fn garder_les_parts(nom: &str, choisie: Option<&Path>) -> Result<(), Refus> {
    let c = cibles()?.into_iter().find(|c| c.nom == nom);
    let cible = c.ok_or_else(|| inconnue(nom))?;
    let Some(milieu) = &cible.par else {
        return Ok(());
    };
    let par = client(milieu, choisie, false).await?;
    if temoin(&par, &cible).await == Some(false) {
        return Ok(());
    }
    Err(Refus::new(
        "R1804",
        format!("« {milieu} » ne connaît pas « {nom} » comme machine de confiance"),
        "un témoin n'a jamais besoin des parts de la clé maître. S'il les demande, méfiez-vous-en",
    ))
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
    /// Machine à traverser.
    par: Option<ApiClient>,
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
        self.entrer(tcp, a).await
    }

    /// Poignée de main avec la machine de la carte, et personne d'autre.
    async fn entrer<S: Tuyau + 'static>(&self, s: S, a: &str) -> Result<Box<dyn Tuyau>, Echec> {
        let mut s = self.tls.connect(tls::nom(), s).await.map_err(|e| {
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

    /// À travers une autre machine, qui ne voit passer que des octets chiffrés.
    async fn traverser(&self, par: &ApiClient) -> Result<Box<dyn Tuyau>, ClientError> {
        let nom = &self.cible.nom;
        let milieu = self.cible.par.as_deref().unwrap_or_default();
        let chemin = format!("/v1/noeuds/{nom}/passage");
        let tuyau = match par.session(&chemin, &serde_json::Value::Null).await? {
            Ok(t) => t,
            Err((_, v)) => {
                let dit = |k: &str| crate::debug::printable(v[k].as_str().unwrap_or(""));
                let r = Refus::new(
                    if v["code"] == "R1806" {
                        "R1806"
                    } else {
                        "R1821"
                    },
                    format!("« {milieu} » ne mène pas à « {nom} » : {}", dit("erreur")),
                    match dit("aide") {
                        a if a.is_empty() => format!("mettez Ruche à jour sur « {milieu} »"),
                        a => a,
                    },
                );
                return Err(ClientError::Distant(r.to_string()));
            }
        };
        let r = tokio::time::timeout(TRAVERSEE, self.entrer(tuyau, milieu)).await;
        match r.unwrap_or_else(|_| Err(Echec::Muette("sans réponse".into()))) {
            Ok(s) => Ok(s),
            Err(Echec::Muette(e)) => Err(ClientError::Distant(
                Refus::new(
                    "R1821",
                    format!("« {nom} » n'a pas répondu à travers « {milieu} » ({e})"),
                    "sa version de Ruche est trop ancienne, son administration à distance est fermée (`--admin non`), ou elle ne connaît encore aucune clé",
                )
                .to_string(),
            )),
            Err(e) => Err(self.dire(e)),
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
            if let Some(par) = &self.par {
                return self.traverser(par).await;
            }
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

    fn relais(&self) -> Option<&str> {
        self.cible.par.as_deref()
    }

    fn attester<'a>(&'a self, defi: &'a str, grave: bool) -> BoxFuture<'a, Brute> {
        Box::pin(async move {
            let chemin = format!("/v1/noeuds/{}/attestation", self.cible.nom);
            let corps = serde_json::json!({ "defi": defi, "grave": grave }).to_string();
            let Some(par) = &self.par else {
                return Err(ClientError::Distant("aucune machine n'atteste".into()));
            };
            par.request("POST", &chemin, Some(corps.into_bytes()), &[])
                .await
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
