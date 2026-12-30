//! Ménage des vieilles copies : le démon choisit le moment, `ruche __coffre` le fait.
//!
//! Il suit une copie réussie, une fois par jour et par disque, quand plus rien n'attend
//! ce disque. Copies et restaurations passent toujours devant : le ménage s'arrête,
//! rend le dépôt, et reprend plus tard.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ruche_coffre::{Abime, Bilan, Bornes, Calendrier, CoffreError, Empreinte, Regle};
use ruche_config::{DisqueSpec, ObjectKey};
use ruche_core::{Name, human};
use ruche_state::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use super::Echec;
use super::cle;
use super::etat::{interrompue, secondes};
use super::machine::MACHINE;
use super::processus::{
    But, Disque, Mission, Nouvelle, Ordre, Ouvrir, Place, Tenir, Usage, Voix, coupure, interne,
    lire, ouvrir_depot,
};
use super::service::{
    BATTEMENT, Coffre, Enfant, Fiche, generation, lieu, nom_depot, nom_machine, refus, refusee,
    rien,
};
use super::veille::Battement;

/// Clé dans l'état local.
const CLE: &str = "coffre/menage";
/// Temps laissé à un ménage qu'on arrête pour rendre le verrou du dépôt : tué, il
/// laisserait les copies à la porte pendant 30 minutes.
pub(super) const SORTIE: Duration = Duration::from_secs(60);
/// Un ménage remis attend plus longtemps que le premier, et pas sans fin.
const PLUS_TARD: u32 = 10;
const ESSAIS: u32 = 30;
/// Un ménage ne descend jamais sous cette part libre du disque, en centièmes.
const PLANCHER: u64 = 5;
/// Ménages pendant lesquels un paquet récrit garde son ancienne place.
const MENAGES: u64 = 30;
/// Services rétrécis, et abîmés, dits par ménage.
const DITS: usize = 200;
/// Blocs abîmés dits par ménage, tous services ensemble, et retenus une fois acceptés. Ce
/// qui dépasse se dira une fois le reste réglé.
const BLOCS: usize = 20_000;
/// Dépôts dont les jours sont gardés, par nom de disque.
const DEPOTS: usize = 8;

/// Ce qu'il faut pour un ménage.
#[derive(Debug, Serialize, Deserialize)]
pub struct Menager {
    /// Machine dont les copies sont triées.
    pub machine: String,
    /// Petites copies acceptées : service, et heure en secondes Unix.
    pub acceptes: Vec<(String, u64)>,
    /// Blocs abîmés auxquels on renonce, par service.
    pub renonces: Vec<(String, Empreinte)>,
    /// Jours comptés jusqu'au dernier ménage de ce dépôt.
    pub jours: Calendrier,
    /// Copies dont une restauration pas finie a encore besoin.
    pub proteges: BTreeSet<String>,
    /// Passé ce temps, plus rien n'est récrit.
    pub temps: Duration,
}

/// Une copie qui fait moins de la moitié de la précédente.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Petite {
    /// `projet/service`.
    pub service: String,
    /// Heure de la dernière copie d'avant, en secondes Unix, et sa taille.
    pub avant: (u64, u64),
    /// Heure de la petite, et sa taille.
    pub apres: (u64, u64),
}

/// Blocs abîmés d'un service, et les copies qui s'en servent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Abimee {
    /// `projet/service` ; vide, des copies faites par un autre programme.
    pub service: String,
    /// Blocs illisibles.
    pub blocs: Vec<Empreinte>,
    /// Début du numéro de chaque copie touchée, et son heure en secondes Unix.
    pub copies: Vec<(String, u64)>,
}

impl From<Abime> for Abimee {
    fn from(a: Abime) -> Self {
        let copies = a.copies.iter();
        Abimee {
            service: a.service,
            blocs: a.blocs,
            copies: copies
                .map(|(id, d)| (id.to_string()[..8].to_owned(), secondes(*d)))
                .collect(),
        }
    }
}

/// Ce qu'un ménage a fait. Sans la liste des copies : elle n'a pas de limite.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    /// Copies retirées.
    pub copies: u64,
    /// Services laissés tels quels.
    pub petites: Vec<Petite>,
    /// Services laissés tels quels à cause de blocs abîmés.
    pub abimes: Vec<Abimee>,
    /// Octets passés à la corbeille, et octets rendus au disque.
    pub ranges: u64,
    pub rendus: u64,
    /// Taille de la corbeille.
    pub corbeille: u64,
    /// La place a manqué pour tout ranger.
    pub plein: bool,
}

impl From<Bilan> for Range {
    fn from(b: Bilan) -> Self {
        let petites = b.retrecis.into_iter().take(DITS).map(|r| Petite {
            service: r.service,
            avant: (secondes(r.avant), r.avant_octets),
            apres: (secondes(r.date), r.octets),
        });
        let mut reste = BLOCS;
        let abimes = b.abimes.into_iter().take(DITS).map(Abimee::from);
        let abimes = abimes.filter_map(|mut a| {
            a.blocs.truncate(reste);
            reste -= a.blocs.len();
            (!a.blocs.is_empty()).then_some(a)
        });
        Range {
            copies: b.retires.len() as u64,
            abimes: abimes.collect(),
            petites: petites.collect(),
            ranges: b.octets,
            rendus: b.vides,
            corbeille: b.corbeille,
            plein: b.plein,
        }
    }
}

/// Ce qu'un ménage peut récrire sur un disque de `total` octets, dont `libre`. Même si
/// chaque jour en prend autant avant que la corbeille ne le rende, il en reste.
fn a_recrire(libre: u64, total: u64) -> u64 {
    libre.saturating_sub(total / 100 * PLANCHER) / MENAGES
}

/// Fait le ménage, côté processus. Le dépôt doit exister, et être le nôtre.
pub(super) fn servir(
    canal: &UnixStream,
    place: Place,
    voix: &Voix,
    battement: &Battement,
) -> Result<(), Echec> {
    let Ordre::Ouvrir(ouvrir) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    if ouvrir.attendu.is_none() {
        return Err(interne("ménage d'un dépôt inconnu"));
    }
    let (mut depot, support) = ouvrir_depot(&place, &ouvrir, battement)?;
    drop(ouvrir);
    voix.dire(&Nouvelle::Pret(depot.id().to_owned()))?;
    let Ordre::Menage(m) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let arret = Arc::new(AtomicBool::new(false));
    let ecoute = canal.try_clone().map_err(interne)?;
    let (vu, coupe) = (arret.clone(), place.coupe);
    std::thread::spawn(move || {
        let demande = matches!(lire(&ecoute), Ok(Ordre::Arreter));
        vu.store(true, SeqCst);
        if !demande {
            // Le démon n'est plus là : rendre d'abord le verrou.
            std::thread::sleep(SORTIE);
            coupe();
        }
    });
    let mut regle = Regle::new(&m.machine);
    let date = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
    regle.acceptes = m.acceptes.into_iter().map(|(s, d)| (s, date(d))).collect();
    regle.renonces = m.renonces.into_iter().collect();
    regle.proteges = m.proteges;
    let recrits = support.libre().map_or(0, |(l, t)| a_recrire(l, t));
    let bornes = Bornes {
        temps: m.temps,
        recrits,
    };
    let mut jours = m.jours;
    // Perdu, le compte repart de plus loin : rien à attendre.
    let garder = &mut |c: &Calendrier| {
        let _ = voix.dire(&Nouvelle::Jours(c.clone()));
    };
    let tri = depot.a_garder(regle, SystemTime::now());
    let fait = tri.and_then(|tri| {
        depot.menage(
            &tri,
            bornes,
            (&mut jours, garder),
            &mut || match arret.load(SeqCst) {
                true => ControlFlow::Break(()),
                false => ControlFlow::Continue(()),
            },
        )
    });
    let fait = fait.map_err(|e| coupure(&e).unwrap_or_else(|| echec(&e)))?;
    voix.dire(&Nouvelle::Menage(Box::new(fait.into())))
}

fn echec(e: &CoffreError) -> Echec {
    let code = match e {
        CoffreError::Annule => return interrompue(),
        CoffreError::Occupe { .. }
        | CoffreError::Verrouille { .. }
        | CoffreError::VerrouAbime(_) => "R1740",
        CoffreError::MenageImpossible(_)
        | CoffreError::Horloge
        | CoffreError::HorlogeSautee { .. } => "R1741",
        _ => "R1723",
    };
    match e {
        CoffreError::MenageImpossible(_) => Echec::new(code, e.to_string()),
        _ => Echec::new(code, format!("ménage des vieilles copies : {e}")),
    }
}

/// Ce que l'on sait du ménage d'un disque.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Note {
    /// Heure du dernier ménage mené au bout, ou refusé pour de bon ; 0 : jamais.
    fini: u64,
    /// Pourquoi le dernier n'a pas tout fait.
    dit: Option<String>,
    /// Son code, si c'est une panne, et depuis quand elle dure.
    code: Option<String>,
    depuis: u64,
    petites: Vec<Petite>,
    abimes: Vec<Abimee>,
    /// Blocs abîmés auxquels on a renoncé, par service.
    renonces: BTreeSet<(String, Empreinte)>,
    /// Jours comptés dans chaque dépôt : deux disques peuvent porter ce nom tour à tour.
    #[serde(deserialize_with = "relire_jours")]
    jours: BTreeMap<String, Calendrier>,
    /// Petites copies acceptées, par service.
    acceptes: BTreeMap<String, u64>,
    /// Taille de la corbeille.
    corbeille: u64,
}

/// Avant, un seul dépôt : son identité, puis ses jours.
fn relire_jours<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Calendrier>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Lus {
        Tous(BTreeMap<String, Calendrier>),
        Un(String, Calendrier),
    }
    Ok(match Lus::deserialize(d)? {
        Lus::Tous(t) => t,
        Lus::Un(depot, jours) => BTreeMap::from([(depot, jours)]),
    })
}

impl Note {
    /// Blocs auxquels on a renoncé, tels que le ménage les reçoit : ceux en trop seront
    /// dits de nouveau.
    fn envoyes(&self) -> BTreeSet<(String, Empreinte)> {
        self.renonces.iter().take(BLOCS).cloned().collect()
    }

    /// Retient les jours de ce dépôt, et en oublie un autre s'il y en a trop : sa corbeille
    /// attendra plus longtemps.
    fn compter(&mut self, depot: &str, jours: Calendrier) {
        if !self.jours.contains_key(depot) && self.jours.len() >= DEPOTS {
            self.jours.pop_first();
        }
        self.jours.insert(depot.to_owned(), jours);
    }

    /// Ce qu'il faut dire de chaque service, et que `accepter` lève. `copies` : les nommer.
    fn dites<'a>(
        &'a self,
        disque: &'a str,
        copies: bool,
    ) -> impl Iterator<Item = (&'a str, String)> {
        let petites = self.petites.iter();
        let petites = petites.map(move |p| (&p.service[..], p.dire(disque)));
        let abimes = self.abimes.iter();
        petites.chain(abimes.map(move |a| (&a.service[..], a.dire(disque, copies))))
    }

    /// Ce qu'il y a à accepter pour ce service.
    fn a_accepter(&self, disque: &str, service: &str) -> Vec<String> {
        let siennes = self.dites(disque, true).filter(|(s, _)| *s == service);
        siennes.map(|(_, dite)| dite).collect()
    }
}

impl Abimee {
    fn dire(&self, disque: &str, copies: bool) -> String {
        let (projet, nom) = self.service.rsplit_once('/').unwrap_or_default();
        let lancer = match &self.service[..] {
            MACHINE => String::new(),
            _ => format!(" {nom} -n {projet}"),
        };
        // D'autres blocs, même aussi nombreux, donnent une autre phrase.
        let tous: String = self.blocs.iter().map(Empreinte::to_string).collect();
        let liste = Empreinte::de(tous.as_bytes()).to_string();
        let mut dite = format!(
            "R1741 : {} bloc(s) abîmé(s) (liste {}) dans {} de ses copies sur « {disque} »",
            self.blocs.len(),
            &liste[..8],
            self.copies.len(),
        );
        if copies {
            let nommer = |(id, d): &(String, u64)| format!("{id} du {}", ruche_core::utc(d * 1000));
            let noms: Vec<_> = self.copies.iter().map(nommer).collect();
            dite += &format!(" : {}", noms.join(", "));
        }
        dite + &format!(
            " ; ses vieilles copies ne sont plus effacées ; `ruche sauvegarde lancer{lancer}` renvoie ce qu'il a encore, et l'alerte part au ménage du lendemain ; si elle reste, `ruche sauvegarde accepter {nom} -n {projet}` y renonce"
        )
    }
}

/// Ménages de cette machine, par disque.
#[derive(Debug)]
pub(super) struct Menages {
    local: Arc<Local>,
    notes: Mutex<BTreeMap<String, Note>>,
    /// Disques dont le ménage est demandé.
    demandes: Mutex<BTreeSet<String>>,
    acces: Mutex<BTreeMap<String, Acces>>,
}

/// Qui se sert d'un disque, à part les copies en cours.
#[derive(Debug, Clone)]
pub(super) struct Acces {
    /// Copies et lectures qui veulent la place.
    pub(super) veulent: watch::Sender<usize>,
    /// Un ménage tourne.
    pub(super) menage: watch::Sender<bool>,
}

impl Acces {
    /// Vrai si une copie, une lecture ou un ménage le veut, en plus de `nous`.
    pub(super) fn voulu(&self, nous: bool) -> bool {
        *self.veulent.borrow() > usize::from(nous) || *self.menage.borrow()
    }
}

/// Quelqu'un veut le disque : aucun ménage n'y commence, tant qu'on la garde.
#[derive(Debug)]
pub(super) struct Appel(watch::Sender<usize>);

impl Drop for Appel {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Un ménage tourne, tant qu'on la garde.
pub(super) struct EnCours(pub(super) watch::Sender<bool>);

impl Drop for EnCours {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

fn tenir<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Menages {
    pub(super) fn ouvrir(local: Arc<Local>) -> Self {
        let lu = local.lire(CLE).and_then(|b| match b {
            Some(b) => Ok(serde_json::from_slice(&b)?),
            None => Ok(BTreeMap::new()),
        });
        let notes = lu.unwrap_or_else(|e| {
            ruche_journal::error!("suivi du ménage illisible, il repart de zéro : {e}");
            BTreeMap::new()
        });
        Menages {
            local,
            notes: Mutex::new(notes),
            demandes: Mutex::default(),
            acces: Mutex::default(),
        }
    }

    pub(super) fn acces(&self, disque: &str) -> Acces {
        let mut a = tenir(&self.acces);
        let neuf = || Acces {
            veulent: watch::Sender::new(0),
            menage: watch::Sender::new(false),
        };
        a.entry(disque.to_owned()).or_insert_with(neuf).clone()
    }

    /// Dit qu'on veut le disque : un ménage en cours s'arrête.
    pub(super) fn appeler(&self, disque: &str) -> Appel {
        let veulent = self.acces(disque).veulent;
        veulent.send_modify(|n| *n += 1);
        Appel(veulent)
    }

    /// Comme `appeler`, et attend que le ménage ait rendu le dépôt. Pas sans fin : on
    /// peut aussi lire pendant qu'il travaille.
    pub(super) async fn ecarter(&self, disque: &str) -> Appel {
        let appel = self.appeler(disque);
        let mut menage = self.acces(disque).menage.subscribe();
        let _ = tokio::time::timeout(SORTIE, menage.wait_for(|m| !m)).await;
        appel
    }

    /// Des blocs abîmés y sont connus, et les services qui ont renoncé aux leurs.
    pub(super) fn abimes(&self, disque: &str) -> (bool, BTreeSet<(String, Empreinte)>) {
        let n = self.note(disque);
        (!n.abimes.is_empty(), n.renonces)
    }

    fn note(&self, disque: &str) -> Note {
        tenir(&self.notes).get(disque).cloned().unwrap_or_default()
    }

    fn changer(&self, disque: &str, f: impl FnOnce(&mut Note)) -> Result<(), String> {
        self.changer_dans(&mut tenir(&self.notes), disque, f)
    }

    fn changer_dans(
        &self,
        notes: &mut BTreeMap<String, Note>,
        disque: &str,
        f: impl FnOnce(&mut Note),
    ) -> Result<(), String> {
        let avant = notes.get(disque).cloned().unwrap_or_default();
        let mut note = avant.clone();
        f(&mut note);
        if note == avant {
            return Ok(());
        }
        notes.insert(disque.to_owned(), note);
        let octets = serde_json::to_vec(notes).expect("sérialisation sans échec");
        let ecrit = self.local.ecrire(CLE, &octets);
        ecrit.map_err(|e| {
            ruche_journal::error!("suivi du ménage non enregistré : {e}");
            e.to_string()
        })
    }

    /// Accepte ce qui a été vu de ce service, et rend ses disques. Une alerte arrivée
    /// entre-temps fait tout refuser.
    fn accepter(
        &self,
        disques: &BTreeSet<String>,
        nom: &str,
        vues: &[String],
    ) -> Result<Vec<String>, Echec> {
        let mut notes = tenir(&self.notes);
        let siennes = notes.iter().filter(|(d, _)| disques.contains(*d));
        let siennes = siennes.map(|(d, n)| (d.clone(), n.a_accepter(d, nom)));
        let siennes: Vec<_> = siennes.filter(|(_, dites)| !dites.is_empty()).collect();
        if siennes.is_empty() {
            return Err(rien(format!(
                "`{nom}` n'a rien à accepter : au dernier ménage, aucune copie n'a rétréci de plus de moitié, et rien n'était abîmé"
            )));
        }
        if siennes
            .iter()
            .any(|(_, d)| d.iter().any(|d| !vues.contains(d)))
        {
            return Err(rien(format!(
                "ce qui est à accepter pour `{nom}` a changé : relisez `ruche sauvegarde`, puis recommencez"
            )));
        }
        for (d, _) in &siennes {
            let change = self.changer_dans(&mut notes, d, |n| {
                let petites = n.petites.iter().filter(|p| p.service == nom);
                if let Some(quand) = petites.map(|p| p.apres.0).max() {
                    n.acceptes.insert(nom.to_owned(), quand);
                }
                n.petites.retain(|p| p.service != nom);
                for a in n.abimes.extract_if(.., |a| a.service == nom) {
                    let blocs = a.blocs.into_iter();
                    n.renonces.extend(blocs.map(|b| (nom.to_owned(), b)));
                }
                n.fini = 0;
            });
            change.map_err(interne)?;
        }
        Ok(siennes.into_iter().map(|(d, _)| d).collect())
    }

    /// Ce qu'il faut dire du ménage de ce disque : pour tous, et par service.
    fn dites(&self, disque: &str) -> (Option<String>, BTreeMap<String, Vec<String>>) {
        let note = self.note(disque);
        let mut services: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (service, dite) in note.dites(disque, false) {
            services.entry(service.to_owned()).or_default().push(dite);
        }
        (note.dit, services)
    }

    /// Ce que `ruche status` dit de chaque service, pour les disques d'ici.
    pub(super) fn alertes(&self, disques: &BTreeSet<String>) -> Vec<(String, String)> {
        let notes = tenir(&self.notes);
        let notes = notes.iter().filter(|(d, _)| disques.contains(*d));
        let toutes = notes.flat_map(|(d, n)| n.dites(d, false));
        toutes.map(|(s, dite)| (s.to_owned(), dite)).collect()
    }

    /// Ce que `ruche status` dit de ces disques et de l'état de Ruche.
    pub(super) fn pannes(&self, disques: &BTreeSet<String>, longtemps: Duration) -> Vec<String> {
        let toutes = self.arretes(disques, longtemps).into_iter();
        toutes
            .map(|(quoi, dit)| format!("{quoi} : {dit}"))
            .collect()
    }

    /// De même : où, et ce qui s'y passe. Un dépôt occupé l'est souvent un moment : il
    /// n'est dit que s'il l'est depuis `longtemps`.
    pub(super) fn arretes(
        &self,
        disques: &BTreeSet<String>,
        longtemps: Duration,
    ) -> Vec<(String, String)> {
        let maintenant = secondes(SystemTime::now());
        let notes = tenir(&self.notes);
        let mut pannes = Vec::new();
        for (d, n) in notes.iter().filter(|(d, _)| disques.contains(*d)) {
            let dure = maintenant.saturating_sub(n.depuis) >= longtemps.as_secs();
            let vaut = n.code.as_ref().is_some_and(|c| c != "R1740" || dure);
            if let Some(dit) = n.dit.as_ref().filter(|_| vaut) {
                pannes.push((format!("ménage des copies sur « {d} »"), dit.clone()));
            }
            let siennes = n.dites(d, false).filter(|(s, _)| *s == MACHINE);
            pannes.extend(siennes.map(|(_, dite)| ("état de Ruche".into(), dite)));
        }
        pannes
    }
}

impl Petite {
    fn dire(&self, disque: &str) -> String {
        let (projet, nom) = self.service.rsplit_once('/').unwrap_or_default();
        format!(
            "sa copie sur « {disque} » est passée de {} à {} : ses vieilles copies ne sont plus effacées ; si c'est voulu : `ruche sauvegarde accepter {nom} -n {projet}`",
            human(self.avant.1),
            human(self.apres.1),
        )
    }
}

/// Comment un ménage a fini.
pub(super) enum Fin {
    /// Fait, ou rien à y faire avant demain.
    Faite,
    /// Quelqu'un avait besoin du disque.
    Remise,
}

impl Coffre {
    /// Une copie vient de finir sur ce disque, ou n'y a pas tenu (`plein`) : y faire le
    /// ménage quand il sera libre, si le dernier n'est pas d'aujourd'hui.
    pub(super) fn demander_menage(&self, disque: &Name, plein: bool) {
        let Some(moi) = self.moi.upgrade() else {
            return;
        };
        let Note { fini, .. } = self.menages.note(disque.as_str());
        let maintenant = secondes(SystemTime::now());
        // Dans le futur, l'heure a été corrigée : elle ne dit plus rien.
        let recent = fini <= maintenant && maintenant - fini < self.delais.menage.as_secs();
        if recent && !plein {
            return;
        }
        if !tenir(&self.menages.demandes).insert(disque.to_string()) {
            return;
        }
        let disque = disque.clone();
        tokio::spawn(async move {
            let mut arret = moi.arret.subscribe();
            let mut attente = moi.delais.menage_apres;
            for _ in 0..ESSAIS {
                tokio::select! {
                    _ = arret.wait_for(|a| *a) => break,
                    () = tokio::time::sleep(attente) => {}
                }
                if let Fin::Faite = moi.menager(&disque).await {
                    break;
                }
                attente = moi.delais.menage_apres * PLUS_TARD;
            }
            tenir(&moi.menages.demandes).remove(disque.as_str());
        });
    }

    /// Fait le ménage d'un disque, si personne n'en a besoin.
    async fn menager(&self, disque: &Name) -> Fin {
        let Ok(_en_cours) = self.entrer().await else {
            return Fin::Faite;
        };
        let siens = self.disques_a_nous().into_iter();
        let Some(d) = siens.filter_map(|(_, d)| d).find(|d| d.name == *disque) else {
            return Fin::Faite;
        };
        let nom = disque.as_str();
        let tour = self.file(&format!("disque {nom}")).lock_owned().await;
        let acces = self.menages.acces(nom);
        // Dit avant de regarder : qui arrive maintenant attendra la fin.
        acces.menage.send_replace(true);
        let _actif = EnCours(acces.menage);
        let mut veulent = acces.veulent.subscribe();
        if *veulent.borrow() > 0 || !self.reprises.aucune() {
            return Fin::Remise;
        }
        // Les fichiers d'une restauration viennent de là : le prochain passage le fera.
        // Dans le doute aussi.
        if self.reste_sur(nom).unwrap_or(true) {
            return Fin::Faite;
        }
        let mut arret = self.arret.subscribe();
        let max = self.delais.menage_temps * 3;
        let (mut enfant, depot) = match self.ouvrir_menage(&d, tour).await {
            Ok(Some(e)) => e,
            Ok(None) => return Fin::Faite,
            Err(e) => return self.menage_fini(nom, Err(e)),
        };
        let finir = async {
            loop {
                match enfant.lire().await {
                    Ok(Nouvelle::Jours(jours)) => {
                        // Déjà dit au journal ; au pire la corbeille attend plus longtemps.
                        let _ = self.menages.changer(nom, |n| n.compter(&depot, jours));
                    }
                    Ok(Nouvelle::Menage(r)) => return Ok(*r),
                    r => return Err(refus(r)),
                }
            }
        };
        let fait = tokio::select! {
            r = finir => Some(r),
            _ = veulent.wait_for(|n| *n > 0) => None,
            _ = arret.wait_for(|a| *a) => None,
            () = tokio::time::sleep(max) => None,
        };
        match fait {
            Some(r) => {
                enfant.sortir().await;
                self.menage_fini(nom, r)
            }
            None => {
                enfant.congedier(SORTIE).await;
                enfant.sortir().await;
                Fin::Remise
            }
        }
    }

    /// Ouvre le dépôt en service de cette machine pour y écrire autre chose qu'une copie, et
    /// rend aussi son identité. Rien s'il n'y en a pas encore.
    pub(super) async fn ouvrir_le_sien(
        &self,
        d: &DisqueSpec,
        usage: Usage,
        tour: super::service::Tour,
        lit: impl FnOnce(),
    ) -> Result<Option<(Enfant, String)>, Echec> {
        super::serveur::copies_permises(&self.ici.local)?;
        let ici = self.ici_id()?;
        let acces = cle::acces(&self.keyring, ici).await;
        let acces = acces.map_err(|_| Echec::new("R1400", "Ruche est verrouillé"))?;
        let (fiche, generation) = {
            let state = self.state.read();
            (Fiche::de(&state, d, ici), generation(&state))
        };
        if fiche.id.is_none() || (fiche.machine, fiche.numero) != (ici, acces.numero) {
            return Ok(None);
        }
        let porte = self.porte(d, acces.numero, But::Menage, self.delais.muet);
        let porte = porte.await?;
        let (dossier, distant) = lieu(d);
        let depot = nom_depot(ici, acces.numero);
        let mission = Mission {
            usage,
            cgroup: None,
            disque: Disque {
                nom: d.name.to_string(),
                dossier,
                distant,
                depot,
                connu: true,
                precedent: None,
                accepte: true,
                generation,
            },
            volumes: vec![],
            donnees: vec![],
            battement: BATTEMENT.min(self.delais.muet / 5),
            loin: None,
            tenir: Tenir::default(),
            // Ce qui part se décide sur le vrai dépôt.
            cache: None,
        };
        let mut e = self.lancer_vers(porte, mission, None, tour).await?;
        match e.lire().await {
            Ok(Nouvelle::Disque) => e.muet = self.delais.muet,
            r => return Err(refus(r)),
        }
        lit();
        let ouvrir = Ordre::Ouvrir(Ouvrir {
            mot_de_passe: acces.mot_de_passe.to_string(),
            cle: acces.fichier.clone(),
            generation,
            attendu: fiche.id.clone(),
            jeton: e.tenir(&self.jetons),
        });
        e.dire(&ouvrir).await?;
        drop(ouvrir);
        match e.lire().await {
            Ok(Nouvelle::Pret(_)) => {}
            r => return Err(refus(r)),
        }
        Ok(Some((e, fiche.id.unwrap_or_default())))
    }

    /// Ouvre ce dépôt, et y lance le ménage.
    async fn ouvrir_menage(
        &self,
        d: &DisqueSpec,
        tour: super::service::Tour,
    ) -> Result<Option<(Enfant, String)>, Echec> {
        // Un autre dépôt a une autre corbeille.
        let Some((mut e, depot)) = self.ouvrir_le_sien(d, Usage::Menage, tour, || {}).await? else {
            return Ok(None);
        };
        let ici = self.ici_id()?;
        let machine = nom_machine(&self.state.read(), ici);
        let mut note = self.menages.note(d.name.as_str());
        let ordre = Ordre::Menage(Menager {
            machine,
            renonces: note.envoyes().into_iter().collect(),
            acceptes: note.acceptes.into_iter().collect(),
            jours: note.jours.remove(&depot).unwrap_or_default(),
            proteges: self.proteges()?,
            temps: self.delais.menage_temps,
        });
        e.dire(&ordre).await?;
        Ok(Some((e, depot)))
    }

    /// Note ce qu'un ménage a donné, et le dit.
    pub(super) fn menage_fini(&self, disque: &str, r: Result<Range, Echec>) -> Fin {
        let maintenant = secondes(SystemTime::now());
        let (fin, dit, code) = match &r {
            Ok(r) => {
                if r.copies + r.ranges + r.rendus > 0 {
                    ruche_journal::info!(
                        "ménage de « {disque} » : {} copies retirées, {} rangés dans la corbeille, {} rendus au disque",
                        r.copies,
                        human(r.ranges),
                        human(r.rendus)
                    );
                }
                for p in &r.petites {
                    ruche_journal::warn!("{} : {}", p.service, p.dire(disque));
                }
                let (siens, ailleurs): (Vec<_>, _) =
                    r.abimes.iter().partition(|a| !a.service.is_empty());
                for a in siens {
                    ruche_journal::warn!("{} : {}", a.service, a.dire(disque, false));
                }
                let plein = "ménage des vieilles copies : le disque est plein, une partie attend ; ce qui est retiré rend sa place après 30 jours";
                // Ruche ne trie pas ces copies : à dire, mais rien à accepter.
                let ailleurs = ailleurs.first().map(|a: &&Abimee| {
                    format!(
                        "des copies faites par un autre programme, ou sous un autre nom de machine, ont {} bloc(s) abîmé(s) ; `restic check --read-data` en dit plus",
                        a.blocs.len()
                    )
                });
                let dit = r.plein.then(|| plein.to_owned()).or(ailleurs);
                (Fin::Faite, dit, None)
            }
            // Le démon s'arrête, ou quelqu'un voulait le disque.
            Err(e) if e.code == "R1725" => return Fin::Remise,
            Err(e) => {
                ruche_journal::warn!("« {disque} » : {e}");
                let dit = Some(format!("{e} ; {}", e.aide()));
                let code = Some(e.code.clone());
                match e.code.as_str() {
                    // Le dépôt sera libre plus tard.
                    "R1740" => (Fin::Remise, dit, code),
                    _ => (Fin::Faite, dit, code),
                }
            }
        };
        let _ = self.menages.changer(disque, |n| {
            if let Fin::Faite = fin {
                n.fini = maintenant;
            }
            n.dit = dit;
            if n.code != code {
                (n.code, n.depuis) = (code, maintenant);
            }
            if let Ok(r) = r {
                // Quelqu'un a pu accepter pendant ce temps. Du futur, l'accord ne vaut
                // rien : le ménage ne l'a pas suivi non plus.
                let vaut = |a: &u64, p: &Petite| (p.apres.0..=maintenant).contains(a);
                let accord = |p: &Petite| n.acceptes.get(&p.service).is_some_and(|a| vaut(a, p));
                let reste = |p: &Petite| !accord(p);
                n.petites = r.petites.into_iter().filter(reste).collect();
                let renonces = n.envoyes();
                n.abimes = r.abimes;
                n.abimes.retain_mut(|a| {
                    a.blocs
                        .retain(|b| !renonces.contains(&(a.service.clone(), *b)));
                    !a.service.is_empty() && !a.blocs.is_empty()
                });
                n.corbeille = r.corbeille;
            }
        });
        fin
    }

    /// Ajoute aux lignes de `ruche sauvegarde` ce que le ménage a à dire de chaque
    /// disque : une fois pour tout le disque, puis service par service.
    pub(super) fn ajouter_menage(&self, lignes: &mut [Value]) {
        let mut dits = BTreeSet::new();
        for l in lignes {
            let service = l["service"].as_str().unwrap_or_default().to_owned();
            for c in l["copies"].as_array_mut().into_iter().flatten() {
                let disque = c["disque"].as_str().unwrap_or_default().to_owned();
                let (pour_tous, mut petites) = self.menages.dites(&disque);
                let mut dites = petites.remove(&service).unwrap_or_default();
                let a_accepter = self.menages.note(&disque).a_accepter(&disque, &service);
                if !a_accepter.is_empty() {
                    c["a_accepter"] = a_accepter.into();
                }
                if dits.insert(disque) {
                    dites.extend(pour_tous);
                }
                if !dites.is_empty() {
                    c["menage"] = dites.into();
                }
            }
        }
    }

    /// Accepte la petite copie d'un service, ou renonce à ses données abîmées, sur tous
    /// ses disques : son ménage reprend. `vues` : ce qui a été montré à celui qui
    /// accepte, et rien d'autre n'est accepté.
    pub(super) fn accepter_petite(
        &self,
        service: &ObjectKey,
        vues: &[String],
    ) -> Result<(), Echec> {
        let nom = super::reprise::nom(service);
        let disques = self.menages.accepter(&self.noms_ici(), &nom, vues)?;
        for d in disques.iter().filter_map(|d| d.parse().ok()) {
            self.demander_menage(&d, false);
        }
        Ok(())
    }

    pub(super) fn accepter_petite_json(
        &self,
        service: &ObjectKey,
        vues: &[String],
    ) -> Result<(), Value> {
        self.accepter_petite(service, vues).map_err(|e| refusee(&e))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Chaque jour un peu moins : il reste toujours de la place, et même un disque presque
    /// plein avance.
    #[test]
    fn rewriting_never_fills_the_disk() {
        const TOTAL: u64 = 1000 << 30;
        let plancher = TOTAL / 100 * PLANCHER;
        assert_eq!(a_recrire(plancher, TOTAL), 0);
        assert_eq!(a_recrire(0, TOTAL), 0);
        for part in [80, 15, 6] {
            let debut = TOTAL / 100 * part;
            let mut libre = debut;
            for _ in 0..60 {
                let recrit = a_recrire(libre, TOTAL);
                assert!(recrit > 0, "{part}");
                libre -= recrit;
                assert!(libre > plancher, "{part}");
            }
        }
        // Avec 15 % de libre, des Gio par jour.
        assert!(a_recrire(TOTAL / 100 * 15, TOTAL) > 3 << 30);
    }

    fn jours(compte: u32) -> Calendrier {
        serde_json::from_value(json!({ "compte": compte })).unwrap()
    }

    /// Deux disques qui portent ce nom tour à tour gardent chacun leur compte. Celui d'avant
    /// cette version, seul, est relu.
    #[test]
    fn each_repository_counts_its_own_days() {
        let avant = json!({ "fini": 5, "jours": ["depot-a", { "compte": 12 }] });
        let mut n: Note = serde_json::from_value(avant).unwrap();
        assert_eq!((n.fini, &n.jours["depot-a"]), (5, &jours(12)));
        n.compter("depot-b", jours(3));
        n.compter("depot-a", jours(13));
        let n: Note = serde_json::from_slice(&serde_json::to_vec(&n).unwrap()).unwrap();
        assert_eq!(n.jours["depot-a"], jours(13));
        assert_eq!(n.jours["depot-b"], jours(3));
        // Jamais plus que quelques dépôts.
        let mut n = n;
        (0..20).for_each(|i| n.compter(&format!("neuf-{i}"), jours(i)));
        assert_eq!(n.jours.len(), DEPOTS);
        assert!(n.jours.contains_key("neuf-19"));
        assert_eq!(
            serde_json::from_value::<Note>(json!({}))
                .unwrap()
                .jours
                .len(),
            0
        );
    }

    /// Au-delà de ce que le ménage reçoit, il ne sait pas qu'on y a renoncé : ce qu'il en
    /// dit compte.
    #[test]
    fn only_what_was_sent_counts_as_given_up() {
        let bloc = |n: usize| ("m/a".to_owned(), Empreinte::de(&n.to_le_bytes()));
        let n = Note {
            renonces: (0..BLOCS + 10).map(bloc).collect(),
            ..Note::default()
        };
        let envoyes = n.envoyes();
        assert_eq!(envoyes.len(), BLOCS);
        assert!(envoyes.is_subset(&n.renonces));
    }
}
