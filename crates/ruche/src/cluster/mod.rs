//! Cette machine dans le cluster : registre, invitations, lien.

mod rejoindre;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use ruche_api::{Arrivee, Exclusion, Invitation, Invite, NoeudError, NoeudVu, Noeuds, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::Kind;
use ruche_core::Name;
use ruche_lien::{
    Annuaire, Attente, ClePublique, Flux, Identite, Lien, LienError, Machine, Role, Service, tls,
};
use ruche_proxy::EntreeNoeuds;
use ruche_state::{Registre, StateNode};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use rejoindre::{
    ATTEND, Attendue, Demande, INVITE, Jeton, Presentation, Secret, VALIDITE, cartes, completer,
    devinees,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Appel : le fondateur envoie le registre à jour.
const REGISTRE: u8 = 1;
/// Appel : celle qui appelle quitte le cluster.
const DEPART: u8 = 2;
/// Même réponse dans tous les cas : ne dit pas ce qui manque.
const REFUS: &str = "jeton inconnu, déjà utilisé, ou de plus de 15 minutes";
/// Attente d'un appel ordinaire.
const APPEL: Duration = Duration::from_secs(10);
/// Invitations en attente au plus.
const INVITATIONS: usize = 8;

/// Registre du moment, relu par le lien à chaque connexion.
#[derive(Debug, Default)]
struct Vivant(RwLock<Option<Registre>>);

impl Vivant {
    fn lire(&self) -> Option<Registre> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    fn poser(&self, r: Option<Registre>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = r;
    }
}

impl Annuaire for Vivant {
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine> {
        self.lire()?.par_cle(cle)
    }
    fn toutes(&self) -> Vec<Machine> {
        self.lire().map(|r| r.machines).unwrap_or_default()
    }
}

/// Lien en marche.
#[derive(Debug, Clone)]
struct Marche {
    lien: Arc<Lien>,
    cle: ClePublique,
    tx: mpsc::Sender<(
        tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        SocketAddr,
    )>,
}

/// Cette machine dans le cluster ; ne fait rien tant qu'elle est seule.
pub struct Cluster {
    data: PathBuf,
    ecoute: SocketAddr,
    state: Arc<StateNode>,
    audit: Arc<dyn Trail>,
    registre: Arc<Vivant>,
    marche: Mutex<Option<Marche>>,
    invitations: Mutex<Vec<Attendue>>,
    /// Jeton donné par cette machine, qui attend qu'on l'appelle.
    attente: Mutex<Option<Secret>>,
    entree: watch::Sender<Option<EntreeNoeuds>>,
    /// Port réservé aux machines, en plus du 443.
    port: watch::Sender<Option<u16>>,
    /// Une modification du registre à la fois.
    tour: tokio::sync::Mutex<()>,
    moi: Weak<Cluster>,
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cluster").finish_non_exhaustive()
    }
}

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn interne(e: impl std::fmt::Display) -> NoeudError {
    NoeudError::new(
        "R1510",
        e.to_string(),
        "rien n'a changé ; détails : `ruche logs`",
    )
}

/// Pourquoi l'appel d'un jeton a échoué ; `source` en donne un autre.
fn injoignable(e: LienError, j: &Jeton, source: &str) -> NoeudError {
    let adresses = j.adresses.join(", ");
    match e {
        LienError::Absente => NoeudError::new(
            "R1509",
            format!("l'autre machine ne répond pas : {adresses}"),
            format!(
                "le jeton date-t-il de plus de 15 minutes ? Le port est-il ouvert ? Sinon, donnez une autre adresse avec `--adresse` : {source}"
            ),
        ),
        // Elle répond, puis coupe : plus aucun jeton n'est en attente chez elle.
        LienError::SansReponse => NoeudError::new(
            "R1501",
            REFUS,
            format!("demandez un nouveau jeton : {source}"),
        ),
        LienError::Refus(r) => {
            NoeudError::new("R1501", r, format!("demandez un nouveau jeton : {source}"))
        }
        e => NoeudError::new(
            "R1509",
            format!("{adresses} : {e}"),
            "relancez la même commande",
        ),
    }
}

/// Nom de cette machine dans le cluster, tiré de son nom d'hôte.
fn mon_nom(hote: &str) -> Option<Name> {
    let court = hote.split('.').next()?.to_ascii_lowercase();
    let sain: String = court
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    sain.trim_matches('-').parse().ok()
}

impl Cluster {
    /// Ouvre le cluster de `state`, et relie cette machine si elle en a un.
    /// `ecoute` : adresse du 443.
    pub fn ouvrir(
        data: PathBuf,
        ecoute: SocketAddr,
        state: Arc<StateNode>,
        audit: Arc<dyn Trail>,
    ) -> Result<Arc<Self>, String> {
        let registre = Registre::lire(&state.read());
        let c = Arc::new_cyclic(|moi| Cluster {
            data,
            ecoute,
            state,
            audit,
            registre: Arc::new(Vivant::default()),
            marche: Mutex::default(),
            invitations: Mutex::default(),
            attente: Mutex::default(),
            entree: watch::Sender::new(None),
            port: watch::Sender::new(None),
            tour: tokio::sync::Mutex::default(),
            moi: moi.clone(),
        });
        if registre.is_some() {
            c.registre.poser(registre);
            c.demarrer().map_err(|e| e.to_string())?;
            c.noter_port();
        }
        tokio::spawn(ecouter_reserve(ecoute.ip(), c.port(), c.entree()));
        Ok(c)
    }

    /// Entrée des autres machines sur le 443 ; `None` tant qu'on est seul.
    pub fn entree(&self) -> watch::Receiver<Option<EntreeNoeuds>> {
        self.entree.subscribe()
    }

    /// Port réservé aux machines, s'il y en a un.
    pub fn port(&self) -> watch::Receiver<Option<u16>> {
        self.port.subscribe()
    }

    fn noter_port(&self) {
        let marche = verrou(&self.marche);
        let port = self.registre.lire().and_then(|r| {
            let moi = r.par_cle(&marche.as_ref()?.cle)?;
            r.ports.get(&moi.id).copied()
        });
        self.port
            .send_if_modified(|p| std::mem::replace(p, port) != port);
    }

    /// Arrête le lien. Les autres machines voient celle-ci partir aussitôt.
    pub fn arreter(&self) {
        self.entree.send_replace(None);
        verrou(&self.marche).take();
    }

    fn demarrer(&self) -> Result<Marche, LienError> {
        let mut marche = verrou(&self.marche);
        if let Some(m) = &*marche {
            return Ok(m.clone());
        }
        let identite = Identite::ouvrir(&self.data)?;
        let cle = identite.cle();
        let (tx, rx) = mpsc::channel(64);
        let lien = Lien::demarrer(
            identite,
            self.registre.clone(),
            rx,
            Arc::new(Portier(self.moi.clone())),
            VERSION,
        );
        tokio::spawn(diffuser(self.moi.clone(), lien.presences()));
        let m = Marche { lien, cle, tx };
        *marche = Some(m.clone());
        drop(marche);
        self.publier()?;
        Ok(m)
    }

    /// Ouvre l'entrée aux machines du registre, ou à toute machine le temps
    /// d'une invitation.
    fn publier(&self) -> Result<(), LienError> {
        let Some(m) = verrou(&self.marche).clone() else {
            return Ok(());
        };
        let identite = Identite::ouvrir(&self.data)?;
        let invite = verrou(&self.invitations).iter().any(|i| i.secret.libre())
            || verrou(&self.attente).as_ref().is_some_and(Secret::libre);
        let tls = if invite {
            tls::serveur_invitation(&identite)?
        } else {
            tls::serveur(&identite, self.registre.clone())?
        };
        self.entree
            .send_replace(Some(EntreeNoeuds { tls, tx: m.tx }));
        Ok(())
    }

    /// Range le registre dans l'état, puis l'applique.
    async fn adopter(&self, r: Registre) -> Result<(), String> {
        self.state
            .write(r.ecriture())
            .await
            .map_err(|e| e.to_string())?;
        self.registre.poser(Some(r));
        if let Some(m) = &*verrou(&self.marche) {
            m.lien.revoir();
        }
        self.noter_port();
        Ok(())
    }

    fn adresses(&self) -> Vec<String> {
        let ip = self.ecoute.ip();
        let locales = match ip {
            IpAddr::V4(a) if !a.is_unspecified() => vec![a],
            _ => cartes(),
        };
        devinees(&self.state.read(), &locales, self.ecoute.port())
    }

    /// Adresses données, ou devinées si aucune ne l'est.
    fn joignable(&self, donnees: &[String]) -> Result<Vec<String>, NoeudError> {
        let mut out = Vec::new();
        for a in donnees {
            out.push(completer(a).map_err(|e| {
                NoeudError::new("R1508", e, "exemple : --adresse maison.example.org:443")
            })?);
        }
        if out.is_empty() {
            out = self.adresses();
        }
        Ok(out)
    }

    /// Jeton neuf ; son secret n'est gardé que haché.
    fn jeton(&self, sorte: &str, adresses: &[String]) -> Result<(String, Secret), NoeudError> {
        if adresses.is_empty() {
            return Err(NoeudError::new(
                "R1508",
                "aucune adresse où joindre cette machine",
                "donnez-en une : --adresse maison.example.org:443",
            ));
        }
        let mut secret = [0u8; 32];
        rng()
            .fill(&mut secret)
            .map_err(|_| interne("tirage au sort impossible"))?;
        let j = Jeton {
            adresses: adresses.to_vec(),
            cle: Identite::ouvrir(&self.data).map_err(interne)?.cle(),
            secret,
        };
        Ok((j.texte(sorte).map_err(interne)?, Secret::nouveau(&secret)))
    }

    /// Rend cette machine seule. Ses services et ses données restent.
    async fn oublier(&self) -> Result<(), String> {
        self.state
            .write(Registre::oubli())
            .await
            .map_err(|e| e.to_string())?;
        self.registre.poser(None);
        self.noter_port();
        *verrou(&self.attente) = None;
        verrou(&self.invitations).clear();
        self.entree.send_replace(None);
        let moi = self.moi.clone();
        tokio::spawn(async move {
            // Laisse partir la réponse à celle qui a demandé ce départ.
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Some(c) = moi.upgrade()
                && c.registre.lire().is_none()
                && verrou(&c.attente).is_none()
            {
                c.arreter();
            }
        });
        Ok(())
    }

    /// Retire une machine du cluster. Nommer celle-ci la fait partir.
    async fn evincer(&self, nom: &str) -> Result<Exclusion, NoeudError> {
        let _tour = self.tour.lock().await;
        let (mut r, m) = self.trouver(nom)?;
        let marche = self.demarrer().map_err(interne)?;
        let ici = m.cle == marche.cle;
        if ici {
            if r.fondateur == m.id && r.machines.len() > 1 {
                return Err(NoeudError::new(
                    "R1511",
                    "cette machine a créé le cluster : elle ne peut pas en sortir la première",
                    "retirez d'abord les autres : `ruche node evict <nom>`",
                ));
            }
            let prevenue = r.fondateur == m.id
                || marche
                    .lien
                    .appeler(r.fondateur, DEPART, Vec::new(), APPEL)
                    .await
                    .is_ok();
            self.oublier().await.map_err(interne)?;
            return Ok(Exclusion { ici, prevenue });
        }
        self.fondateur(&r, &marche.cle)?;
        r.retirer(m.id);
        // Son nouveau registre, sans elle : elle redevient seule.
        let corps = serde_json::to_vec(&r).map_err(interne)?;
        let prevenue = marche
            .lien
            .appeler(m.id, REGISTRE, corps, APPEL)
            .await
            .is_ok();
        self.adopter(r).await.map_err(interne)?;
        Ok(Exclusion { ici, prevenue })
    }

    /// Le registre, et la machine de ce nom.
    fn trouver(&self, nom: &str) -> Result<(Registre, Machine), NoeudError> {
        let r = self.registre.lire().ok_or_else(|| {
            NoeudError::new(
                "R1512",
                "cette machine est seule",
                "pour en ajouter une : `ruche node invite <nom>`",
            )
        })?;
        let Some(m) = r.nommee(nom).cloned() else {
            let noms: Vec<&str> = r.machines.iter().map(|m| m.nom.as_str()).collect();
            return Err(NoeudError::new(
                "R1512",
                format!("aucune machine ne s'appelle « {nom} »"),
                format!("machines : {}", noms.join(", ")),
            ));
        };
        Ok((r, m))
    }

    /// Fait passer les liens d'une machine par un port réservé ; 443 : partagé
    /// avec les sites, comme au départ.
    async fn changer_port(&self, nom: &str, port: u16) -> Result<(), NoeudError> {
        // 30010 à 30299 : ports dédiés des portes `tls`.
        if port == 80 || port == 0 || (30_010..=30_299).contains(&port) {
            return Err(NoeudError::new(
                "R1513",
                format!("port {port} déjà réservé à un autre usage"),
                "prenez 30001, ou 443 pour revenir au port des sites",
            ));
        }
        let _tour = self.tour.lock().await;
        let (mut r, m) = self.trouver(nom)?;
        let marche = self.demarrer().map_err(interne)?;
        self.fondateur(&r, &marche.cle)?;
        r.reserver(m.id, (port != 443).then_some(port));
        self.adopter(r).await.map_err(interne)
    }

    /// Laisse entrer les machines inconnues le temps d'un jeton.
    fn ouvrir_quinze_minutes(&self) -> Result<(), NoeudError> {
        self.demarrer().map_err(interne)?;
        self.publier().map_err(interne)?;
        let moi = self.moi.clone();
        tokio::spawn(async move {
            tokio::time::sleep(VALIDITE + Duration::from_secs(1)).await;
            if let Some(c) = moi.upgrade()
                && let Err(e) = c.publier()
            {
                ruche_journal::error!("fin d'invitation : {e}");
            }
        });
        Ok(())
    }

    async fn inviter(&self, d: Invitation) -> Result<Invite, NoeudError> {
        let nom: Name = d.nom.parse().map_err(|e| {
            NoeudError::new(
                "R1505",
                format!("nom de machine refusé : {e}"),
                "exemple : `ruche node invite pc`",
            )
        })?;
        let role = if d.temoin {
            Role::Temoin
        } else {
            Role::Confiance
        };
        let adresses = self.joignable(&d.adresses)?;
        let _tour = self.tour.lock().await;
        let r = self.registre_pour(&nom, &adresses, !d.adresses.is_empty())?;
        if let Some(j) = d.jeton {
            return self.appeler_nouvelle(r, nom, role, &j).await;
        }
        let (jeton, secret) = self.jeton(INVITE, &adresses)?;
        {
            let mut inv = verrou(&self.invitations);
            // Une nouvelle invitation au même nom remplace l'ancienne.
            inv.retain(|i| Instant::now() < i.secret.fin && i.nom != nom);
            if inv.len() >= INVITATIONS {
                return Err(NoeudError::new(
                    "R1506",
                    "trop d'invitations en attente",
                    "attendez 15 minutes",
                ));
            }
        }
        if self.registre.lire().as_ref() != Some(&r) {
            self.adopter(r).await.map_err(interne)?;
        }
        verrou(&self.invitations).push(Attendue { nom, role, secret });
        self.ouvrir_quinze_minutes()?;
        Ok(Invite {
            jeton: Some(jeton),
            adresses,
            jointe: None,
        })
    }

    /// Registre prêt à recevoir `nom` ; créé si cette machine est seule.
    fn registre_pour(
        &self,
        nom: &Name,
        adresses: &[String],
        donnees: bool,
    ) -> Result<Registre, NoeudError> {
        let cle = Identite::ouvrir(&self.data).map_err(interne)?.cle();
        let mut r = match self.registre.lire() {
            Some(r) => r,
            None => {
                let hote = nix::unistd::gethostname().unwrap_or_default();
                let hote = hote.to_string_lossy();
                let moi = mon_nom(&hote).ok_or_else(|| {
                    NoeudError::new(
                        "R1505",
                        format!("nom d'hôte inutilisable : {hote}"),
                        "changez-le : `sudo hostnamectl set-hostname <nom>`",
                    )
                })?;
                Registre::nouveau(moi, cle, adresses.to_vec())
            }
        };
        self.fondateur(&r, &cle)?;
        if r.nommee(nom.as_str()).is_some() {
            return Err(NoeudError::new(
                "R1505",
                format!("une machine s'appelle déjà « {nom} »"),
                "choisissez un autre nom, ou retirez-la : `ruche node evict`",
            ));
        }
        // Le registre garde les adresses données : les autres s'en servent aussi.
        if let Some(moi) = r.machines.iter_mut().find(|m| m.cle == cle)
            && (donnees || moi.adresses.is_empty())
            && moi.adresses != adresses
        {
            moi.adresses = adresses.to_vec();
            r.revision += 1;
        }
        Ok(r)
    }

    /// Appelle une machine qui attend. Elle n'est inscrite ici qu'après avoir
    /// accepté ; si sa réponse se perd, la même commande la redemande.
    async fn appeler_nouvelle(
        &self,
        mut r: Registre,
        nom: Name,
        role: Role,
        jeton: &str,
    ) -> Result<Invite, NoeudError> {
        let j = Jeton::lire(ATTEND, jeton).ok_or_else(|| {
            NoeudError::new(
                "R1502",
                "jeton abîmé ou incomplet",
                "recopiez-le en entier ; `ruche join --attendre` le donne, il commence par `ruche2.`",
            )
        })?;
        if r.par_cle(&j.cle).is_some() {
            return Err(NoeudError::new(
                "R1504",
                "cette machine est déjà dans le cluster",
                "voyez sous quel nom : `ruche node`",
            ));
        }
        r.ajouter(nom, j.cle, role, j.adresses.clone());
        let registre = serde_json::to_vec(&r).map_err(interne)?;
        let corps = postcard::to_stdvec(&Presentation::Accueil {
            secret: j.secret,
            registre,
        })
        .map_err(interne)?;
        let identite = Identite::ouvrir(&self.data).map_err(interne)?;
        let (adresse, _) = ruche_lien::rejoindre(&identite, j.cle, &j.adresses, corps)
            .await
            .map_err(|e| injoignable(e, &j, "`ruche join --attendre` sur l'autre machine"))?;
        if let Some(nouvelle) = r.par_cle(&j.cle) {
            self.arrivee(&nouvelle).await.map_err(interne)?;
        }
        self.adopter(r).await.map_err(interne)?;
        self.demarrer().map_err(interne)?;
        Ok(Invite {
            jeton: None,
            adresses: j.adresses,
            jointe: Some(adresse),
        })
    }

    /// Donne un jeton à la machine qui invite, puis attend son appel.
    async fn attendre(&self, adresses: Vec<String>) -> Result<Invite, NoeudError> {
        let adresses = self.joignable(&adresses)?;
        let _tour = self.tour.lock().await;
        self.libre_de_rejoindre()?;
        let (jeton, secret) = self.jeton(ATTEND, &adresses)?;
        *verrou(&self.attente) = Some(secret);
        self.ouvrir_quinze_minutes()?;
        Ok(Invite {
            jeton: Some(jeton),
            adresses,
            jointe: None,
        })
    }

    /// Refuse une machine déjà en cluster, ou qui a des services.
    fn libre_de_rejoindre(&self) -> Result<(), NoeudError> {
        if self.registre.lire().is_some_and(|r| r.machines.len() > 1) {
            return Err(NoeudError::new(
                "R1504",
                "cette machine est déjà dans un cluster",
                "voyez lequel : `ruche node`",
            ));
        }
        let objets = [Kind::Service, Kind::Secret, Kind::Porte, Kind::Envol];
        let etat = self.state.read();
        if objets.iter().any(|k| !etat.list(*k, None).is_empty()) {
            return Err(NoeudError::new(
                "R1503",
                "cette machine a déjà des services : la rattacher n'est pas encore possible",
                "rien n'a changé ; une prochaine version de Ruche saura les garder",
            ));
        }
        Ok(())
    }

    /// Les changements du registre se font sur la machine qui l'a créé.
    fn fondateur(&self, r: &Registre, cle: &ClePublique) -> Result<(), NoeudError> {
        match r.numero(r.fondateur) {
            Some(f) if f.cle != *cle => Err(NoeudError::new(
                "R1507",
                "cette commande se lance sur la machine qui a créé le cluster",
                format!("lancez-la sur {}", f.nom),
            )),
            _ => Ok(()),
        }
    }

    async fn rejoindre(&self, jeton: String) -> Result<Arrivee, NoeudError> {
        let _tour = self.tour.lock().await;
        self.libre_de_rejoindre()?;
        let j = Jeton::lire(INVITE, &jeton).ok_or_else(|| {
            NoeudError::new(
                "R1502",
                "jeton abîmé ou incomplet",
                "recopiez-le en entier, il commence par `ruche1.`",
            )
        })?;
        let identite = Identite::ouvrir(&self.data).map_err(interne)?;
        let cle = identite.cle();
        if j.cle == cle {
            return Err(NoeudError::new(
                "R1502",
                "ce jeton vient de cette machine",
                "lancez `ruche join` sur l'autre",
            ));
        }
        let demande = Demande {
            secret: j.secret,
            version: VERSION.into(),
            adresses: self.adresses(),
        };
        let corps = postcard::to_stdvec(&Presentation::Arrivee(demande)).map_err(interne)?;
        let (adresse, b) = ruche_lien::rejoindre(&identite, j.cle, &j.adresses, corps)
            .await
            .map_err(|e| injoignable(e, &j, "`ruche node invite` sur l'autre machine"))?;
        let r: Registre = serde_json::from_slice(&b).map_err(interne)?;
        let (Some(moi), Some(par)) = (r.par_cle(&cle), r.par_cle(&j.cle)) else {
            return Err(interne("réponse inattendue de la machine qui invite"));
        };
        self.arreter();
        self.adopter(r).await.map_err(interne)?;
        self.demarrer().map_err(interne)?;
        ruche_journal::info!("cluster de {} rejoint sous le nom {}", par.nom, moi.nom);
        Ok(Arrivee {
            nom: moi.nom.to_string(),
            par: par.nom.to_string(),
            adresse,
        })
    }

    /// Demande d'une machine inconnue, arrivée par le lien.
    async fn presenter(&self, cle: ClePublique, corps: &[u8]) -> Result<Vec<u8>, String> {
        match postcard::from_bytes(corps) {
            Ok(Presentation::Arrivee(d)) => self.admettre(cle, d).await,
            Ok(Presentation::Accueil { secret, registre }) => {
                self.accueillie(cle, &secret, &registre).await
            }
            Err(_) => Err(REFUS.into()),
        }
    }

    /// Une machine appelle celle-ci, qui attend, avec le registre du cluster.
    async fn accueillie(
        &self,
        par: ClePublique,
        secret: &[u8; 32],
        registre: &[u8],
    ) -> Result<Vec<u8>, String> {
        let _tour = self.tour.lock().await;
        let deja = {
            let attente = verrou(&self.attente);
            let a = attente
                .as_ref()
                .filter(|a| a.ouvre(secret, &par, Instant::now()))
                .ok_or(REFUS)?;
            a.prise.is_some()
        };
        if !deja {
            self.libre_de_rejoindre().map_err(|e| e.message)?;
        }
        let r: Registre = serde_json::from_slice(registre).map_err(|e| e.to_string())?;
        let ici = Identite::ouvrir(&self.data).map_err(|e| e.to_string())?;
        let (Some(moi), Some(elle)) = (r.par_cle(&ici.cle()), r.par_cle(&par)) else {
            return Err("ce registre ne contient pas les deux machines".into());
        };
        if elle.id != r.fondateur || elle.role != Role::Confiance {
            return Err("seule la machine qui a créé le cluster peut inviter".into());
        }
        self.arrivee(&moi).await?;
        let par_nom = elle.nom;
        self.adopter(r).await?;
        if let Some(a) = verrou(&self.attente).as_mut() {
            a.prise = Some(par);
        }
        self.publier().map_err(|e| e.to_string())?;
        ruche_journal::info!("cluster de {par_nom} rejoint sous le nom {}", moi.nom);
        Ok(Vec::new())
    }

    /// Trace une arrivée ; sans trace, pas d'arrivée.
    async fn arrivee(&self, m: &Machine) -> Result<(), String> {
        self.audit
            .commit(AuditEntry {
                at: SystemTime::now(),
                actor: format!("noeud:{}", m.nom),
                action: "node-join".into(),
                target: format!("noeud/{}", m.nom),
                outcome: Outcome::Ok,
                details: Some(json!({ "cle": m.cle.empreinte() })),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Une nouvelle machine présente une invitation donnée ici.
    async fn admettre(&self, cle: ClePublique, d: Demande) -> Result<Vec<u8>, String> {
        let _tour = self.tour.lock().await;
        let mut r = self.registre.lire().ok_or(REFUS)?;
        let json = |r: &Registre| serde_json::to_vec(r).map_err(|e| e.to_string());
        let (nom, role) = {
            let inv = verrou(&self.invitations);
            let i = inv
                .iter()
                .find(|i| i.secret.ouvre(&d.secret, &cle, Instant::now()))
                .ok_or(REFUS)?;
            if i.secret.prise.is_some() {
                return json(&r);
            }
            (i.nom.clone(), i.role)
        };
        if r.par_cle(&cle).is_some() || r.nommee(nom.as_str()).is_some() {
            return Err("cette machine, ou ce nom, est déjà dans le cluster".into());
        }
        let mut adresses: Vec<String> = Vec::new();
        for a in d.adresses.iter().take(16) {
            adresses.extend(completer(a).ok().filter(|a| a.len() < 300));
        }
        r.ajouter(nom.clone(), cle, role, adresses);
        let nouvelle = r.par_cle(&cle).ok_or("machine non inscrite")?;
        self.arrivee(&nouvelle).await?;
        self.adopter(r.clone()).await?;
        for i in verrou(&self.invitations).iter_mut() {
            if i.secret.ouvre(&d.secret, &cle, Instant::now()) {
                i.secret.prise = Some(cle);
            }
        }
        // Plus d'invitation en attente : la porte se referme aussitôt.
        self.publier().map_err(|e| e.to_string())?;
        ruche_journal::info!("{nom} a rejoint le cluster (version {})", d.version);
        json(&r)
    }

    /// Registre envoyé par le fondateur.
    async fn recevoir_registre(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        let neuf: Registre = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        let _tour = self.tour.lock().await;
        let ancien = self.registre.lire().ok_or("pas de cluster ici")?;
        if de.id != ancien.fondateur || de.role != Role::Confiance {
            return Err("le registre ne vient que de la machine qui a créé le cluster".into());
        }
        if neuf.revision > ancien.revision && neuf.generation == ancien.generation {
            let ici = Identite::ouvrir(&self.data).map_err(|e| e.to_string())?;
            if neuf.par_cle(&ici.cle()).is_some() {
                self.adopter(neuf).await?;
            } else {
                ruche_journal::warn!("{} a retiré cette machine du cluster", de.nom);
                self.oublier().await?;
            }
        }
        Ok(Vec::new())
    }

    /// Une machine annonce qu'elle quitte le cluster.
    async fn depart(&self, de: &Machine) -> Result<Vec<u8>, String> {
        let _tour = self.tour.lock().await;
        let mut r = self.registre.lire().ok_or("pas de cluster ici")?;
        let ici = Identite::ouvrir(&self.data).map_err(|e| e.to_string())?;
        self.fondateur(&r, &ici.cle()).map_err(|e| e.message)?;
        self.audit
            .commit(AuditEntry {
                at: SystemTime::now(),
                actor: format!("noeud:{}", de.nom),
                action: "node-leave".into(),
                target: format!("noeud/{}", de.nom),
                outcome: Outcome::Ok,
                details: None,
            })
            .await
            .map_err(|e| e.to_string())?;
        r.retirer(de.id);
        // Après la réponse : la retirer coupe le lien.
        let moi = self.moi.clone();
        self.state
            .write(r.ecriture())
            .await
            .map_err(|e| e.to_string())?;
        self.registre.poser(Some(r));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Some(c) = moi.upgrade()
                && let Some(m) = &*verrou(&c.marche)
            {
                m.lien.revoir();
            }
        });
        Ok(Vec::new())
    }

    fn vues(&self) -> Vec<NoeudVu> {
        let (Some(r), Some(m)) = (self.registre.lire(), verrou(&self.marche).clone()) else {
            return Vec::new();
        };
        let presences = m.lien.presences().borrow().clone();
        let machines = r.ordre.iter().filter_map(|id| r.numero(*id));
        machines
            .map(|n| {
                let ici = n.cle == m.cle;
                let p = presences.get(&n.id);
                NoeudVu {
                    nom: n.nom.to_string(),
                    role: match n.role {
                        Role::Temoin => "temoin",
                        Role::Confiance if r.ordre.first() == Some(&n.id) => "maitre",
                        Role::Confiance => "second",
                    },
                    ici,
                    presente: ici || p.is_some_and(|p| p.reliee),
                    vue_il_y_a: p.and_then(|p| p.vu).map(|v| v.elapsed().as_secs()),
                    aller_retour_ms: p
                        .and_then(|p| p.aller_retour)
                        .and_then(|d| d.as_millis().try_into().ok()),
                    version: match ici {
                        true => Some(VERSION.into()),
                        false => p.map(|p| p.version.clone()).filter(|v| !v.is_empty()),
                    },
                    refus: p.and_then(|p| p.refus.clone()),
                    adresses: n.adresses.clone(),
                }
            })
            .collect()
    }
}

/// Sans conteneurs, donc sans proxy : ouvre le 443 aux seules machines, dès
/// qu'il y a un cluster.
pub async fn ecouter_seul(ecoute: SocketAddr, mut noeuds: watch::Receiver<Option<EntreeNoeuds>>) {
    if noeuds.wait_for(Option::is_some).await.is_ok() {
        servir_machines(ecoute, noeuds).await;
    }
}

/// Écoute le port réservé tant que le registre en donne un à cette machine.
async fn ecouter_reserve(
    ip: IpAddr,
    mut port: watch::Receiver<Option<u16>>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
) {
    loop {
        let p = *port.borrow_and_update();
        let ecouter = async {
            match p {
                Some(p) => servir_machines(SocketAddr::new(ip, p), noeuds.clone()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = ecouter => {}
            r = port.changed() => if r.is_err() { return },
        }
    }
}

/// Entrée réservée aux machines : aucun site n'y répond. Port pris : réessaie.
async fn servir_machines(ecoute: SocketAddr, noeuds: watch::Receiver<Option<EntreeNoeuds>>) {
    let mut dit = false;
    loop {
        let servir = async {
            let l = tokio::net::TcpListener::bind(ecoute).await?;
            let (_table, table) = watch::channel(Arc::default());
            let (_arret, arret) = watch::channel(false);
            let certs = Arc::new(ruche_proxy::certs::StaticCerts::default());
            ruche_proxy::https::serve_https(l, table, certs, noeuds.clone(), arret).await
        };
        if let Err(e) = servir.await
            && !std::mem::replace(&mut dit, true)
        {
            ruche_journal::error!("error[R0706]: entrée {ecoute} indisponible : {e}");
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn rng() -> &'static dyn rustls::crypto::SecureRandom {
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider().secure_random
}

/// Le fondateur garde le registre des autres à jour.
async fn diffuser(
    cluster: Weak<Cluster>,
    mut presences: watch::Receiver<BTreeMap<u64, ruche_lien::Presence>>,
) {
    let mut envoyes: BTreeMap<u64, u64> = BTreeMap::new();
    loop {
        {
            let Some(c) = cluster.upgrade() else { return };
            let marche = verrou(&c.marche).clone();
            if let (Some(r), Some(m)) = (c.registre.lire(), marche)
                && r.numero(r.fondateur).is_some_and(|f| f.cle == m.cle)
            {
                let reliees: Vec<u64> = presences
                    .borrow_and_update()
                    .iter()
                    .filter_map(|(id, p)| p.reliee.then_some(*id))
                    .collect();
                envoyes.retain(|id, _| reliees.contains(id));
                for id in reliees {
                    if envoyes.get(&id) == Some(&r.revision) {
                        continue;
                    }
                    let corps = serde_json::to_vec(&r).unwrap_or_default();
                    match m.lien.appeler(id, REGISTRE, corps, APPEL).await {
                        Ok(_) => {
                            envoyes.insert(id, r.revision);
                        }
                        Err(e) => ruche_journal::detail!("registre vers la machine {id} : {e}"),
                    }
                }
            }
        }
        // La présence change chaque seconde : un envoi manqué est repris là.
        if presences.changed().await.is_err() {
            return;
        }
    }
}

/// Ce que cette machine répond aux autres.
#[derive(Debug)]
struct Portier(Weak<Cluster>);

impl Service for Portier {
    fn appel(
        &self,
        de: Machine,
        genre: u8,
        corps: Vec<u8>,
    ) -> Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let c = self.0.upgrade().ok_or("arrêt en cours")?;
            match genre {
                REGISTRE => c.recevoir_registre(&de, &corps).await,
                DEPART => c.depart(&de).await,
                _ => Err(format!("demande inconnue de {VERSION} : {genre}")),
            }
        })
    }

    fn flux(&self, _de: Machine, _ouverture: Vec<u8>, _flux: Flux) -> Attente<'_, ()> {
        Box::pin(async {})
    }

    fn rejoindre(&self, cle: ClePublique, corps: Vec<u8>) -> Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let c = self.0.upgrade().ok_or("arrêt en cours")?;
            c.presenter(cle, &corps).await
        })
    }
}

impl Noeuds for Cluster {
    fn inviter(&self, d: Invitation) -> BoxFuture<'_, Result<Invite, NoeudError>> {
        Box::pin(self.inviter(d))
    }
    fn rejoindre(&self, jeton: String) -> BoxFuture<'_, Result<Arrivee, NoeudError>> {
        Box::pin(self.rejoindre(jeton))
    }
    fn attendre(&self, adresses: Vec<String>) -> BoxFuture<'_, Result<Invite, NoeudError>> {
        Box::pin(self.attendre(adresses))
    }
    fn evincer(&self, nom: String) -> BoxFuture<'_, Result<Exclusion, NoeudError>> {
        Box::pin(async move { self.evincer(&nom).await })
    }
    fn port(&self, nom: String, port: u16) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async move { self.changer_port(&nom, port).await })
    }
    fn lister(&self) -> Vec<NoeudVu> {
        self.vues()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_name_comes_from_the_host() {
        let nom = |h| mon_nom(h).map(|n| n.to_string());
        assert_eq!(nom("DSM01.maison.lan").as_deref(), Some("dsm01"));
        assert_eq!(nom("mon_pc").as_deref(), Some("mon-pc"));
        assert_eq!(nom("---"), None);
    }
}
