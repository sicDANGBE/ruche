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

use ruche_coffre::{Bilan, Bornes, CoffreError, Regle};
use ruche_config::{DisqueSpec, Lieu, ObjectKey};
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
    Disque, Mission, Nouvelle, Ordre, Ouvrir, Place, Usage, Voix, interne, lire, ouvrir_depot,
};
use super::service::{
    BATTEMENT, Coffre, Enfant, Fiche, generation, nom_depot, nom_machine, refus, refusee, rien,
};
use super::veille::Battement;

/// Clé dans l'état local.
const CLE: &str = "coffre/menage";
/// Temps laissé à un ménage qu'on arrête pour rendre le verrou du dépôt : tué, il
/// laisserait les copies à la porte pendant 30 minutes.
const SORTIE: Duration = Duration::from_secs(60);
/// Un ménage remis attend plus longtemps que le premier, et pas sans fin.
const PLUS_TARD: u32 = 10;
const ESSAIS: u32 = 30;
/// Part de la place libre qu'un ménage peut prendre en récrivant.
const PART: u64 = 4;
/// Un ménage ne récrit rien sous cette part libre du disque, en centièmes : les anciens
/// paquets y restent 30 jours, et il faut de la place pour les copies.
const RESERVE: u64 = 20;
/// Services rétrécis, et paquets abîmés, dits par ménage.
const RETRECIS: usize = 200;

/// Ce qu'il faut pour un ménage.
#[derive(Debug, Serialize, Deserialize)]
pub struct Menager {
    /// Machine dont les copies sont triées.
    pub machine: String,
    /// Petites copies acceptées : service, et heure en secondes Unix.
    pub acceptes: Vec<(String, u64)>,
    /// Données abîmées auxquelles on renonce : service et paquet.
    pub renonces: Vec<(String, String)>,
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

/// Ce qu'un ménage a fait. Sans la liste des copies : elle n'a pas de limite.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    /// Copies retirées.
    pub copies: u64,
    /// Services laissés tels quels.
    pub petites: Vec<Petite>,
    /// Paquets abîmés, et les services laissés tels quels à cause d'eux.
    pub abimes: Vec<(String, Vec<String>)>,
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
        let petites = b.retrecis.into_iter().take(RETRECIS).map(|r| Petite {
            service: r.service,
            avant: (secondes(r.avant), r.avant_octets),
            apres: (secondes(r.date), r.octets),
        });
        let abimes = b.abimes.into_iter().take(RETRECIS);
        Range {
            copies: b.retires.len() as u64,
            abimes: abimes.map(|a| (a.paquet, a.services)).collect(),
            petites: petites.collect(),
            ranges: b.octets,
            rendus: b.vides,
            corbeille: b.corbeille,
            plein: b.plein,
        }
    }
}

/// Ce qu'un ménage peut récrire sur un disque de `total` octets, dont `libre`.
fn a_recrire(libre: u64, total: u64) -> u64 {
    let reserve = total / 100 * RESERVE;
    (libre / PART).min(libre.saturating_sub(reserve))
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
    let mut depot = ouvrir_depot(&place, &ouvrir, battement)?;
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
    let place = rustix::fs::statvfs(&place.depot);
    let recrits = place.map_or(0, |s| {
        let octets = |blocs: u64| blocs.saturating_mul(s.f_frsize);
        a_recrire(octets(s.f_bavail), octets(s.f_blocks))
    });
    let bornes = Bornes {
        temps: m.temps,
        recrits,
    };
    let tri = depot.a_garder(regle, SystemTime::now());
    let fait = tri.and_then(|tri| {
        depot.menage(&tri, bornes, &mut || match arret.load(SeqCst) {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        })
    });
    let fait = fait.map_err(|e| echec(&e))?;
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
    /// Service et paquet abîmé.
    abimes: Vec<(String, String)>,
    /// Ceux auxquels on a renoncé.
    renonces: BTreeSet<(String, String)>,
    /// Petites copies acceptées, par service.
    acceptes: BTreeMap<String, u64>,
    /// Taille de la corbeille.
    corbeille: u64,
}

impl Note {
    /// Ce qu'il faut dire de chaque service, et que `accepter` lève.
    fn dites<'a>(&'a self, disque: &'a str) -> impl Iterator<Item = (&'a str, String)> {
        let petites = self.petites.iter();
        let petites = petites.map(move |p| (&p.service[..], p.dire(disque)));
        let abimes = self.abimes.iter();
        petites.chain(abimes.map(move |(s, paquet)| (&s[..], abime(s, paquet, disque))))
    }
}

/// Ce qu'il faut dire d'un service dont des données sont abîmées.
fn abime(service: &str, paquet: &str, disque: &str) -> String {
    let (projet, nom) = service.rsplit_once('/').unwrap_or_default();
    let lancer = match service {
        MACHINE => String::new(),
        _ => format!(" {nom} -n {projet}"),
    };
    format!(
        "R1741 : ses copies sur « {disque} » ont des données abîmées (`{paquet}`), ses vieilles copies ne sont plus effacées ; `ruche sauvegarde lancer{lancer}` renvoie ce qu'il a encore, et le ménage suivant le voit ; si l'alerte reste, `ruche sauvegarde accepter {nom} -n {projet}` y renonce"
    )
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
struct Acces {
    /// Copies et lectures qui veulent la place.
    veulent: watch::Sender<usize>,
    /// Un ménage tourne.
    menage: watch::Sender<bool>,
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
struct EnCours(watch::Sender<bool>);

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

    fn acces(&self, disque: &str) -> Acces {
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

    fn note(&self, disque: &str) -> Note {
        tenir(&self.notes).get(disque).cloned().unwrap_or_default()
    }

    fn changer(&self, disque: &str, f: impl FnOnce(&mut Note)) -> Result<(), String> {
        let mut notes = tenir(&self.notes);
        let avant = notes.get(disque).cloned().unwrap_or_default();
        let mut note = avant.clone();
        f(&mut note);
        if note == avant {
            return Ok(());
        }
        notes.insert(disque.to_owned(), note);
        let octets = serde_json::to_vec(&*notes).expect("sérialisation sans échec");
        let ecrit = self.local.ecrire(CLE, &octets);
        ecrit.map_err(|e| {
            ruche_journal::error!("suivi du ménage non enregistré : {e}");
            e.to_string()
        })
    }

    /// Ce qu'il faut dire du ménage de ce disque : pour tous, et par service.
    fn dites(&self, disque: &str) -> (Option<String>, BTreeMap<String, Vec<String>>) {
        let note = self.note(disque);
        let mut services: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (service, dite) in note.dites(disque) {
            services.entry(service.to_owned()).or_default().push(dite);
        }
        (note.dit, services)
    }

    /// Ce que `ruche status` dit de chaque service, pour les disques d'ici.
    pub(super) fn alertes(&self, disques: &BTreeSet<String>) -> Vec<(String, String)> {
        let notes = tenir(&self.notes);
        let notes = notes.iter().filter(|(d, _)| disques.contains(*d));
        let toutes = notes.flat_map(|(d, n)| n.dites(d));
        toutes.map(|(s, dite)| (s.to_owned(), dite)).collect()
    }

    /// Ce que `ruche status` dit de ces disques et de l'état de Ruche. Un dépôt occupé
    /// l'est souvent un moment : il n'est dit que s'il l'est depuis `longtemps`.
    pub(super) fn pannes(&self, disques: &BTreeSet<String>, longtemps: Duration) -> Vec<String> {
        let maintenant = secondes(SystemTime::now());
        let notes = tenir(&self.notes);
        let mut pannes = Vec::new();
        for (d, n) in notes.iter().filter(|(d, _)| disques.contains(*d)) {
            let dure = maintenant.saturating_sub(n.depuis) >= longtemps.as_secs();
            let vaut = n.code.as_ref().is_some_and(|c| c != "R1740" || dure);
            if let Some(dit) = n.dit.as_ref().filter(|_| vaut) {
                pannes.push(format!("ménage des copies sur « {d} » : {dit}"));
            }
            let siennes = n.dites(d).filter(|(s, _)| *s == MACHINE);
            pannes.extend(siennes.map(|(_, dite)| format!("état de Ruche : {dite}")));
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
        let Note { fini, abimes, .. } = self.menages.note(disque.as_str());
        let maintenant = secondes(SystemTime::now());
        // Dans le futur, l'heure a été corrigée : elle ne dit plus rien.
        let recent = fini <= maintenant && maintenant - fini < self.delais.menage.as_secs();
        // Cette copie a peut-être renvoyé ce qui était abîmé.
        if recent && !plein && abimes.is_empty() {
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
        let siens = self.disques_ici().into_iter();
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
        let mut arret = self.arret.subscribe();
        let max = self.delais.menage_temps * 3;
        let mut enfant = match self.ouvrir_menage(&d, tour).await {
            Ok(Some(e)) => e,
            Ok(None) => return Fin::Faite,
            Err(e) => return self.menage_fini(nom, Err(e)),
        };
        let fait = tokio::select! {
            n = enfant.lire() => Some(match n {
                Ok(Nouvelle::Menage(r)) => Ok(*r),
                r => Err(refus(r)),
            }),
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

    /// Ouvre le dépôt en service de cette machine. Rien s'il n'y en a pas encore.
    async fn ouvrir_menage(
        &self,
        d: &DisqueSpec,
        tour: super::service::Tour,
    ) -> Result<Option<Enfant>, Echec> {
        super::serveur::copies_permises(&self.ici.local)?;
        let ici = self.ici_id()?;
        let acces = cle::acces(&self.keyring, ici).await;
        let acces = acces.map_err(|_| Echec::new("R1400", "Ruche est verrouillé"))?;
        let (fiche, generation, machine) = {
            let state = self.state.read();
            let fiche = Fiche::lire(&state, &d.name);
            (fiche, generation(&state), nom_machine(&state, ici))
        };
        if fiche.id.is_none() || (fiche.machine, fiche.numero) != (ici, acces.numero) {
            return Ok(None);
        }
        let Lieu::Vm { dossier, .. } = &d.lieu;
        let mission = Mission {
            usage: Usage::Menage,
            cgroup: None,
            disque: Disque {
                nom: d.name.to_string(),
                dossier: dossier.into(),
                depot: nom_depot(ici, acces.numero),
                connu: true,
                precedent: None,
                accepte: true,
                generation,
            },
            volumes: vec![],
            donnees: vec![],
            battement: BATTEMENT.min(self.delais.muet / 5),
        };
        let reponse = self.delais.reponse;
        let mut e = self.lanceur.lancer(mission, None, tour, reponse).await?;
        match e.lire().await {
            Ok(Nouvelle::Disque) => e.muet = self.delais.muet,
            r => return Err(refus(r)),
        }
        let ouvrir = Ordre::Ouvrir(Ouvrir {
            mot_de_passe: acces.mot_de_passe.to_string(),
            cle: acces.fichier.clone(),
            generation,
            attendu: fiche.id,
            jeton: e.tenir(&self.jetons),
        });
        e.dire(&ouvrir).await?;
        drop(ouvrir);
        match e.lire().await {
            Ok(Nouvelle::Pret(_)) => {}
            r => return Err(refus(r)),
        }
        let note = self.menages.note(d.name.as_str());
        let ordre = Ordre::Menage(Menager {
            machine,
            acceptes: note.acceptes.into_iter().collect(),
            renonces: note.renonces.into_iter().collect(),
            temps: self.delais.menage_temps,
        });
        e.dire(&ordre).await?;
        Ok(Some(e))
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
                for (p, services) in &r.abimes {
                    for s in services {
                        ruche_journal::warn!("{s} : {}", abime(s, p, disque));
                    }
                }
                let plein = "ménage des vieilles copies : le disque est plein, une partie attend ; ce qui est retiré rend sa place après 30 jours";
                let seuls = r.abimes.iter().filter(|(_, s)| s.is_empty());
                let seuls: Vec<_> = seuls.map(|(p, _)| format!("`{p}`")).collect();
                if seuls.is_empty() {
                    (Fin::Faite, r.plein.then(|| plein.to_owned()), None)
                } else {
                    let dit = format!(
                        "R1741 : {} : données abîmées, dont se servent des copies faites par un autre programme ou une autre machine ; `restic find --pack <nom du paquet>` dit lesquelles",
                        seuls.join(", ")
                    );
                    ruche_journal::warn!("« {disque} » : {dit}");
                    (Fin::Faite, Some(dit), Some("R1741".to_owned()))
                }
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
                // Quelqu'un a pu accepter pendant ce temps.
                let reste = |p: &Petite| n.acceptes.get(&p.service).is_none_or(|a| *a < p.apres.0);
                n.petites = r.petites.into_iter().filter(reste).collect();
                let abimes = r.abimes.into_iter();
                let abimes = abimes.flat_map(|(p, s)| s.into_iter().map(move |s| (s, p.clone())));
                n.abimes = abimes.filter(|a| !n.renonces.contains(a)).collect();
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
                if !dites.is_empty() {
                    c["a_accepter"] = dites.clone().into();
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
        let mut dites = Vec::new();
        let mut disques = Vec::new();
        for d in self.noms_ici() {
            let siennes = self.menages.dites(&d).1.remove(&nom).unwrap_or_default();
            if !siennes.is_empty() {
                disques.push(d);
                dites.extend(siennes);
            }
        }
        if disques.is_empty() {
            return Err(rien(format!(
                "`{nom}` n'a rien à accepter : au dernier ménage, aucune copie n'a rétréci de plus de moitié, et rien n'était abîmé"
            )));
        }
        if dites.iter().any(|d| !vues.contains(d)) {
            return Err(rien(format!(
                "ce qui est à accepter pour `{nom}` a changé : relisez `ruche sauvegarde`, puis recommencez"
            )));
        }
        for d in disques {
            let change = self.menages.changer(&d, |n| {
                let siennes = n.petites.iter().filter(|p| p.service == nom);
                if let Some(quand) = siennes.map(|p| p.apres.0).max() {
                    n.acceptes.insert(nom.clone(), quand);
                }
                n.petites.retain(|p| p.service != nom);
                let abimes = std::mem::take(&mut n.abimes).into_iter();
                let (siens, autres) = abimes.partition(|(s, _)| *s == nom);
                n.abimes = autres;
                n.renonces.extend::<Vec<_>>(siens);
                n.fini = 0;
            });
            change.map_err(interne)?;
            if let Ok(d) = d.parse() {
                self.demander_menage(&d, false);
            }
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
    use super::*;

    /// Chaque jour un peu moins, puis plus rien : un cinquième du disque reste libre.
    #[test]
    fn rewriting_never_fills_the_disk() {
        const TOTAL: u64 = 1000 << 30;
        assert_eq!(a_recrire(TOTAL, TOTAL), TOTAL / 4);
        assert_eq!(a_recrire(TOTAL / 100 * 20, TOTAL), 0);
        assert_eq!(a_recrire(TOTAL / 10, TOTAL), 0);
        let mut libre = TOTAL / 100 * 80;
        for _ in 0..60 {
            libre -= a_recrire(libre, TOTAL);
            assert!(libre >= TOTAL / 100 * RESERVE);
        }
    }
}
