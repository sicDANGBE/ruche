//! `ruche test reseau` : les liaisons marchent-elles pour de vrai ?
//!
//! Contrairement à `doctor`, ouvre des connexions : entre deux conteneurs
//! d'essai, vers chaque site par son nom, et vers ce dont Ruche a besoin
//! dehors. N'interroge aucun service tiers et ne demande aucun certificat.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruche_api::SiteAttendu;
use ruche_net::{NetError, ProjectNet, link};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;

use super::Theme::Reseau as Theme;
use super::demon::Reponses;
use super::distant::Ailleurs;
use super::machine::Machine;
use super::reseau::{PLAGE, repris};
use super::{Bilan, Constat, nombre};
use crate::install::{Settings, host};

/// Temps laissé à une connexion.
const DELAI: Duration = Duration::from_secs(3);
/// Pas un `rb-…` : les règles de Ruche ne s'y appliquent pas, celles des
/// autres pare-feu si.
const PONT: &str = "rt-essai";
const DOSSIER: &str = "/run/ruche-essai";
const NOMS: [&str; 2] = ["essai-a", "essai-b"];

/// Un /24 de Ruche dont aucune route ne se sert, en partant de la fin : Ruche
/// donne les siens à partir du début.
fn libre(routes: &str) -> Option<Ipv4Addr> {
    let pris: BTreeSet<[u8; 3]> = routes
        .lines()
        .skip(1)
        .filter_map(|l| {
            let d = u32::from_str_radix(l.split_whitespace().nth(1)?, 16).ok()?;
            let [a, b, c, _] = d.to_le_bytes();
            Some([a, b, c])
        })
        .collect();
    (1..=255u8)
        .rev()
        .find(|n| !pris.contains(&[10, 88, *n]))
        .map(|n| Ipv4Addr::new(10, 88, n, 0))
}

fn netns(nom: &str) -> PathBuf {
    Path::new(DOSSIER).join(nom)
}

/// Retire tout ce que l'essai a posé, ou qu'un essai interrompu a laissé.
fn nettoyer() {
    for nom in NOMS {
        let _ = link::delete_link(&link::host_veth(nom));
        let _ = link::delete_netns(&netns(nom));
    }
    let _ = link::delete_link(PONT);
}

struct Menage;

impl Drop for Menage {
    fn drop(&mut self) {
        nettoyer();
    }
}

/// Ctrl-C ou arrêt demandé : retire tout, puis finit.
fn guetter() {
    std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let Ok(rt) = rt else { return };
        rt.block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut a), Ok(mut b)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) else {
                return;
            };
            tokio::select! { _ = a.recv() => {}, _ = b.recv() => {} }
            nettoyer();
            std::process::exit(130);
        });
    });
}

/// Ce que deux conteneurs d'essai d'un même projet ont pu faire.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Liaison {
    Passe,
    Coupee(String),
}

fn entre_services(routes: &str) -> Result<Liaison, String> {
    let texte = |e: NetError| e.to_string();
    std::fs::create_dir_all(DOSSIER).map_err(|e| format!("{DOSSIER} : {e}"))?;
    // Deux essais à la fois se retireraient l'un l'autre leurs conteneurs.
    let verrou = File::create(Path::new(DOSSIER).join("verrou")).map_err(|e| e.to_string())?;
    let seul = rustix::fs::FlockOperation::NonBlockingLockExclusive;
    rustix::fs::flock(&verrou, seul).map_err(|_| "un autre essai est en cours".to_owned())?;
    nettoyer();
    let subnet = libre(routes).ok_or("aucun réseau libre dans 10.88.0.0/16")?;
    let adresse = |n: u8| Ipv4Addr::from(u32::from(subnet) + u32::from(n));
    let net = ProjectNet {
        bridge: PONT.into(),
        subnet,
        prefix: 24,
        gateway: adresse(1),
    };
    let _menage = Menage;
    link::ensure_bridge(&net).map_err(texte)?;
    let ips = [adresse(2), adresse(3)];
    for (nom, ip) in NOMS.iter().zip(ips) {
        link::create_netns(&netns(nom)).map_err(texte)?;
        link::attach(nom, &netns(nom), &net, ip).map_err(texte)?;
    }
    for (de, vers) in [(0, 1), (1, 0)] {
        let cible = SocketAddr::from((ips[vers], 8080));
        let io = |e| NetError::Netlink {
            what: "écoute".into(),
            source: e,
        };
        // Le noyau accepte la connexion lui-même : pas de serveur à faire tourner.
        let _ecoute = link::in_netns(&netns(NOMS[vers]), move || {
            TcpListener::bind(cible).map_err(io)
        })
        .map_err(texte)?;
        let r = link::in_netns(&netns(NOMS[de]), move || {
            Ok(TcpStream::connect_timeout(&cible, DELAI).map(drop))
        })
        .map_err(texte)?;
        if let Err(e) = r {
            return Ok(Liaison::Coupee(match e.kind() {
                ErrorKind::TimedOut => "aucune réponse en 3 s".into(),
                _ => e.to_string(),
            }));
        }
    }
    Ok(Liaison::Passe)
}

/// Qui coupe. Une cause trouvée par déduction, faute d'une trace du noyau.
fn coupable(m: &Machine, vu: &str) -> Constat {
    let c = Constat::new(
        "R1622",
        Theme,
        "deux conteneurs d'un même projet ne se joignent pas",
    )
    .detail(format!(
        "Essai réel entre deux conteneurs vides, retirés depuis : {vu}. Vos services ne se joignent donc pas non plus, base de données comprise."
    ));
    let s = m.lancer("iptables", &["-S"]).unwrap_or_default().texte;
    let docker = s.lines().any(|l| l == "-N DOCKER-USER");
    let refuse = s.lines().any(|l| l == "-P FORWARD DROP");
    let regle = |chaine| format!("`sudo iptables -I {chaine} -s {PLAGE} -d {PLAGE} -j ACCEPT`");
    let ailleurs = "à refaire après chaque redémarrage de la machine ou du pare-feu";
    let unites = m.chemin("/etc/systemd/system");
    let reglages = Settings::read(&unites).ok().flatten().unwrap_or_default();
    // ufw d'abord : Docker et lui refusent tous deux ce qu'ils ne connaissent
    // pas, et ses règles, elles, survivent au redémarrage.
    if let Some(f) = host::firewall(&reglages, &m.chemin("/etc/ufw")) {
        let f = repris(f);
        let mut c = c.detail(format!("Cause probable : {}.", f.titre));
        c.remede = f.remede;
        if docker && refuse {
            c = c.remede(regle("DOCKER-USER")).remede(ailleurs);
        }
        return c;
    }
    if docker {
        return c
            .detail("Cause probable : Docker, qui refuse le trafic qu'il ne connaît pas.")
            .remede(regle("DOCKER-USER"))
            .remede(ailleurs);
    }
    if refuse {
        return c
            .detail("Cause probable : iptables refuse par défaut ce qui passe d'un conteneur à l'autre.")
            .remede(regle("FORWARD"))
            .remede(ailleurs);
    }
    c.detail("Cause : un autre pare-feu, que cet essai ne sait pas nommer.")
        .remede(format!(
            "cherchez une règle qui refuse {PLAGE} : `sudo iptables -S`, puis `sudo nft list ruleset`"
        ))
}

/// Ce qui répond à une adresse, quand on demande un site.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Vu {
    /// Son certificat, sans le juger.
    Certificat(Vec<u8>),
    /// Quelqu'un écoute, sans certificat pour ce nom.
    Ouvert,
    Muet,
    /// La machine n'a pas de quoi y aller, par exemple sans IPv6.
    HorsPortee,
}

/// Le réseau, ou un faux pour les tests.
trait Reseau: Sync {
    fn adresses(&self, hote: &str) -> Vec<IpAddr>;
    /// Ce qui répond à `a` ; `None` : Ruche, sur cette machine.
    fn voir(&self, a: Option<IpAddr>, hote: &str) -> Vu;
    /// Va jusqu'au certificat, et le vérifie sauf si `clair`.
    fn joindre(&self, hote: &str, port: u16, clair: bool) -> Result<Duration, String>;
}

/// Tous à la fois : un nom muet coûte plusieurs secondes.
fn ensemble<'a, T: Sync, R: Send>(l: &'a [T], f: impl Fn(&'a T) -> R + Sync) -> Vec<R> {
    std::thread::scope(|s| {
        let f = &f;
        let fils: Vec<_> = l.iter().map(|x| s.spawn(move || f(x))).collect();
        fils.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

/// Un site, vu d'une autre machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vue {
    /// La réponse attendue.
    Bon,
    /// Un autre certificat, ou un autre programme.
    Autre,
    Muet,
    SansAdresse,
}

fn empreinte(certificat: &[u8]) -> String {
    let d = sha2::Sha256::digest(certificat);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Joint les sites d'une autre machine. Le certificat attendu vient d'elle :
/// celle-ci n'a pas à le connaître.
fn ailleurs(l: &[SiteAttendu], r: &dyn Reseau) -> BTreeMap<String, Vue> {
    let vues = ensemble(l, |s| {
        let vus = ensemble(&r.adresses(&s.hote), |a| r.voir(Some(*a), &s.hote));
        let une = |v: &Vu| match (v, &s.empreinte) {
            (Vu::HorsPortee, _) => None,
            (Vu::Muet, _) => Some(Vue::Muet),
            (Vu::Certificat(c), Some(e)) if empreinte(c) == *e => Some(Vue::Bon),
            (Vu::Ouvert, None) => Some(Vue::Bon),
            _ => Some(Vue::Autre),
        };
        let mut vus: Vec<Vue> = vus.iter().filter_map(une).collect();
        // La moins bonne : un visiteur peut tomber sur n'importe quelle adresse.
        vus.sort_by_key(|v| matches!(v, Vue::Bon));
        (
            s.hote.clone(),
            vus.first().copied().unwrap_or(Vue::SansAdresse),
        )
    });
    vues.into_iter().collect()
}

/// Les sites, comme les voit un visiteur depuis cette machine.
pub fn voir_ailleurs(l: &[SiteAttendu]) -> Result<BTreeMap<String, Vue>, String> {
    Ok(ailleurs(l, &Vrai::new("0.0.0.0:443", &[])?))
}

/// Demande aux autres machines de joindre ces sites.
pub type Autres<'a> = &'a (dyn Fn(Vec<SiteAttendu>) -> Result<Vec<Ailleurs>, String> + Sync);

/// Ce qu'en disent les autres machines : retire de `muets` ceux qu'elles
/// joignent.
fn departager(muets: &mut Vec<&str>, autres: &[Ailleurs], b: &mut Bilan) {
    for a in autres {
        match &a.vus {
            Err(e) => b.non_vu(Theme, format!("sites vus de {} : {e}", a.nom)),
            Ok(vus) => {
                let bons = vus.values().filter(|v| **v == Vue::Bon).count();
                if bons > 0 {
                    let n = nombre(bons, "site joint", "sites joints");
                    b.bien(Theme, format!("{n} depuis {}", a.nom));
                }
            }
        }
    }
    let vue = |a: &Ailleurs, h: &str| a.vus.as_ref().ok().and_then(|v| v.get(h).copied());
    muets.retain(|h| {
        if autres.iter().any(|a| vue(a, h) == Some(Vue::Bon)) {
            return false;
        }
        // Derrière la même box, un silence ne prouve rien.
        let dehors = autres.iter().filter(|a| a.dehors);
        let muet: Vec<&str> = dehors
            .filter(|a| matches!(vue(a, h), Some(Vue::Muet | Vue::Autre)))
            .map(|a| a.nom.as_str())
            .collect();
        if muet.is_empty() {
            return true;
        }
        let dehors_autre = autres
            .iter()
            .any(|a| a.dehors && vue(a, h) == Some(Vue::Autre));
        b.constats.push(
            Constat::new(
                "R1629",
                Theme,
                format!("{h} n'est pas joignable d'Internet"),
            )
            .detail(match dehors_autre {
                true => format!(
                    "Depuis {}, un autre programme répond à ce nom.",
                    muet.join(", ")
                ),
                false => format!("Ni d'ici, ni depuis {}.", muet.join(", ")),
            })
            .remede("renvoyez le port 443 vers cette machine, ou menez ce nom à une machine exposée (`ruche node`)"),
        );
        false
    });
}

struct Site<'a> {
    hote: &'a str,
    /// Ce que Ruche sert ici sous ce nom.
    ici: Vu,
    vus: Vec<(IpAddr, Vu)>,
}

impl Site<'_> {
    fn bon(&self, v: &Vu) -> bool {
        // Sans certificat encore, un port ouvert est tout ce qu'on peut voir.
        *v == self.ici && matches!(v, Vu::Certificat(_) | Vu::Ouvert)
    }
}

fn sites(hotes: &[String], r: &dyn Reseau, autres: Option<Autres<'_>>, b: &mut Bilan) {
    let vus = ensemble(hotes, |h| {
        let adresses = r.adresses(h);
        Site {
            hote: h,
            ici: r.voir(None, h),
            vus: ensemble(&adresses, |a| (*a, r.voir(Some(*a), h))),
        }
    });
    let attendus = || {
        let l = vus.iter().map(|s| SiteAttendu {
            hote: s.hote.to_owned(),
            empreinte: match &s.ici {
                Vu::Certificat(c) => Some(empreinte(c)),
                _ => None,
            },
        });
        l.collect()
    };
    let autres = match autres.map(|f| f(attendus())) {
        None => vec![],
        Some(Ok(l)) => l,
        Some(Err(e)) => {
            b.non_vu(Theme, format!("sites vus des autres machines : {e}"));
            vec![]
        }
    };
    let mut compte: BTreeMap<IpAddr, usize> = BTreeMap::new();
    let mut prouvees = BTreeSet::new();
    for s in &vus {
        for (a, v) in &s.vus {
            *compte.entry(*a).or_default() += 1;
            if s.bon(v) && matches!(v, Vu::Certificat(_)) {
                prouvees.insert(*a);
            }
        }
    }
    // Là où mènent la plupart des sites : l'adresse de cette machine, sans doute.
    let usuelle = |a: &IpAddr| {
        let autres = compte
            .iter()
            .filter(|(x, _)| *x != a && x.is_ipv4() == a.is_ipv4());
        compte.get(a) >= autres.map(|(_, n)| n).max()
    };
    let mut bons = 0;
    let mut a_verifier = Vec::new();
    for s in &vus {
        let hote = s.hote;
        if s.vus.is_empty() {
            b.constats.push(
                Constat::new("R1626", Theme, format!("{hote} : ce nom ne mène nulle part"))
                    .detail("Aucune adresse ne lui est donnée, vu de cette machine.")
                    .remede(format!("chez votre fournisseur de nom de domaine, donnez à {hote} l'adresse publique de cette machine")),
            );
            continue;
        }
        let mut mauvais = false;
        for (a, v) in &s.vus {
            if s.bon(v) || *v == Vu::HorsPortee {
                continue;
            }
            mauvais = true;
            let muet = *v == Vu::Muet;
            if prouvees.contains(a) {
                b.constats.push(
                    Constat::new("R1627", Theme, format!("{hote} : mauvaise réponse à la bonne adresse"))
                        .detail(match muet {
                            true => format!("{a} répond pour d'autres sites, pas pour celui-ci."),
                            false => format!("À {a}, {hote} ne reçoit pas le certificat que Ruche sert ici."),
                        })
                        .remede("relancez l'essai ; si cela dure, un répartiteur ou une autre machine se trouve sur le chemin"),
                );
            } else if muet && usuelle(a) {
                a_verifier.push(hote);
            } else {
                b.constats.push(
                    Constat::new("R1621", Theme, format!("{hote} ne mène pas à cette machine"))
                        .detail(match muet {
                            true => format!("Ce nom mène à {a}, qui ne répond pas ; vos autres sites mènent ailleurs."),
                            false => format!("Ce nom mène à {a}, où un autre programme répond."),
                        })
                        .detail("Si vous passez exprès par un intermédiaire (Cloudflare, un répartiteur), c'est lui qui répond.")
                        .remede(format!("chez votre fournisseur de nom de domaine, donnez à {hote} l'adresse publique de cette machine")),
                );
            }
        }
        if !mauvais {
            match s.vus.iter().any(|(_, v)| s.bon(v)) {
                true => bons += 1,
                false => a_verifier.push(hote),
            }
        }
    }
    if bons > 0 {
        b.bien(
            Theme,
            format!(
                "{} par son nom et son adresse publique",
                nombre(bons, "site joint", "sites joints, chacun")
            ),
        );
    }
    a_verifier.dedup();
    departager(&mut a_verifier, &autres, b);
    if let Some(h) = a_verifier.first() {
        b.constats.push(
            Constat::new(
                "W1622",
                Theme,
                format!(
                    "{} d'ailleurs",
                    nombre(a_verifier.len(), "site à vérifier", "sites à vérifier")
                ),
            )
            .detail(format!("Sans réponse depuis cette machine : {}.", a_verifier.join(", ")))
            .detail("Beaucoup de box refusent qu'une machine passe par sa propre adresse publique : les visiteurs peuvent très bien y arriver.")
            .remede(format!("ouvrez https://{h} depuis un téléphone en 4G, sans Wi-Fi"))
            .remede("s'il n'y répond pas non plus, renvoyez le port 443 vers cette machine (box, hébergeur, pare-feu)"),
        );
    }
}

/// Ce dont Ruche a besoin dehors.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sortie {
    nom: String,
    hote: String,
    port: u16,
    /// Miroir en `http://` : pas de certificat à attendre.
    clair: bool,
}

impl Sortie {
    fn lire(nom: &str, adresse: &str) -> Self {
        let clair = adresse.starts_with("http://");
        let a = adresse.split_once("://").map_or(adresse, |(_, r)| r);
        let a = a.split('/').next().unwrap_or(a);
        let defaut = if clair { 80 } else { 443 };
        let (hote, port) = match a.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(':') => (h, p.parse().unwrap_or(defaut)),
            _ => (a, defaut),
        };
        Sortie {
            nom: nom.into(),
            hote: hote.into(),
            port,
            clair,
        }
    }
}

fn sorties(l: &[Sortie], r: &dyn Reseau, b: &mut Bilan) {
    let vus = ensemble(l, |s| r.joindre(&s.hote, s.port, s.clair));
    for (s, v) in l.iter().zip(vus) {
        match v {
            Ok(d) => b.bien(Theme, format!("sortie vers {} : {} ms", s.nom, d.as_millis())),
            Err(e) => b.constats.push(
                Constat::new("W1624", Theme, format!("{} ne se joint pas d'ici", s.nom))
                    .detail(format!("{} : {e}.", s.hote))
                    .detail("Ce qui tourne continue. Ce qui en dépend attendra : une nouvelle image, ou un certificat à renouveler.")
                    .remede("si une seule sortie échoue, attendez : la panne est sans doute chez eux")
                    .remede(format!("si toutes échouent, voyez la connexion de la machine : `curl -v https://{}/`", s.hote)),
            ),
        }
    }
}

/// Sans aucun nom traduit, chaque site et chaque sortie serait dit en panne.
fn dns(hotes: &[String], l: &[Sortie], r: &dyn Reseau) -> Option<Constat> {
    let noms: Vec<&str> = hotes
        .iter()
        .chain(l.iter().map(|s| &s.hote))
        .map(String::as_str)
        .collect();
    let muet = ensemble(&noms, |h| r.adresses(h).is_empty());
    (!noms.is_empty() && muet.iter().all(|m| *m)).then(|| {
        Constat::new("R1628", Theme, "cette machine ne traduit plus aucun nom")
            .detail(format!("Essayé : {}.", noms.join(", ")))
            .detail("Ruche ne peut ni prendre d'image, ni renouveler de certificat. Ce qui tourne continue.")
            .remede("vérifiez que la machine a Internet, puis son serveur de noms : `cat /etc/resolv.conf`")
    })
}

/// Garde le certificat reçu sans le juger : seul compte de savoir si c'est
/// celui de Ruche. Rien n'est envoyé à qui répond.
#[derive(Debug)]
struct SansJuger(Vec<SignatureScheme>);

impl ServerCertVerifier for SansJuger {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.clone()
    }
}

/// La machine, pour de vrai.
struct Vrai {
    /// Où Ruche écoute ici.
    ici: SocketAddr,
    strict: Arc<ClientConfig>,
    curieux: Arc<ClientConfig>,
}

impl Vrai {
    fn new(https: &str, racines: &[CertificateDer<'static>]) -> Result<Self, String> {
        let strict = ruche_proxy::certs::client_tls(racines)?;
        let mut curieux = strict.clone();
        let schemas = strict
            .crypto_provider()
            .signature_verification_algorithms
            .supported_schemes();
        curieux
            .dangerous()
            .set_certificate_verifier(Arc::new(SansJuger(schemas)));
        let mut ici: SocketAddr = https
            .parse()
            .map_err(|_| format!("adresse illisible : {https}"))?;
        if ici.ip().is_unspecified() {
            ici.set_ip(Ipv4Addr::LOCALHOST.into());
        }
        Ok(Vrai {
            ici,
            strict: strict.into(),
            curieux: curieux.into(),
        })
    }
}

fn poignee(
    mut s: TcpStream,
    config: &Arc<ClientConfig>,
    hote: &str,
) -> Result<Option<Vec<u8>>, String> {
    let nom = ServerName::try_from(hote.to_owned()).map_err(|e| e.to_string())?;
    let mut c = ClientConnection::new(config.clone(), nom).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(DELAI));
    let _ = s.set_write_timeout(Some(DELAI));
    let fin = Instant::now() + 2 * DELAI;
    while c.is_handshaking() {
        if Instant::now() > fin {
            return Err("trop lent".into());
        }
        c.complete_io(&mut s).map_err(|e| match e.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => "aucune réponse en 3 s".to_owned(),
            _ => e.to_string(),
        })?;
    }
    let feuille = c.peer_certificates().and_then(|l| l.first());
    Ok(feuille.map(|c| c.to_vec()))
}

impl Reseau for Vrai {
    fn adresses(&self, hote: &str) -> Vec<IpAddr> {
        let l = (hote, 0).to_socket_addrs().map(|l| l.map(|a| a.ip()));
        let l: BTreeSet<IpAddr> = l.map(Iterator::collect).unwrap_or_default();
        l.into_iter().collect()
    }

    fn voir(&self, a: Option<IpAddr>, hote: &str) -> Vu {
        // De dehors, un site est toujours au port 443.
        let a = a.map_or(self.ici, |a| SocketAddr::new(a, 443));
        match TcpStream::connect_timeout(&a, DELAI) {
            Ok(s) => match poignee(s, &self.curieux, hote) {
                Ok(Some(c)) => Vu::Certificat(c),
                _ => Vu::Ouvert,
            },
            Err(e) => match e.kind() {
                ErrorKind::NetworkUnreachable | ErrorKind::AddrNotAvailable => Vu::HorsPortee,
                _ => Vu::Muet,
            },
        }
    }

    fn joindre(&self, hote: &str, port: u16, clair: bool) -> Result<Duration, String> {
        let adresses = self.adresses(hote);
        let mut dernier = "ce nom n'a pas d'adresse".to_owned();
        // IPv4 d'abord : bien des machines ont un IPv6 qui ne mène nulle part.
        for a in adresses.iter().take(4) {
            let debut = Instant::now();
            let r = TcpStream::connect_timeout(&SocketAddr::new(*a, port), DELAI)
                .map_err(|e| match e.kind() {
                    ErrorKind::TimedOut => "aucune réponse en 3 s".to_owned(),
                    _ => e.to_string(),
                })
                .and_then(|s| match clair {
                    true => Ok(()),
                    false => poignee(s, &self.strict, hote).map(drop),
                });
            match r {
                Ok(()) => return Ok(debut.elapsed()),
                Err(e) => dernier = e,
            }
        }
        Err(dernier)
    }
}

/// Registres permis par les namespaces ; chacun remplacé par son miroir.
fn registres(namespaces: Option<&Value>, miroirs: &[&str]) -> Vec<Sortie> {
    let objets = namespaces.and_then(Value::as_array).into_iter().flatten();
    let mut noms = BTreeSet::new();
    for o in objets {
        if let Ok(ruche_config::Object::Namespace(n)) = serde_json::from_value(o["objet"].clone()) {
            noms.extend(n.registries);
        }
    }
    let lire = |nom: &String| {
        let miroir = miroirs.iter().find_map(|m| {
            let (r, url) = m.split_once('=')?;
            (r == nom).then_some(url)
        });
        let hote = match (miroir, nom.as_str()) {
            (Some(url), _) => url,
            (None, "docker.io" | "index.docker.io") => "registry-1.docker.io",
            (None, n) => n.split('/').next().unwrap_or(n),
        };
        Sortie::lire(nom, hote)
    };
    noms.iter().map(lire).collect()
}

/// L'essai entier, une dizaine de secondes au plus dans le pire cas courant.
pub fn examiner(m: &Machine, r: &Reponses, autres: Option<Autres<'_>>, b: &mut Bilan) {
    guetter();
    let unites = m.chemin("/etc/systemd/system");
    let reglages = Settings::read(&unites).ok().flatten().unwrap_or_default();
    let routes = m.lire("/proc/net/route").unwrap_or_default();
    let annuaire = reglages.get("--acme-annuaire");
    let mut dehors = registres(r.namespaces.as_ref(), &reglages.tous("--miroir"));
    dehors.push(Sortie::lire(
        "Let's Encrypt",
        annuaire.unwrap_or(ruche_proxy::acme::LETS_ENCRYPT),
    ));
    let (liaison, reste) = std::thread::scope(|s| {
        let liaison = s.spawn(|| entre_services(&routes));
        let mut b = Bilan::default();
        noms(r, &reglages, &dehors, autres, &mut b);
        let liaison = liaison.join();
        (
            liaison.unwrap_or_else(|_| Err("essai interrompu".into())),
            b,
        )
    });
    match liaison {
        Ok(Liaison::Passe) => b.bien(Theme, "deux conteneurs d'un même projet se joignent"),
        Ok(Liaison::Coupee(vu)) => b.constats.push(coupable(m, &vu)),
        Err(e) => b.non_vu(Theme, format!("liaison entre conteneurs : {e}")),
    }
    b.constats.extend(reste.constats);
    b.bien.extend(reste.bien);
    b.non_vus.extend(reste.non_vus);
}

fn noms(
    r: &Reponses,
    reglages: &Settings,
    dehors: &[Sortie],
    autres: Option<Autres<'_>>,
    b: &mut Bilan,
) {
    let https = reglages.get("--https").unwrap_or("0.0.0.0:443");
    // Un annuaire de certificats privé a sa propre autorité.
    let racines = reglages.get("--acme-racine");
    let racines = racines.map_or(Ok(vec![]), |p| crate::edge::racines(Path::new(p)));
    let vrai = match racines.and_then(|l| Vrai::new(https, &l)) {
        Ok(v) => v,
        Err(e) => return b.non_vu(Theme, format!("sites et sorties : {e}")),
    };
    let hotes = r.sante.as_ref().map(|s| {
        let l = s["certificats"].as_array().into_iter().flatten();
        let l: BTreeSet<_> = l.filter_map(|c| c["hote"].as_str()).collect();
        l.into_iter().map(str::to_owned).collect::<Vec<_>>()
    });
    let verrou = r.statut.as_ref().is_ok_and(|s| s["verrouille"] == true);
    let connus = hotes.as_deref().unwrap_or_default();
    if let Some(c) = dns(connus, dehors, &vrai) {
        b.constats.push(c);
        return;
    }
    match &hotes {
        None => b.non_vu(
            Theme,
            "sites : Ruche ne répond pas, `sudo ruche doctor` dit pourquoi",
        ),
        Some(_) if verrou => b.non_vu(Theme, "sites : Ruche est verrouillé"),
        Some(h) if h.is_empty() => b.bien(Theme, "aucun site déclaré sur cette machine"),
        Some(h) => sites(h, &vrai, autres, b),
    }
    sorties(dehors, &vrai, b);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Faux {
        noms: BTreeMap<&'static str, Vec<&'static str>>,
        /// Ce que Ruche sert ici ; sinon, `Ouvert`.
        ici: BTreeMap<&'static str, u8>,
        dehors: BTreeMap<(&'static str, &'static str), Vu>,
    }

    impl Reseau for Faux {
        fn adresses(&self, h: &str) -> Vec<IpAddr> {
            let l = self.noms.get(h).into_iter().flatten();
            l.map(|a| a.parse().unwrap()).collect()
        }

        fn voir(&self, a: Option<IpAddr>, h: &str) -> Vu {
            let Some(a) = a.map(|a| a.to_string()) else {
                return self
                    .ici
                    .get(h)
                    .map_or(Vu::Ouvert, |n| Vu::Certificat(vec![*n]));
            };
            let v = self.dehors.iter().find(|((x, n), _)| *x == a && *n == h);
            v.map_or(Vu::Muet, |(_, v)| v.clone())
        }

        fn joindre(&self, h: &str, _: u16, _: bool) -> Result<Duration, String> {
            match self.adresses(h).is_empty() {
                true => Err("pas d'adresse".into()),
                false => Ok(DELAI),
            }
        }
    }

    const ICI: &str = "203.0.113.1";
    const LOIN: &str = "198.51.100.7";

    fn codes(f: &Faux, hotes: &[&str]) -> (Vec<&'static str>, Vec<String>) {
        let mut b = Bilan::default();
        let hotes: Vec<String> = hotes.iter().map(|h| h.to_string()).collect();
        sites(&hotes, f, None, &mut b);
        (
            b.constats.iter().map(|c| c.code).collect(),
            b.bien.into_iter().map(|b| b.1).collect(),
        )
    }

    #[test]
    fn another_machine_settles_it() {
        let f = Faux {
            noms: [("a", vec![ICI]), ("b", vec![ICI]), ("c", vec![ICI])].into(),
            ici: [("a", 1), ("b", 2)].into(),
            ..Default::default()
        };
        let essai = |dehors: bool, vus: &[(&str, Vue)]| {
            let vus: BTreeMap<_, _> = vus.iter().map(|(h, v)| (h.to_string(), *v)).collect();
            let demande = move |l: Vec<SiteAttendu>| {
                assert!(l[0].empreinte.is_some() && l[2].empreinte.is_none());
                Ok(vec![Ailleurs {
                    nom: "ionos".into(),
                    dehors,
                    vus: Ok(vus.clone()),
                }])
            };
            let mut b = Bilan::default();
            let hotes = ["a", "b", "c"].map(str::to_owned);
            sites(&hotes, &f, Some(&demande), &mut b);
            let titres = b.constats.iter().map(|c| format!("{} {}", c.code, c.titre));
            titres.collect::<Vec<_>>()
        };
        let tous = [("a", Vue::Bon), ("b", Vue::Bon), ("c", Vue::Bon)];
        assert_eq!(essai(true, &tous), [""; 0]);
        let un = [("a", Vue::Bon), ("b", Vue::Muet), ("c", Vue::Bon)];
        assert_eq!(essai(true, &un), ["R1629 b n'est pas joignable d'Internet"]);
        // Même maison, même box.
        assert_eq!(essai(false, &un), ["W1622 1 site à vérifier d'ailleurs"]);
    }

    #[test]
    fn seen_from_elsewhere() {
        let f = Faux {
            noms: [("a", vec![ICI, LOIN]), ("b", vec![ICI])].into(),
            dehors: [
                ((ICI, "a"), Vu::Certificat(vec![1])),
                ((LOIN, "a"), Vu::Muet),
                ((ICI, "b"), Vu::Certificat(vec![2])),
            ]
            .into(),
            ..Default::default()
        };
        let s = |hote: &str, n: u8| SiteAttendu {
            hote: hote.into(),
            empreinte: Some(empreinte(&[n])),
        };
        let v = ailleurs(&[s("a", 1), s("b", 2), s("c", 3)], &f);
        assert_eq!(
            (v["a"], v["b"], v["c"]),
            (Vue::Muet, Vue::Bon, Vue::SansAdresse)
        );
        assert_eq!(ailleurs(&[s("b", 9)], &f)["b"], Vue::Autre);
    }

    #[test]
    fn one_site_of_three_leads_elsewhere() {
        let mut f = Faux {
            noms: [("a", vec![ICI]), ("b", vec![ICI]), ("c", vec![LOIN])].into(),
            ici: [("a", 1), ("b", 2), ("c", 3)].into(),
            ..Default::default()
        };
        // Box qui ne laisse pas revenir : la majorité est à vérifier, pas `c`.
        let (c, bien) = codes(&f, &["a", "b", "c"]);
        assert_eq!((c, bien.len()), (vec!["R1621", "W1622"], 0));
        f.dehors = [
            ((ICI, "a"), Vu::Certificat(vec![1])),
            ((ICI, "b"), Vu::Certificat(vec![2])),
            ((LOIN, "c"), Vu::Certificat(vec![9])),
        ]
        .into();
        let (c, bien) = codes(&f, &["a", "b", "c"]);
        assert_eq!(c, ["R1621"]);
        assert!(bien[0].starts_with("2 sites joints"), "{bien:?}");
        // Bonne adresse, mauvais certificat.
        f.noms.insert("c", vec![ICI]);
        f.dehors.insert((ICI, "c"), Vu::Certificat(vec![9]));
        assert_eq!(codes(&f, &["a", "b", "c"]).0, ["R1627"]);
    }

    #[test]
    fn a_single_silent_site_is_only_to_be_checked() {
        let f = Faux {
            noms: [("a", vec![ICI])].into(),
            ici: [("a", 1)].into(),
            ..Default::default()
        };
        assert_eq!(codes(&f, &["a"]).0, ["W1622"]);
        assert_eq!(codes(&f, &["absent"]).0, ["R1626"]);
    }

    #[test]
    fn a_site_waiting_for_its_certificate() {
        let mut f = Faux {
            noms: [("a", vec![ICI, "2001:db8::1"])].into(),
            dehors: [
                ((ICI, "a"), Vu::Ouvert),
                (("2001:db8::1", "a"), Vu::HorsPortee),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(codes(&f, &["a"]).0.len(), 0);
        // Ruche n'a pas ce certificat, et quelqu'un en présente un.
        f.dehors.insert((ICI, "a"), Vu::Certificat(vec![9]));
        assert_eq!(codes(&f, &["a"]).0, ["R1621"]);
        // Une seule des deux adresses est mauvaise : une partie des visiteurs
        // n'arrive pas.
        f.dehors.insert((ICI, "a"), Vu::Ouvert);
        f.dehors
            .insert(("2001:db8::1", "a"), Vu::Certificat(vec![9]));
        assert_eq!(codes(&f, &["a"]).0, ["R1621"]);
    }

    #[test]
    fn a_silent_dns_is_said_once() {
        let f = Faux {
            noms: [("ghcr.io", vec![LOIN])].into(),
            ..Default::default()
        };
        let l = [Sortie::lire("x", "ghcr.io"), Sortie::lire("y", "absent")];
        assert!(dns(&["a".into()], &l, &f).is_none());
        assert_eq!(dns(&["a".into()], &l[1..], &f).unwrap().code, "R1628");
        let mut b = Bilan::default();
        sorties(&l, &f, &mut b);
        assert_eq!((b.constats[0].code, b.constats.len()), ("W1624", 1));
        assert_eq!(b.bien[0].1, "sortie vers x : 3000 ms");
    }

    #[test]
    fn exits_are_read_from_settings() {
        let s = |a| {
            let s = Sortie::lire("x", a);
            (s.hote, s.port, s.clair)
        };
        assert_eq!(s("ghcr.io"), ("ghcr.io".into(), 443, false));
        assert_eq!(s("https://a.b:8443/dir"), ("a.b".into(), 8443, false));
        assert_eq!(s("http://10.0.0.2:5000"), ("10.0.0.2".into(), 5000, true));
    }

    #[test]
    fn a_free_subnet_is_taken_from_the_end() {
        let t = "Iface Destination Gateway\n";
        assert_eq!(libre(t), Some(Ipv4Addr::new(10, 88, 255, 0)));
        let pris = format!("{t}rb-1 00FF580A 0\nrb-2 0001580A 0\n");
        assert_eq!(libre(&pris), Some(Ipv4Addr::new(10, 88, 254, 0)));
    }

    #[test]
    fn who_cuts_the_link() {
        let d = tempfile::tempdir().unwrap();
        let mut m = Machine::fausse(d.path());
        let remede = |m: &Machine| coupable(m, "aucune réponse").remede.concat();
        assert!(remede(&m).contains("nft list ruleset"));
        m.repond("iptables -S", Ok("-P FORWARD DROP\n"));
        assert!(remede(&m).contains("-I FORWARD "));
        m.repond("iptables -S", Ok("-P FORWARD DROP\n-N DOCKER-USER\n"));
        assert!(remede(&m).contains("-I DOCKER-USER "));
        let p = d.path().join("etc/ufw");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("ufw.conf"), "ENABLED=yes\n").unwrap();
        let r = remede(&m);
        assert!(
            r.contains("ufw route allow") && r.contains("DOCKER-USER"),
            "{r}"
        );
    }
}
