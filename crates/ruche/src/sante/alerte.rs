//! `ruche alerte` : prévient une adresse HTTPS de ce qui apparaît et de ce qui
//! est réglé. Le réglage est aussi en mémoire : une alerte doit partir quand
//! le disque de Ruche ne répond plus, ou quand Ruche est verrouillé.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use ruche_api::{AlerteReglage, AlerteVue, Alertes};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde_json::{Value, json};

/// Dans le dossier de données, lisible par root seul.
const FICHIER: &str = "alerte.json";
const DELAI: Duration = Duration::from_secs(8);
/// Lignes d'un message.
const LIGNES: usize = 10;
/// Annonces gardées tant que rien ne passe ; au-delà, les plus vieilles partent.
const ATTENTE: usize = 50;
const TITRE: usize = 160;

/// Une ligne d'un message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annonce {
    pub code: String,
    pub titre: String,
    pub regle: bool,
}

impl Annonce {
    fn ligne(&self) -> String {
        let titre: String = self.titre.chars().take(TITRE).collect();
        let titre = ruche_cli::printable(&titre);
        let signe = match (self.regle, self.code.starts_with('R')) {
            (true, _) => "✓ réglé :",
            (_, true) => "✗",
            _ => "⚠",
        };
        format!("{signe} {titre} ({})", self.code)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forme {
    Ntfy,
    Discord,
    Slack,
    Json,
}

impl Forme {
    const TOUTES: [(&str, Forme); 4] = [
        ("ntfy", Forme::Ntfy),
        ("discord", Forme::Discord),
        ("slack", Forme::Slack),
        ("json", Forme::Json),
    ];

    fn mot(self) -> &'static str {
        let t = Self::TOUTES.iter().find(|(_, f)| *f == self);
        t.map_or("json", |(m, _)| m)
    }

    fn devinee(hote: &str) -> Self {
        let sous = |d: &str| hote == d || hote.ends_with(&format!(".{d}"));
        match () {
            () if hote.starts_with("ntfy.") => Forme::Ntfy,
            () if sous("discord.com") || sous("discordapp.com") => Forme::Discord,
            () if sous("hooks.slack.com") => Forme::Slack,
            () => Forme::Json,
        }
    }
}

/// Adresse découpée, une fois vérifiée.
#[derive(Clone, PartialEq, Eq)]
struct Adresse {
    hote: String,
    port: u16,
    chemin: String,
}

impl Adresse {
    fn lire(s: &str) -> Result<Self, &'static str> {
        let reste = s
            .strip_prefix("https://")
            .ok_or("l'adresse doit commencer par https://")?;
        if !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("l'adresse contient un espace, un accent ou un caractère invisible");
        }
        let reste = reste.split('#').next().unwrap_or("");
        let fin = reste.find(['/', '?']).unwrap_or(reste.len());
        let (autorite, chemin) = reste.split_at(fin);
        if autorite.contains(['@', '[']) {
            return Err("donnez un nom de machine, sans identifiant ni adresse IPv6");
        }
        let (hote, port) = match autorite.split_once(':') {
            Some((h, p)) => (h, p.parse().map_err(|_| "port illisible")?),
            None => (autorite, 443),
        };
        if hote.is_empty() || ServerName::try_from(hote.to_owned()).is_err() {
            return Err("nom de machine illisible");
        }
        Ok(Adresse {
            hote: hote.to_ascii_lowercase(),
            port,
            chemin: match chemin.starts_with('/') {
                true => chemin.to_owned(),
                false => format!("/{chemin}"),
            },
        })
    }
}

struct Actif {
    reglage: AlerteReglage,
    adresse: Adresse,
    forme: Forme,
    dernier: Option<(u64, Result<(), String>)>,
    attente: VecDeque<Annonce>,
}

impl Actif {
    fn nouveau(reglage: AlerteReglage) -> Result<Self, String> {
        let adresse = Adresse::lire(&reglage.adresse)?;
        let forme = match reglage.forme.as_deref() {
            None => Forme::devinee(&adresse.hote),
            Some(m) => {
                let f = Forme::TOUTES.iter().find(|(n, _)| *n == m);
                f.ok_or("forme inconnue : ntfy, discord, slack ou json")?.1
            }
        };
        let code = |c: &String| {
            c.len() == 5 && c.starts_with(['R', 'W']) && c[1..].bytes().all(|b| b.is_ascii_digit())
        };
        if let Some(c) = reglage.sans.iter().find(|c| !code(c)) {
            return Err(format!("`{c}` n'est pas un code, comme W1660"));
        }
        Ok(Actif {
            reglage,
            adresse,
            forme,
            dernier: None,
            attente: VecDeque::new(),
        })
    }
}

/// Corps et type du message ; `grave` : à voir tout de suite.
fn message(forme: Forme, machine: &str, l: &[Annonce]) -> (Vec<u8>, &'static str, bool) {
    let grave = l.iter().any(|a| !a.regle && a.code.starts_with('R'));
    let mut lignes = vec![machine.to_owned()];
    lignes.extend(l.iter().take(LIGNES).map(Annonce::ligne));
    if l.len() > LIGNES {
        lignes.push(format!("et {} autres", l.len() - LIGNES));
    }
    if l.iter().any(|a| !a.regle) {
        lignes.push("Que faire : sudo ruche doctor".into());
    }
    let texte = lignes.join("\n");
    let json = "application/json";
    match forme {
        Forme::Ntfy => (texte.into_bytes(), "text/plain; charset=utf-8", grave),
        // Un titre ne doit pas pouvoir appeler tout le salon.
        Forme::Discord => {
            let v = json!({ "content": texte, "allowed_mentions": { "parse": [] } });
            (v.to_string().into(), json, grave)
        }
        Forme::Slack => {
            let t = texte
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            (json!({ "text": t }).to_string().into(), json, grave)
        }
        Forme::Json => {
            let un = |a: &Annonce| json!({ "code": a.code, "titre": a.titre, "regle": a.regle });
            let v = json!({
                "machine": machine,
                "texte": texte,
                "annonces": l.iter().map(un).collect::<Vec<Value>>(),
            });
            (v.to_string().into(), json, grave)
        }
    }
}

/// Un `POST`, sans suivre de redirection : l'adresse est un secret.
fn poster(
    a: &Adresse,
    tls: Arc<ClientConfig>,
    corps: &[u8],
    genre: &str,
    grave: bool,
) -> Result<(), String> {
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "pas de réponse".into(),
        _ => e.to_string(),
    };
    let nom = ServerName::try_from(a.hote.clone()).map_err(|e| e.to_string())?;
    let adresses = (a.hote.as_str(), a.port).to_socket_addrs();
    let adresses = adresses.map_err(|_| format!("{} : ce nom n'a pas d'adresse", a.hote))?;
    let mut dernier = format!("{} : ce nom n'a pas d'adresse", a.hote);
    let fin = Instant::now() + DELAI;
    let mut prise = None;
    for ip in adresses {
        let reste = fin.saturating_duration_since(Instant::now());
        if reste.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&ip, reste) {
            Ok(s) => {
                prise = Some(s);
                break;
            }
            Err(e) => dernier = io(e),
        }
    }
    let s = prise.ok_or(dernier)?;
    s.set_read_timeout(Some(DELAI)).map_err(io)?;
    s.set_write_timeout(Some(DELAI)).map_err(io)?;
    let c = ClientConnection::new(tls, nom).map_err(|e| e.to_string())?;
    let mut s = StreamOwned::new(c, s);
    let port = match a.port {
        443 => String::new(),
        p => format!(":{p}"),
    };
    let priorite = if grave { "Priority: high\r\n" } else { "" };
    let tete = format!(
        "POST {} HTTP/1.1\r\nHost: {}{port}\r\nUser-Agent: ruche\r\nContent-Type: {genre}\r\nContent-Length: {}\r\n{priorite}Connection: close\r\n\r\n",
        a.chemin,
        a.hote,
        corps.len()
    );
    s.write_all(&[tete.as_bytes(), corps].concat())
        .map_err(io)?;
    s.flush().map_err(io)?;
    // `HTTP/1.1 204 `
    let mut debut = [0; 13];
    s.read_exact(&mut debut).map_err(io)?;
    let statut = std::str::from_utf8(&debut[9..12]).ok();
    match statut.and_then(|s| s.parse::<u16>().ok()) {
        Some(200..=299) => Ok(()),
        Some(s @ 300..=399) => Err(format!("{} renvoie ailleurs ({s})", a.hote)),
        Some(s @ (401 | 403 | 404 | 410)) => Err(format!("{} refuse cette adresse ({s})", a.hote)),
        Some(s) => Err(format!("{} répond {s}", a.hote)),
        None => Err(format!("{} ne parle pas HTTP", a.hote)),
    }
}

/// Les alertes de cette machine.
pub struct Alerte {
    data: PathBuf,
    actif: Mutex<Option<Actif>>,
    /// Un envoi à la fois, sans tenir `actif` : `ruche alerte` reste lisible.
    envoi: Mutex<()>,
}

static ALERTE: OnceLock<Arc<Alerte>> = OnceLock::new();

/// Celle de ce démon, une fois [`Alerte::ouvrir`] passé.
pub fn ici() -> Option<Arc<Alerte>> {
    ALERTE.get().cloned()
}

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn machine() -> String {
    let h = nix::unistd::gethostname().unwrap_or_default();
    ruche_cli::printable(&h.to_string_lossy())
}

impl Alerte {
    pub fn ouvrir(data: &Path) {
        let _ = ALERTE.set(Arc::new(Self::lire(data)));
    }

    fn lire(data: &Path) -> Self {
        let actif = match std::fs::read(data.join(FICHIER)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                ruche_journal::warn!("alertes : {FICHIER} illisible : {e}");
                None
            }
            Ok(b) => {
                let r = serde_json::from_slice(&b).map_err(|_| "illisible".to_owned());
                let r = r.and_then(Actif::nouveau);
                r.inspect_err(|e| ruche_journal::warn!("alertes : {FICHIER} : {e}"))
                    .ok()
            }
        };
        Alerte {
            data: data.to_owned(),
            actif: Mutex::new(actif),
            envoi: Mutex::default(),
        }
    }

    pub fn active(&self) -> bool {
        verrou(&self.actif).is_some()
    }

    /// Prévient, avec ce qui n'avait pas pu partir. Bloque 20 s au plus.
    pub fn annoncer(&self, l: Vec<Annonce>) {
        {
            let mut actif = verrou(&self.actif);
            let Some(a) = &mut *actif else { return };
            let tus = a.reglage.sans.clone();
            let dits = l.into_iter().filter(|x| !tus.contains(&x.code));
            a.attente.extend(dits);
            while a.attente.len() > ATTENTE {
                a.attente.pop_front();
            }
            if a.attente.is_empty() {
                return;
            }
        }
        if let Err(e) = self.envoyer(false) {
            ruche_journal::warn!("alertes : message non envoyé, nouvel essai dans 5 min : {e}");
        }
    }

    fn envoyer(&self, essai: bool) -> Result<(), String> {
        let _seul = verrou(&self.envoi);
        let (adresse, forme, l) = {
            let actif = verrou(&self.actif);
            let a = actif
                .as_ref()
                .ok_or("aucune adresse : `ruche alerte set`")?;
            let l: Vec<Annonce> = a.attente.iter().cloned().collect();
            (a.adresse.clone(), a.forme, l)
        };
        let (corps, genre, grave) = match essai {
            true => message(
                forme,
                &format!(
                    "{} : essai de `ruche alerte`, tout est bien réglé",
                    machine()
                ),
                &[],
            ),
            false => message(forme, &machine(), &l),
        };
        let r = ruche_proxy::certs::client_tls(&[])
            .and_then(|tls| poster(&adresse, tls.into(), &corps, genre, grave));
        let mut actif = verrou(&self.actif);
        // Réglée autrement entre-temps : ce résultat ne la concerne plus.
        if let Some(a) = actif.as_mut().filter(|a| a.adresse == adresse) {
            let quand = UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
            a.dernier = Some((quand, r.clone()));
            if r.is_ok() && !essai {
                a.attente.drain(..l.len().min(a.attente.len()));
            }
        }
        r
    }
}

impl Alertes for Alerte {
    fn voir(&self) -> Option<AlerteVue> {
        let actif = verrou(&self.actif);
        let a = actif.as_ref()?;
        Some(AlerteVue {
            hote: a.adresse.hote.clone(),
            forme: a.forme.mot().into(),
            sans: a.reglage.sans.clone(),
            dernier: a.dernier.as_ref().map(|d| d.0),
            erreur: a.dernier.as_ref().and_then(|d| d.1.clone().err()),
            attente: a.attente.len(),
        })
    }

    fn regler(&self, r: Option<AlerteReglage>) -> Result<(), String> {
        let neuf = r.map(Actif::nouveau).transpose()?;
        let p = self.data.join(FICHIER);
        let ecrit = match &neuf {
            None => match std::fs::remove_file(&p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                r => r,
            },
            Some(a) => ecrire(&p, &a.reglage),
        };
        ecrit.map_err(|e| format!("{FICHIER} : {e}"))?;
        *verrou(&self.actif) = neuf;
        Ok(())
    }

    fn essayer(&self) -> Result<(), String> {
        self.envoyer(true)
    }
}

fn ecrire(p: &Path, r: &AlerteReglage) -> std::io::Result<()> {
    let tmp = p.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp);
    let mut f = f?;
    f.write_all(&serde_json::to_vec(r)?)?;
    f.sync_all()?;
    std::fs::rename(tmp, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reglage(adresse: &str) -> AlerteReglage {
        AlerteReglage {
            adresse: adresse.into(),
            forme: None,
            sans: vec!["W1660".into()],
        }
    }

    fn annonce(code: &str, titre: &str, regle: bool) -> Annonce {
        Annonce {
            code: code.into(),
            titre: titre.into(),
            regle,
        }
    }

    #[test]
    fn only_https_and_a_plain_name() {
        let a = Adresse::lire("https://ntfy.sh/mon-sujet?x=1#y").unwrap();
        assert_eq!(
            (a.hote.as_str(), a.port, a.chemin.as_str()),
            ("ntfy.sh", 443, "/mon-sujet?x=1")
        );
        assert_eq!(Adresse::lire("https://n8n.lan:8443").unwrap().chemin, "/");
        for m in [
            "http://ntfy.sh/a",
            "https:///a",
            "https://moi:mot@x.fr/",
            "https://x.fr/a\r\nHost: y",
            "https://x.fr:99999/",
            "ntfy.sh/a",
        ] {
            assert!(Adresse::lire(m).is_err(), "{m}");
        }
    }

    #[test]
    fn each_service_gets_its_own_shape() {
        for (h, f) in [
            ("ntfy.sh", Forme::Ntfy),
            ("ntfy.maison.fr", Forme::Ntfy),
            ("discord.com", Forme::Discord),
            ("hooks.slack.com", Forme::Slack),
            ("n8n.maison.fr", Forme::Json),
            ("mondiscord.com", Forme::Json),
        ] {
            assert_eq!(Forme::devinee(h), f, "{h}");
        }
        let l = [
            annonce("R1601", "sdb <@everyone>\x1b", false),
            annonce("W1602", "câble", true),
        ];
        let texte = |f| String::from_utf8(message(f, "dsm01", &l).0).unwrap();
        let n = texte(Forme::Ntfy);
        assert!(
            n.starts_with("dsm01\n✗ sdb") && n.contains("✓ réglé : câble (W1602)"),
            "{n}"
        );
        assert!(
            !n.contains('\x1b') && n.ends_with("sudo ruche doctor"),
            "{n}"
        );
        assert!(texte(Forme::Discord).contains(r#""parse":[]"#));
        assert!(texte(Forme::Slack).contains("&lt;@everyone&gt;"));
        let v: Value = serde_json::from_str(&texte(Forme::Json)).unwrap();
        assert_eq!(
            (&v["machine"], &v["annonces"][1]["regle"]),
            (&json!("dsm01"), &json!(true))
        );
        assert!(message(Forme::Ntfy, "x", &l).2 && !message(Forme::Ntfy, "x", &l[1..]).2);
        // Discord refuse plus de 2000 signes, ntfy plus de 4096 octets.
        let long: Vec<_> = (0..90)
            .map(|_| annonce("R1601", &"é".repeat(900), false))
            .collect();
        let t = String::from_utf8(message(Forme::Ntfy, "dsm01", &long).0).unwrap();
        assert!(t.chars().count() < 2000 && t.len() < 4096 && t.contains("et 80 autres"));
    }

    #[test]
    fn the_address_stays_between_root_and_ruche() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let a = Alerte::lire(d.path());
        assert!(a.voir().is_none() && a.essayer().is_err());
        a.regler(Some(reglage("https://ntfy.sh/jeton-secret")))
            .unwrap();
        let mode = std::fs::metadata(d.path().join(FICHIER))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let relu = Alerte::lire(d.path());
        let vue = serde_json::to_string(&relu.voir()).unwrap();
        assert!(vue.contains("ntfy.sh") && !vue.contains("jeton"), "{vue}");
        assert!(!format!("{:?}", reglage("https://ntfy.sh/jeton")).contains("jeton"));
        assert!(relu.regler(Some(reglage("http://x"))).is_err() && relu.active());
        relu.regler(None).unwrap();
        assert!(Alerte::lire(d.path()).voir().is_none());
    }

    #[test]
    fn a_failed_message_waits_and_silenced_codes_never_leave() {
        let d = tempfile::tempdir().unwrap();
        let a = Alerte::lire(d.path());
        // Port fermé, sur cette machine.
        a.regler(Some(reglage("https://localhost:1/x"))).unwrap();
        a.annoncer(vec![annonce("W1660", "pc est absent", false)]);
        assert_eq!(a.voir().unwrap().dernier, None);
        a.annoncer(vec![annonce("R1601", "sdb", false)]);
        let v = a.voir().unwrap();
        assert!(v.attente == 1 && v.erreur.is_some(), "{v:?}");
        a.annoncer((0..80).map(|_| annonce("R1601", "sdb", false)).collect());
        assert_eq!(a.voir().unwrap().attente, ATTENTE);
    }
}
