//! Le maître à jour fait suivre les autres, une par une.
//!
//! L'ordre dit seulement quand : chaque machine vérifie elle-même la signature
//! de la version, et refuse de revenir en arrière.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ruche_api::NoeudError;
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::matrice::{Version, version};
use ruche_image::Puller;
use ruche_lien::{Flux, Machine, Role};
use ruche_state::{Forme, Registre, Vue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{Instant, timeout};

use super::{APPEL, Cluster, VERSION, interne, options, suit, verrou};
use crate::install::ordre::{self, Phase, Suivi};
use crate::install::update::{self, MAX, Paquet, ecrite};

/// Appel du maître : où en es-tu ? Corps : sa [`Consigne`]. Appels et flux ont
/// chacun leurs numéros : le flux 12 est `ADMIN`. De 21 à 24, réservés dans les
/// deux aux sauvegardes d'une machine à l'autre.
pub(super) const ETAT: u8 = 12;
/// Appel du maître : passe à cette version. Corps : un [`Paquet`].
pub(super) const ORDRE: u8 = 13;
/// Flux ouvert par une machine qui n'a pas pu télécharger son programme.
pub(super) const PROGRAMME: u8 = 14;
/// Consigne du moment, dans l'état local.
const CONSIGNE: &str = "maj_consigne";
/// Dernière mise à jour ordonnée inscrite à l'audit, dans l'état local.
const INSCRITE: &str = "maj_inscrite";
/// Une copie en cours retarde l'ordre du maître de ce temps, au plus. Elle peut être
/// longue ; des copies qui se suivent sans fin ne bloquent pas pour autant les mises à
/// jour.
const COPIE: Duration = Duration::from_secs(6 * 3600);
/// Sans question du maître pendant ce temps, cette attente repart de zéro.
const OUBLI: Duration = Duration::from_secs(10 * 60);
/// De même pour une copie commencée pendant le téléchargement. Le maître attend le retour
/// de la machine 20 minutes, tout compris.
const COPIE_ORDRE: Duration = Duration::from_secs(5 * 60);
/// Et pour une mise à jour que quelqu'un demande.
const COPIE_DEMANDE: Duration = Duration::from_secs(3600);
/// Attente d'un morceau du programme.
const MORCEAU: Duration = Duration::from_secs(30);

/// Délais des mises à jour, plus courts dans les essais.
#[derive(Debug, Clone, Copy)]
struct Delais {
    /// Marche sans souci du maître avant le premier ordre.
    recul: Duration,
    /// Entre deux tours.
    tour: Duration,
    /// Entre deux recherches de la fiche.
    fiche: Duration,
    /// Temps laissé à une machine : téléchargement, installation, retour, ou
    /// remise de l'ancienne version.
    retour: Duration,
}

fn delais() -> Delais {
    // 15 s d'élection sur de vraies machines : 10 min, 15 s, 5 min et 20 min.
    let e = options().election;
    Delais {
        recul: e * 40,
        tour: e,
        fiche: e * 20,
        retour: e * 80,
    }
}

/// Arrêt ou reprise des mises à jour ordonnées. La plus récente l'emporte, sur
/// toutes les machines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Consigne {
    suspendu: bool,
    /// Pourquoi, si personne ne l'a demandé.
    raison: Option<String>,
    /// Nanosecondes depuis 1970.
    quand: u64,
}

impl Consigne {
    fn neuve(suspendu: bool, raison: Option<String>) -> Self {
        let quand = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        Consigne {
            suspendu,
            raison,
            quand: quand.map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
        }
    }
}

/// Ce qu'une machine répond au maître.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Etat {
    consigne: Consigne,
    suivi: Option<Suivi>,
    /// Elle télécharge.
    occupee: bool,
    /// Pourquoi elle ne peut pas se mettre à jour sans aide.
    empechee: Option<String>,
    /// Ce qu'elle finit d'abord : « une copie ». Aussi dans `empechee`, le seul des deux
    /// qu'un maître plus ancien connaît.
    #[serde(default)]
    attend: Option<String>,
}

/// Une autre machine, vue par le maître.
#[derive(Debug, Clone)]
struct Autre {
    id: u64,
    nom: String,
    temoin: bool,
    vote: bool,
    reliee: bool,
    /// Reliée, et sa copie suit celle du maître.
    saine: bool,
    version: Option<Version>,
    /// `None` : absente, ou trop ancienne pour répondre.
    etat: Option<Etat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Suite {
    /// Rien à faire maintenant.
    Attendre,
    /// À celle-ci.
    Ordonner(u64),
    /// Plus aucun ordre avant `--reprendre`.
    Arreter(String),
}

/// Ce que le maître fait maintenant, et ce qu'il en dit machine par machine.
fn suite(
    moi: Version,
    recul: Option<Duration>,
    autres: &[Autre],
    consigne: &Consigne,
    ordonnee: Option<(u64, bool)>,
) -> (Suite, BTreeMap<u64, String>) {
    let mut dits = BTreeMap::new();
    let vers = ecrite(moi);
    let retard = |a: &&Autre| a.version.is_none_or(|v| v < moi);
    let a_faire: Vec<&Autre> = autres.iter().filter(retard).collect();
    let mut dire = |a: &Autre, t: String| {
        dits.insert(a.id, t);
    };

    // Un échec arrête tout, même s'il n'a pas été ordonné par ce maître.
    let echec = autres.iter().find_map(|a| {
        let s = a.etat.as_ref()?.suivi.as_ref()?;
        match &s.phase {
            Phase::Echec(e) if s.version == moi => Some((a, e.clone())),
            _ => None,
        }
    });
    let perdue = ordonnee.and_then(|(id, trop)| {
        let a = autres.iter().find(|a| a.id == id && trop)?;
        Some((a, "elle n'est pas revenue saine à temps".to_owned()))
    });
    let echec = echec.or(perdue);
    if consigne.suspendu {
        for a in &a_faire {
            let e = echec.as_ref().filter(|(x, _)| x.id == a.id);
            dire(
                a,
                match (e, &consigne.raison) {
                    (Some((_, e)), _) => format!("mise à jour vers la {vers} échouée : {e}"),
                    (None, Some(r)) => format!("mises à jour arrêtées : {r}"),
                    (None, None) => "mises à jour suspendues".into(),
                },
            );
        }
        return (Suite::Attendre, dits);
    }
    if let Some((a, e)) = echec {
        return (Suite::Arreter(format!("{} : {e}", a.nom)), dits);
    }

    let mut en_cours = false;
    for a in autres {
        let ordonnee = ordonnee.is_some_and(|(id, _)| id == a.id);
        let dit = a.etat.as_ref().is_some_and(|e| {
            e.occupee || (e.suivi.as_ref()).is_some_and(|s| s.phase == Phase::EnCours)
        });
        if dit || ordonnee {
            en_cours = true;
            dire(a, format!("passe à la {vers}"));
        }
    }
    // Les témoins d'abord, puis les copies en commençant par la fin de l'ordre.
    let mut rang = a_faire;
    rang.reverse();
    rang.sort_by_key(|a| !a.temoin);
    let votants = 1 + autres.iter().filter(|a| a.vote).count();
    let mut choisie = None;
    for a in rang {
        if dits.contains_key(&a.id) {
            continue;
        }
        let presents = 1 + autres
            .iter()
            .filter(|x| x.vote && x.reliee && x.id != a.id)
            .count();
        let t = if !a.reliee {
            format!("passera à la {vers} à son retour")
        } else if let Some(quoi) = a.etat.as_ref().and_then(|e| e.attend.as_ref()) {
            format!("passera à la {vers} à la fin d'{quoi} en cours")
        } else if let Some(e) = a.etat.as_ref().map(|e| e.empechee.as_ref()) {
            match e {
                Some(e) => format!("{e} : lancez-y `sudo ruche update`"),
                None if a.vote && presents <= votants / 2 => {
                    format!("passera à la {vers} quand les autres machines seront là")
                }
                None if en_cours || choisie.is_some() => {
                    format!("passera à la {vers} après les autres")
                }
                None => match recul {
                    Some(d) => format!("passera à la {vers} dans {} min", d.as_secs().div_ceil(60)),
                    None => {
                        choisie = Some(a.id);
                        format!("passe à la {vers}")
                    }
                },
            }
        } else {
            "trop ancienne pour suivre le maître : lancez-y `sudo ruche update`".into()
        };
        dits.insert(a.id, t);
    }
    (choisie.map_or(Suite::Attendre, Suite::Ordonner), dits)
}

/// Mémoire du maître, et téléchargement en cours ici.
#[derive(Debug, Default)]
pub(super) struct Conduite {
    occupee: bool,
    tour: Option<Instant>,
    tourne: bool,
    paquet: Option<Arc<Paquet>>,
    cherche: Option<Instant>,
    ordonnee: Option<(u64, Instant)>,
    /// Ici, une copie en cours : vue la première fois, et la dernière.
    copie: Option<(Instant, Instant)>,
    /// La mise à jour, prête, en attend la fin.
    attend: Option<&'static str>,
    /// Ce qui est dit de chaque machine par `ruche node`.
    pub(super) dits: BTreeMap<u64, String>,
}

fn impossible(e: String) -> NoeudError {
    NoeudError::new("R1815", e, "rien n'a changé sur la machine")
}

/// Dernière version publiée, cherchée par cette machine.
pub(super) async fn publiee() -> Result<ruche_api::Publiee, NoeudError> {
    let web = Puller::new().map_err(|e| impossible(e.to_string()))?;
    let p = update::publiee(&web).await.map_err(impossible)?;
    Ok(ruche_api::Publiee {
        ici: VERSION.into(),
        publiee: ecrite(p),
        plus_recente: version(VERSION).is_some_and(|v| v < p),
    })
}

/// « une copie », « une restauration »
fn une(quoi: &str) -> String {
    format!("une {quoi}")
}

/// Vrai si une copie vue maintenant retarde encore l'ordre du maître.
fn retarde(copie: &mut Option<(Instant, Instant)>, occupee: bool, ici: Instant) -> bool {
    if !occupee {
        *copie = None;
        return false;
    }
    let suite = copie.filter(|(_, vue)| ici - *vue < OUBLI);
    let debut = suite.map_or(ici, |(debut, _)| debut);
    *copie = Some((debut, ici));
    ici - debut < COPIE
}

/// Attend que `occupee` ne rende plus rien, `max` au plus. Rend ce qui dure encore.
async fn finir_d_abord(
    occupee: impl Fn() -> Option<&'static str>,
    max: Duration,
) -> Option<&'static str> {
    let debut = Instant::now();
    loop {
        let quoi = occupee()?;
        if debut.elapsed() >= max {
            return Some(quoi);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn installer(programme: Vec<u8>, v: Version) -> Result<(), String> {
    tokio::task::spawn_blocking(move || ordre::lancer(&programme, v))
        .await
        .map_err(|e| e.to_string())?
}

fn confiance(de: &Machine) -> Result<(), String> {
    match de.role {
        Role::Confiance => Ok(()),
        Role::Temoin => Err("un témoin ne commande pas les autres machines".into()),
    }
}

impl Cluster {
    fn consigne(&self) -> Consigne {
        let c = self.local.lire(CONSIGNE).ok().flatten();
        c.and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Retient cette consigne si elle est plus récente.
    async fn suivre_consigne(&self, c: &Consigne) -> Result<(), String> {
        if c.quand <= self.consigne().quand {
            return Ok(());
        }
        // Reprendre oublie l'issue de la précédente : l'audit d'abord.
        self.inscrire_fin().await?;
        let b = serde_json::to_vec(c).map_err(|e| e.to_string())?;
        self.local.ecrire(CONSIGNE, &b).map_err(|e| e.to_string())?;
        if !c.suspendu {
            if Suivi::actuel().is_some_and(|s| s.finie()) {
                Suivi::oublier();
            }
            verrou(&self.conduite).ordonnee = None;
        }
        Ok(())
    }

    /// `ruche update --suspendre` et `--reprendre`.
    pub(super) async fn regler_maj(&self, suspendre: bool) -> Result<(), NoeudError> {
        self.trancher(Consigne::neuve(suspendre, None))
            .await
            .map_err(interne)
    }

    /// Retient une consigne et la donne aux machines présentes. Les autres la
    /// reçoivent du maître avant tout ordre.
    async fn trancher(&self, c: Consigne) -> Result<(), String> {
        self.suivre_consigne(&c).await?;
        let corps = serde_json::to_vec(&c).map_err(|e| e.to_string())?;
        let marche = verrou(&self.marche).clone();
        if let Some(m) = marche {
            let envois = self.reliees().into_iter().map(|id| {
                let (lien, corps) = (m.lien.clone(), corps.clone());
                async move { lien.appeler(id, ETAT, corps, APPEL).await }
            });
            futures::future::join_all(envois).await;
        }
        Ok(())
    }

    /// Réponse à [`ETAT`].
    pub(super) async fn dire_maj(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        confiance(de)?;
        let c: Consigne = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        self.suivre_consigne(&c).await?;
        let occupee = verrou(&self.conduite).occupee;
        let attend = self.retardee();
        let e = Etat {
            consigne: self.consigne(),
            suivi: Suivi::actuel(),
            occupee,
            empechee: (ordre::prete().await.err())
                .or_else(|| Some(format!("{} est en cours", attend.as_ref()?))),
            attend,
        };
        serde_json::to_vec(&e).map_err(|e| e.to_string())
    }

    /// Ce que cette machine finit avant d'obéir au maître.
    fn retardee(&self) -> Option<String> {
        let quoi = self.occupation();
        let mut c = verrou(&self.conduite);
        let oui = retarde(&mut c.copie, quoi.is_some(), Instant::now());
        quoi.filter(|_| oui).map(une)
    }

    /// Laisse finir une copie ou une restauration, `max` au plus, avant d'installer.
    async fn laisser_finir(&self, v: Version, max: Duration) {
        let Some(quoi) = self.occupation() else {
            return;
        };
        let vers = ecrite(v);
        ruche_journal::info!(
            "mise à jour vers la {vers} : {} est en cours, attente de sa fin, {} min au plus",
            une(quoi),
            max.as_secs() / 60
        );
        verrou(&self.conduite).attend = Some(quoi);
        let reste = finir_d_abord(|| self.occupation(), max).await;
        verrou(&self.conduite).attend = None;
        if let Some(quoi) = reste {
            ruche_journal::warn!(
                "mise à jour vers la {vers} : {} dure encore, elle est coupée ; {}",
                une(quoi),
                update::apres_coupure(quoi)
            );
        }
    }

    /// Réponse à [`ORDRE`] : vérifie tout, puis télécharge et installe après
    /// avoir répondu.
    pub(super) async fn obeir(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        confiance(de)?;
        if *verrou(&self.maitre_vu) != Some(de.id) {
            return Err(format!("{} n'est pas le maître", de.nom));
        }
        let p: Paquet = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        p.convient()?;
        if self.consigne().suspendu {
            return Err("mises à jour suspendues".into());
        }
        ordre::prete().await?;
        if let Some(quoi) = self.retardee() {
            return Err(format!("{quoi} est en cours"));
        }
        let moi = self.moi.upgrade().ok_or("arrêt en cours")?;
        self.occuper(p.version, false)?;
        let de = de.clone();
        tokio::spawn(async move {
            let r = moi.appliquer(&de, &p).await;
            moi.finir_maj(p.version, r);
        });
        Ok(Vec::new())
    }

    /// Où en est la mise à jour de cette machine.
    pub(super) fn dire_version(&self) -> ruche_api::Version {
        let (version, etat, raison) = match Suivi::actuel() {
            None => (None, None, None),
            Some(s) => match s.phase {
                Phase::Telechargement | Phase::EnCours => (Some(s.version), Some("en_cours"), None),
                Phase::Faite => (Some(s.version), Some("faite"), None),
                Phase::Echec(e) => (Some(s.version), Some("echec"), Some(e)),
            },
        };
        ruche_api::Version {
            ici: VERSION.into(),
            version: version.map(ecrite),
            etat,
            raison,
            attend: verrou(&self.conduite).attend,
        }
    }

    /// Réserve cette machine pour une mise à jour. Un échec ne se retente que si
    /// une personne le demande.
    fn occuper(&self, v: Version, retenter: bool) -> Result<(), String> {
        let mut c = verrou(&self.conduite);
        let suivi = Suivi::actuel();
        if c.occupee || suivi.as_ref().is_some_and(|s| !s.finie()) {
            return Err("une mise à jour est déjà en cours".into());
        }
        let echouee = |s: Suivi| s.version == v && matches!(s.phase, Phase::Echec(_));
        if !retenter && suivi.is_some_and(echouee) {
            return Err("cette mise à jour a déjà échoué".into());
        }
        Suivi::commencer(v)?;
        c.occupee = true;
        Ok(())
    }

    /// Demandée par une personne : vérifie tout, puis télécharge et installe
    /// après avoir répondu. Un échec passé n'empêche pas de réessayer.
    pub(super) async fn demander_maj(&self, vers: String) -> Result<(), NoeudError> {
        let v = version(&vers).filter(|v| ecrite(*v) == vers);
        let v = v.ok_or_else(|| {
            impossible(format!(
                "« {vers} » n'est pas un numéro de version, comme 0.5.1"
            ))
        })?;
        ordre::prete().await.map_err(|e| {
            NoeudError::new(
                "R1815",
                format!("cette machine ne peut pas se mettre à jour d'ici : {e}"),
                "sur la machine : `sudo ruche update`",
            )
        })?;
        let web = Puller::new().map_err(|e| impossible(e.to_string()))?;
        let p = Paquet::trouver(&web, v).await.map_err(impossible)?;
        p.convient().map_err(impossible)?;
        let moi = self.moi.upgrade();
        let moi = moi.ok_or_else(|| impossible("arrêt en cours".into()))?;
        // L'issue de la précédente ne doit pas manquer à l'audit.
        self.inscrire_fin().await.map_err(impossible)?;
        self.occuper(v, true).map_err(impossible)?;
        tokio::spawn(async move {
            let r = async {
                let programme = p.telecharger(&web).await?;
                moi.laisser_finir(v, COPIE_DEMANDE).await;
                installer(programme, v).await
            };
            moi.finir_maj(v, r.await);
        });
        Ok(())
    }

    fn finir_maj(&self, v: Version, r: Result<(), String>) {
        if let Err(e) = &r {
            ruche_journal::error!("mise à jour vers la {} : {e}", ecrite(v));
            Suivi::echouer(v, e);
        }
        verrou(&self.conduite).occupee = false;
    }

    async fn appliquer(&self, de: &Machine, p: &Paquet) -> Result<(), String> {
        let vers = ecrite(p.version);
        self.inscrire_maj("maj-ordre", &vers, &de.nom.to_string(), Outcome::Ok, None)
            .await?;
        ruche_journal::info!("mise à jour vers la {vers}, demandée par {}", de.nom);
        let web = Puller::new().map_err(|e| e.to_string())?;
        let programme = match p.telecharger(&web).await {
            Ok(b) => b,
            Err(e) => {
                ruche_journal::warn!("{e} ; le programme est demandé à {}", de.nom);
                let b = self.demander_programme(de.id).await?;
                p.verifier(&Paquet::nom(), b).await?
            }
        };
        self.laisser_finir(p.version, COPIE_ORDRE).await;
        installer(programme, p.version).await
    }

    async fn demander_programme(&self, id: u64) -> Result<Vec<u8>, String> {
        let m = verrou(&self.marche).clone().ok_or("lien arrêté")?;
        let mut ouverture = vec![PROGRAMME];
        ouverture.extend(Paquet::nom().into_bytes());
        let mut f = m
            .lien
            .flux(id, ouverture)
            .await
            .map_err(|e| e.to_string())?;
        // L'émetteur peut servir une autre machine avant.
        let n = timeout(MORCEAU * 10, f.read_u64()).await;
        let n = n
            .map_err(|_| "le maître n'envoie pas le programme")?
            .map_err(|_| "le maître n'a pas ce programme")?;
        let n = usize::try_from(n).ok().filter(|n| *n <= MAX);
        let mut out = Vec::new();
        let mut reste = n.ok_or("programme trop gros")?;
        let mut tampon = vec![0; 1 << 16];
        while reste > 0 {
            let place = reste.min(tampon.len());
            let lu = timeout(MORCEAU, f.read(&mut tampon[..place])).await;
            match lu {
                Ok(Ok(k)) if k > 0 => {
                    out.extend_from_slice(&tampon[..k]);
                    reste -= k;
                }
                _ => return Err("envoi du programme coupé en route".into()),
            }
        }
        Ok(out)
    }

    /// Sert [`PROGRAMME`] : une machine à la fois, pour ne pas gêner les sites.
    /// Un programme publié n'est pas un secret : un témoin y a droit.
    pub(super) async fn envoyer_programme(&self, nom: &str, mut f: Flux) {
        let paquet = verrou(&self.conduite).paquet.clone();
        let (Some(p), Ok(_place)) = (paquet, self.envoi.acquire().await) else {
            return;
        };
        let r = async {
            let mien = tokio::fs::read("/proc/self/exe").await;
            let mien = match mien {
                Ok(b) if nom == Paquet::nom() => p.verifier(nom, b).await.ok(),
                _ => None,
            };
            let programme = match mien {
                Some(b) => b,
                // Autre processeur : sa version est à chercher.
                None => {
                    let web = Puller::new().map_err(|e| e.to_string())?;
                    p.publie(&web, nom).await?
                }
            };
            let coupe = |e: std::io::Error| e.to_string();
            let lent = |_| "machine trop lente".to_owned();
            f.write_u64(programme.len() as u64).await.map_err(coupe)?;
            for m in programme.chunks(1 << 16) {
                timeout(MORCEAU, f.write_all(m))
                    .await
                    .map_err(lent)?
                    .map_err(coupe)?;
            }
            f.shutdown().await.map_err(coupe)
        };
        if let Err::<(), String>(e) = r.await {
            ruche_journal::warn!("envoi de {nom} à une autre machine : {e}");
        }
    }

    async fn inscrire_maj(
        &self,
        action: &str,
        vers: &str,
        par: &str,
        outcome: Outcome,
        raison: Option<&str>,
    ) -> Result<(), String> {
        self.audit
            .commit(AuditEntry {
                at: SystemTime::now(),
                actor: format!("noeud:{par}"),
                action: action.into(),
                target: format!("ruche/{vers}"),
                outcome,
                details: raison.map(|r| json!({ "raison": r })),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Inscrit à l'audit la fin d'une mise à jour ordonnée : elle a lieu hors de
    /// ce démon.
    async fn inscrire_fin(&self) -> Result<(), String> {
        let Some(s) = Suivi::actuel().filter(Suivi::finie) else {
            return Ok(());
        };
        let b = serde_json::to_vec(&s).map_err(|e| e.to_string())?;
        if self.local.lire(INSCRITE).ok().flatten().as_ref() == Some(&b) {
            return Ok(());
        }
        let (outcome, raison) = match &s.phase {
            Phase::Echec(e) => (Outcome::Refus, Some(e.as_str())),
            _ => (Outcome::Ok, None),
        };
        self.inscrire_maj(
            "maj-fin",
            &ecrite(s.version),
            &self.mon_nom_ici(),
            outcome,
            raison,
        )
        .await?;
        self.local.ecrire(INSCRITE, &b).map_err(|e| e.to_string())
    }

    fn mon_nom_ici(&self) -> String {
        let r = self.registre.lire();
        r.and_then(|r| Some(r.numero(self.numero(&r)?)?.nom.to_string()))
            .or_else(|| self.nom_d_hote().ok().map(|n| n.to_string()))
            .unwrap_or_default()
    }

    /// Appelé à chaque tour de veille ; travaille à côté, un tour à la fois.
    pub(super) fn suivre_maj(&self, chef: bool) {
        let mut c = verrou(&self.conduite);
        let trop_tot = c.tour.is_some_and(|t| t.elapsed() < delais().tour);
        if c.tourne || trop_tot {
            return;
        }
        let Some(moi) = self.moi.upgrade() else {
            return;
        };
        if !chef {
            c.dits.clear();
            c.ordonnee = None;
        }
        (c.tourne, c.tour) = (true, Some(Instant::now()));
        drop(c);
        tokio::spawn(async move {
            let r = async {
                moi.inscrire_fin().await?;
                if chef { moi.conduire().await } else { Ok(()) }
            };
            if let Err(e) = r.await {
                ruche_journal::detail!("mises à jour : {e}");
            }
            verrou(&moi.conduite).tourne = false;
        });
    }

    async fn conduire(&self) -> Result<(), String> {
        let d = delais();
        let moi = version(VERSION).ok_or("version illisible")?;
        let r = self.registre.lire().ok_or("pas de cluster")?;
        let v = self.state.vue().map_err(|e| e.to_string())?;
        let m = verrou(&self.marche).clone().ok_or("lien arrêté")?;
        if !matches!(v.forme, Forme::Cluster { .. }) {
            return Ok(());
        }
        let mut autres = self.autres(&r, &v);
        if autres.iter().all(|a| a.version.is_some_and(|v| v >= moi)) {
            let mut c = verrou(&self.conduite);
            c.dits.clear();
            c.ordonnee = None;
            return Ok(());
        }

        let corps = serde_json::to_vec(&self.consigne()).map_err(|e| e.to_string())?;
        let demandes = autres.iter().filter(|a| a.reliee).map(|a| {
            let (lien, corps, id) = (m.lien.clone(), corps.clone(), a.id);
            async move {
                let r = lien.appeler(id, ETAT, corps, APPEL).await;
                (id, r.ok().and_then(|b| serde_json::from_slice(&b).ok()))
            }
        });
        let demandes: Vec<(u64, Option<Etat>)> = futures::future::join_all(demandes).await;
        for (id, etat) in demandes {
            let Some(a) = autres.iter_mut().find(|a| a.id == id) else {
                continue;
            };
            if let Some(e) = etat.as_ref().filter(|_| !a.temoin) {
                self.suivre_consigne(&e.consigne).await?;
            }
            a.etat = etat;
        }

        let marche = self.demarre.elapsed();
        let recul = d.recul.checked_sub(marche).filter(|d| !d.is_zero());
        let ordonnee = {
            let mut c = verrou(&self.conduite);
            // Revenue, à jour, installée pour de bon et copie juste.
            if let Some((id, _)) = c.ordonnee
                && autres.iter().any(|a| {
                    let finie = a.etat.as_ref().is_some_and(|e| {
                        !e.occupee && e.suivi.as_ref().is_none_or(|s| s.phase == Phase::Faite)
                    });
                    a.id == id && a.saine && finie && a.version.is_some_and(|v| v >= moi)
                })
            {
                c.ordonnee = None;
            }
            c.ordonnee.map(|(id, t)| (id, t.elapsed() > d.retour))
        };
        let consigne = self.consigne();
        let (suite, dits) = suite(moi, recul, &autres, &consigne, ordonnee);
        verrou(&self.conduite).dits = dits;
        match suite {
            Suite::Attendre => Ok(()),
            Suite::Arreter(raison) => {
                ruche_journal::error!(
                    "mises à jour arrêtées : {raison}. Une fois corrigé : \
                     `sudo ruche update --reprendre`"
                );
                self.inscrire_maj(
                    "maj-arret",
                    VERSION,
                    &self.mon_nom_ici(),
                    Outcome::Refus,
                    Some(&raison),
                )
                .await?;
                self.trancher(Consigne::neuve(true, Some(raison))).await
            }
            Suite::Ordonner(id) => {
                let nom = autres.iter().find(|a| a.id == id).map(|a| a.nom.clone());
                let nom = nom.unwrap_or_default();
                let r = self.ordonner(&m.lien, id, moi, d.fiche).await;
                let dit = match &r {
                    Ok(()) => {
                        ruche_journal::info!("{nom} passe à la {VERSION}");
                        format!("passe à la {VERSION}")
                    }
                    Err(e) => format!("ne passe pas à la {VERSION} : {e}"),
                };
                verrou(&self.conduite).dits.insert(id, dit);
                r
            }
        }
    }

    async fn ordonner(
        &self,
        lien: &ruche_lien::Lien,
        id: u64,
        moi: Version,
        attente: Duration,
    ) -> Result<(), String> {
        let connu = verrou(&self.conduite).paquet.clone();
        let paquet = match connu {
            Some(p) => p,
            None => {
                let essai = verrou(&self.conduite).cherche;
                if essai.is_some_and(|t| t.elapsed() < attente) {
                    return Err("sa fiche signée n'a pas pu être téléchargée".into());
                }
                verrou(&self.conduite).cherche = Some(Instant::now());
                let web = Puller::new().map_err(|e| e.to_string())?;
                let p = Arc::new(Paquet::trouver(&web, moi).await?);
                verrou(&self.conduite).paquet = Some(p.clone());
                p
            }
        };
        let corps = serde_json::to_vec(&*paquet).map_err(|e| e.to_string())?;
        // Noté avant : sans réponse, elle a peut-être obéi.
        verrou(&self.conduite).ordonnee = Some((id, Instant::now()));
        lien.appeler(id, ORDRE, corps, APPEL)
            .await
            .map(drop)
            .map_err(|e| {
                if !matches!(e, ruche_lien::LienError::SansReponse) {
                    verrou(&self.conduite).ordonnee = None;
                }
                e.to_string()
            })
    }

    fn autres(&self, r: &Registre, v: &Vue) -> Vec<Autre> {
        let soucis = verrou(&self.soucis).clone();
        let vues = self.vues();
        r.ordre
            .iter()
            .filter(|id| **id != v.id)
            .filter_map(|id| r.numero(*id))
            .map(|n| {
                let vue = vues.iter().find(|x| x.nom == n.nom.as_str());
                let reliee = vue.is_some_and(|x| x.presente);
                Autre {
                    id: n.id,
                    nom: n.nom.to_string(),
                    temoin: n.role == Role::Temoin,
                    vote: v.votants.contains(&n.id),
                    reliee,
                    saine: reliee && suit(v, n.id) && !soucis.contains_key(&n.id),
                    version: vue.and_then(|x| x.version.as_deref()).and_then(version),
                    etat: None,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEUVE: Version = (0, 5, 0);
    const VIEILLE: Version = (0, 4, 1);
    const PC: u64 = 2;
    const VPS: u64 = 3;

    fn autre(id: u64, version: Version) -> Autre {
        Autre {
            id,
            nom: if id == PC { "pc" } else { "ionos" }.into(),
            temoin: id == VPS,
            vote: true,
            reliee: true,
            saine: true,
            version: Some(version),
            etat: Some(Etat::default()),
        }
    }

    fn faire(a: &[Autre]) -> (Suite, BTreeMap<u64, String>) {
        suite(NEUVE, None, a, &Consigne::default(), None)
    }

    #[test]
    fn witness_then_the_rest_one_at_a_time() {
        let (s, d) = faire(&[autre(PC, VIEILLE), autre(VPS, VIEILLE)]);
        assert_eq!(s, Suite::Ordonner(VPS));
        assert_eq!(d[&PC], "passera à la 0.5.0 après les autres");
        let (s, _) = faire(&[autre(PC, VIEILLE), autre(VPS, NEUVE)]);
        assert_eq!(s, Suite::Ordonner(PC));
        let (s, d) = faire(&[autre(PC, NEUVE), autre(VPS, NEUVE)]);
        assert_eq!((s, d.len()), (Suite::Attendre, 0));
        // Plus récente que le maître : elle ne redescend pas.
        let (s, _) = faire(&[autre(PC, (0, 6, 0)), autre(VPS, NEUVE)]);
        assert_eq!(s, Suite::Attendre);
    }

    #[test]
    fn waits_for_the_one_in_progress() {
        let mut vps = autre(VPS, VIEILLE);
        let tous = [autre(PC, VIEILLE), vps.clone()];
        let c = Consigne::default();
        let (s, d) = suite(NEUVE, None, &tous, &c, Some((VPS, false)));
        assert_eq!(s, Suite::Attendre);
        assert_eq!(d[&VPS], "passe à la 0.5.0");
        // Un nouveau maître n'a rien ordonné, mais elle le lui dit.
        vps.etat = Some(Etat {
            occupee: true,
            ..Etat::default()
        });
        assert_eq!(faire(&[autre(PC, VIEILLE), vps]).0, Suite::Attendre);
    }

    #[test]
    fn delay_after_the_master_itself() {
        let d = Some(Duration::from_secs(541));
        let c = Consigne::default();
        let (s, d) = suite(NEUVE, d, &[autre(PC, NEUVE), autre(VPS, VIEILLE)], &c, None);
        assert_eq!(s, Suite::Attendre);
        assert_eq!(d[&VPS], "passera à la 0.5.0 dans 10 min");
    }

    #[test]
    fn never_loses_the_majority() {
        let mut pc = autre(PC, VIEILLE);
        (pc.reliee, pc.etat) = (false, None);
        let (s, d) = faire(&[pc.clone(), autre(VPS, VIEILLE)]);
        assert_eq!(s, Suite::Attendre);
        assert_eq!(d[&PC], "passera à la 0.5.0 à son retour");
        assert!(d[&VPS].contains("quand les autres machines seront là"));
        // À deux machines, le maître vote seul : rien à perdre.
        let mut seule = autre(PC, VIEILLE);
        seule.vote = false;
        assert_eq!(faire(&[seule]).0, Suite::Ordonner(PC));
    }

    #[test]
    fn one_failure_stops_everything() {
        let mut vps = autre(VPS, VIEILLE);
        vps.etat = Some(Etat {
            suivi: Some(Suivi {
                version: NEUVE,
                phase: Phase::Echec("Ruche ne répond pas".into()),
                quand: 0,
            }),
            ..Etat::default()
        });
        let tous = [autre(PC, VIEILLE), vps.clone()];
        let arret = Suite::Arreter("ionos : Ruche ne répond pas".into());
        assert_eq!(faire(&tous).0, arret);
        let c = Consigne::neuve(true, Some("ionos : Ruche ne répond pas".into()));
        let (s, d) = suite(NEUVE, None, &tous, &c, None);
        assert_eq!(s, Suite::Attendre);
        assert!(d[&PC].starts_with("mises à jour arrêtées : ionos"));
        assert!(d[&VPS].contains("échouée"));
        // Jamais revenue.
        let c = Consigne::default();
        let tous = [autre(PC, VIEILLE), autre(VPS, VIEILLE)];
        let (s, _) = suite(NEUVE, None, &tous, &c, Some((VPS, true)));
        assert!(matches!(s, Suite::Arreter(_)));
        // L'échec d'une autre version ne compte plus.
        if let Some(s) = vps.etat.as_mut().and_then(|e| e.suivi.as_mut()) {
            s.version = VIEILLE;
        }
        assert_eq!(faire(&[autre(PC, NEUVE), vps]).0, Suite::Ordonner(VPS));
    }

    #[test]
    fn those_that_cannot_follow_are_skipped() {
        let mut vps = autre(VPS, VIEILLE);
        vps.etat = Some(Etat {
            empechee: Some("elle est verrouillée".into()),
            ..Etat::default()
        });
        let (s, d) = faire(&[autre(PC, VIEILLE), vps.clone()]);
        assert_eq!(s, Suite::Ordonner(PC));
        assert_eq!(
            d[&VPS],
            "elle est verrouillée : lancez-y `sudo ruche update`"
        );
        vps.etat = None;
        assert!(faire(&[vps]).1[&VPS].starts_with("trop ancienne"));
    }

    /// Une copie en cours : son tour attend, les autres passent. Un maître plus ancien ne
    /// l'ordonne pas non plus.
    #[test]
    fn copy_in_progress_is_not_cut() {
        let mut vps = autre(VPS, VIEILLE);
        vps.etat = Some(Etat {
            attend: Some("une copie".into()),
            empechee: Some("une copie est en cours".into()),
            ..Etat::default()
        });
        let (s, d) = faire(&[autre(PC, VIEILLE), vps.clone()]);
        assert_eq!(s, Suite::Ordonner(PC));
        assert_eq!(d[&VPS], "passera à la 0.5.0 à la fin d'une copie en cours");
        // Ce que lit un maître d'avant, et ce que répond une machine d'avant.
        let mut ancien = serde_json::to_value(&vps.etat).unwrap();
        ancien.as_object_mut().unwrap().remove("attend");
        vps.etat = serde_json::from_value(ancien).unwrap();
        assert_eq!(faire(&[vps]).0, Suite::Attendre);
    }

    /// L'attente est bornée, même si des copies se suivent sans fin.
    #[test]
    fn endless_copies_delay_an_update_six_hours_at_most() {
        let t = Instant::now();
        let min = |n: u64| t + Duration::from_secs(n * 60);
        let mut c = None;
        for n in 0..360 {
            assert!(retarde(&mut c, true, min(n)), "{n}");
        }
        assert!(!retarde(&mut c, true, min(360)));
        // Finie, ou plus personne n'a demandé : le compte repart.
        assert!(!retarde(&mut c, false, min(361)));
        assert!(retarde(&mut c, true, min(362)));
        assert!(retarde(&mut c, true, min(3000)));
    }

    #[tokio::test(start_paused = true)]
    async fn install_waits_for_the_copy_but_not_for_ever() {
        let debut = Instant::now();
        let fin = Duration::from_secs(60);
        let copie = || (debut.elapsed() < fin).then_some("copie");
        assert_eq!(finir_d_abord(copie, COPIE_ORDRE).await, None);
        assert_eq!(debut.elapsed(), fin);
        let sans_fin = finir_d_abord(|| Some("copie"), COPIE_ORDRE).await;
        assert_eq!(sans_fin, Some("copie"));
        assert_eq!(debut.elapsed(), fin + COPIE_ORDRE);
    }

    #[test]
    fn suspended_by_hand() {
        let c = Consigne::neuve(true, None);
        let (s, d) = suite(NEUVE, None, &[autre(VPS, VIEILLE)], &c, None);
        assert_eq!(s, Suite::Attendre);
        assert_eq!(d[&VPS], "mises à jour suspendues");
    }
}
