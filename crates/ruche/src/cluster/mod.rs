//! Cette machine dans le cluster : registre, inscriptions, lien.

pub mod carte;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use ruche_api::{
    Arrivee, Bilan, CarteVue, Exclusion, Inscriptions, NoeudError, NoeudVu, Noeuds, Trail,
};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::Kind;
use ruche_core::Name;
use ruche_lien::{
    Annuaire, Attente, Carte, ClePublique, Flux, Identite, Lien, LienError, Machine, Role, Service,
    completer, tls,
};
use ruche_proxy::EntreeNoeuds;
use ruche_state::{Command, Registre, StateNode};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use carte::{cartes, devinees};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Appel : le fondateur envoie le registre à jour.
const REGISTRE: u8 = 1;
/// Réponse à un registre plus ancien que celui de la machine qui le reçoit.
const PERIME: &[u8] = b"perime";
/// Appel : celle qui appelle quitte le cluster.
const DEPART: u8 = 2;
/// Attente d'un appel ordinaire.
const APPEL: Duration = Duration::from_secs(10);
/// Adresses données à la main pour cette machine, en JSON dans l'état.
const ADRESSES: &str = "cluster/adresses";
/// Attente de la réponse d'une machine qu'on vient de retirer.
const ADIEU: Duration = Duration::from_secs(2);
/// Au plus une reprise de main par minute : voir [`Cluster::reprendre`].
const REPRISE: Duration = Duration::from_secs(60);
/// Temps laissé à une réponse pour partir avant de couper son lien.
const REPONSE: Duration = Duration::from_millis(200);
/// Attente de la marraine par `ruche join`, avant de rendre la main.
const PATIENCE: Duration = Duration::from_secs(3);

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
    entree: watch::Sender<Option<EntreeNoeuds>>,
    /// Port réservé aux machines, en plus du 443.
    port: watch::Sender<Option<u16>>,
    /// Dernière reprise de main sur des machines plus à jour.
    reprise: Mutex<Option<Instant>>,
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

fn abimee(quoi: &str) -> NoeudError {
    NoeudError::new(
        "R1502",
        format!("carte {quoi} abîmée ou incomplète"),
        "recopiez-la en entier : `ruche node carte` la donne, elle commence par `ruche1.`",
    )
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
            entree: watch::Sender::new(None),
            port: watch::Sender::new(None),
            reprise: Mutex::default(),
            tour: tokio::sync::Mutex::default(),
            moi: moi.clone(),
        });
        if registre.is_some() {
            c.registre.poser(registre);
            // Les services de cette machine ne dépendent pas de son lien.
            match c.demarrer() {
                Err(e) => ruche_journal::error!("lien entre machines arrêté : {e}"),
                Ok(m) if c.registre.par_cle(&m.cle).is_none() => ruche_journal::error!(
                    "la clé de cette machine a changé (noeud.cle perdu ?) : le cluster la refuse. \
                     Inscrivez-la à nouveau : `ruche node add <nom> <carte> --remplacer`"
                ),
                Ok(_) => {}
            }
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
        if let Some(m) = verrou(&self.marche).take() {
            m.lien.arreter();
        }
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

    /// Ouvre l'entrée aux machines du registre, et à elles seules.
    fn publier(&self) -> Result<(), LienError> {
        if let Some(m) = verrou(&self.marche).clone() {
            let tls = tls::serveur(&Identite::ouvrir(&self.data)?, self.registre.clone())?;
            self.entree
                .send_replace(Some(EntreeNoeuds { tls, tx: m.tx }));
        }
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

    /// Où joindre cette machine : adresses données, et alors retenues, sinon
    /// celles retenues, sinon devinées.
    async fn joignable(&self, donnees: &[String]) -> Result<Vec<String>, NoeudError> {
        let mut out = Vec::new();
        for a in donnees {
            out.push(completer(a).map_err(|e| {
                NoeudError::new("R1508", e, "exemple : --adresse maison.example.org:443")
            })?);
        }
        if !out.is_empty() {
            let retenir = Command::PutBlob {
                key: ADRESSES.into(),
                value: serde_json::to_vec(&out).map_err(interne)?,
            };
            self.state.write(retenir).await.map_err(interne)?;
            return Ok(out);
        }
        let retenues: Option<Vec<String>> = self
            .state
            .read()
            .blob(ADRESSES)
            .and_then(|b| serde_json::from_slice(b).ok());
        Ok(retenues.unwrap_or_else(|| self.adresses()))
    }

    /// Carte de cette machine.
    async fn ma_carte(&self, donnees: &[String]) -> Result<CarteVue, NoeudError> {
        let c = Carte {
            cle: Identite::ouvrir(&self.data).map_err(interne)?.cle(),
            adresses: self.joignable(donnees).await?,
        };
        if !donnees.is_empty() {
            self.corriger(&c).await?;
        }
        Ok(CarteVue {
            carte: c.texte().map_err(interne)?,
            empreinte: c.cle.empreinte(),
            adresses: c.adresses,
        })
    }

    /// Une adresse donnée après coup vaut aussi pour les machines déjà
    /// reliées, si celle-ci tient le registre.
    async fn corriger(&self, c: &Carte) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        let Some(mut r) = self.registre.lire().filter(|r| !r.attend()) else {
            return Ok(());
        };
        match r.par_cle(&c.cle) {
            Some(m) if m.id == r.fondateur && r.adresser(m.id, &c.adresses) => {
                self.adopter(r).await.map_err(interne)
            }
            _ => Ok(()),
        }
    }

    /// Rend cette machine seule. Ses services et ses données restent.
    async fn oublier(&self) -> Result<(), String> {
        self.state
            .write(Registre::oubli())
            .await
            .map_err(|e| e.to_string())?;
        self.registre.poser(None);
        self.noter_port();
        self.entree.send_replace(None);
        let moi = self.moi.clone();
        tokio::spawn(async move {
            tokio::time::sleep(REPONSE).await;
            let Some(c) = moi.upgrade() else { return };
            let _tour = c.tour.lock().await;
            if c.registre.lire().is_none() {
                c.arreter();
            }
        });
        Ok(())
    }

    /// Retire une machine du cluster. Nommer celle-ci la fait partir.
    async fn evincer(&self, nom: &str) -> Result<Exclusion, NoeudError> {
        let tour = self.tour.lock().await;
        let (mut r, m) = self.trouver(nom)?;
        if r.attend() {
            return Err(self.en_attente(&r));
        }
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
        self.tracer("node-evict", &m).await.map_err(interne)?;
        // Sa clé d'abord n'ouvre plus rien ; elle l'apprend ensuite.
        let adieu = self.congedier(&r, &m);
        self.adopter(r).await.map_err(interne)?;
        drop(tour);
        let prevenue = adieu.await;
        Ok(Exclusion { ici, prevenue })
    }

    /// Le registre, et la machine de ce nom.
    fn trouver(&self, nom: &str) -> Result<(Registre, Machine), NoeudError> {
        let r = self.registre.lire().ok_or_else(|| {
            NoeudError::new(
                "R1512",
                "cette machine est seule",
                "pour en ajouter une : `ruche node add <nom> <carte>`",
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
        // 30000 : administration à distance ; 30010 à 30299 : portes `tls`.
        if [0, 80, 30_000].contains(&port) || (30_010..=30_299).contains(&port) {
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

    fn en_attente(&self, r: &Registre) -> NoeudError {
        let marraine = r.numero(r.fondateur).map(|m| m.cle.empreinte());
        NoeudError::new(
            "R1504",
            format!(
                "cette machine attend d'être inscrite par celle d'empreinte {}",
                marraine.unwrap_or_default()
            ),
            "pour y renoncer : `ruche join --annuler`",
        )
    }

    /// Inscrit des machines par leur carte. Tout passe, ou rien ne change ;
    /// refaire la même demande ne change rien.
    async fn inscrire(&self, d: Inscriptions) -> Result<Bilan, NoeudError> {
        let mut voulues = Vec::new();
        for i in &d.machines {
            let nom: Name = i.nom.parse().map_err(|e| {
                NoeudError::new(
                    "R1505",
                    format!("nom de machine refusé : {e}"),
                    "exemple : `ruche node add pc <carte>`",
                )
            })?;
            let carte = Carte::lire(&i.carte).ok_or_else(|| abimee(&format!("de « {nom} »")))?;
            voulues.push((nom, carte, i));
        }
        let adresses = self.joignable(&d.adresses).await?;
        let tour = self.tour.lock().await;
        let ici = Identite::ouvrir(&self.data).map_err(interne)?.cle();
        let avant = self.registre.lire();
        if let Some(r) = avant.as_ref().filter(|r| r.attend()) {
            return Err(self.en_attente(r));
        }
        let mut r = match &avant {
            Some(r) => r.clone(),
            None => {
                // Le nom déclaré pour cette machine l'emporte sur son nom d'hôte.
                let declaree = voulues.iter().find(|(_, c, _)| c.cle == ici);
                let nom = match declaree {
                    Some((n, _, _)) => n.clone(),
                    None => self.nom_d_hote()?,
                };
                Registre::nouveau(nom, ici, adresses.clone())
            }
        };
        self.fondateur(&r, &ici)?;
        if let Some(moi) = r.par_cle(&ici)
            && moi.adresses.is_empty() | !d.adresses.is_empty()
        {
            r.adresser(moi.id, &adresses);
        }
        let mut b = Bilan::default();
        let mut sorties: Vec<Machine> = Vec::new();
        for m in r.machines.clone() {
            let citee = voulues.iter().any(|(n, _, _)| *n == m.nom);
            if d.complete && !citee && m.cle != ici {
                if d.retirer {
                    b.retirees.push(m.nom.to_string());
                    r.retirer(m.id);
                    sorties.push(m);
                } else {
                    b.en_trop.push(m.nom.to_string());
                }
            }
        }
        for (nom, carte, i) in voulues {
            let role = if i.temoin {
                Role::Temoin
            } else {
                Role::Confiance
            };
            if let Some(m) = r.par_cle(&carte.cle)
                && m.nom != nom
            {
                return Err(NoeudError::new(
                    "R1505",
                    format!("la carte de « {nom} » est celle de « {} »", m.nom),
                    "une clé ne sert qu'à une machine : vérifiez les deux cartes",
                ));
            }
            match r.nommee(nom.as_str()).cloned() {
                Some(m) if m.cle == carte.cle => {
                    if m.role != role {
                        return Err(NoeudError::new(
                            "R1514",
                            format!("« {nom} » est déjà inscrite avec l'autre rôle"),
                            "pour en changer : `ruche node evict`, puis inscrivez-la à nouveau",
                        ));
                    }
                    if r.adresser(m.id, &carte.adresses) {
                        b.changees.push(nom.to_string());
                    } else {
                        b.inchangees.push(nom.to_string());
                    }
                }
                Some(m) if !d.retirer || m.cle == ici => {
                    return Err(NoeudError::new(
                        "R1505",
                        format!(
                            "« {nom} » est inscrite avec une autre clé (empreinte {}, carte reçue {})",
                            m.cle.empreinte(),
                            carte.cle.empreinte()
                        ),
                        "machine réinstallée ? Vérifiez sa carte, puis relancez avec `--remplacer` (`node apply` : `--retirer`)",
                    ));
                }
                ancienne => {
                    if let Some(m) = ancienne {
                        r.retirer(m.id);
                        b.remplacees.push(nom.to_string());
                        sorties.push(m);
                    } else {
                        b.ajoutees.push(nom.to_string());
                    }
                    r.ajouter(nom, carte.cle, role, carte.adresses);
                }
            }
        }
        let mut adieux = Vec::new();
        if avant.as_ref() != Some(&r) {
            for nom in b.ajoutees.iter().chain(&b.remplacees) {
                if let Some(m) = r.nommee(nom) {
                    self.tracer("node-add", m).await.map_err(interne)?;
                }
            }
            for m in &sorties {
                self.tracer("node-evict", m).await.map_err(interne)?;
            }
            if avant.is_none() {
                // Un lien d'avant peut finir de s'arrêter.
                self.arreter();
            }
            adieux.extend(sorties.iter().map(|m| self.congedier(&r, m)));
            self.adopter(r).await.map_err(interne)?;
        }
        self.demarrer().map_err(interne)?;
        drop(tour);
        futures::future::join_all(adieux).await;
        Ok(b)
    }

    /// Envoie à une machine retirée le registre sans elle ; elle redevient
    /// seule. À demander avant [`Cluster::adopter`], à attendre après. Faux si
    /// elle est absente.
    fn congedier(&self, r: &Registre, m: &Machine) -> impl Future<Output = bool> + use<> {
        let marche = verrou(&self.marche).clone();
        let corps = serde_json::to_vec(r).unwrap_or_default();
        let envoi = marche.map(|x| x.lien.congedier(m.id, REGISTRE, corps, ADIEU));
        async move {
            match envoi {
                Some(e) => e.await,
                None => false,
            }
        }
    }

    /// Une machine a un registre plus récent que celui-ci, ou autre : cette
    /// machine a été rétablie depuis une sauvegarde. Son registre passe
    /// devant, puisqu'elle seule le change.
    async fn reprendre(&self) -> Result<(), String> {
        let _tour = self.tour.lock().await;
        let Some(mut r) = self.registre.lire() else {
            return Ok(());
        };
        // Une machine piratée peut le prétendre sans fin.
        let avant = verrou(&self.reprise).replace(Instant::now());
        if let Some(t) = avant.filter(|t| t.elapsed() < REPRISE) {
            verrou(&self.reprise).replace(t);
            return Ok(());
        }
        r.avancer();
        ruche_journal::warn!(
            "une machine a un registre plus récent (sauvegarde rétablie ici ?) : celui-ci l'emporte ; \
             vérifiez `ruche node`"
        );
        self.adopter(r).await
    }

    fn nom_d_hote(&self) -> Result<Name, NoeudError> {
        let hote = nix::unistd::gethostname().unwrap_or_default();
        let hote = hote.to_string_lossy();
        mon_nom(&hote).ok_or_else(|| {
            NoeudError::new(
                "R1505",
                format!("nom d'hôte inutilisable : {hote}"),
                "changez-le : `sudo hostnamectl set-hostname <nom>`",
            )
        })
    }

    /// Refuse une machine déjà en cluster, ou qui a des services.
    fn libre_de_rejoindre(&self) -> Result<(), NoeudError> {
        if (self.registre.lire()).is_some_and(|r| !r.attend() && r.machines.len() > 1) {
            return Err(NoeudError::new(
                "R1504",
                "cette machine est déjà dans un autre cluster",
                "voyez lequel : `ruche node`. Pour en sortir : `ruche node evict <son nom>`",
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

    /// N'accepte plus que la machine de cette carte, et attend d'elle le
    /// registre. L'ordre avec son `ruche node add` ne compte pas.
    async fn rejoindre(&self, carte: &str, adresses: &[String]) -> Result<Arrivee, NoeudError> {
        let c = Carte::lire(carte).ok_or_else(|| abimee("de l'autre machine"))?;
        let moi = self.ma_carte(adresses).await?;
        {
            let _tour = self.tour.lock().await;
            let ici = Identite::ouvrir(&self.data).map_err(interne)?.cle();
            if c.cle == ici {
                return Err(NoeudError::new(
                    "R1502",
                    "cette carte est celle de cette machine",
                    "donnez celle de l'autre : lancez-y `ruche node carte`",
                ));
            }
            let deja = self.registre.lire().filter(|r| {
                let marraine = r.numero(r.fondateur);
                marraine
                    .is_some_and(|m| m.cle == c.cle && (!r.attend() || m.adresses == c.adresses))
            });
            if deja.is_none() {
                self.libre_de_rejoindre()?;
                let nom = self.nom_d_hote()?;
                let marraine = "marraine".parse().map_err(interne)?;
                self.arreter();
                self.adopter(Registre::provisoire(
                    (nom, ici),
                    (marraine, c.cle),
                    c.adresses,
                ))
                .await
                .map_err(interne)?;
            }
            // Rappelle tout de suite, sans attendre le prochain essai.
            self.demarrer().map_err(interne)?.lien.revoir();
        }
        let debut = Instant::now();
        let reliee = loop {
            if let Some(a) = self.marraine_reliee() {
                break Some(a);
            }
            if debut.elapsed() > PATIENCE {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let (nom, par) = reliee.unzip();
        Ok(Arrivee {
            nom,
            par,
            empreinte: c.cle.empreinte(),
            carte: moi.carte,
        })
    }

    /// Mon nom et celui de la marraine, une fois inscrite et reliée.
    fn marraine_reliee(&self) -> Option<(String, String)> {
        let r = self.registre.lire().filter(|r| !r.attend())?;
        let m = verrou(&self.marche).clone()?;
        let marraine = r.numero(r.fondateur)?;
        let presences = m.lien.presences();
        let reliee = presences.borrow().get(&marraine.id)?.reliee;
        reliee.then(|| Some((r.par_cle(&m.cle)?.nom.to_string(), marraine.nom.to_string())))?
    }

    /// Renonce à une arrivée en attente.
    async fn annuler(&self) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        match self.registre.lire() {
            Some(r) if r.attend() => self.oublier().await.map_err(interne),
            Some(_) => Err(NoeudError::new(
                "R1504",
                "cette machine est déjà dans le cluster",
                "pour en sortir : `ruche node evict <son nom>`",
            )),
            None => Ok(()),
        }
    }

    /// Inscrit un changement du registre au journal d'audit ; sans trace, pas
    /// de changement.
    async fn tracer(&self, action: &str, m: &Machine) -> Result<(), String> {
        self.audit
            .commit(AuditEntry {
                at: SystemTime::now(),
                actor: format!("noeud:{}", m.nom),
                action: action.into(),
                target: format!("noeud/{}", m.nom),
                outcome: Outcome::Ok,
                details: Some(json!({ "cle": m.cle.empreinte() })),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Registre envoyé par le fondateur.
    async fn recevoir_registre(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        let neuf: Registre = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        let _tour = self.tour.lock().await;
        let ancien = self.registre.lire().ok_or("pas de cluster ici")?;
        if de.id != ancien.fondateur || de.role != Role::Confiance {
            return Err("le registre ne vient que de la machine qui a créé le cluster".into());
        }
        let ici = Identite::ouvrir(&self.data).map_err(|e| e.to_string())?;
        let ancien_id = ancien.par_cle(&ici.cle()).map(|m| m.id);
        let neuve = neuf.par_cle(&ici.cle());
        if neuf.numero(neuf.fondateur).map(|m| m.cle) != Some(de.cle) || neuf.attend() {
            return Err("registre qui ne vient pas de sa propre machine".into());
        }
        let (n, a) = (
            (neuf.generation, neuf.revision),
            (ancien.generation, ancien.revision),
        );
        if n < a || (n == a && neuf != ancien) {
            return Ok(PERIME.to_vec());
        }
        if n > a {
            let Some(moi) = neuve else {
                ruche_journal::warn!("{} a retiré cette machine du cluster", de.nom);
                self.oublier().await?;
                return Ok(Vec::new());
            };
            if ancien.attend() {
                self.tracer("node-join", &moi).await?;
                let par = neuf.numero(neuf.fondateur).map(|m| m.nom.to_string());
                ruche_journal::info!(
                    "cluster de {} rejoint sous le nom {}",
                    par.unwrap_or_default(),
                    moi.nom
                );
            }
            self.adopter(neuf).await?;
            if ancien_id != Some(moi.id) {
                self.relancer();
            }
        }
        Ok(Vec::new())
    }

    /// Refait les liens sous un nouveau numéro, une fois la réponse partie.
    fn relancer(&self) {
        let moi = self.moi.clone();
        tokio::spawn(async move {
            tokio::time::sleep(REPONSE).await;
            let Some(c) = moi.upgrade() else { return };
            let _tour = c.tour.lock().await;
            if c.registre.lire().is_some() {
                c.arreter();
                if let Err(e) = c.demarrer() {
                    ruche_journal::error!("lien entre machines : {e}");
                }
            }
        });
    }

    /// Une machine annonce qu'elle quitte le cluster.
    async fn depart(&self, de: &Machine) -> Result<Vec<u8>, String> {
        let _tour = self.tour.lock().await;
        let mut r = self.registre.lire().ok_or("pas de cluster ici")?;
        let ici = Identite::ouvrir(&self.data).map_err(|e| e.to_string())?;
        self.fondateur(&r, &ici.cle()).map_err(|e| e.message)?;
        self.tracer("node-leave", de).await?;
        r.retirer(de.id);
        // Après la réponse : la retirer coupe le lien.
        let moi = self.moi.clone();
        self.state
            .write(r.ecriture())
            .await
            .map_err(|e| e.to_string())?;
        self.registre.poser(Some(r));
        tokio::spawn(async move {
            tokio::time::sleep(REPONSE).await;
            if let Some(c) = moi.upgrade()
                && let Some(m) = &*verrou(&c.marche)
            {
                m.lien.revoir();
            }
        });
        Ok(Vec::new())
    }

    fn vues(&self) -> Vec<NoeudVu> {
        let registre = self.registre.lire().filter(|r| !r.attend());
        let (Some(r), Some(m)) = (registre, verrou(&self.marche).clone()) else {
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
                    empreinte: n.cle.empreinte(),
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

/// Le fondateur garde le registre des autres à jour.
async fn diffuser(
    cluster: Weak<Cluster>,
    mut presences: watch::Receiver<BTreeMap<u64, ruche_lien::Presence>>,
) {
    let mut envoyes: BTreeMap<u64, Edition> = BTreeMap::new();
    // Chacune à son rythme : une machine muette ne retarde pas les autres.
    let mut envois = tokio::task::JoinSet::new();
    let mut en_cours = BTreeSet::new();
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
                let edition = (r.generation, r.revision);
                for id in reliees {
                    if envoyes.get(&id) == Some(&edition) || !en_cours.insert(id) {
                        continue;
                    }
                    let corps = serde_json::to_vec(&r).unwrap_or_default();
                    let lien = m.lien.clone();
                    envois.spawn(async move {
                        let r = lien.appeler(id, REGISTRE, corps, APPEL).await;
                        (id, edition, r)
                    });
                }
            }
        }
        // La présence change chaque seconde : un envoi manqué est repris là.
        tokio::select! {
            r = presences.changed() => if r.is_err() { return },
            Some(Ok((id, edition, r))) = envois.join_next() => {
                en_cours.remove(&id);
                match r {
                    Ok(r) if r == PERIME => {
                        let Some(c) = cluster.upgrade() else { return };
                        if let Err(e) = c.reprendre().await {
                            ruche_journal::error!("registre du cluster : {e}");
                        }
                    }
                    Ok(_) => {
                        envoyes.insert(id, edition);
                    }
                    Err(e) => ruche_journal::detail!("registre vers la machine {id} : {e}"),
                }
            }
        }
    }
}

/// Génération et révision d'un registre.
type Edition = (u64, u64);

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
}

impl Noeuds for Cluster {
    fn carte(&self, adresses: Vec<String>) -> BoxFuture<'_, Result<CarteVue, NoeudError>> {
        Box::pin(async move { self.ma_carte(&adresses).await })
    }
    fn inscrire(&self, d: Inscriptions) -> BoxFuture<'_, Result<Bilan, NoeudError>> {
        Box::pin(self.inscrire(d))
    }
    fn rejoindre(
        &self,
        carte: String,
        adresses: Vec<String>,
    ) -> BoxFuture<'_, Result<Arrivee, NoeudError>> {
        Box::pin(async move { self.rejoindre(&carte, &adresses).await })
    }
    fn annuler(&self) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(self.annuler())
    }
    fn attendue(&self) -> Option<String> {
        let r = self.registre.lire().filter(Registre::attend)?;
        Some(r.numero(r.fondateur)?.cle.empreinte())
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
