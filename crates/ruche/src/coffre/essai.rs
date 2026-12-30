//! Essais de restauration : une copie jamais relue ne vaut peut-être rien.
//!
//! Une fois par semaine, la dernière copie de chaque base est rechargée dans une instance
//! à part, sans réseau, sur des volumes neufs, puis exportée à nouveau et comparée. C'est
//! le chemin de `ruche restaurer` ([`Coffre::recharger`]), sans l'échange : le service et
//! ses volumes ne sont jamais touchés. Ce qu'un démon tué laisse est balayé comme pour une
//! restauration, au démarrage.
//!
//! Pour un service copié par ses fichiers, une part en est récupérée de chacun de ses
//! disques et comparée ([`Coffre::essayer_fichiers`]) ; la nuit répare ce qui est abîmé
//! ([`super::relecture`]). Un seul calendrier pour les deux.
//!
//! Un service à la fois. Copies, restaurations et arrêt de Ruche passent devant : l'essai
//! s'arrête, rend tout, et reprend plus tard ; la relecture de nuit, elle, le laisse passer.
//! Le moment dépend du nom du service ; manqué, il se rattrape. Les résultats restent dans
//! l'état propre à cette machine. Un projet entier s'essaie à la demande : [`super::projet`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{Porteur, Restauration, Sealer, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_coffre::Instantane;
use ruche_config::{Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, human};
use ruche_debug::trame::Trame;
use ruche_state::{Local, NamespaceFilter, Placement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};

use super::Echec;
use super::banc::est_sans_image;
use super::estimation::Mesurees;
use super::etat::secondes;
use super::horaire::{Horloge, RETOUR, change};
use super::relecture::EssaiFichiers;
use super::reprise::{self, Lieux, nom};
use super::restaurer::{
    Choisie, Coupure, Depuis, Mesure, Ou, Poste, Rechargee, Recontrole, choisir, coupee, derniere,
    est_un_export,
};
use super::service::{Coffre, cle_objet, destinations, rien};

/// Début des clés dans l'état local, suivi de `projet/service`.
const PREFIXE: &str = "coffre/essai/";
/// Essais gardés par service.
const GARDES: usize = 10;
const JOUR: i64 = 24 * 3600;
const SEMAINE: i64 = 7 * JOUR;
/// Sans essai depuis ce temps, c'est un avertissement.
const SANS_ESSAI: i64 = 2 * SEMAINE;
/// Attente après chaque report, en secondes ; la dernière se répète.
const ATTENTES: [i64; 5] = [3600, 2 * 3600, 4 * 3600, 8 * 3600, JOUR];
/// Une copie prévue avant ce temps passe d'abord ; plus si l'essai dure plus.
const AVANT_COPIE: i64 = 15 * 60;
const AVANT_COPIE_MAX: i64 = 3600;
/// Reports à cause d'une copie prochaine, avant d'essayer quand même : elle le coupera.
const POLI: usize = 3;
/// Un dixième de la mémoire de la machine doit rester libre.
const MEMOIRE: u64 = 10;
/// De même pour le disque des volumes, sans dépasser cette taille.
const DISQUE: u64 = 10;
const DISQUE_MAX: u64 = 20 << 30;
/// Entre deux regards sur la mémoire et le disque pendant un essai.
const REGARD: Duration = Duration::from_secs(2);
/// Temps laissé à un essai coupé pour tout rendre, avant une restauration.
const RENDRE: Duration = Duration::from_secs(60);

const MEMOIRE_PRISE: &str = "il ne resterait pas 10 % de la mémoire libre";
const DISQUE_PRIS: &str =
    "il ne resterait pas assez de place libre sur le disque pour les services";
const PAS_FINI: &str = "il n'était pas fini après 24 h";
const TOMBE: &str = "Ruche s'est arrêté pendant l'essai précédent";
const PASSE_AVANT: &str = "une copie ou une restauration passe avant";

/// Ce qu'un essai a donné.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resultat {
    /// Rechargée, elle a donné le même export.
    Identique,
    /// Rechargée, mais son export n'est plus le même. Aucune donnée : des nombres.
    Different {
        /// Dans la copie.
        avant: Mesure,
        /// Une fois rechargée.
        apres: Mesure,
    },
    /// Rechargée, mais son export change à chaque fois : rien à en conclure.
    Incomparable {
        /// Dans la copie.
        avant: Mesure,
        /// Une fois rechargée.
        apres: Mesure,
    },
    /// La copie ne se recharge pas.
    Echec(String),
    /// Pas essayée : la machine n'avait pas la place, ou autre chose passait avant.
    Reporte(String),
}

/// Un essai.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Essai {
    /// `projet/service`.
    pub service: String,
    /// Disque lu ; vide si aucun ne l'a été.
    pub disque: String,
    /// Numéro de la copie, et son heure en secondes Unix ; vide s'il n'y en a pas eu.
    pub copie: String,
    pub prise: u64,
    /// Début de l'essai, en secondes Unix.
    pub a: i64,
    /// Durée, de la lecture de la copie à l'arrêt de l'instance à part.
    pub duree: Duration,
    /// Taille de la copie.
    pub octets: u64,
    pub resultat: Resultat,
    /// Pourquoi une différence n'en est pas une.
    pub explique: Option<String>,
}

impl Resultat {
    fn ecart(&self) -> Option<String> {
        let (Resultat::Different { avant, apres } | Resultat::Incomparable { avant, apres }) = self
        else {
            return None;
        };
        let lignes = match (avant.lignes, apres.lignes) {
            (a, b) if a == b => format!("{a} lignes des deux côtés, pas toutes les mêmes"),
            (a, b) => format!("{a} lignes dans la copie, {b} une fois rechargée"),
        };
        Some(match avant.octets == apres.octets {
            true => lignes,
            false => format!(
                "{lignes} ({} puis {})",
                human(avant.octets),
                human(apres.octets)
            ),
        })
    }
}

impl Essai {
    fn reporte(service: &str, a: i64, raison: impl Into<String>) -> Self {
        Essai {
            service: service.to_owned(),
            disque: String::new(),
            copie: String::new(),
            prise: 0,
            a,
            duree: Duration::ZERO,
            octets: 0,
            resultat: Resultat::Reporte(raison.into()),
            explique: None,
        }
    }

    fn est_reporte(&self) -> bool {
        matches!(self.resultat, Resultat::Reporte(_))
    }

    fn est_incomparable(&self) -> bool {
        matches!(self.resultat, Resultat::Incomparable { .. })
    }

    /// Vrai si la copie ne vaut peut-être rien.
    fn mauvais(&self) -> bool {
        match self.resultat {
            Resultat::Identique | Resultat::Incomparable { .. } | Resultat::Reporte(_) => false,
            Resultat::Different { .. } => self.explique.is_none(),
            Resultat::Echec(_) => true,
        }
    }

    /// Ce qui ne va pas, en clair.
    fn raison(&self) -> Option<String> {
        match &self.resultat {
            Resultat::Identique => None,
            Resultat::Different { .. } => match &self.explique {
                Some(e) => Some(e.clone()),
                None => self.resultat.ecart(),
            },
            Resultat::Incomparable { .. } => {
                let dits = [self.explique.clone(), self.resultat.ecart()];
                Some(dits.into_iter().flatten().collect::<Vec<_>>().join(" ; "))
            }
            Resultat::Echec(e) | Resultat::Reporte(e) => Some(e.clone()),
        }
    }

    /// Pour l'API.
    pub(super) fn json(&self) -> Value {
        json!({
            "service": self.service,
            "disque": self.disque,
            "copie": self.copie,
            "prise": self.prise,
            "a": self.a,
            "secondes": self.duree.as_secs_f64(),
            "octets": self.octets,
            "resultat": match self.resultat {
                Resultat::Identique => "identique",
                Resultat::Different { .. } => "different",
                Resultat::Incomparable { .. } => "incomparable",
                Resultat::Echec(_) => "echec",
                Resultat::Reporte(_) => "reporte",
            },
            "raison": self.raison(),
            "mauvais": self.mauvais(),
        })
    }
}

/// Les essais d'un service, du plus ancien au plus récent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Histoire {
    /// Dernier essai mené au bout ; ou quand le service a été vu, s'il est neuf ici.
    compte: i64,
    /// Il n'avait plus de copie à essayer sur cette machine.
    hors: bool,
    /// Reporté : pas avant cette heure.
    encore: Option<i64>,
    /// Reports de suite.
    fois: usize,
    /// Un essai du calendrier est en cours. Encore vrai au départ : Ruche est tombé.
    #[serde(default)]
    commence: bool,
    /// Ses fichiers sont réparés : à essayer de nouveau.
    #[serde(default)]
    refaire: bool,
    essais: Vec<Essai>,
    /// Ce que ses restaurations et ses essais ont pris de temps.
    #[serde(default)]
    mesures: Mesurees,
}

impl Histoire {
    /// Un essai est allé au bout.
    fn faire(&mut self, maintenant: i64) {
        self.compte = maintenant;
        self.encore = None;
        self.fois = 0;
        self.commence = false;
        self.refaire = false;
    }

    /// L'essai du moment que cette heure fixe reste à faire.
    fn du(&self, maintenant: i64, service: &str) -> bool {
        self.refaire || self.compte < moment(service, maintenant)
    }

    fn noter(&mut self, e: Essai, maintenant: i64) {
        if e.est_reporte() {
            let attente = match &e.resultat {
                Resultat::Reporte(r) if r == PAS_FINI => JOUR,
                _ => ATTENTES[self.fois.min(ATTENTES.len() - 1)],
            };
            self.encore = Some(maintenant + attente);
            self.fois += 1;
            self.commence = false;
            // Une suite de reports n'en laisse qu'un.
            if self.essais.last().is_some_and(Essai::est_reporte) {
                self.essais.pop();
            }
        } else {
            self.faire(maintenant);
        }
        self.essais.push(e);
        if self.essais.len() > GARDES {
            // Un vieux report n'apprend rien ; « non comparable », pas grand-chose.
            let vieux = |f: fn(&Essai) -> bool| self.essais[..GARDES].iter().position(f);
            let i = vieux(Essai::est_reporte).or(vieux(Essai::est_incomparable));
            self.essais.remove(i.unwrap_or(0));
        }
    }

    fn sur(&self, disque: &str) -> Option<&Essai> {
        let mut siens = self.essais.iter().rev();
        siens.find(|e| !e.est_reporte() && e.disque == disque)
    }

    /// Ce qu'on sait de la copie de ce disque. « Non comparable » ne dit pas qu'elle est
    /// bonne : ce qui n'allait pas avant reste dit.
    fn verdict(&self, disque: &str) -> Option<&Essai> {
        let dernier = self.sur(disque)?;
        let siens = self.essais.iter().rev();
        let mut siens = siens.filter(|e| !e.est_reporte() && e.disque == disque);
        let connu = siens.find(|e| !e.est_incomparable());
        let mauvais =
            connu.filter(|e| e.mauvais() && matches!(e.resultat, Resultat::Different { .. }));
        Some(mauvais.unwrap_or(dernier))
    }

    /// Le dernier mené au bout.
    fn dernier(&self) -> Option<&Essai> {
        self.essais.iter().rev().find(|e| !e.est_reporte())
    }

    /// Pourquoi il est reporté, s'il l'est.
    fn report(&self) -> Option<&str> {
        match &self.essais.last()?.resultat {
            Resultat::Reporte(r) => Some(r),
            _ => None,
        }
    }
}

/// Dernier moment de ce service à cette heure : le même chaque semaine, et chacun le sien.
fn moment(service: &str, maintenant: i64) -> i64 {
    let h = ring::digest::digest(&ring::digest::SHA256, service.as_bytes());
    let debut = h.as_ref()[..8].try_into().expect("32 octets");
    let decalage = (u64::from_be_bytes(debut) % SEMAINE.unsigned_abs()).cast_signed();
    maintenant - (maintenant - decalage).rem_euclid(SEMAINE)
}

/// Quand essayer un service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quand {
    /// Depuis cette heure.
    Du(i64),
    /// À cette heure.
    A(i64),
}

/// Une copie ou une restauration a besoin de la machine, tant qu'il existe.
#[derive(Debug)]
pub(super) struct Appel(Arc<watch::Sender<usize>>, Arc<Notify>);

impl Drop for Appel {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
        // Une première copie est peut-être là.
        self.1.notify_one();
    }
}

/// L'autre bout d'une [`Coupure`] d'essai. L'abandonner le coupe.
pub(super) struct Fil {
    annule: watch::Sender<bool>,
    _client: mpsc::Sender<Trame>,
}

/// Ce que les essais partagent avec le reste des copies.
#[derive(Debug)]
pub(super) struct Essais {
    local: Arc<Local>,
    histoires: Mutex<BTreeMap<String, Histoire>>,
    /// Un à la fois.
    tour: tokio::sync::Mutex<()>,
    /// Ce qui passe devant.
    appels: Arc<watch::Sender<usize>>,
    revoir: Arc<Notify>,
}

impl Essais {
    pub(super) fn ouvrir(local: Arc<Local>) -> Self {
        let mut histoires = BTreeMap::new();
        for cle in local.cles(PREFIXE).unwrap_or_default() {
            let lu = local.lire(&cle).ok().flatten().unwrap_or_default();
            // Vide : oubliée.
            if lu.is_empty() {
                continue;
            }
            match serde_json::from_slice(&lu) {
                Ok(h) => {
                    histoires.insert(cle[PREFIXE.len()..].to_owned(), h);
                }
                Err(e) => ruche_journal::warn!("{cle} illisible, ses essais repartent : {e}"),
            }
        }
        Essais {
            local,
            histoires: Mutex::new(histoires),
            tour: tokio::sync::Mutex::default(),
            appels: Arc::default(),
            revoir: Arc::default(),
        }
    }

    /// L'état propre à cette machine, où restent les résultats.
    pub(super) fn local(&self) -> &Local {
        &self.local
    }

    fn table(&self) -> MutexGuard<'_, BTreeMap<String, Histoire>> {
        self.histoires
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lire(&self, service: &str) -> Histoire {
        self.table().get(service).cloned().unwrap_or_default()
    }

    /// Change une histoire, et ne l'écrit que si elle a changé. Le disque peut refuser : la
    /// mémoire suffit jusqu'au prochain départ.
    fn changer<T>(&self, service: &str, neuve: i64, f: impl FnOnce(&mut Histoire) -> T) -> T {
        let mut t = self.table();
        let connue = t.contains_key(service);
        let h = t.entry(service.to_owned()).or_insert_with(|| Histoire {
            compte: neuve,
            ..Histoire::default()
        });
        let avant = h.clone();
        let r = f(h);
        if !connue || *h != avant {
            let octets = serde_json::to_vec(h).expect("sérialisation sans échec");
            self.ecrire(service, &octets);
        }
        r
    }

    /// Retient ce qu'une lecture ou une restauration a pris de temps.
    pub(super) fn mesurer(&self, service: &str, f: impl FnOnce(&mut Mesurees)) {
        let vu = i64::try_from(secondes(SystemTime::now())).unwrap_or(i64::MAX);
        self.changer(service, vu, |h| f(&mut h.mesures));
    }

    /// Ce que prendrait sa restauration, d'après ces mesures.
    pub(super) fn estimer(
        &self,
        service: &str,
        disque: &str,
        octets: u64,
        tot: &[String],
        base: bool,
    ) -> Value {
        self.lire(service).mesures.json(disque, octets, tot, base)
    }

    fn ecrire(&self, service: &str, octets: &[u8]) {
        if let Err(e) = self.local.ecrire(&format!("{PREFIXE}{service}"), octets) {
            ruche_journal::error!("essai de {service} non enregistré : {e}");
        }
    }

    /// Oublie les services effacés, et met à part ceux qui n'ont plus rien à essayer ici :
    /// revenus, ils repartent de zéro.
    fn oublier(&self, tous: &BTreeSet<String>, sujets: &Sujets) {
        let connus: Vec<String> = self.table().keys().cloned().collect();
        for s in connus {
            if !tous.contains(&s) {
                self.table().remove(&s);
                self.ecrire(&s, b"");
            } else if !sujets.contains_key(&s) {
                self.changer(&s, 0, |h| h.hors = true);
            }
        }
    }

    /// Quand essayer ce service.
    fn regarder(&self, service: &str, maintenant: i64) -> Quand {
        self.changer(service, maintenant, |h| {
            // L'heure a reculé : ne pas attendre qu'elle y revienne.
            if std::mem::take(&mut h.hors) || h.compte > maintenant || h.compte == 0 {
                h.compte = maintenant;
            }
            if h.commence {
                h.noter(Essai::reporte(service, maintenant, TOMBE), maintenant);
            }
            h.encore = h.encore.map(|e| e.min(maintenant + JOUR));
            let moment = moment(service, maintenant);
            match h.encore {
                _ if !h.du(maintenant, service) => Quand::A(moment + SEMAINE),
                Some(e) if e > maintenant => Quand::A(e),
                _ => Quand::Du(moment),
            }
        })
    }

    /// Ses fichiers sont réparés : à essayer de nouveau, sans attendre une semaine.
    pub(super) fn refaire(&self, service: &str) {
        self.changer(service, 0, |h| h.refaire = true);
        self.revoir.notify_one();
    }

    /// Vrai si un essai est en cours.
    pub(super) fn en_cours(&self) -> bool {
        self.tour.try_lock().is_err()
    }

    /// Fait céder l'essai en cours, et retient les suivants.
    pub(super) fn appeler(&self) -> Appel {
        self.appels.send_modify(|n| *n += 1);
        Appel(self.appels.clone(), self.revoir.clone())
    }

    /// Un à la fois.
    pub(super) fn prendre(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, Echec> {
        let tour = self.tour.try_lock();
        tour.map_err(|_| Echec::new("R1731", "un autre essai est en cours"))
    }

    /// De même, et attend qu'il ait tout rendu.
    pub(super) async fn ecarter(&self) -> Appel {
        let appel = self.appeler();
        let _ = tokio::time::timeout(RENDRE, self.tour.lock()).await;
        appel
    }

    /// Ce que `ruche sauvegarde` montre d'un service.
    pub(super) fn montrer(
        &self,
        service: &str,
        sujet: &Sujet,
        fichiers: &Fichiers,
        maintenant: i64,
    ) -> Value {
        let h = self.lire(service);
        let disques = &sujet.disques;
        if !sujet.base {
            let siens = disques.iter().filter_map(|d| {
                let e = fichiers.get(d.as_str())?.get(service)?;
                Some((d, e))
            });
            // De même : le mauvais d'abord, puis le dernier.
            let dernier = siens.max_by_key(|(_, e)| (e.differents > 0, e.fait));
            let mut v = match dernier {
                Some((d, e)) => fichiers_json(d.as_str(), e),
                None => jamais(service, maintenant),
            };
            v["reporte"] = json!(h.report());
            return v;
        }
        // Un disque dont la copie est mauvaise ne se cache pas derrière un autre.
        let mauvais = disques.iter().filter_map(|d| h.verdict(d.as_str()));
        let mauvais = mauvais.filter(|e| e.mauvais()).max_by_key(|e| e.a);
        let mut v = match mauvais.or(h.dernier()) {
            Some(e) => e.json(),
            None => jamais(service, maintenant),
        };
        v["reporte"] = json!(h.report());
        v
    }

    /// Ce qui ne va pas, pour [`super::bilan`].
    pub(super) fn soucis(&self, sujets: &Sujets, verrouille: bool, maintenant: i64) -> Soucis {
        let mut s = Soucis::default();
        for (service, sujet) in sujets {
            let h = self.lire(service);
            // Des fichiers abîmés sont dits, et réparés, par la relecture de nuit.
            for d in sujet.disques.iter().filter(|_| sujet.base) {
                let Some(e) = h.verdict(d.as_str()).filter(|e| e.mauvais()) else {
                    continue;
                };
                let raison = e.raison().unwrap_or_default();
                // Rien n'a pu en être lu : aucune date à donner.
                let detail = match e.prise {
                    0 => raison,
                    t => format!("copie du {} : {raison}", ruche_core::utc(t * 1000)),
                };
                let un = (service.clone(), d.to_string(), detail);
                match e.resultat {
                    Resultat::Echec(_) => s.echecs.push(un),
                    _ => s.differents.push(un),
                }
            }
            let raison = match h.report() {
                _ if verrouille => "Ruche est verrouillé",
                Some(r) => r,
                // Une machine éteinte longtemps le rattrape à son retour.
                None => continue,
            };
            if !h.hors && h.compte > 0 && maintenant - h.compte >= SANS_ESSAI {
                s.sans.push(format!("{service} ({raison})"));
            }
        }
        s
    }
}

/// Ce qui ne va pas dans les essais.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Soucis {
    /// Service, disque, et ce qui s'est passé.
    pub(super) echecs: Vec<(String, String, String)>,
    pub(super) differents: Vec<(String, String, String)>,
    /// Services sans essai depuis deux semaines, et pourquoi.
    pub(super) sans: Vec<String>,
}

/// Un service dont les copies s'essaient d'ici.
#[derive(Debug)]
pub(super) struct Sujet {
    pub(super) cle: ObjectKey,
    /// Disques qui en ont une copie.
    pub(super) disques: Vec<Name>,
    /// Une base, à recharger ; sinon, des fichiers à comparer.
    pub(super) base: bool,
}

/// Tous, par `projet/service`.
pub(super) type Sujets = BTreeMap<String, Sujet>;

/// Derniers essais des fichiers, par disque puis par service.
type Fichiers = BTreeMap<String, BTreeMap<String, EssaiFichiers>>;

fn jamais(service: &str, maintenant: i64) -> Value {
    json!({
        "resultat": "jamais",
        "prochain": moment(service, maintenant) + SEMAINE,
    })
}

fn fichiers_json(disque: &str, e: &EssaiFichiers) -> Value {
    json!({
        "resultat": "fichiers",
        "disque": disque,
        "copie": e.copie,
        "prise": e.date,
        "a": e.fait,
        "fichiers": e.fichiers,
        "octets": e.octets,
        "sur": e.sur,
        "differents": e.differents,
        "mauvais": e.differents > 0,
    })
}

/// Vrai si un autre disque peut servir à la place.
fn absent(e: &Echec) -> bool {
    let codes = [
        "R1703", "R1720", "R1721", "R1740", "R1742", "R1743", "R1745",
    ];
    codes.contains(&e.code.as_str())
}

/// Le verdict d'un essai mené au bout.
fn juger(r: Rechargee) -> (Resultat, Option<String>) {
    let (apres, encore) = match r.controle {
        Recontrole::Fait { apres, encore } => (apres, encore),
        Recontrole::Rate(e) => return (Resultat::Echec(e.to_string()), None),
        Recontrole::Sans => {
            return (
                Resultat::Echec("le service n'a plus d'`export`".into()),
                None,
            );
        }
    };
    let avant = r.avant;
    if apres.pareille(&avant) {
        return (Resultat::Identique, None);
    }
    if apres.memes_lignes(&avant) {
        let explique = "les mêmes lignes, dans un autre ordre".into();
        return (Resultat::Different { avant, apres }, Some(explique));
    }
    if encore.is_some_and(|e| !e.pareille(&apres) && dans_le_bruit(&avant, &apres, &e)) {
        let explique = "son export change à chaque fois, même sans rien toucher : impossible de dire si tout y est".into();
        return (Resultat::Incomparable { avant, apres }, Some(explique));
    }
    (Resultat::Different { avant, apres }, None)
}

/// Vrai si la copie ne s'écarte pas plus de la base rechargée que deux exports de suite de
/// celle-ci entre eux. Ceux-ci ne montrent qu'un hasard parmi d'autres, d'où le facteur ; et
/// une date n'a pas toujours la même longueur.
fn dans_le_bruit(avant: &Mesure, apres: &Mesure, encore: &Mesure) -> bool {
    let lignes = apres.lignes.abs_diff(encore.lignes);
    let octets = apres.octets.abs_diff(encore.octets);
    avant.lignes.abs_diff(apres.lignes) <= 4 * lignes
        && avant.octets.abs_diff(apres.octets) <= 4 * octets + 64 + avant.octets / 100
}

impl Coffre {
    /// Les services d'ici dont une copie déjà écrite s'essaie : les bases, avec un `export` et
    /// un `[load]`, et ceux copiés par leurs fichiers. `None` : cette machine ne sait pas
    /// encore ce qu'elle fait tourner.
    pub(super) fn sujets(&self) -> Option<Sujets> {
        let mut sujets = Sujets::new();
        let suivis = self.suivis.lire();
        let state = self.state.read();
        let placement = self.state.placement(&state);
        if matches!(placement, Placement::Inconnu) {
            return None;
        }
        for v in state.list(Kind::Service, None) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            let export = s.sauvegarde.as_ref().and_then(|r| r.export.as_ref());
            let base = export.is_some();
            // Un export que rien ne recharge ne se vérifie pas.
            let possible = !base || s.load.is_some() && self.hote.lance();
            if !possible || !placement.lance(&state, s) {
                continue;
            }
            let porteur = Porteur::de(&state, &placement, s);
            if porteur.temoin {
                continue;
            }
            let k = cle_objet(s);
            let service = nom(&k);
            let copie = |d: &Name| {
                let suivi = suivis.get(&service).and_then(|s| s.get(d.as_str()));
                suivi.and_then(derniere).is_some()
            };
            let vers = destinations(&state, &porteur, s).unwrap_or_default();
            let vers: Vec<Name> = vers.into_iter().map(|(d, _)| d).filter(copie).collect();
            if !vers.is_empty() {
                let sujet = Sujet {
                    cle: k,
                    disques: vers,
                    base,
                };
                sujets.insert(service, sujet);
            }
        }
        Some(sujets)
    }

    /// Lance les essais à leur moment, jusqu'à l'arrêt de Ruche. Sans rien à essayer, il
    /// ne se réveille que pour ce qui peut en donner.
    pub async fn suivre_les_essais(&self, horloge: &dyn Horloge, audit: &dyn Trail) {
        let mut objets = self.state.bus().subscribe(NamespaceFilter::All);
        let mut placement = self.state.placement_change();
        let mut cle = self.keyring.watch();
        let mut arret = self.arret.subscribe();
        // Déverrouillé depuis ce moment, compté depuis le départ de Ruche.
        let mut ouvert: Option<Duration> = None;
        while !*arret.borrow_and_update() {
            cle.borrow_and_update();
            placement.borrow_and_update();
            let maintenant = horloge.maintenant();
            let (mut du, mut reveil): (Option<(i64, Sujet)>, Option<i64>) = (None, None);
            // Sans placement, rien n'est prévu ni oublié : son annonce réveille.
            if let Some(sujets) = self.sujets() {
                self.essais.oublier(&self.services_connus(), &sujets);
                let copie = |s: &str| sujets.get(s).is_some_and(|s| !s.base);
                self.relectures.oublier_essais(copie);
                for (service, sujet) in sujets {
                    match self.essais.regarder(&service, maintenant) {
                        Quand::Du(t) if du.as_ref().is_none_or(|(d, _)| t < *d) => {
                            du = Some((t, sujet));
                        }
                        Quand::Du(_) => {}
                        Quand::A(t) => reveil = Some(reveil.map_or(t, |r| r.min(t))),
                    }
                }
            }
            ouvert = match self.keyring.is_locked() {
                true => None,
                false => ouvert.or_else(|| Some(horloge.ecoule())),
            };
            let reste = ouvert.map(|o| RETOUR.saturating_sub(horloge.ecoule().saturating_sub(o)));
            if let Some((_, s)) = du.as_ref().filter(|_| reste == Some(Duration::ZERO)) {
                self.essai_du(s, horloge, audit).await;
                continue;
            }
            let attendre = async {
                match reste {
                    _ if du.is_none() => horloge.jusqu_a(reveil).await,
                    Some(r) => horloge.pendant(r).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = attendre => {}
                () = change(&mut objets) => {}
                () = self.essais.revoir.notified() => {}
                _ = placement.changed() => {}
                _ = cle.changed() => {}
                _ = arret.changed() => {}
            }
        }
    }

    fn services_connus(&self) -> BTreeSet<String> {
        let state = self.state.read();
        let tous = state.list(Kind::Service, None).into_iter();
        tous.map(|v| nom(&v.value.key())).collect()
    }

    /// Un essai dont le moment est venu, au nom de Ruche ; ou son report.
    async fn essai_du(&self, sujet: &Sujet, horloge: &dyn Horloge, audit: &dyn Trail) {
        let k = &sujet.cle;
        let service = nom(k);
        let maintenant = horloge.maintenant();
        let h = self.essais.lire(&service);
        if h.fois < POLI
            && let Some(apres) = self.copie_proche(&h, maintenant)
        {
            let e = Essai::reporte(&service, maintenant, "une copie part bientôt");
            self.essais.changer(&service, maintenant, |h| {
                h.noter(e, maintenant);
                h.encore = Some(apres);
            });
            return;
        }
        let reporter = |raison: String| {
            ruche_journal::info!("{service} : essai de restauration reporté : {raison}");
            // Il a peut-être duré des heures : l'attente commence maintenant.
            let fin = horloge.maintenant();
            let e = Essai::reporte(&service, maintenant, raison);
            self.essais.changer(&service, fin, |h| h.noter(e, fin));
        };
        let limite = match sujet.base {
            true => self.service(k).map_or(0, |s| s.resources.memory.0),
            false => 0,
        };
        if let Some(raison) = self.empechement(limite, sujet.base) {
            return reporter(raison.into());
        }
        let entree = AuditEntry {
            at: SystemTime::now(),
            actor: "ruche".into(),
            action: "sauvegarde-essayer".into(),
            target: k.to_string(),
            outcome: Outcome::Ok,
            details: Some(json!({ "horaire": true })),
        };
        if let Err(e) = audit.commit(entree).await {
            return reporter(format!("il n'a pas pu être inscrit dans l'audit : {e}"));
        }
        // S'il fait tomber la machine, il ne recommence pas dès son retour.
        self.essais
            .changer(&service, maintenant, |h| h.commence = true);
        let pourquoi = if sujet.base {
            let r = self.essayer_base(k, None, maintenant).await;
            r.map_or_else(|e| Some(e.texte), |e| e.raison())
        } else {
            // Coupé en route, il ne reprend que ce qui n'a pas été essayé cette semaine.
            let debut = moment(&service, maintenant);
            let r = self.comparer_fichiers(k, None, Some(debut), maintenant);
            r.await.err().map(|e| e.texte)
        };
        // Seul ce qui a été mené au bout est déjà noté. Le reste attend, quelle qu'en soit la
        // raison : sinon, il recommencerait aussitôt, sans fin.
        let h = self.essais.lire(&service);
        if h.commence || h.du(maintenant, &service) {
            reporter(pourquoi.unwrap_or_else(|| "il n'a rien donné".into()));
        }
    }

    /// Heure après laquelle essayer, si une copie part avant la fin probable de l'essai.
    fn copie_proche(&self, h: &Histoire, maintenant: i64) -> Option<i64> {
        let prochaine = self.horaires.prochaine()?;
        let dure = h.dernier().map_or(0, |e| e.duree.as_secs());
        let dure = i64::try_from(dure + dure / 2).unwrap_or(i64::MAX);
        let marge = dure.clamp(AVANT_COPIE, AVANT_COPIE_MAX);
        (prochaine <= maintenant + marge).then(|| prochaine.max(maintenant) + AVANT_COPIE)
    }

    /// Pourquoi un essai qui prend au plus cette mémoire ne peut pas commencer. `ecrit` : il lui
    /// faut des volumes neufs.
    pub(super) fn empechement(&self, limite: u64, ecrit: bool) -> Option<&'static str> {
        if *self.essais.appels.borrow() > 0 || !self.reprises.aucune() {
            return Some(PASSE_AVANT);
        }
        if self.a_venir() > 0 {
            return Some("une restauration n'a pas fini de rendre ses fichiers");
        }
        self.a_l_etroit(limite, ecrit)
    }

    /// Ce qui manquerait aux services, `memoire` prise.
    fn a_l_etroit(&self, memoire: u64, ecrit: bool) -> Option<&'static str> {
        if self.memoire_basse(memoire) {
            return Some(MEMOIRE_PRISE);
        }
        if !ecrit {
            return None;
        }
        let (libre, _) = self.hote.disque()?;
        (libre < self.place_gardee()).then_some(DISQUE_PRIS)
    }

    /// Place qu'un essai laisse libre sur le disque des volumes : une base en service qui ne
    /// peut plus écrire s'arrête.
    pub(super) fn place_gardee(&self) -> u64 {
        let taille = self.hote.disque().map_or(0, |(_, t)| t);
        (taille / DISQUE).min(DISQUE_MAX)
    }

    /// Vrai si, `a_prendre` ôté, il resterait moins de 10 % de la mémoire. Une base prend
    /// rarement toute sa limite : pas plus de 10 % de la machine n'est compté d'avance.
    fn memoire_basse(&self, a_prendre: u64) -> bool {
        self.hote.memoire().is_some_and(|(libre, total)| {
            let part = total / MEMOIRE;
            libre < part + a_prendre.min(part)
        })
    }

    /// De même pour plusieurs services qui tournent ensemble : ici, toutes leurs limites
    /// doivent tenir.
    pub(super) fn trop_pour(&self, limites: u64) -> Option<String> {
        let (libre, total) = self.hote.memoire()?;
        let prenable = libre.saturating_sub(total / MEMOIRE);
        (limites > prenable).then(|| {
            format!(
                "ses services peuvent prendre {} de mémoire, il n'y en a que {} à prendre sans gêner le reste",
                human(limites),
                human(prenable)
            )
        })
    }

    /// Attend une raison de céder. `ecrit` : l'essai remplit des volumes neufs.
    pub(super) async fn ceder(&self, ecrit: bool) -> &'static str {
        let mut appels = self.essais.appels.subscribe();
        let etroit = async {
            loop {
                if let Some(raison) = self.a_l_etroit(0, ecrit) {
                    return raison;
                }
                tokio::time::sleep(REGARD).await;
            }
        };
        tokio::select! {
            _ = appels.wait_for(|n| *n > 0) => PASSE_AVANT,
            raison = etroit => raison,
        }
    }

    /// Essaie la dernière copie d'une base, sur le disque essayé il y a le plus longtemps,
    /// ou sur `depuis`. Un report est rendu, mais pas noté. L'erreur : rien à essayer.
    pub(super) async fn essayer_base(
        &self,
        k: &ObjectKey,
        depuis: Option<&Name>,
        maintenant: i64,
    ) -> Result<Essai, Echec> {
        let _en_cours = self.entrer().await?;
        let service = nom(k);
        // Il lit l'état lui-même.
        let sujets = self.sujets().unwrap_or_default();
        let s = self.service(k)?;
        let export = s.sauvegarde.as_ref().and_then(|r| r.export.as_ref());
        if export.is_none() || s.load.is_none() {
            return Err(rien(format!(
                "`{service}` ne s'essaie pas : il faut un `export` dans `[sauvegarde]`, et un `[load]`"
            )));
        }
        let demande = Restauration {
            service: k.clone(),
            copie: None,
            depuis: depuis.cloned(),
            annuler: false,
            renoncer: false,
            avant: None,
        };
        let mut disques = self.ou_chercher(&s, &demande)?;
        if depuis.is_none() {
            let siens = sujets.get(&service).map(|s| s.disques.as_slice());
            disques.retain(|(d, _)| siens.unwrap_or_default().contains(&d.name));
        }
        if disques.is_empty() {
            return Err(Echec::new("R1726", format!("aucune copie de `{service}`")));
        }
        if let Some(raison) = self.empechement(s.resources.memory.0, true) {
            return Ok(Essai::reporte(&service, maintenant, raison));
        }
        let _tour = self.essais.prendre()?;
        let h = self.essais.lire(&service);
        // Le mauvais d'abord : à la demande, quelqu'un vient de le corriger. Au calendrier, une
        // fois sur deux : il ne doit pas cacher les autres.
        let presse = !h.commence || h.dernier().is_none_or(|e| !e.mauvais());
        disques.sort_by_key(|(d, _)| match h.sur(d.name.as_str()) {
            Some(e) => (!(presse && e.mauvais()), e.a),
            None => (true, 0),
        });
        let mut report = None;
        for (disque, _) in disques {
            let depuis = Depuis {
                disque,
                depot: Ou::Ici,
                avant: None,
            };
            let debut = Instant::now();
            let mut vue = None;
            let r = self.essayer_sous(&s, &depuis, &mut vue).await;
            // Sans avoir vu de copie, c'est le disque qui est en cause, sauf R1728 : elle est là,
            // et ne se lit pas.
            let suivant = r.as_ref().is_err_and(|e| {
                let pas_vue = vue.is_none() && e.code != "R1728" && !reporte(e);
                absent(e) || e.code == "R1726" || pas_vue
            });
            let (resultat, explique) = match r {
                Ok(r) => juger(r),
                Err(e) if suivant || reporte(&e) => (Resultat::Reporte(e.texte), None),
                Err(e) => (Resultat::Echec(e.to_string()), None),
            };
            let essai = Essai {
                service: service.clone(),
                disque: depuis.disque.name.to_string(),
                copie: vue.as_ref().map(|i| i.id.to_string()).unwrap_or_default(),
                prise: vue.as_ref().map_or(0, |i| secondes(i.date)),
                a: maintenant,
                duree: debut.elapsed(),
                octets: vue.as_ref().map_or(0, |i| i.octets),
                resultat,
                explique,
            };
            if suivant {
                report.get_or_insert(essai);
                continue;
            }
            if !essai.est_reporte() {
                self.garder_essai(&essai, maintenant);
            }
            return Ok(essai);
        }
        Ok(report.expect("un disque au moins"))
    }

    /// L'essai qu'on demande : une base est rechargée ([`Coffre::essayer_base`]), des fichiers
    /// sont comparés.
    pub(super) async fn essayer_service(
        &self,
        k: &ObjectKey,
        depuis: Option<&Name>,
        maintenant: i64,
    ) -> Result<Value, Echec> {
        let s = self.service(k)?;
        if s.sauvegarde.as_ref().is_some_and(|r| r.export.is_some()) {
            return Ok(self.essayer_base(k, depuis, maintenant).await?.json());
        }
        let service = nom(k);
        if let Some(raison) = self.empechement(0, false) {
            return Ok(Essai::reporte(&service, maintenant, raison).json());
        }
        match self.comparer_fichiers(k, depuis, None, maintenant).await {
            Ok(faits) => Ok(json!({
                "service": service,
                "resultat": "fichiers",
                "mauvais": faits.iter().any(|f| f["mauvais"] == true),
                "disques": faits,
            })),
            Err(e) if reporte(&e) && e.code != "R1726" => {
                Ok(Essai::reporte(&service, maintenant, e.texte).json())
            }
            Err(e) => Err(e),
        }
    }

    /// Compare une part des fichiers d'un service sur chacun de ses disques, ou sur `depuis`.
    /// `apres` : laisse ceux déjà essayés depuis cette heure. L'erreur : rien n'a pu l'être, ou
    /// il a fallu céder la place.
    async fn comparer_fichiers(
        &self,
        k: &ObjectKey,
        depuis: Option<&Name>,
        apres: Option<i64>,
        maintenant: i64,
    ) -> Result<Vec<Value>, Echec> {
        let _en_cours = self.entrer().await?;
        let service = nom(k);
        let sans = || Echec::new("R1726", format!("aucune copie des fichiers de `{service}`"));
        let sujet = self.sujets().unwrap_or_default().remove(&service);
        let sujet = sujet.filter(|s| !s.base).ok_or_else(sans)?;
        let voulu = |d: &Name| depuis.is_none_or(|v| v == d);
        let disques = self.disques_a_nous().into_iter().filter_map(|(_, d)| d);
        let disques: Vec<_> = disques
            .filter(|d| sujet.disques.contains(&d.name) && voulu(&d.name))
            .collect();
        let tot = self.service(k)?.sauvegarde;
        let tot = tot.map(|r| r.demarrer_apres).unwrap_or_default();
        let _tour = self.essais.prendre()?;
        let connus = self.relectures.essais();
        let deja = |d: &str| {
            let e = connus.get(d).and_then(|c| c.get(&service));
            let fait = e.map(|e| i64::try_from(e.fait).unwrap_or(0));
            apres.zip(fait).is_some_and(|(a, f)| f >= a)
        };
        let (mut faits, mut rate) = (vec![], None);
        for d in disques.iter().filter(|d| !deja(d.name.as_str())) {
            let disque = d.name.as_str();
            let (essai, suspects) = match self.essayer_fichiers(d, &service, &tot, maintenant).await
            {
                Ok((e, _)) if e.copie.is_empty() => {
                    rate.get_or_insert_with(sans);
                    continue;
                }
                Ok(r) => r,
                // La copie elle-même ne se lit pas : à soigner, et à dire.
                Err(e) if e.code == "R1728" => {
                    let essai = EssaiFichiers {
                        fait: u64::try_from(maintenant).unwrap_or(0),
                        differents: 1,
                        ..EssaiFichiers::default()
                    };
                    (essai, vec![])
                }
                Err(e) if coupee(&e) => return Err(e),
                Err(e) => {
                    ruche_journal::warn!("{service} : fichiers de « {disque} » pas comparés : {e}");
                    rate.get_or_insert(e);
                    continue;
                }
            };
            if essai.differents > 0 {
                ruche_journal::warn!(
                    "{service} : {} fichier(s) récupéré(s) de « {disque} » ne sont pas ceux que la copie annonce",
                    essai.differents
                );
            }
            faits.push(fichiers_json(disque, &essai));
            let depot = self.depot_soigne(d);
            self.relectures
                .garder_essai(disque, depot, &service, essai, suspects);
        }
        let deja = disques.iter().any(|d| deja(d.name.as_str()));
        if faits.is_empty() && !deja {
            return Err(rate.unwrap_or_else(sans));
        }
        self.essais.changer(&service, maintenant, |h| {
            h.faire(maintenant);
            h.essais.clear();
        });
        self.essais.revoir.notify_one();
        Ok(faits)
    }

    fn garder_essai(&self, e: &Essai, maintenant: i64) {
        let ou = format!("{} : essai de la copie de « {} »", e.service, e.disque);
        match (e.raison(), e.mauvais()) {
            (Some(r), true) => ruche_journal::warn!("{ou} : {r}"),
            (Some(r), false) => ruche_journal::info!("{ou} : rechargée ; {r}"),
            (None, _) => ruche_journal::info!("{ou} : contenu identique"),
        }
        let noter = |h: &mut Histoire| h.noter(e.clone(), maintenant);
        self.essais.changer(&e.service, maintenant, noter);
        self.essais.revoir.notify_one();
    }

    /// Un essai, jusqu'à ce qu'il doive céder.
    async fn essayer_sous(
        &self,
        s: &ServiceSpec,
        depuis: &Depuis,
        vue: &mut Option<Instantane>,
    ) -> Result<Rechargee, Echec> {
        let (mut coupure, fil) = self.coupure();
        let essai = self.essayer_copie(s, depuis, vue, &mut coupure);
        self.sauf_a_ceder(&fil, essai).await
    }

    /// De quoi arrêter un essai.
    pub(super) fn coupure(&self) -> (Coupure, Fil) {
        let (annule, vu) = watch::channel(false);
        // Personne n'écoute, et personne ne s'en va.
        let (client, recu) = mpsc::channel(1);
        let coupure = Coupure {
            arret: self.arret.subscribe(),
            annule: vu,
            recu,
            essai: true,
        };
        let fil = Fil {
            annule,
            _client: client,
        };
        (coupure, fil)
    }

    /// Mène `essai` au bout, ou le coupe par ce fil et dit pourquoi.
    pub(super) async fn sauf_a_ceder<T>(
        &self,
        fil: &Fil,
        essai: impl Future<Output = Result<T, Echec>>,
    ) -> Result<T, Echec> {
        let mut essai = std::pin::pin!(tokio::time::timeout(self.delais.essai, essai));
        let mut pourquoi = None;
        let r = tokio::select! {
            r = &mut essai => r,
            p = self.ceder(true) => {
                pourquoi = Some(p);
                fil.annule.send_replace(true);
                essai.await
            }
        };
        match (r, pourquoi) {
            (Err(_), _) => Err(Echec::new("R1729", PAS_FINI)),
            (Ok(Err(e)), Some(p)) if coupee(&e) => Err(Echec::new(&e.code, p)),
            (Ok(r), _) => r,
        }
    }

    async fn essayer_copie(
        &self,
        s: &ServiceSpec,
        depuis: &Depuis,
        vue: &mut Option<Instantane>,
        coupure: &mut Coupure,
    ) -> Result<Rechargee, Echec> {
        let service = nom(&cle_objet(s));
        let (tx, _) = mpsc::channel(1);
        let poste = Poste(tx);
        // Lu avant : une copie qui finit pendant ce temps ne doit pas sembler perdue.
        let suivi = self.suivis.lire();
        let suivi = suivi.get(&service);
        let attendue = suivi.and_then(|d| derniere(d.get(depuis.disque.name.as_str())?));
        let copies = self.copies(depuis, &service, super::processus::Usage::Essayer);
        let (copies, illisibles) = coupure.sous(copies).await?;
        if copies.is_empty() && illisibles.nombre > 0 {
            let dit = format!("{} copie(s), aucune ne se lit", illisibles.nombre);
            return Err(Echec::new("R1728", dit));
        }
        let (copie, _) = choisir(copies, None)?;
        if let Some(c) = attendue.filter(|c| c.date > secondes(copie.date)) {
            return Err(Echec::new(
                "R1728",
                format!(
                    "la dernière copie, du {}, ne se lit pas",
                    ruche_core::utc(c.date * 1000)
                ),
            ));
        }
        if !est_un_export(&copie, s) {
            return Err(Echec::new(
                "R1726",
                "la dernière copie n'est pas encore un export",
            ));
        }
        *vue = Some(copie.clone());
        let gardes = s.volumes.iter().filter(|(_, v)| !v.ephemere);
        let volumes: Vec<String> = gardes.map(|(n, _)| n.to_string()).collect();
        if volumes.is_empty() {
            return Err(Echec::new(
                "R1729",
                "ce service n'a aucun volume à garder où recharger l'export",
            ));
        }
        let racine = self.hote.racine();
        let attendre = async {
            reprise::attendre_effacements(&racine).await;
            Ok(())
        };
        coupure.sous(attendre).await?;
        let mut alertes = vec![];
        let place =
            self.assez_de_place(s, &copie, true, &volumes, self.place_gardee(), &mut alertes);
        let _reserve = place.await?;
        // Balayés au démarrage, comme l'instance à part, si Ruche est tué.
        let neufs = Lieux::new(&racine, &service).neufs(true);
        let choisie = Choisie {
            depuis: depuis.clone(),
            copie,
            complete: None,
        };
        self.recharger(s, &choisie, &neufs, true, &poste, coupure)
            .await
    }
}

/// Vrai si la copie n'y est pour rien.
pub(super) fn reporte(e: &Echec) -> bool {
    coupee(e)
        || absent(e)
        || e.passager()
        || matches!(&*e.code, "R1726" | "R1727")
        || e.texte == PAS_FINI
        || est_sans_image(e)
}
