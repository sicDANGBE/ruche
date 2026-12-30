//! Restauration d'un service, côté démon.
//!
//! 1. Préparer : la copie est rendue dans des volumes neufs, à côté de ceux du
//!    service, qui continue. Un export est rechargé par `[load]` dans une instance
//!    à part ([`super::banc`]), puis exporté à nouveau et comparé.
//! 2. Demander l'accord, en disant ce qui sera perdu et ce qui manque.
//! 3. Échanger : le service s'arrête, ses volumes sont échangés d'un coup
//!    ([`super::reprise`]), il repart. S'il ne redevient pas prêt, l'ancien volume
//!    revient.
//!
//! Avant l'accord, tout s'arrête sur demande, au départ du client et à l'arrêt du
//! démon, sans rien changer au service. Après, l'échange va au bout.
//!
//! Restaurer passe avant le reste : un disque plein, en lecture seule, qu'une copie
//! occupe, ou dont un verrou est abîmé, se lit quand même.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hasher};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{Live, MotDePasse, Porteur, Restauration, sans_copie};
use ruche_cli::jour;
use ruche_coffre::{Instantane, NonCopie};
use ruche_config::{DisqueSpec, Genre, Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, human};
use ruche_debug::trame::Trame;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};

use super::estimation::Mesuree;
use super::etat::{Compte, Essai, Suivi, interrompue, secondes};
use super::horaire::Prevue;
use super::hote::Atelier;
use super::machine::MACHINE;
use super::processus::{
    But, Disque, EnDeux, Illisibles, Mission, Nouvelle, Ordre, Ouvrir, Revenu, TOUT, Tenir, Usage,
};
use super::reprise::{self, ATELIERS, Echange, Garde, Gardee, Issue, Lieux, Neufs, Reprise, nom};
use super::reste::Reste;
use super::serveur::Endroit;
use super::serveur::Source;
use super::service::{
    BATTEMENT, Coffre, Enfant, Fiche, cle_objet, destinations, disques, est_une_base, interne,
    nom_depot, nom_machine, refus, refusee, tube,
};
use super::{Echec, cle};
use crate::keyring;

/// Retard d'un disque au-delà duquel il passe après les autres.
const RETARD: u64 = 6 * 3600;
/// Avance d'une copie sur l'heure d'ici, au-delà de laquelle l'une des deux est fausse.
const AVANCE: Duration = Duration::from_secs(10 * 60);
/// Attente d'un accord : une nuit, puis tout est rendu.
const ACCORD: Duration = Duration::from_secs(24 * 3600);
/// Place laissée libre, en plus de la copie : 5 %, et ceci.
const MARGE: u64 = 64 << 20;
/// Entre deux avis de ce qui avance.
const AVIS: Duration = Duration::from_secs(10);
/// Instances différentes au bout desquelles le service est dit cassé.
const RELANCES: usize = 3;
/// Dit quand une restauration `--avant` ne se fait pas en deux temps.
const VIDABLE: &str = "`demarrer_apres` laissé de côté, tout est rendu avant de repartir : avec `--avant`, la copie n'est peut-être plus que dans la corbeille de l'autre machine, qui se vide";
/// Noms montrés dans une proposition, et leur longueur.
const NOMS: usize = 40;
const LONGUEUR: usize = 300;
/// Une trame en porte 64 Kio.
const TRAME: usize = 60 << 10;

/// Rien ne protégeait la lecture : un `restic prune` lancé pendant elle l'aurait gênée.
pub(super) const SANS_VERROU: &str = "la copie a été lue sans verrou : rien ne s'écrit sur ce disque, un autre programme s'est réservé le dépôt, ou un verrou abîmé y reste";

/// Arrêtée par quelqu'un.
pub(super) fn arretee() -> Echec {
    Echec::new("R1730", "restauration arrêtée à la demande")
}

/// Restaurations en cours, par service.
#[derive(Debug, Default, Clone)]
pub struct EnCours(Arc<Mutex<BTreeMap<String, Inscrite>>>);

#[derive(Debug)]
struct Inscrite {
    annule: watch::Sender<bool>,
    /// L'accord est donné : elle va au bout.
    lancee: bool,
    /// Octets qu'elle va encore écrire à côté des volumes.
    reste: u64,
}

/// Place d'une restauration, rendue à sa destruction.
pub(super) struct Place {
    en_cours: EnCours,
    service: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.en_cours.table().remove(&self.service);
    }
}

impl EnCours {
    fn table(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Inscrite>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn inscrire(&self, service: &str) -> Result<(Place, watch::Receiver<bool>), Echec> {
        let mut t = self.table();
        if t.contains_key(service) {
            return Err(Echec::new(
                "R1731",
                format!(
                    "une restauration de `{service}` est déjà en cours ; `--annuler` l'arrête tant qu'elle attend l'accord"
                ),
            ));
        }
        let (annule, vu) = watch::channel(false);
        let i = Inscrite {
            annule,
            lancee: false,
            reste: 0,
        };
        t.insert(service.to_owned(), i);
        let place = Place {
            en_cours: self.clone(),
            service: service.to_owned(),
        };
        Ok((place, vu))
    }

    /// Vrai si aucune restauration n'est en cours.
    pub(super) fn aucune(&self) -> bool {
        self.table().is_empty()
    }

    /// Vrai si ce service est en cours de restauration.
    pub fn contient(&self, service: &str) -> bool {
        self.table().contains_key(service)
    }

    /// Arrête celle d'un service. `None` : il n'y en a pas.
    fn annuler(&self, service: &str) -> Option<Result<(), Echec>> {
        let t = self.table();
        let i = t.get(service)?;
        Some(match i.lancee {
            true => Err(Echec::new(
                "R1731",
                format!(
                    "les volumes de `{service}` sont en train d'être échangés : attendez la fin, puis relancez"
                ),
            )),
            false => {
                i.annule.send_replace(true);
                Ok(())
            }
        })
    }
}

impl EnCours {
    /// Réserve cette place si elle est libre, une fois ôté ce que les autres
    /// restaurations vont encore écrire. Rend ce qui reste, et la réserve si elle
    /// tient.
    fn reserver(
        &self,
        service: &str,
        voulu: u64,
        libre: impl FnOnce() -> Result<u64, Echec>,
    ) -> Result<(u64, Option<Reserve>), Echec> {
        let mut t = self.table();
        let autres = t.iter().filter(|(n, _)| *n != service);
        let autres = autres.map(|(_, i)| i.reste).fold(0, u64::saturating_add);
        let libre = libre()?.saturating_sub(autres);
        if voulu > libre {
            return Ok((libre, None));
        }
        if let Some(i) = t.get_mut(service) {
            i.reste = voulu;
        }
        let reserve = Reserve {
            en_cours: self.clone(),
            service: service.to_owned(),
            voulu,
        };
        Ok((libre, Some(reserve)))
    }

    fn reste(&self, service: &str, reste: u64) {
        if let Some(i) = self.table().get_mut(service) {
            i.reste = reste;
        }
    }
}

/// Place réservée, rendue à sa destruction : tout est écrit, ou abandonné.
pub(super) struct Reserve {
    en_cours: EnCours,
    service: String,
    voulu: u64,
}

impl Reserve {
    /// Ce qui est écrit n'est déjà plus libre.
    fn avance(&self, fait: u64) {
        let reste = self.voulu.saturating_sub(fait);
        self.en_cours.reste(&self.service, reste);
    }
}

impl Drop for Reserve {
    fn drop(&mut self) {
        self.en_cours.reste(&self.service, 0);
    }
}

impl Place {
    /// À partir d'ici, elle va au bout ; sauf si on vient de l'arrêter.
    pub(super) fn lancer(&self) -> Result<(), Echec> {
        let mut t = self.en_cours.table();
        match t.get_mut(&self.service) {
            Some(i) if *i.annule.borrow() => Err(arretee()),
            Some(i) => {
                i.lancee = true;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// Ce qui est dit au client. Parti, il ne gêne personne.
pub(super) struct Poste(pub(super) mpsc::Sender<Trame>);

impl Poste {
    pub(super) async fn avis(&self, texte: impl Into<String>) {
        let _ = self.0.send(Trame::Avis(texte.into())).await;
    }

    pub(super) async fn donner(&self, v: &Value) {
        let _ = self.0.send(Trame::Donnees(v.to_string().into())).await;
    }
}

/// Ce qui arrête une restauration avant l'accord.
pub(super) struct Coupure {
    pub(super) arret: watch::Receiver<bool>,
    pub(super) annule: watch::Receiver<bool>,
    pub(super) recu: mpsc::Receiver<Trame>,
    /// Ce n'est qu'un essai : il ne retient ni le disque, ni la machine d'où il lit.
    pub(super) essai: bool,
}

impl Coupure {
    /// Pour quoi lire un dépôt.
    fn lire(&self) -> Usage {
        match self.essai {
            true => Usage::Essayer,
            false => Usage::Lire,
        }
    }

    /// Attend une raison d'arrêter. `accord` : ou l'accord, rendu par `None`.
    async fn ecouter(&mut self, accord: bool) -> Option<Echec> {
        let client = async {
            loop {
                match self.recu.recv().await {
                    None | Some(Trame::Interruption) => return Some(arretee()),
                    Some(Trame::Ligne(l)) if accord && l == "oui" => return None,
                    Some(_) => {}
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.arret.wait_for(|a| *a) => Some(interrompue()),
            _ = self.annule.wait_for(|a| *a) => Some(arretee()),
            r = client => r,
        }
    }

    pub(super) async fn attendre(&mut self) -> Echec {
        self.ecouter(false).await.unwrap_or_else(arretee)
    }

    /// Mène `f` au bout, sauf arrêt.
    pub(super) async fn sous<T>(
        &mut self,
        f: impl Future<Output = Result<T, Echec>>,
    ) -> Result<T, Echec> {
        tokio::select! {
            r = f => r,
            e = self.attendre() => Err(e),
        }
    }
}

/// Un dépôt où chercher une copie.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Depuis {
    /// Son disque.
    pub(super) disque: DisqueSpec,
    pub(super) depot: Ou,
    /// Sur le disque d'une autre machine : tel qu'il était à cette heure, en secondes Unix.
    pub(super) avant: Option<u64>,
}

/// Quel dépôt de ce disque.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ou {
    /// Celui où cette machine copie.
    Ici,
    /// Un d'avant `ruche sauvegarde cle --renouveler`, par son numéro.
    Ancien(u64),
    /// Celui d'où un serveur entier revient.
    Serveur(Source),
}

#[cfg(test)]
impl Depuis {
    /// Un dépôt qui n'existe pas.
    pub(super) fn d_essai() -> Self {
        let disque = json!({ "name": "coffre", "namespace": "plateforme" });
        Depuis {
            disque: DisqueSpec {
                name: serde_json::from_value(disque["name"].clone()).unwrap(),
                namespace: serde_json::from_value(disque["namespace"].clone()).unwrap(),
                usage: ruche_config::UsageDisque::Sauvegarde,
                lieu: ruche_config::Lieu::Vm {
                    machine: "ici".parse().unwrap(),
                    dossier: "/mnt".into(),
                },
                defaut: true,
                quand: None,
                debit_max: None,
                part_max: None,
            },
            depot: Ou::Ici,
            avant: None,
        }
    }
}

impl Ou {
    /// Vrai si le dépôt n'est peut-être pas sur ce disque : son absence n'est pas une panne.
    pub(super) fn ancien(&self) -> bool {
        match self {
            Ou::Ici => false,
            Ou::Ancien(_) => true,
            Ou::Serveur(s) => s.id.is_empty(),
        }
    }
}

/// Une copie choisie.
pub(super) struct Choisie {
    pub(super) depuis: Depuis,
    pub(super) copie: Instantane,
    /// Date de la dernière complète, si celle-ci ne l'est pas.
    pub(super) complete: Option<Instantane>,
}

/// Temps que le service se donne pour démarrer.
pub(super) fn demarrage(s: &ServiceSpec) -> Duration {
    let d = s.start.as_ref();
    d.map_or(s.probe_timing.start_period, |d| d.max)
}

/// Volumes neufs prêts, et ce qu'il faut en dire.
pub(super) struct Prete {
    choisie: Choisie,
    revenu: Revenu,
    /// Où ils sont. Effacés s'ils ne sont pas échangés.
    neufs: Neufs,
    /// Volumes à échanger.
    volumes: Vec<String>,
    /// Ce qui viendra dans chaque volume une fois le service reparti : numéro et inode à
    /// remplir.
    restes: Vec<Reste>,
    /// Temps que prendra cette suite, au rythme du début.
    secondes: Option<u64>,
    /// Ce que cette copie rend de moins, ou de plus vieux, qu'il ne faudrait.
    pertes: Vec<String>,
    pub(super) alertes: Vec<String>,
}

impl Prete {
    /// Ce qui manque, dans la copie ou depuis elle.
    fn trous(&self) -> u64 {
        self.revenu.manquants_total + self.choisie.copie.non_copies_total
    }

    /// Ce qui manque, s'il manque quelque chose : ce serait à accepter.
    pub(super) fn manque(&self) -> Option<String> {
        let (i, total) = (&self.choisie.copie, self.trous());
        let trous = (!i.complet || abimee(&self.revenu)).then(|| {
            format!(
                "copie incomplète, il y manque {total} fichier(s) ou dossier(s) ; `ruche sauvegarde lister` donne les autres"
            )
        });
        let tout: Vec<String> = trous.into_iter().chain(self.pertes.clone()).collect();
        (!tout.is_empty()).then(|| tout.join(" ; "))
    }

    /// Note les copies illisibles peut-être plus récentes que celle-ci, une fois chacune.
    pub(super) fn douter(&mut self, illisibles: &[(Name, Illisibles)]) {
        for (disque, i) in illisibles {
            let dit = douteuses(disque, i);
            if i.apres(self.date()) && !self.pertes.contains(&dit) {
                self.pertes.push(dit);
            }
        }
    }

    /// Ce qui viendra une fois le service reparti.
    pub(super) fn arrive(&self) -> Option<String> {
        let (fichiers, octets) = laisse(&self.restes)?;
        Some(format!(
            "il repart sans attendre le reste, {} en {fichiers} fichier(s), qui arrive pendant qu'il tourne : `ruche status` dit où il en est",
            human(octets),
        ))
    }

    /// Dossier des volumes neufs, tant que `self` existe.
    pub(super) fn dossier(&self) -> &std::path::Path {
        &self.neufs.dossier
    }

    /// Disque de la copie.
    pub(super) fn disque(&self) -> &Name {
        &self.choisie.depuis.disque.name
    }

    /// Date de la copie.
    pub(super) fn date(&self) -> u64 {
        secondes(self.choisie.copie.date)
    }
}

/// Copies illisibles d'un disque, vues d'un service.
pub(super) fn douteuses(disque: &Name, i: &Illisibles) -> String {
    format!(
        "disque « {disque} » : {} copie(s) illisible(s), d'un service ou d'un autre ; la dernière de celui-ci en était peut-être une",
        i.nombre
    )
}

/// Une copie datée du futur passera toujours pour la dernière.
pub(super) fn du_futur(copie: SystemTime, maintenant: SystemTime) -> Option<String> {
    let trop = copie.duration_since(maintenant).ok()? > AVANCE;
    trop.then(|| {
        format!(
            "copie datée du {}, dans le futur : l'horloge d'ici ou celle d'alors est fausse, et une copie plus récente a pu passer pour plus vieille",
            jour(secondes(copie))
        )
    })
}

/// Vrai si l'erreur vient de l'arrêt, et non de la copie ou du disque.
pub(super) fn coupee(e: &Echec) -> bool {
    matches!(e.code.as_str(), "R1725" | "R1730")
}

fn cle_fermee() -> Echec {
    Echec::new(
        "R1728",
        "la clé de ce dépôt ne s'ouvre pas avec les parts d'aujourd'hui",
    )
}

/// Vrai si c'est tout le disque qui ne se lit pas, et pas seulement ce dépôt.
fn illisible(e: &Echec) -> bool {
    !matches!(e.code.as_str(), "R1703" | "R1726" | "R1728")
}

/// Vrai si une autre copie ne ferait pas mieux.
fn definitive(e: &Echec) -> bool {
    matches!(e.code.as_str(), "R1400" | "R1727" | "R1729")
}

/// Ce qui est revenu, mais sans un attribut, n'est pas perdu.
fn perdu(n: &NonCopie) -> bool {
    !n.raison.starts_with("rendu, mais")
}

fn abimee(r: &Revenu) -> bool {
    r.manquants.iter().any(perdu) || r.manquants_total > r.manquants.len() as u64
}

/// Dernière copie écrite, d'après le suivi.
pub(super) fn derniere(s: &Suivi) -> Option<&Compte> {
    match &s.essai {
        Essai::Faite(c) => Some(c),
        _ => s.bonne.as_ref(),
    }
}

/// Dans l'ordre voulu, sauf les disques en retard sur le plus à jour, qui passent
/// après, du plus récent au plus ancien.
pub(super) fn ranger<T>(disques: Vec<(T, Option<u64>)>) -> Vec<T> {
    let limite = disques.iter().filter_map(|(_, d)| *d).max().unwrap_or(0);
    let a_jour = |d: &Option<u64>| d.is_some_and(|d| d + RETARD >= limite);
    let (premiers, mut reste): (Vec<_>, Vec<_>) = disques.into_iter().partition(|(_, d)| a_jour(d));
    reste.sort_by_key(|(_, d)| std::cmp::Reverse(*d));
    premiers.into_iter().chain(reste).map(|(t, _)| t).collect()
}

/// La copie dont le numéro commence ainsi, ou la dernière.
pub(super) fn choisir(copies: Vec<Instantane>, voulue: Option<&str>) -> Result<Trouvee, Echec> {
    let Some(debut) = voulue else {
        let complete = copies.iter().rfind(|i| i.complet).cloned();
        let copie = copies.into_iter().next_back();
        let copie = copie.ok_or_else(|| Echec::new("R1726", "aucune copie de ce service"))?;
        let complete = complete.filter(|_| !copie.complet);
        return Ok((copie, complete));
    };
    let mut trouvees = copies
        .into_iter()
        .filter(|i| i.id.to_string().starts_with(debut));
    match (trouvees.next(), trouvees.next()) {
        (Some(i), None) => Ok((i, None)),
        (None, _) => Err(Echec::new("R1726", format!("aucune copie `{debut}`"))),
        _ => Err(Echec::new(
            "R1726",
            format!("plusieurs copies commencent par `{debut}` : donnez plus de lettres"),
        )),
    }
}

/// Une copie, et la dernière complète si elle ne l'est pas.
pub(super) type Trouvee = (Instantane, Option<Instantane>);

/// Vrai si la copie est un export, et non des volumes.
pub(super) fn est_un_export(i: &Instantane, s: &ServiceSpec) -> bool {
    i.chemins == ["/export"] && !s.volumes.keys().any(|v| v.as_str() == "export")
}

/// Premier dossier d'un chemin de copie : le volume.
fn volume_de(chemin: &str) -> &str {
    let c = chemin.trim_start_matches('/');
    c.split('/').next().unwrap_or(c)
}

/// Ce qu'un export contient, sans les lignes qui changent à chaque fois. Seuls les
/// nombres se gardent : ni donnée, ni empreinte.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mesure {
    /// Lignes comptées.
    pub lignes: u64,
    /// Leur taille.
    pub octets: u64,
    #[serde(skip)]
    somme: Vec<u8>,
    /// Somme des empreintes de chaque ligne : l'ordre n'y change rien.
    #[serde(skip)]
    melange: u64,
}

impl Mesure {
    /// Vrai si les deux exports ont le même contenu, octet pour octet.
    pub(super) fn pareille(&self, autre: &Mesure) -> bool {
        self.somme == autre.somme
    }

    /// Vrai s'ils ont les mêmes lignes, dans un ordre ou un autre.
    pub(super) fn memes_lignes(&self, autre: &Mesure) -> bool {
        (self.lignes, self.octets, self.melange) == (autre.lignes, autre.octets, autre.melange)
    }
}

/// Mesure d'un export, au fil de sa lecture.
struct Controle {
    somme: ring::digest::Context,
    /// Début de la ligne en cours, tant qu'on ne sait pas s'il faut la compter.
    debut: Vec<u8>,
    lieu: Lieu,
    /// Fin de la ligne en cours, si c'est un `COPY`.
    fin: Option<Vec<u8>>,
    /// Écrit par `mysqldump` : aucune de ses données ne commence une ligne.
    mysql: bool,
    /// Le mot au hasard de `pg_dump`.
    mot: Vec<u8>,
    etat: Ligne,
    vu: Mesure,
    /// Empreinte de la ligne en cours, si elle est commencée.
    ligne: Option<DefaultHasher>,
}

enum Ligne {
    Debut,
    Comptee,
    Passee,
}

/// Où en est la lecture d'un export.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lieu {
    /// Avant la première instruction : des commentaires.
    Entete,
    Corps,
    /// Les lignes d'un `COPY … FROM stdin;`.
    Donnees,
}

/// La version de l'outil et du serveur, dans l'en-tête : elle change avec l'image.
const VERSIONS: [&[u8]; 3] = [
    b"-- Dumped from database version ",
    b"-- Dumped by pg_dump version ",
    b"-- Server version",
];
/// De même, et cela dit qui a écrit l'export.
const MYSQL: [&[u8]; 2] = [b"-- MySQL dump ", b"-- MariaDB dump "];
/// Fin d'une ligne qui ouvre des données.
const COPY: &[u8] = b" FROM stdin;\n";
/// Assez du début d'une ligne pour la reconnaître.
const DEBUT: usize = 128;

impl Controle {
    fn new() -> Self {
        Controle {
            somme: ring::digest::Context::new(&ring::digest::SHA256),
            debut: vec![],
            lieu: Lieu::Entete,
            fin: None,
            mysql: false,
            mot: vec![],
            etat: Ligne::Debut,
            vu: Mesure::default(),
            ligne: None,
        }
    }

    fn lire(&mut self, mut octets: &[u8]) {
        while !octets.is_empty() {
            if let Ligne::Debut = self.etat {
                let voulu = octets.len().min(DEBUT - self.debut.len());
                let fin = octets[..voulu].iter().position(|o| *o == b'\n');
                let (debut, suite) = octets.split_at(fin.map_or(voulu, |f| f + 1));
                self.debut.extend_from_slice(debut);
                octets = suite;
                if fin.is_some() || self.debut.len() == DEBUT {
                    self.commencer(fin.is_some());
                }
                continue;
            }
            let fin = octets.iter().position(|o| *o == b'\n');
            let (ligne, suite) = octets.split_at(fin.map_or(octets.len(), |f| f + 1));
            if let Ligne::Comptee = self.etat {
                self.compter(ligne);
            }
            if fin.is_some() {
                self.etat = Ligne::Debut;
            }
            octets = suite;
        }
    }

    /// Le début d'une ligne est là, ou toute la ligne.
    fn commencer(&mut self, entiere: bool) {
        let debut = std::mem::take(&mut self.debut);
        let passee = self.passer(&debut);
        if !passee {
            self.compter(&debut);
        }
        self.etat = match (entiere, passee) {
            (true, _) => Ligne::Debut,
            (false, true) => Ligne::Passee,
            (false, false) => Ligne::Comptee,
        };
    }

    /// Vrai si la ligne change sans que la base change : `pg_dump` y met un mot au hasard,
    /// `mysqldump` la date, et tous deux leur version. Jamais une donnée.
    fn passer(&mut self, ligne: &[u8]) -> bool {
        let est = |debuts: &[&[u8]]| debuts.iter().any(|d| ligne.starts_with(d));
        if self.lieu == Lieu::Donnees {
            if ligne == b"\\.\n" {
                self.lieu = Lieu::Corps;
            }
            return false;
        }
        if let Some(mot) = ligne.strip_prefix(b"\\unrestrict ") {
            return !self.mot.is_empty() && mot.trim_ascii() == self.mot;
        }
        if self.mysql && ligne.starts_with(b"-- Dump completed on ") {
            return true;
        }
        if self.lieu == Lieu::Entete {
            if let Some(mot) = ligne.strip_prefix(b"\\restrict ") {
                self.mot = mot.trim_ascii().to_vec();
                return true;
            }
            if est(&MYSQL) {
                self.mysql = true;
                return true;
            }
            if est(&VERSIONS) {
                return true;
            }
        }
        if ligne.starts_with(b"\\connect ") {
            // `pg_dumpall` : l'en-tête d'une autre base suit.
            self.lieu = Lieu::Entete;
        } else if ligne != b"\n" && !est(&[b"--", b"/*"]) {
            self.lieu = Lieu::Corps;
        }
        self.fin = (!self.mysql && ligne.starts_with(b"COPY ")).then(Vec::new);
        false
    }

    /// Un morceau d'une seule ligne, sa fin comprise si elle y est.
    fn compter(&mut self, morceau: &[u8]) {
        if let Some(fin) = &mut self.fin {
            fin.extend_from_slice(&morceau[morceau.len().saturating_sub(COPY.len())..]);
            if fin.ends_with(COPY) {
                self.lieu = Lieu::Donnees;
            }
            fin.drain(..fin.len().saturating_sub(COPY.len()));
        }
        self.somme.update(morceau);
        self.vu.octets += morceau.len() as u64;
        self.ligne.get_or_insert_default().write(morceau);
        if morceau.ends_with(b"\n") {
            self.finir_ligne();
        }
    }

    fn finir_ligne(&mut self) {
        self.fin = None;
        if let Some(l) = self.ligne.take() {
            self.vu.lignes += 1;
            self.vu.melange = self.vu.melange.wrapping_add(l.finish());
        }
    }

    fn finir(mut self) -> Mesure {
        if !self.debut.is_empty() {
            self.commencer(false);
        }
        self.finir_ligne();
        Mesure {
            somme: self.somme.finish().as_ref().to_vec(),
            ..self.vu
        }
    }
}

/// Une base rechargée à part, puis exportée à nouveau.
pub(super) struct Rechargee {
    /// L'export a été lu sans verrou.
    pub(super) sans_verrou: bool,
    /// Ce que la copie contenait.
    pub(super) avant: Mesure,
    pub(super) controle: Recontrole,
}

/// Ce que le nouvel export a donné.
pub(super) enum Recontrole {
    /// Le service n'a plus d'`export`.
    Sans,
    /// Il n'a pas pu être fait.
    Rate(Echec),
    /// `encore` : un second export de la même base, s'il a servi à voir ce qui change seul.
    Fait {
        apres: Mesure,
        encore: Option<Mesure>,
    },
}

/// Une liste bornée, et le nombre de ce qui n'y est pas.
fn borner(l: impl IntoIterator<Item = Value>, max: usize) -> Vec<Value> {
    l.into_iter().take(max).collect()
}

/// Des phrases, bornées ; la dernière dit combien manquent.
fn dites(l: &[String], max: usize) -> Vec<Value> {
    let mut dit = borner(l.iter().map(|a| json!(court(a))), max);
    if l.len() > dit.len() {
        dit.push(json!(format!("… et {} autre(s)", l.len() - dit.len())));
    }
    dit
}

fn court(s: &str) -> String {
    match s.char_indices().nth(LONGUEUR) {
        Some((fin, _)) => format!("{}…", &s[..fin]),
        None => s.to_owned(),
    }
}

/// Des noms à la suite, et combien ne sont pas montrés.
fn quelques<S: AsRef<str>>(noms: &[S]) -> String {
    let mut t = String::new();
    for (i, n) in noms.iter().enumerate() {
        let n = n.as_ref();
        if i > 0 && t.len() + n.len() > LONGUEUR / 2 {
            return format!("{t} et {} autre(s)", noms.len() - i);
        }
        if i > 0 {
            t.push_str(", ");
        }
        t.extend(n.chars().take(LONGUEUR / 2));
    }
    t
}

fn manquants(l: &[NonCopie]) -> impl Iterator<Item = Value> {
    l.iter()
        .map(|n| json!({ "chemin": court(&n.chemin), "raison": court(&n.raison) }))
}

/// Pour `lister` et l'accord.
fn montrer(i: &Instantane, max: usize) -> Value {
    json!({
        "copie": i.id.to_string(),
        "date": secondes(i.date),
        "octets": i.octets,
        "nouveaux": i.nouveaux,
        "complet": i.complet,
        "non_copies_total": i.non_copies_total,
        "non_copies": borner(manquants(&i.non_copies), max),
        "changes": i.changes,
        "changes_pendant": borner(i.changes_pendant.iter().map(|c| json!(court(c))), max),
        "alertes": dites(&i.alertes, max),
    })
}

/// Ce que cette copie ne remettra pas : ce qu'elle fait perdre, puis les volumes à
/// garder qu'elle n'a pas.
fn laisses(s: &ServiceSpec, copie: &Instantane) -> (Vec<String>, Vec<String>) {
    let (mut perdus, mut restent) = (vec![], vec![]);
    for (n, v) in &s.volumes {
        let n = n.as_str();
        let chemins = copie.chemins.iter().map(|c| c.trim_matches('/'));
        let siens: Vec<&str> = chemins.filter(|c| volume_de(c) == n).collect();
        if siens.is_empty() {
            if !v.ephemere {
                restent.push(format!(
                    "volume `{n}` : il n'est pas dans la copie, elle ne le rend pas"
                ));
            }
        } else if !siens.contains(&n) {
            perdus.push(format!(
                "volume `{n}` : tout ce qui n'est pas dans la copie sera perdu ; elle n'a que {}",
                quelques(&siens)
            ));
        }
    }
    let exclus = s.sauvegarde.as_ref().map_or(&[][..], |r| &r.exclure);
    if !exclus.is_empty() {
        perdus.push(format!(
            "`exclure` les tient hors des copies, ils ne reviendront pas : {}",
            quelques(exclus)
        ));
    }
    (perdus, restent)
}

impl Coffre {
    /// Lance une restauration, dans sa propre tâche.
    pub fn restaurer(self: Arc<Self>, r: Restauration) -> Live {
        let (input, recu) = mpsc::channel(8);
        let (dire, output) = mpsc::channel(64);
        tokio::spawn(async move {
            let poste = Poste(dire);
            let service = nom(&r.service);
            let fait = match self.mener_restauration(&r, &poste, recu).await {
                Ok(v) => {
                    ruche_journal::info!("{service} : {}", v["fait"].as_str().unwrap_or("fait"));
                    poste.donner(&v).await;
                    ("terminé".to_owned(), 0)
                }
                Err(e) => {
                    ruche_journal::warn!("{service} : pas restauré : {e}");
                    poste.donner(&refusee(&e)).await;
                    (e.to_string(), 1)
                }
            };
            // `--renoncer` ou `--annuler` : une copie qui attendait peut partir.
            self.horaires.revoir.notify_one();
            let (raison, code) = fait;
            let _ = poste.0.send(Trame::Cloture { raison, code }).await;
        });
        Live { input, output }
    }

    async fn mener_restauration(
        &self,
        r: &Restauration,
        poste: &Poste,
        recu: mpsc::Receiver<Trame>,
    ) -> Result<Value, Echec> {
        let _en_cours = self.entrer().await?;
        let service = nom(&r.service);
        if r.annuler
            && let Some(fait) = self.reprises.annuler(&service)
        {
            return fait.map(|()| {
                json!({ "fait": "restauration en cours arrêtée, rien n'a changé pour le service" })
            });
        }
        let (place, annule) = self.reprises.inscrire(&service)?;
        // Un essai lui laisse la mémoire, la place et les disques.
        let _appel = self.essais.ecarter().await;
        let mut coupure = Coupure {
            arret: self.arret.subscribe(),
            annule,
            recu,
            essai: false,
        };
        let s = self.service(&r.service)?;
        if r.annuler {
            return self.revenir(&s, poste, &mut coupure, &place).await;
        }
        if r.renoncer {
            return self.renoncer(&s, poste, &mut coupure, &place).await;
        }
        let (candidats, pannes) = self.candidats(&s, r, poste, &mut coupure).await?;
        let prete = self.preparer(&s, r, candidats, r.avant, poste, &mut coupure);
        let mut prete = prete.await?;
        prete.alertes.extend(pannes);
        self.accorder(&s, prete, poste, &mut coupure, &place).await
    }

    pub(super) fn ici_id(&self) -> Result<u64, Echec> {
        Ok(self.state.vue().map_err(|e| interne(e.to_string()))?.id)
    }

    pub(super) fn service(&self, k: &ObjectKey) -> Result<ServiceSpec, Echec> {
        let state = self.state.read();
        match state.get(k).map(|v| &v.value) {
            Some(Object::Service(s)) => self.d_ici(&state, s).map(|()| s.clone()),
            _ => Err(Echec::new(
                "R1726",
                format!(
                    "aucun service `{}` : `ruche apply` d'abord, puis relancez",
                    nom(k)
                ),
            )),
        }
    }

    /// Dépôts où chercher : ceux des disques dans l'ordre de [`Coffre::ou_chercher`], un
    /// disque en retard après les autres ; puis les anciens, leurs copies sont plus
    /// vieilles. Avec eux, les disques qui n'ont pas pu être regardés.
    pub(super) async fn candidats(
        &self,
        s: &ServiceSpec,
        r: &Restauration,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<(Vec<Depuis>, Vec<String>), Echec> {
        let disques = self.ou_chercher(s, r)?;
        // Un seul disque, ou une copie nommée : aucun ordre à trouver.
        let simple = disques.len() == 1 || r.copie.is_some();
        let mut sans_suivi = false;
        let (mut premiers, mut anciens) = (vec![], vec![]);
        let mut pannes = vec![];
        for (disque, date) in disques {
            let nom_disque = disque.name.clone();
            let autres = async { Ok(self.anciens(&disque).await) };
            let (mut autres, panne) = coupure.sous(autres).await?;
            autres.iter_mut().for_each(|d| d.avant = r.avant);
            pannes.extend(panne.map(|e| format!("disque « {nom_disque} » : {}", e.texte)));
            let ici = Depuis {
                disque,
                depot: Ou::Ici,
                avant: r.avant,
            };
            if simple || date.is_some() {
                premiers.push((ici, date));
                anciens.extend(autres);
                continue;
            }
            // Aucun suivi, comme sur un serveur remonté : ses copies disent leur date.
            sans_suivi = true;
            let dit = format!("recherche des dernières copies du disque « {nom_disque} »");
            poste.avis(dit).await;
            let mut muet = false;
            for depuis in std::iter::once(ici).chain(autres) {
                let mut date = None;
                if !muet {
                    match coupure
                        .sous(self.copies(&depuis, &nom(&r.service), coupure.lire()))
                        .await
                    {
                        Ok((l, _)) => date = l.last().map(|i| secondes(i.date)),
                        Err(e) if coupee(&e) => return Err(e),
                        // Il sera nommé à la vraie lecture.
                        Err(e) => muet = illisible(&e),
                    }
                }
                premiers.push((depuis, date));
            }
        }
        if sans_suivi {
            // Rien ne dit quel disque est d'ordinaire à jour : la plus récente d'abord.
            premiers.sort_by_key(|(_, date)| std::cmp::Reverse(*date));
        }
        let tous = ranger(premiers).into_iter().chain(anciens);
        Ok((tous.collect(), pannes))
    }

    /// Disques où chercher : ceux du service dans l'ordre de `vers`, puis les autres de
    /// cette machine ; et la date de la dernière copie, d'après le suivi.
    pub(super) fn ou_chercher(
        &self,
        s: &ServiceSpec,
        r: &Restauration,
    ) -> Result<Vec<(DisqueSpec, Option<u64>)>, Echec> {
        let state = self.state.read();
        let tous: Vec<DisqueSpec> = disques(&state).cloned().collect();
        if let Some(voulu) = &r.depuis {
            let trouve: Vec<_> = tous.into_iter().filter(|d| d.name == *voulu).collect();
            return match trouve.is_empty() {
                true => Err(Echec::new(
                    "R1726",
                    format!("aucun disque de sauvegarde « {voulu} » : `ruche disque` les montre"),
                )),
                false => Ok(trouve.into_iter().map(|d| (d, None)).collect()),
            };
        }
        let porteur = Porteur::de(&state, &self.state.placement(&state), s);
        let siens = destinations(&state, &porteur, s).unwrap_or_default();
        let siens: Vec<DisqueSpec> = siens.into_iter().filter_map(|(_, d)| d).collect();
        let autres = tous
            .into_iter()
            .filter(|d| porteur.a(d) && !siens.iter().any(|m| m.name == d.name));
        let voulus: Vec<DisqueSpec> = siens.iter().cloned().chain(autres).collect();
        let suivi = self.suivis.lire();
        let suivi = suivi.get(&nom(&r.service));
        let dates = voulus.into_iter().map(|d| {
            let c = suivi.and_then(|s| s.get(d.name.as_str()));
            let date = c.and_then(derniere).map(|c| c.date);
            (d, date)
        });
        let dates: Vec<_> = dates.collect();
        match dates.is_empty() {
            true => Err(Echec::new(
                "R1726",
                "aucun disque de sauvegarde n'est déclaré sur cette machine",
            )),
            false => Ok(dates),
        }
    }

    /// Le dépôt de cette machine sur ce disque, d'après sa fiche.
    fn depot_d_ici(&self, d: &DisqueSpec, ici: u64) -> Result<Source, Echec> {
        let fiche = Fiche::de(&self.state.read(), d, ici);
        match fiche.id {
            Some(id) if fiche.machine == ici => Ok(Source {
                dossier: Endroit::de(d),
                machine: ici,
                numero: fiche.numero,
                id,
            }),
            _ => Err(Echec::new(
                "R1726",
                format!(
                    "cette machine n'a encore rien copié sur le disque « {} »",
                    d.name
                ),
            )),
        }
    }

    /// Ce dépôt, nommé pour de bon : « celui d'ici » en change avec `cle --renouveler`.
    fn figer(&self, d: &Depuis) -> Result<Depuis, Echec> {
        let mut fige = d.clone();
        if d.depot == Ou::Ici {
            let source = self.depot_d_ici(&d.disque, self.ici_id()?)?;
            fige.depot = Ou::Ancien(source.numero);
        }
        Ok(fige)
    }

    /// Les autres dépôts où chercher sur ce disque, du plus récent au plus ancien : ceux
    /// dont l'état a la clé, et ceux que le disque porte vraiment. Un état remonté peut
    /// être d'avant sa fiche. L'échec : sans fiche, le disque n'a pas pu être regardé.
    pub(super) async fn anciens(&self, d: &DisqueSpec) -> (Vec<Depuis>, Option<Echec>) {
        let Ok(ici) = self.ici_id() else {
            return (vec![], None);
        };
        let (mut numeros, dernier) = {
            let state = self.state.read();
            let fiche = Fiche::de(&state, d, ici);
            // Pas encore de copie sous la clé neuve : c'est encore lui, `Ou::Ici`.
            let sien = fiche.id.is_some() && fiche.machine == ici;
            let connus = keyring::anciens_depots(&state, ici);
            (connus, sien.then_some(fiche.numero))
        };
        let panne = match self.presents(d, ici).await {
            Ok(n) => {
                numeros.extend(n);
                None
            }
            // Avec une fiche, `Ou::Ici` la dira.
            Err(e) => dernier.is_none().then_some(e),
        };
        numeros.retain(|n| Some(*n) != dernier);
        numeros.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
        numeros.dedup();
        let anciens = numeros.into_iter().map(|n| Depuis {
            disque: d.clone(),
            depot: Ou::Ancien(n),
            avant: None,
        });
        (anciens.collect(), panne)
    }

    /// Le mot de passe d'un dépôt, d'après l'état et le `ruche.cle` qu'il porte. Faux
    /// si ce n'est qu'un essai : le dépôt est peut-être celui d'une autre machine.
    async fn mot_du_depot(
        &self,
        ou: &Ou,
        source: &Source,
        sur_disque: &[u8],
    ) -> Result<(MotDePasse, bool), Echec> {
        let verrou = |_| Echec::new("R1400", "Ruche est verrouillé");
        let ici = self.ici_id()?;
        let c = match self.keyring.copie(ici).await {
            Ok(c) => Some(c),
            // Sans savoir lequel est en service, un dépôt se relit quand même.
            Err(_) if keyring::numero_copie(&self.state, ici).is_none() => None,
            Err(e) => return Err(verrou(e)),
        };
        let etat = || {
            let a = self.keyring.copie_ancienne(source.machine, source.numero)?;
            cle::deriver(&a.maitre, &a.cle).ok()
        };
        let disque = || {
            let (_, k) = cle::lire(sur_disque).ok()?;
            cle::deriver(&c.as_ref()?.maitre, &k).ok()
        };
        // Le numéro d'une machine d'ailleurs peut être celui d'une autre d'ici : son
        // disque d'abord. Il ne suit pas un `ruche rekey` fait depuis ; l'état, si.
        let mot = match ou {
            Ou::Serveur(_) => disque()
                .map(|m| (m, true))
                .or_else(|| Some((etat()?, false))),
            Ou::Ici | Ou::Ancien(_) => etat().or_else(disque).map(|m| (m, true)),
        };
        mot.ok_or_else(cle_fermee)
    }

    /// Ouvre un dépôt pour le relire, sans attendre la fin d'une copie.
    pub(super) async fn relire(
        &self,
        depuis: &Depuis,
        usage: Usage,
        volumes: Vec<(String, PathBuf)>,
        tube: Option<std::os::fd::OwnedFd>,
    ) -> Result<Enfant, Echec> {
        let ici = self.ici_id()?;
        let d = &depuis.disque;
        let source = match &depuis.depot {
            Ou::Serveur(s) => s.clone(),
            Ou::Ici => self.depot_d_ici(d, ici)?,
            Ou::Ancien(numero) => Source {
                dossier: Endroit::de(d),
                machine: ici,
                numero: *numero,
                id: String::new(),
            },
        };
        let appel = self.menages.ecarter(d.name.as_str()).await;
        // Une suite ou un essai dure des heures : personne d'autre n'attend sa fin.
        let quoi = match usage {
            Usage::Suivre => "suite",
            Usage::Essayer | Usage::RendreAPart => "essai",
            _ => "lecture",
        };
        let tour = self.file(&format!("{quoi} {}", d.name)).lock_owned().await;
        let but = match (depuis.avant, usage) {
            (Some(t), _) => But::Avant(t),
            (None, Usage::Essayer | Usage::RendreAPart) => But::Essayer,
            (None, _) => But::Lire,
        };
        let porte = match (&depuis.depot, &source.dossier) {
            // Son dossier est sur cette machine.
            (Ou::Serveur(_), Endroit::Dossier(_)) => None,
            _ => {
                let porte = self.porte(d, source.numero, but, self.delais.muet);
                porte.await?
            }
        };
        let ailleurs = porte.as_ref().is_some_and(|p| p.loin.is_some());
        let (dossier, distant) = source.dossier.lieu();
        let mission = Mission {
            usage,
            cgroup: None,
            disque: Disque {
                nom: d.name.to_string(),
                dossier,
                distant,
                depot: nom_depot(source.machine, source.numero),
                connu: true,
                precedent: None,
                accepte: true,
                generation: 0,
            },
            volumes,
            donnees: vec![],
            battement: BATTEMENT.min(self.delais.muet / 5),
            loin: None,
            tenir: Tenir::default(),
            cache: None,
        };
        let mut e = self.lancer_vers(porte, mission, tube, tour).await?;
        e.appel = Some(appel);
        match e.lire().await {
            Ok(Nouvelle::Disque) => e.muet = self.delais.muet,
            r => return Err(refus(r)),
        }
        let sur_disque = match e.lire().await {
            Ok(Nouvelle::Cle(c)) => c,
            r => return Err(refus(r)),
        };
        let (mot, sur) = self
            .mot_du_depot(&depuis.depot, &source, &sur_disque)
            .await?;
        let ouvrir = Ordre::Ouvrir(Ouvrir {
            mot_de_passe: mot.to_string(),
            cle: vec![],
            generation: 0,
            // D'un ancien, l'état n'a que la clé : elle suffit à le reconnaître.
            attendu: Some(source.id.clone()).filter(|id| !id.is_empty()),
            jeton: e.tenir(&self.jetons),
        });
        e.dire(&ouvrir).await?;
        drop(ouvrir);
        match e.lire().await {
            Ok(Nouvelle::Pret(_)) => Ok(e),
            r => match refus(r) {
                x if x.code == "R1703" && ailleurs && depuis.avant.is_some() => Err(Echec::new(
                    "R1726",
                    format!("rien n'était encore arrivé sur « {} » à cette date", d.name),
                )),
                x if x.code == "R1703" && !sur => Err(cle_fermee()),
                // Son dossier est là : ce n'est plus « pas sur ce disque ».
                x if x.code == "R1703" && depuis.depot.ancien() => Err(Echec::new(
                    "R1728",
                    format!(
                        "le dépôt `{}` est là, mais la clé gardée ne l'ouvre pas",
                        nom_depot(source.machine, source.numero)
                    ),
                )),
                x => Err(x),
            },
        }
    }

    /// Les copies d'un service. `usage` : un essai ne passe pas pour une copie chez celui
    /// qui a le disque.
    pub(super) async fn copies(
        &self,
        d: &Depuis,
        service: &str,
        usage: Usage,
    ) -> Result<(Vec<Instantane>, Illisibles), Echec> {
        let mut e = self.relire(d, usage, vec![], None).await?;
        let lues = lister(&mut e, service).await;
        e.sortir().await;
        lues
    }

    /// Les copies d'un service sur ce disque, anciens dépôts compris, de la plus
    /// ancienne à la plus récente.
    async fn toutes(&self, d: &DisqueSpec, service: &str) -> Result<Lues, Echec> {
        let ici = Depuis {
            disque: d.clone(),
            depot: Ou::Ici,
            avant: None,
        };
        let (mut l, mut manque) = (Lues::default(), None);
        match self.copies(&ici, service, Usage::Lire).await {
            Ok((copies, abimees)) => (l.copies, l.abimees) = (copies, abimees.nombre),
            Err(e) if illisible(&e) => return Err(e),
            Err(e) => manque = Some(e),
        }
        let (anciens, panne) = self.anciens(d).await;
        // Sans fiche, « rien copié ici » ne dit pas que le disque ne se lit pas.
        manque = panne.or(manque);
        for a in anciens {
            match self.copies(&a, service, Usage::Lire).await {
                Ok((copies, abimees)) => {
                    l.copies.extend(copies);
                    l.abimees += abimees.nombre;
                }
                // Il n'est pas sur ce disque.
                Err(e) if e.code == "R1703" => {}
                Err(e) => l.pannes.push(format!("un ancien dépôt : {}", e.texte)),
            }
        }
        match manque {
            Some(e) if l.copies.is_empty() => return Err(e),
            // Rien copié depuis `cle --renouveler`, ou jamais.
            Some(e) if e.code == "R1726" => {}
            Some(e) => l.pannes.push(format!("le dépôt en service : {}", e.texte)),
            None => {}
        }
        l.copies.sort_by_key(|i| (i.date, i.id));
        Ok(l)
    }

    /// Les copies de ces services dans ce dépôt, ouvert une seule fois, et celles qui ne
    /// se lisent pas.
    pub(super) async fn copies_de(
        &self,
        d: &Depuis,
        services: &[String],
    ) -> Result<(BTreeMap<String, Vec<Instantane>>, Illisibles), Echec> {
        let mut e = self.relire(d, Usage::Lire, vec![], None).await?;
        let (mut tout, mut illisibles) = (BTreeMap::new(), Illisibles::default());
        for s in services {
            let copies;
            (copies, illisibles) = lister(&mut e, s).await?;
            tout.insert(s.clone(), copies);
        }
        e.sortir().await;
        Ok((tout, illisibles))
    }

    /// Attend la réponse à un ordre en disant ce qui avance. Arrêté, il laisse au
    /// processus le temps de rendre le verrou du dépôt.
    async fn suivre(
        &self,
        e: &mut Enfant,
        quoi: &str,
        reserve: Option<&Reserve>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Nouvelle, Echec> {
        let mut dit = Instant::now();
        loop {
            let lu = tokio::select! {
                r = e.lire() => r,
                pourquoi = coupure.attendre() => {
                    e.sortir().await;
                    return Err(pourquoi);
                }
            };
            match lu {
                Ok(Nouvelle::Avancement(fait, total)) => {
                    if let Some(r) = reserve {
                        r.avance(fait);
                    }
                    if dit.elapsed() >= AVIS && total > 0 {
                        dit = Instant::now();
                        let part = (fait.min(total) as u128 * 100 / total as u128) as u64;
                        let (f, t) = (human(fait), human(total));
                        poste.avis(format!("{quoi} : {part} % ({f} sur {t})")).await;
                    }
                }
                // Redit à la fin, par `Extrait`.
                Ok(Nouvelle::SansVerrou) => {}
                Ok(Nouvelle::Echec(e)) | Err(e) => return Err(e),
                Ok(n) => return Ok(n),
            }
        }
    }

    /// Prépare les volumes neufs, depuis la meilleure copie qui se lit. `avant` :
    /// seulement celles commencées avant cette heure.
    pub(super) async fn preparer(
        &self,
        s: &ServiceSpec,
        r: &Restauration,
        candidats: Vec<Depuis>,
        avant: Option<u64>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Prete, Echec> {
        let service = nom(&r.service);
        // Avec le disque où une copie n'était pas, si c'est tout ce qu'il y a à en dire.
        let mut alertes: Vec<(Option<Name>, String)> = vec![];
        let garder = |p: &mut Prete,
                      dites: Vec<(Option<Name>, String)>,
                      manquee: Option<SystemTime>,
                      illisibles: Vec<(Name, Illisibles)>| {
            let prise = p.choisie.copie.date;
            if let Some(m) = manquee.filter(|m| *m > prise && r.copie.is_none()) {
                p.pertes.push(format!(
                    "la copie du {} est abîmée : celle du {} la remplace",
                    jour(secondes(m)),
                    jour(secondes(prise))
                ));
            }
            // Nommée, c'est elle qui était voulue.
            if r.copie.is_none() {
                p.douter(&illisibles);
            }
            // Trouvée dans un autre dépôt du même disque : elle y est donc.
            let ici = Some(p.choisie.depuis.disque.name.clone());
            let dites = dites.into_iter().filter(|(d, _)| *d != ici);
            p.alertes.extend(dites.map(|(_, t)| t));
        };
        // Copies plus récentes que celle rendue, mais abîmées : la date de la dernière.
        let mut manquee: Option<SystemTime> = None;
        let mut illisibles: Vec<(Name, Illisibles)> = vec![];
        // Disques dont rien ne se lit : leurs anciens dépôts non plus.
        let mut muets = vec![];
        // La meilleure à défaut : quelque chose y manque.
        let mut partielle: Option<Prete> = None;
        let mut derniere: Option<Echec> = None;
        for depuis in candidats {
            let d = &depuis.disque;
            let ancien = depuis.depot.ancien();
            if ancien && muets.contains(&d.name) {
                continue;
            }
            let quoi = match ancien {
                true => "lecture d'un ancien dépôt du disque",
                false => "lecture du disque",
            };
            poste.avis(format!("{quoi} « {} »", d.name)).await;
            let mut visee = None;
            let essai = async {
                let (copies, abimees) = coupure
                    .sous(self.copies(&depuis, &service, coupure.lire()))
                    .await?;
                illisibles.push((d.name.clone(), abimees));
                // Chez une autre machine, l'heure d'arrivée a déjà trié, à son horloge.
                let trie = depuis.avant.is_some()
                    && self.voisine(&self.state.read(), &depuis.disque)?.is_some();
                let copies = jusque(copies, avant.filter(|_| !trie));
                let (copie, complete) = choisir(copies, r.copie.as_deref())?;
                visee = Some(copie.date);
                let choisie = Choisie {
                    depuis: depuis.clone(),
                    copie,
                    complete,
                };
                if let Some(p) = &partielle {
                    // Ce qui est prêt ne se refait que pour mieux.
                    if !choisie.copie.complet && p.choisie.copie.complet {
                        return Err(Echec::new("R1728", "la copie est incomplète"));
                    }
                    self.verifier(&choisie, poste, coupure).await?;
                }
                self.remplir(s, choisie, poste, coupure).await
            };
            let fait = essai.await;
            if fait.as_ref().map_or(true, |p| abimee(&p.revenu)) {
                manquee = manquee.max(visee);
            }
            match fait {
                Ok(p) if abimee(&p.revenu) => {
                    let texte = format!(
                        "la copie du disque « {} » est abîmée : il y manque {} fichier(s) ou dossier(s)",
                        d.name, p.revenu.manquants_total
                    );
                    poste.avis(&texte).await;
                    alertes.push((None, texte));
                    if partielle.as_ref().is_none_or(|a| p.trous() < a.trous()) {
                        partielle = Some(p);
                    }
                    if r.copie.is_some() {
                        break;
                    }
                }
                Ok(mut p) => {
                    garder(&mut p, alertes, manquee, illisibles);
                    self.retard(&mut p, &service);
                    return Ok(p);
                }
                // Ce qui est prêt l'emporte sur toute autre panne.
                Err(e) if coupee(&e) || partielle.is_none() && definitive(&e) => return Err(e),
                // Pas sur ce disque, ou pas cette copie : rien à en dire.
                Err(e) if ancien && matches!(&*e.code, "R1703" | "R1726") => {}
                Err(e) => {
                    if illisible(&e) {
                        muets.push(d.name.clone());
                    }
                    let texte = format!("disque « {} » : {}", d.name, e.texte);
                    poste.avis(&texte).await;
                    let absente = (e.code == "R1726").then(|| d.name.clone());
                    alertes.push((absente, texte));
                    // « Aucune copie ici » ne cache pas une vraie panne.
                    if derniere.as_ref().is_none_or(|a| a.code == "R1726") {
                        derniere = Some(e);
                    }
                }
            }
        }
        match partielle {
            Some(mut p) => {
                garder(&mut p, alertes, manquee, illisibles);
                self.retard(&mut p, &service);
                Ok(p)
            }
            None => {
                let e = derniere.unwrap_or_else(|| Echec::new("R1726", "aucune copie"));
                match alertes.len() {
                    0 | 1 => Err(e),
                    _ => {
                        let tout: Vec<_> = alertes.into_iter().map(|(_, t)| t).collect();
                        Err(Echec::new(&e.code, tout.join(" ; ")))
                    }
                }
            }
        }
    }

    /// Dit si une copie plus récente est ailleurs.
    fn retard(&self, p: &mut Prete, service: &str) {
        let suivi = self.suivis.lire();
        let prise = secondes(p.choisie.copie.date);
        for (d, s) in suivi.get(service).into_iter().flatten() {
            let plus = derniere(s).is_some_and(|c| c.date > prise + RETARD);
            if plus && *d != p.choisie.depuis.disque.name.to_string() {
                p.alertes
                    .push(format!("le disque « {d} » a une copie plus récente"));
            }
        }
    }

    async fn verifier(
        &self,
        c: &Choisie,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<(), Echec> {
        let mut e = coupure
            .sous(self.relire(&c.depuis, coupure.lire(), vec![], None))
            .await?;
        e.dire(&Ordre::Verifier(c.copie.id.to_string())).await?;
        let quoi = format!(
            "contrôle de la copie du disque « {} »",
            c.depuis.disque.name
        );
        let n = self.suivre(&mut e, &quoi, None, poste, coupure).await?;
        e.sortir().await;
        match n {
            Nouvelle::Verifiee => Ok(()),
            n => Err(refus(Ok(n))),
        }
    }

    /// Si cette copie est lue dans la corbeille d'une autre machine : celle-ci la vide à
    /// son heure, et n'attend pas une restauration qui dure.
    fn vidable(&self, d: &Depuis) -> Result<bool, Echec> {
        Ok(d.avant.is_some() && self.voisine(&self.state.read(), &d.disque)?.is_some())
    }

    /// Remplit des volumes neufs avec cette copie.
    async fn remplir(
        &self,
        s: &ServiceSpec,
        choisie: Choisie,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Prete, Echec> {
        let service = format!("{}/{}", s.namespace, s.name);
        let export = est_un_export(&choisie.copie, s);
        let (mut alertes, mut pertes) = (vec![], vec![]);
        alertes.extend(du_futur(choisie.copie.date, SystemTime::now()));
        let mut volumes: Vec<String> = vec![];
        if export {
            if s.load.is_none() {
                return Err(Echec::new(
                    "R1729",
                    "cette copie est un export, et le service n'a pas de `[load]` pour le recharger",
                ));
            }
            let gardes = s.volumes.iter().filter(|(_, v)| !v.ephemere);
            volumes = gardes.map(|(n, _)| n.to_string()).collect();
            if volumes.is_empty() {
                return Err(Echec::new(
                    "R1729",
                    "ce service n'a aucun volume à garder où recharger l'export",
                ));
            }
        } else {
            for c in &choisie.copie.chemins {
                let v = volume_de(c);
                if volumes.iter().any(|n| n == v) {
                    continue;
                }
                match s.volumes.keys().any(|n| n.as_str() == v) {
                    true => volumes.push(v.to_owned()),
                    false => {
                        let a = format!(
                            "volume `{v}` de la copie : le service ne l'a plus, il est laissé de côté"
                        );
                        if !alertes.contains(&a) {
                            alertes.push(a);
                        }
                    }
                }
            }
            if volumes.is_empty() {
                return Err(Echec::new(
                    "R1726",
                    "aucun volume de cette copie n'est encore dans le service",
                ));
            }
        }
        match export {
            true if volumes.len() > 1 => pertes.push(format!(
                "un export ne rend que la base : tout le reste de ces volumes sera perdu : {}",
                quelques(&volumes)
            )),
            true => {}
            false => {
                let (perdus, absents) = laisses(s, &choisie.copie);
                alertes.splice(0..0, perdus);
                pertes = absents;
            }
        }
        let racine = self.hote.racine();
        // Ce qui s'efface encore compterait comme pris.
        let attendre = async {
            reprise::attendre_effacements(&racine).await;
            Ok(())
        };
        coupure.sous(attendre).await?;
        let reserve = self
            .assez_de_place(s, &choisie.copie, export, &volumes, 0, &mut alertes)
            .await?;
        let neufs = Lieux::new(&racine, &service).neufs(coupure.essai);
        let tot = s.sauvegarde.as_ref().map(|r| r.demarrer_apres.clone());
        let mut tot = tot.unwrap_or_default();
        if !tot.is_empty() && self.vidable(&choisie.depuis)? {
            tot.clear();
            alertes.push(VIDABLE.into());
        }
        let debut = Instant::now();
        let revenu = match export {
            true => {
                let r = self
                    .recharger(s, &choisie, &neufs, false, poste, coupure)
                    .await?;
                match &r.controle {
                    Recontrole::Sans => alertes.push(
                        "base rechargée, mais pas contrôlée : le service n'a plus d'`export` à comparer"
                            .into(),
                    ),
                    Recontrole::Fait { apres, .. } if apres.pareille(&r.avant) => {}
                    Recontrole::Fait { .. } => alertes.push(
                        "base rechargée, mais son nouvel export n'est pas identique à la copie : contrôlez-la une fois relancée".into(),
                    ),
                    Recontrole::Rate(e) => alertes.push(format!(
                        "base rechargée, mais pas contrôlée : {}",
                        e.texte
                    )),
                }
                // Ceux-là n'ont servi qu'à la base à part.
                for v in s.volumes.keys().map(ToString::to_string) {
                    if !volumes.contains(&v) {
                        reprise::jeter_un(&neufs, &v);
                    }
                }
                Revenu {
                    sans_verrou: r.sans_verrou,
                    ..Revenu::default()
                }
            }
            false => {
                let vers = (&neufs, &volumes[..], &tot[..]);
                let r = self
                    .rendre(s, &choisie, vers, reserve.as_ref(), poste, coupure)
                    .await?;
                if !abimee(&r) {
                    self.essais.mesurer(&service, |m| {
                        let disque = choisie.depuis.disque.name.as_str();
                        let lu = Mesuree::new(r.octets, debut.elapsed(), true);
                        m.noter(disque, lu);
                        if !r.restes.is_empty() {
                            m.noter_premiers(&tot, r.octets);
                        }
                    });
                }
                r
            }
        };
        drop(reserve);
        let mut restes = vec![];
        if revenu.restes.is_empty() {
            reprise::jeter_un(&neufs, ATELIERS);
        } else {
            let depuis = self.figer(&choisie.depuis)?;
            let siens = revenu.restes.iter().map(|r| Reste {
                numero: 0,
                volume: r.volume.clone(),
                inode: 0,
                ne: None,
                depuis: depuis.clone(),
                copie: choisie.copie.id.to_string(),
                date: secondes(choisie.copie.date),
                tot: tot.clone(),
                fichiers: r.fichiers,
                octets: r.octets,
            });
            restes.extend(siens);
        }
        // Trop peu d'octets ne disent rien du débit.
        let mesure = revenu.octets >= MARGE && debut.elapsed() >= Duration::from_secs(2);
        let secondes = laisse(&restes).filter(|_| mesure).map(|(_, octets)| {
            let (reste, fait) = (u128::from(octets), u128::from(revenu.octets));
            (reste * debut.elapsed().as_secs_f64() as u128 / fait.max(1)) as u64
        });
        let entiers = revenu.entiers.iter();
        alertes.extend(entiers.map(|e| {
            format!("`demarrer_apres` laissé de côté, tout est rendu avant de repartir : {e}")
        }));
        if revenu.sans_verrou {
            alertes.push(format!(
                "disque « {} » : {SANS_VERROU}",
                choisie.depuis.disque.name
            ));
        }
        if !export && est_une_base(s) {
            alertes.push(
                "base de données copiée par ses fichiers : contrôlez-la une fois relancée".into(),
            );
        }
        Ok(Prete {
            choisie,
            revenu,
            neufs,
            volumes,
            restes,
            secondes,
            pertes,
            alertes,
        })
    }

    /// Dit avant de commencer s'il n'y aura pas assez de place, et la réserve. Une
    /// taille seulement annoncée ne refuse rien : le quota et le disque trancheront. `garder` :
    /// à laisser libre en plus.
    pub(super) async fn assez_de_place(
        &self,
        s: &ServiceSpec,
        copie: &Instantane,
        export: bool,
        volumes: &[String],
        garder: u64,
        alertes: &mut Vec<String>,
    ) -> Result<Option<Reserve>, Echec> {
        // La taille d'un export ne dit pas celle de la base : elle prendra à peu
        // près ce qu'elle prend aujourd'hui.
        let (taille, sure) = match (export, copie.occupe) {
            (true, _) => {
                let base = self.hote.occupe(s, volumes.to_vec()).await;
                (copie.octets.max(base), true)
            }
            (false, Some(n)) => (n, true),
            (false, None) => (copie.octets, false),
        };
        let mut trop = |texte: String| match sure {
            true => Err(Echec::new("R1727", texte)),
            false => {
                alertes.push(format!(
                    "{texte} ; c'est une taille annoncée, et tout a pourtant tenu"
                ));
                Ok(())
            }
        };
        if let [seul] = volumes
            && !export
        {
            let v = s.volumes.iter().find(|(n, _)| n.as_str() == seul);
            let max = v.and_then(|(_, v)| v.size).map(|m| m.0);
            if let Some(max) = max.filter(|m| taille > *m) {
                trop(format!(
                    "la copie fait {}, et le volume `{seul}` est limité à {}",
                    human(taille),
                    human(max)
                ))?;
            }
        }
        let marge = MARGE.saturating_add(garder);
        let voulu = taille.saturating_add(taille / 20).saturating_add(marge);
        let service = format!("{}/{}", s.namespace, s.name);
        let libre = || Ok(self.hote.libre()?.saturating_sub(self.a_venir()));
        let (libre, reserve) = self.reprises.reserver(&service, voulu, libre)?;
        if reserve.is_none() {
            trop(format!(
                "pas assez de place pour un volume neuf à côté de l'ancien : il faut {}, il reste {}",
                human(voulu),
                human(libre)
            ))?;
        }
        Ok(reserve)
    }

    async fn rendre(
        &self,
        s: &ServiceSpec,
        c: &Choisie,
        (vers, volumes, tot): (&Neufs, &[String], &[String]),
        reserve: Option<&Reserve>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Revenu, Echec> {
        let neufs = self.hote.neufs(s, volumes.to_vec(), &vers.dossier);
        let neufs = coupure.sous(neufs).await?;
        let base_uid = neufs.base_uid;
        let id = c.copie.id.to_string();
        let (dossiers, ordre) = match tot.is_empty() {
            true => (neufs.dossiers, Ordre::Rendre { id, base_uid }),
            false => {
                let ateliers = volumes.iter().map(|v| Atelier {
                    volume: vers.dossier.join(v),
                    atelier: vers.dossier.join(ATELIERS).join(v),
                });
                let ateliers = self.hote.ateliers(s, ateliers.collect());
                coupure.sous(ateliers).await?;
                let ordre = Ordre::RendreEnDeux(EnDeux {
                    id,
                    base_uid,
                    tot: tot.to_vec(),
                    volumes: volumes.iter().map(|v| (v.clone(), None)).collect(),
                    ateliers: ATELIERS.into(),
                    suite: false,
                });
                (vec![(TOUT.to_owned(), vers.dossier.clone())], ordre)
            }
        };
        let usage = match coupure.essai {
            true => Usage::RendreAPart,
            false => Usage::Rendre,
        };
        let ouvert = self.relire(&c.depuis, usage, dossiers, None);
        let mut e = coupure.sous(ouvert).await?;
        e.dire(&ordre).await?;
        let suivi = self.suivre(&mut e, "restauration", reserve, poste, coupure);
        let n = suivi.await?;
        e.sortir().await;
        match n {
            Nouvelle::Rendue(r) => Ok(*r),
            n => Err(refus(Ok(n))),
        }
    }

    /// Recharge un export dans une instance à part, puis l'exporte à nouveau pour
    /// comparer. C'est aussi ce que fait l'essai de chaque semaine ([`super::essai`]) :
    /// `essai` y exporte une fois de plus une base différente, pour savoir ce qui y change
    /// à chaque fois.
    pub(super) async fn recharger(
        &self,
        s: &ServiceSpec,
        c: &Choisie,
        vers: &Neufs,
        essai: bool,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Rechargee, Echec> {
        let debut = Instant::now();
        // L'export de plus d'un essai n'est pas du temps de restauration.
        let mut en_plus = Duration::ZERO;
        let load = s.load.as_deref().unwrap_or_default();
        // Tous, même éphémères : l'instance à part les attend.
        let noms = s.volumes.keys().map(ToString::to_string).collect();
        let neufs = self.hote.neufs(s, noms, &vers.dossier);
        let neufs = coupure.sous(neufs).await?;
        poste.avis("démarrage de la base à part, sans réseau").await;
        let banc = coupure
            .sous(self.hote.a_part(s, neufs, coupure.essai))
            .await?;

        let (lecture, ecriture) = tube()?;
        let ouvert = self.relire(&c.depuis, coupure.lire(), vec![], Some(ecriture));
        let mut enfant = coupure.sous(ouvert).await?;
        let rate = |e: String| Echec::new("R1729", format!("`[load]` : {e}"));
        let (mut entree, mut fin) = banc.charger(load).map_err(rate)?;
        enfant
            .dire(&Ordre::Extraire(c.copie.id.to_string()))
            .await?;
        let mut avant = Controle::new();
        let mut sans_verrou = false;
        let verser = async {
            let mut lecture = tokio::net::unix::pipe::Receiver::from_owned_fd(lecture)?;
            let mut buf = vec![0u8; 64 << 10];
            loop {
                let n = lecture.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                avant.lire(&buf[..n]);
                if entree.ecrire(&buf[..n]).await.is_err() {
                    // La commande est sortie : son code le dira.
                    std::future::pending::<()>().await;
                }
            }
        };
        let copie = async {
            let suivi = self.suivre(&mut enfant, "recharge", None, poste, coupure);
            let verse = async { verser.await.map_err(|e: io::Error| interne(e)) };
            let (n, ()) = tokio::try_join!(suivi, verse)?;
            match n {
                Nouvelle::Extrait { sans_verrou: sans } => {
                    sans_verrou = sans;
                    Ok(())
                }
                n => Err(refus(Ok(n))),
            }
        };
        let tot = tokio::select! {
            biased;
            r = copie => { r?; None }
            r = &mut fin => Some(r),
        };
        let r = match tot {
            Some(Ok((0, _))) => {
                return Err(rate("la commande a fini sans lire tout l'export".into()));
            }
            Some(r) => r,
            None => {
                // Tout l'export est passé, et c'est bien lui : la commande peut
                // conclure.
                let _ = entree.fermer().await;
                coupure.sous(async { Ok(fin.await) }).await?
            }
        };
        drop(entree);
        match r {
            Ok((0, _)) => {}
            Ok((code, dit)) => {
                return Err(rate(format!("la commande a échoué, code {code}")).avec(dit));
            }
            Err(e) => return Err(rate(e)),
        }
        enfant.sortir().await;

        let avant = avant.finir();
        let controle = match s.sauvegarde.as_ref().and_then(|r| r.export.as_ref()) {
            None => Recontrole::Sans,
            Some(export) => {
                poste
                    .avis("contrôle : nouvel export, comparé à la copie")
                    .await;
                match coupure.sous(exporter(&*banc, export)).await {
                    Ok(apres) if apres.pareille(&avant) => {
                        poste.avis("contrôle : contenu identique à la copie").await;
                        let encore = None;
                        Recontrole::Fait { apres, encore }
                    }
                    Ok(apres) => {
                        let depart = Instant::now();
                        let mut encore = None;
                        if essai {
                            encore = match coupure.sous(exporter(&*banc, export)).await {
                                Err(e) if coupee(&e) => return Err(e),
                                r => r.ok(),
                            };
                        }
                        en_plus = depart.elapsed();
                        Recontrole::Fait { apres, encore }
                    }
                    Err(e) if coupee(&e) => return Err(e),
                    Err(e) => Recontrole::Rate(e),
                }
            }
        };
        poste.avis("arrêt de la base à part").await;
        coupure.sous(banc.arreter()).await?;
        self.essais.mesurer(&nom(&cle_objet(s)), |m| {
            let duree = debut.elapsed().saturating_sub(en_plus);
            let disque = c.depuis.disque.name.as_str();
            m.noter(disque, Mesuree::new(c.copie.octets, duree, true).base());
        });
        Ok(Rechargee {
            sans_verrou,
            avant,
            controle,
        })
    }

    /// Montre ce qui va changer, attend l'accord, puis échange.
    async fn accorder(
        &self,
        s: &ServiceSpec,
        p: Prete,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<Value, Echec> {
        let copie = &p.choisie.copie;
        let lieux = Lieux::new(&self.hote.racine(), &place.service);
        // Gardées aujourd'hui, `--annuler` n'y reviendra plus.
        let anciennes = match self.notes.lire(&place.service) {
            Ok(note) => plus_anciennes(&lieux, &note, None),
            Err(_) => vec![],
        };
        let en_cours = self.restes_dits(&place.service).into_iter();
        let en_cours = en_cours.map(|(v, r)| match p.volumes.contains(&v) {
            true => {
                format!("volume `{v}` : {r} ; celle-ci la remplace, et `--annuler` y reviendra")
            }
            false => format!("volume `{v}` : {r} ; elle continue"),
        });
        let en_cours: Vec<String> = en_cours.chain(self.perte_dite(&place.service)).collect();
        let avant = p.volumes.iter().any(|v| lieux.en_place(v).exists());
        let mut max = NOMS;
        let v = loop {
            let mut v = montrer(copie, max);
            v["proposition"] = json!("restaurer");
            v["service"] = json!(place.service);
            v["avant"] = json!(avant);
            v["plus_anciennes"] = json!(anciennes);
            v["disque"] = json!(p.choisie.depuis.disque.name);
            v["complet"] = json!(copie.complet && !abimee(&p.revenu));
            v["fichiers"] = json!(p.revenu.fichiers);
            v["reste"] = json!(laisse(&p.restes).map(|(fichiers, octets)| json!({
                "fichiers": fichiers,
                "octets": octets,
                "tot": quelques(&p.restes[0].tot),
                "secondes": p.secondes,
            })));
            v["manquants_total"] = json!(p.revenu.manquants_total);
            v["manquants"] = json!(borner(manquants(&p.revenu.manquants), max));
            let mut tout = [&p.pertes[..], &p.alertes].concat();
            tout.extend(en_cours.clone());
            v["avertissements"] = json!(dites(&tout, max));
            if let Some(c) = &p.choisie.complete {
                v["derniere_complete"] =
                    json!({ "copie": c.id.to_string(), "date": secondes(c.date) });
            }
            if v.to_string().len() <= TRAME || max == 0 {
                break v;
            }
            max /= 2;
        };
        self.demander(&v, poste, coupure, place).await?;
        let fait = format!(
            "restauré depuis le disque « {} »",
            p.choisie.depuis.disque.name
        );
        let e = self.mettre(s, &p, poste, coupure).await?;
        Ok(e.dire(fait))
    }

    /// Met en place des volumes prêts.
    pub(super) async fn mettre(
        &self,
        s: &ServiceSpec,
        p: &Prete,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Echangee, Echec> {
        let remise = Remise::Neufs(&p.volumes, &p.neufs, &p.restes);
        self.echanger(s, remise, poste, coupure).await
    }

    /// Comme [`Coffre::mettre`], pour un service qui attend ses volumes, arrêté. Relancé
    /// entre-temps, il a pu écrire : `R1738`, et rien n'est échangé.
    pub(super) async fn mettre_arrete(
        &self,
        s: &ServiceSpec,
        p: &Prete,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Echangee, Echec> {
        let remise = Remise::Attendus(&p.volumes, &p.neufs, &p.restes);
        self.echanger(s, remise, poste, coupure).await
    }

    pub(super) async fn demander(
        &self,
        v: &Value,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<(), Echec> {
        poste.donner(v).await;
        match tokio::time::timeout(ACCORD, coupure.ecouter(true)).await {
            Ok(None) => {
                // Un `--annuler` a pu passer entre les deux.
                place.lancer()
            }
            Ok(Some(e)) => Err(e),
            Err(_) => Err(Echec::new("R1730", "aucun accord en 24 h")),
        }
    }

    /// `--annuler` : remet les volumes d'avant la dernière restauration. Si l'une n'a
    /// pas pu être défaite, y revient d'abord.
    async fn revenir(
        &self,
        s: &ServiceSpec,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<Value, Echec> {
        let lieux = Lieux::new(&self.hote.racine(), &place.service);
        let (gardee, defait, anciennes) = {
            let arret = coupure.arret.clone();
            let tour = self.tour(&place.service, poste, arret);
            let _tour = coupure.sous(tour).await?;
            let mut note = self.notes.lire(&place.service)?;
            let defait = self.solder(s, &lieux, &mut note, poste).await?;
            let g = note.a_remettre().cloned();
            let anciennes = plus_anciennes(&lieux, &note, g.as_ref());
            (g, defait, anciennes)
        };
        if let Some(vides) = defait {
            let fait = format!("échange en suspens défait{vides}");
            return Ok(json!({ "fait": fait }));
        }
        let Some(g) = gardee else {
            return Err(Echec::new(
                "R1731",
                "rien à annuler : aucune restauration de ce service sur cette machine depuis 7 jours",
            ));
        };
        entiere(&lieux, &g)?;
        let sans = g.volumes.iter().filter(|v| !v.existait);
        let sans = sans.map(|v| {
            format!(
                "volume `{}` : il n'existait pas avant la restauration, le service repartira sans son contenu",
                v.volume
            )
        });
        let en_cours = self.restes_dits(&place.service).into_iter();
        let en_cours = en_cours.map(|(v, r)| match g.volumes.iter().any(|x| x.volume == v) {
            true => format!(
                "volume `{v}` : {r} ; elle s'arrête là, et reprendrait avec un second `--annuler`"
            ),
            false => format!("volume `{v}` : {r} ; elle continue"),
        });
        let v = json!({
            "proposition": "annuler",
            "service": place.service,
            "date": g.date,
            "avertissements": dites(&sans.chain(en_cours).collect::<Vec<_>>(), NOMS),
            "plus_anciennes": anciennes,
        });
        self.demander(&v, poste, coupure, place).await?;
        let e = self.echanger(s, Remise::Garde(g), poste, coupure).await?;
        Ok(e.dire("volume d'avant la restauration remis".into()))
    }

    /// Attend que ni copie ni autre échange n'ait ce service.
    pub(super) async fn tour(
        &self,
        service: &str,
        poste: &Poste,
        mut arret: watch::Receiver<bool>,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, Echec> {
        let file = self.file(&format!("service {service}"));
        if let Ok(t) = file.clone().try_lock_owned() {
            return Ok(t);
        }
        poste
            .avis("une copie de ce service est en cours : attente de sa fin")
            .await;
        tokio::select! {
            t = file.lock_owned() => Ok(t),
            _ = arret.wait_for(|a| *a) => Err(interrompue()),
        }
    }

    /// Règle un échange resté en suspens, sous le tour du service. Si des volumes ont
    /// été remis, dit ceux qui n'avaient rien à remettre.
    async fn solder(
        &self,
        s: &ServiceSpec,
        lieux: &Lieux,
        note: &mut Reprise,
        poste: &Poste,
    ) -> Result<Option<String>, Echec> {
        let Some(e) = note.echange.clone() else {
            return Ok(None);
        };
        let a_defaire = lieux.a_defaire(&e)?;
        let mut pause = None;
        if a_defaire {
            poste
                .avis("restauration restée en suspens : les volumes d'avant reviennent")
                .await;
            pause = Some(self.hote.arreter(s).await?);
        }
        let issue = sur_disque(lieux, note, |l, n| n.regler(l)).await?;
        // Manquée, la même lecture du disque redonnera la même réponse.
        if let Err(x) = self.notes.ecrire(&nom(&cle_objet(s)), note) {
            ruche_journal::warn!("{} : {x}", nom(&cle_objet(s)));
        }
        let vides = lieux.vides(&e);
        self.hote.bloquer(&cle_objet(s), None);
        drop(pause);
        Ok((a_defaire && issue != Some(Issue::Fini)).then_some(vides))
    }

    /// Avant une copie : ses volumes sont-ils bien les siens ?
    pub(super) async fn sans_suspens(&self, s: &ServiceSpec) -> Result<(), Echec> {
        let service = nom(&cle_objet(s));
        let mut note = self.notes.lire(&service)?;
        let Some(e) = &note.echange else {
            return self.sans_reste(&service);
        };
        let lieux = Lieux::new(&self.hote.racine(), &service);
        if !matches!(lieux.a_defaire(e), Ok(false)) {
            return Err(Echec::new(
                "R1723",
                "une restauration est restée en suspens, les volumes en place ne sont pas les bons : `ruche restaurer … --annuler` d'abord",
            ));
        }
        note.regler(&lieux)?;
        self.notes.ecrire(&service, &note)?;
        self.sans_reste(&service)
    }

    /// L'accord vaut pour le service montré : même image, mêmes volumes, mêmes
    /// réglages.
    fn inchange(&self, s: &ServiceSpec) -> Result<(), Echec> {
        match self.service(&cle_objet(s))? == *s {
            true => Ok(()),
            false => Err(Echec::new(
                "R1736",
                "le service a changé pendant la restauration : elle ne lui va peut-être plus",
            )),
        }
    }

    /// Arrête le service, échange ses volumes, le relance. S'il ne repart pas avec des
    /// volumes restaurés, il retrouve ceux d'avant. L'ordre des étapes, et ce que fait
    /// une coupure à chacune : voir [`super::reprise`].
    pub(super) async fn echanger(
        &self,
        s: &ServiceSpec,
        remise: Remise<'_>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Echangee, Echec> {
        let service = nom(&cle_objet(s));
        let arret = coupure.arret.clone();
        let _tour = self.tour(&service, poste, arret).await?;
        // Repart à la fin, sur les volumes alors en place.
        let _suite = self.suspendre_reste(&service).await?;
        let lieux = Lieux::new(&self.hote.racine(), &service);
        self.inchange(s)?;
        let mut note = self.notes.lire(&service)?;
        self.solder(s, &lieux, &mut note, poste).await?;
        let (volumes, de, garde) = match &remise {
            Remise::Neufs(v, neufs, _) | Remise::Attendus(v, neufs, _) => {
                let v = v.iter().map(|v| Garde {
                    volume: v.clone(),
                    existait: true,
                });
                let numero = note.numero_libre(&lieux);
                (v.collect(), neufs.dossier.clone(), numero)
            }
            Remise::Garde(g) => {
                entiere(&lieux, g)?;
                (g.volumes.clone(), lieux.garde(g.numero), g.numero)
            }
        };
        let noms: Vec<String> = volumes.iter().map(|v| v.volume.clone()).collect();

        poste.avis("arrêt du service").await;
        let pause = self.hote.arreter(s).await?;
        // L'arrêt a pu prendre du temps.
        self.inchange(s)?;
        if matches!(remise, Remise::Attendus(..))
            && self.state.read().stopped(&s.namespace, &s.name).is_none()
        {
            return Err(Echec::new(
                "R1738",
                "le service a été relancé à la main avant d'avoir ses volumes",
            ));
        }
        self.hote.epoque(s, &noms)?;
        let e = lieux.prevoir(&volumes, &de, garde)?;
        let ancien = e.mouvements.iter().any(|m| m.ancien.is_some());
        note.echange = Some(e.clone());
        let restes = match &remise {
            Remise::Neufs(.., r) | Remise::Attendus(.., r) => *r,
            Remise::Garde(_) => &[],
        };
        // Notés avec l'échange : défait, ils suivent leurs volumes dans la garde.
        note.restes.extend(restes.iter().map(|r| r.poser(&e)));
        // Un volume qui n'existait pas ne peut pas revenir : le service repart sans.
        let dire = |mut x: Echec| {
            x.texte.push_str(&lieux.vides(&e));
            x
        };
        self.notes.ecrire(&service, &note).map_err(dire)?;
        let de = (!matches!(remise, Remise::Garde(_))).then_some(de);
        if let Err(x) = echanger_sur_disque(&lieux, &e, de).await {
            self.remettre(s, &lieux, &mut note).await?;
            let x = Echec::new("R1728", format!("échange des volumes : {x}"));
            return Err(dire(x));
        }
        poste.avis("volumes échangés, le service redémarre").await;
        drop(pause);

        let mut arret = coupure.arret.clone();
        let etat = tokio::select! {
            r = self.repart(s) => Some(r),
            _ = arret.wait_for(|a| *a) => None,
        };
        let conclu = etat.is_some();
        let arrete = match etat {
            None => false,
            Some(Ok(tourne)) => !tourne,
            Some(Err(pourquoi)) if matches!(remise, Remise::Garde(_)) => {
                poste
                    .avis(format!("attention, le service n'est pas prêt : {pourquoi}"))
                    .await;
                false
            }
            Some(Err(pourquoi)) => {
                let suite = match ancien {
                    true => "les volumes d'avant reviennent",
                    false => "les volumes restaurés sont retirés, il n'y en avait pas avant",
                };
                poste.avis(format!("{pourquoi} : {suite}")).await;
                let _pause = match self.hote.arreter(s).await {
                    Ok(p) => p,
                    Err(x) => {
                        self.finir(&service, &mut note);
                        return Err(Echec::new(
                            "R1735",
                            format!(
                                "le service ne repart pas ({pourquoi}), et ne s'arrête pas non plus ({}) : les volumes restaurés restent, {}",
                                x.texte,
                                match ancien {
                                    true => "ceux d'avant sont gardés",
                                    false => "il n'y en avait pas avant",
                                }
                            ),
                        ));
                    }
                };
                if let Err(x) = self.hote.epoque(s, &noms) {
                    ruche_journal::warn!("{service} : {x}");
                }
                self.remettre(s, &lieux, &mut note).await?;
                let x =
                    format!("avec les volumes restaurés, le service ne repart pas : {pourquoi}");
                return Err(dire(Echec::new("R1732", x)));
            }
        };
        self.finir(&service, &mut note);
        Ok(Echangee {
            arrete,
            ancien,
            conclu,
            reste: laisse(restes),
        })
    }

    /// Note que l'échange est allé au bout. Manquée, cette écriture ne coûte rien : les
    /// volumes le disent aussi.
    fn finir(&self, service: &str, note: &mut Reprise) {
        note.finir();
        if let Err(x) = self.notes.ecrire(service, note) {
            ruche_journal::warn!("{service} : {x}");
        }
    }

    /// Remet les volumes d'avant, le service arrêté. S'ils ne reviennent pas, il le
    /// reste.
    async fn remettre(
        &self,
        s: &ServiceSpec,
        lieux: &Lieux,
        note: &mut Reprise,
    ) -> Result<(), Echec> {
        let service = nom(&cle_objet(s));
        if let Some(e) = &mut note.echange {
            e.retour = true;
        }
        if let Err(x) = self.notes.ecrire(&service, note) {
            ruche_journal::warn!("{service} : {x}");
        }
        if let Err(x) = sur_disque(lieux, note, |l, n| n.defaire(l)).await {
            self.hote.bloquer(&cle_objet(s), Some(reprise::raison(&x)));
            return Err(Echec::new(
                "R1735",
                format!(
                    "les volumes d'avant ne sont pas remis ({}) : le service reste arrêté, rien n'est effacé",
                    x.texte
                ),
            ));
        }
        if let Err(x) = self.notes.ecrire(&service, note) {
            ruche_journal::warn!("{service} : {x}");
        }
        Ok(())
    }

    /// Attend que le service soit prêt. Faux s'il ne doit pas tourner.
    pub(super) async fn repart(&self, s: &ServiceSpec) -> Result<bool, String> {
        let arrete = self.state.read().stopped(&s.namespace, &s.name).is_some();
        if arrete || !self.hote.lance() {
            return Ok(false);
        }
        let max = self.delais.reprise + demarrage(s);
        let debut = Instant::now();
        let mut vues = std::collections::BTreeSet::new();
        let mut suite = 0;
        loop {
            match self.hote.prete(&s.namespace, &s.name) {
                Some(_) => suite += 1,
                None => suite = 0,
            }
            // Deux fois de suite : pas seulement au passage.
            if suite >= 2 {
                return Ok(true);
            }
            vues.extend(self.hote.instances(&s.namespace, &s.name));
            if vues.len() >= RELANCES {
                return Err(format!(
                    "il a redémarré {} fois sans être prêt",
                    RELANCES - 1
                ));
            }
            if debut.elapsed() >= max {
                return Err(format!(
                    "il n'est pas prêt après {}",
                    super::service::duree(max)
                ));
            }
            tokio::time::sleep(self.delais.regard).await;
        }
    }

    /// Fait vieillir les volumes gardés, et efface ceux de plus de 7 jours. `ecoule` :
    /// depuis le passage précédent. Rend ce qui a été réglé, déjà au journal.
    pub async fn balayer_gardes(&self, ecoule: Duration) -> Vec<String> {
        let mut dits = vec![];
        let Ok(_en_cours) = self.entrer().await else {
            return dits;
        };
        let services = self.notes.services().unwrap_or_else(|e| {
            ruche_journal::error!("{e}");
            vec![]
        });
        for service in services {
            let file = self.file(&format!("service {service}"));
            // Occupé : la prochaine fois.
            let Ok(_tour) = file.try_lock() else { continue };
            if self.reprises.contient(&service) {
                continue;
            }
            let racine = self.hote.racine();
            if let Ok(dit) = reprise::vieillir(&self.notes, &racine, &service, ecoule) {
                dits.extend(dit);
                if let Some(k) = reprise::cle(&service) {
                    self.hote.bloquer(&k, None);
                }
                // Après un démarrage, ou un service revenu.
                self.lancer_reste(&service);
            }
        }
        dits
    }

    /// Où en sont les copies de chaque service qui en a, ou devrait en avoir.
    pub fn tableau(&self) -> Vec<Value> {
        let suivi = self.suivis.lire();
        // Lues avant d'ouvrir l'état : elles le lisent elles-mêmes.
        let sujets = self.sujets().unwrap_or_default();
        let fichiers = self.relectures.essais();
        let maintenant = i64::try_from(secondes(SystemTime::now())).unwrap_or(i64::MAX);
        let voulues = self.horaires_voulus();
        let quand = |service: &str, l: &mut Value| {
            for c in l["copies"].as_array_mut().into_iter().flatten() {
                let disque = c["disque"].as_str().unwrap_or_default().to_owned();
                // Placement pas encore connu : l'horaire ne l'est pas non plus, et rien ne dit
                // qu'il n'y en a pas.
                let Some(voulues) = &voulues else { continue };
                let siens = voulues.get(service);
                let a_l_heure = siens.is_some_and(|d| d.contains_key(&disque));
                c["horaire"] = json!(a_l_heure);
                match self.horaires.prevue(service, &disque).filter(|_| a_l_heure) {
                    Some(Prevue::A(t)) => c["prochaine"] = json!(t),
                    Some(Prevue::Encore(t)) => {
                        c["prochaine"] = json!(t);
                        c["encore"] = json!(true);
                    }
                    Some(Prevue::Verrouille) => c["verrouille"] = json!(true),
                    None => {}
                }
            }
        };
        let state = self.state.read();
        let ici = self.ici_id().map(|i| nom_machine(&state, i));
        let seule = !self.state.en_cluster();
        let local = |d: &str| {
            let d = disques(&state).find(|x| x.name.as_str() == d);
            d.is_none_or(|d| seule || ici.as_ref().is_ok_and(|i| d.lieu.joint_de(i)))
        };
        let placement = self.state.placement(&state);
        let mut lignes = vec![];
        let etat = voulues.as_ref().and_then(|v| v.get(MACHINE));
        let etat = etat.map(|d| d.keys().cloned().collect());
        if suivi.contains_key(MACHINE) || etat.is_some() {
            let vide = BTreeMap::new();
            let copies = suivi.get(MACHINE).unwrap_or(&vide);
            let mut l = ligne(MACHINE, etat.unwrap_or_default(), copies, &local);
            quand(MACHINE, &mut l);
            lignes.push(l);
        }
        for v in state.list(Kind::Service, None) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            let nom = format!("{}/{}", s.namespace, s.name);
            let vide = BTreeMap::new();
            let copies = suivi.get(&nom).unwrap_or(&vide);
            let porteur = Porteur::de(&state, &placement, s);
            let voulus: Vec<String> = match destinations(&state, &porteur, s) {
                Ok(d) if porteur.ici => d.into_iter().map(|(n, _)| n.to_string()).collect(),
                _ => vec![],
            };
            if voulus.is_empty() && copies.is_empty() && s.genre() == Genre::Stateless {
                continue;
            }
            let mut l = ligne(&nom, voulus, copies, &local);
            quand(&nom, &mut l);
            let avis = sans_copie(&state, &placement, s);
            l["sans_copie"] = json!(avis.is_some());
            l["avis"] = json!(avis);
            // Seule sa machine sait où en sont ses copies.
            l["sur"] = json!(porteur.nom.filter(|_| !porteur.ici));
            l["perdue"] = json!(porteur.perdue);
            l["restaurable"] = json!(self.annulable(&nom));
            if let Some(sujet) = sujets.get(&nom) {
                l["essai"] = self.essais.montrer(&nom, sujet, &fichiers, maintenant);
                // Le premier disque de `vers` est celui qu'une restauration lit d'abord.
                let premier = sujet.disques[0].as_str();
                let octets = copies
                    .get(premier)
                    .and_then(derniere)
                    .map_or(0, |c| c.octets);
                let tot = s.sauvegarde.as_ref().filter(|_| !sujet.base);
                let tot = tot.map_or(&[][..], |r| &r.demarrer_apres);
                l["reprise"] = self.essais.estimer(&nom, premier, octets, tot, sujet.base);
            }
            [l["reste"], l["manques"]] = self.reste_json(&nom);
            lignes.push(l);
        }
        self.ajouter_menage(&mut lignes);
        lignes
    }

    /// Ce que `ruche status` doit dire de chaque service.
    pub fn alertes(&self) -> BTreeMap<String, Vec<String>> {
        let mut alertes = self.perdus();
        for (service, dite) in self.menages.alertes(&self.noms_ici()) {
            alertes.entry(service).or_default().push(dite);
        }
        for (service, dite) in self.alertes_restes() {
            alertes.entry(service).or_default().push(dite);
        }
        alertes
    }

    /// Volumes gardés que plus aucune note ne dit, par service.
    fn perdus(&self) -> BTreeMap<String, Vec<String>> {
        let racine = self.hote.racine();
        let mut perdues = reprise::sans_note(&self.notes, &racine);
        if perdues.is_empty() {
            return BTreeMap::new();
        }
        let noms: Vec<String> = {
            let state = self.state.read();
            let tous = state.list(Kind::Service, None).into_iter();
            tous.map(|v| nom(&v.value.key())).collect()
        };
        let siennes = noms.into_iter().filter_map(|n| {
            let gardes = perdues.remove(Lieux::new(&racine, &n).dossier())?;
            let dites = gardes.iter().map(|g| reprise::oubliee(g)).collect();
            Some((n, dites))
        });
        siennes.collect()
    }

    /// Heure de la dernière restauration qui s'annule encore.
    pub(super) fn annulable(&self, service: &str) -> Option<u64> {
        let r = self.notes.lire(service).ok()?;
        r.a_remettre().map(|g| g.date)
    }

    /// Les copies d'un service, disque par disque.
    pub async fn lister(&self, k: &ObjectKey) -> Vec<Value> {
        let service = nom(k);
        let r = Restauration {
            service: k.clone(),
            copie: None,
            depuis: None,
            annuler: false,
            renoncer: false,
            avant: None,
        };
        let disques = self.service(k).and_then(|s| self.ou_chercher(&s, &r));
        let disques: Vec<DisqueSpec> = match disques {
            Ok(d) => ranger(d),
            Err(e) => return vec![refusee(&e)],
        };
        let mut lus = vec![];
        for d in disques {
            let mut v = match self.toutes(&d, &service).await {
                Ok(l) => json!({
                    "copies": l.copies.iter().rev().map(|i| montrer(i, 0)).collect::<Vec<_>>(),
                    "abimees": l.abimees,
                    "pannes": l.pannes,
                }),
                Err(e) => refusee(&e),
            };
            v["disque"] = json!(d.name);
            lus.push(v);
        }
        lus
    }
}

/// Les copies d'un service, de la plus ancienne à la plus récente, et combien ne se
/// lisent pas, tous services confondus.
pub(super) async fn lister(
    e: &mut Enfant,
    service: &str,
) -> Result<(Vec<Instantane>, Illisibles), Echec> {
    e.dire(&Ordre::Lister(service.to_owned())).await?;
    let mut copies = vec![];
    loop {
        match e.lire().await {
            Ok(Nouvelle::Copie(i)) => copies.push(*i),
            Ok(Nouvelle::Liste(abimees)) => return Ok((copies, abimees)),
            r => return Err(refus(r)),
        }
    }
}

/// Ce qu'un disque a d'un service, tous dépôts confondus.
#[derive(Default)]
struct Lues {
    copies: Vec<Instantane>,
    /// Copies illisibles, tous services confondus.
    abimees: u64,
    /// Dépôts qui ne se lisent pas.
    pannes: Vec<String>,
}

/// Les copies commencées avant cette heure ; toutes sans elle.
pub(super) fn jusque(mut copies: Vec<Instantane>, avant: Option<u64>) -> Vec<Instantane> {
    copies.retain(|i| avant.is_none_or(|a| secondes(i.date) < a));
    copies
}

/// Fichiers et octets laissés à la suite, s'il y en a.
fn laisse(restes: &[Reste]) -> Option<(u64, u64)> {
    let somme = restes.iter().fold((0, 0u64), |(f, o), r| {
        (f + r.fichiers, o.saturating_add(r.octets))
    });
    (!restes.is_empty()).then_some(somme)
}

/// Ce qui prend la place des volumes du service.
pub(super) enum Remise<'a> {
    /// Une copie restaurée : ses volumes, et où ils sont.
    Neufs(&'a [String], &'a Neufs, &'a [Reste]),
    /// De même, pour un service qui doit être arrêté.
    Attendus(&'a [String], &'a Neufs, &'a [Reste]),
    /// Ce qu'une restauration avait remplacé.
    Garde(Gardee),
}

/// Ce qu'un échange a donné.
pub(super) struct Echangee {
    /// Le service ne tourne pas : quelqu'un l'a arrêté.
    arrete: bool,
    /// Il y avait un volume avant, et il est gardé.
    ancien: bool,
    /// Faux si Ruche s'est arrêté avant de savoir si le service repart.
    conclu: bool,
    /// Fichiers et octets qui arrivent encore.
    reste: Option<(u64, u64)>,
}

impl Echangee {
    fn dire(&self, fait: String) -> Value {
        let suite = match self.conclu {
            true => "",
            false => {
                " ; Ruche s'arrête avant que le service ait répondu : voyez `ruche status` ensuite"
            }
        };
        json!({
            "fait": format!("{fait}{suite}"),
            "arrete": self.arrete,
            "garde_jours": reprise::GARDE.as_secs() / 86_400,
            "avant": self.ancien,
            "reste": self.reste.map(|(f, o)| json!({ "fichiers": f, "octets": o })),
        })
    }
}

/// Gardes où `--annuler` n'ira pas, `sauf` celle-là exceptée : leur date, et où elles sont.
fn plus_anciennes(lieux: &Lieux, note: &Reprise, sauf: Option<&Gardee>) -> Vec<Value> {
    let autres = note.gardes.iter();
    let autres = autres.filter(|g| !g.ecartee && sauf.is_none_or(|s| s.numero != g.numero));
    let dites = autres.map(|g| json!({ "date": g.date, "dossier": lieux.garde(g.numero) }));
    borner(dites, NOMS)
}

/// Refuse une garde où un volume manque : le service repartirait vide.
fn entiere(lieux: &Lieux, g: &Gardee) -> Result<(), Echec> {
    let disparus = lieux.disparus(g);
    match disparus.is_empty() {
        true => Ok(()),
        false => Err(Echec::new(
            "R1731",
            format!(
                "volume gardé disparu ({}) : rien n'a changé, le service garde ceux qu'il a",
                quelques(&disparus)
            ),
        )),
    }
}

/// Règle la note et les volumes hors des fils du démon : le disque peut être lent.
async fn sur_disque<T: Send + 'static>(
    lieux: &Lieux,
    note: &mut Reprise,
    f: impl FnOnce(&Lieux, &mut Reprise) -> Result<T, Echec> + Send + 'static,
) -> Result<T, Echec> {
    let (l, mut n) = (lieux.clone(), note.clone());
    let fait = tokio::task::spawn_blocking(move || {
        let r = f(&l, &mut n);
        (n, r)
    });
    let (n, r) = fait.await.map_err(|x| interne(x.to_string()))?;
    *note = n;
    r
}

async fn echanger_sur_disque(
    lieux: &Lieux,
    e: &Echange,
    de: Option<PathBuf>,
) -> Result<(), String> {
    let (l, e) = (lieux.clone(), e.clone());
    let fait = tokio::task::spawn_blocking(move || l.echanger(&e, de.as_deref()));
    let fait = fait.await.map_err(|x| x.to_string())?;
    fait.map_err(|x| x.to_string())
}

/// Exporte la base à part, et mesure ce qu'elle écrit.
async fn exporter(banc: &dyn super::banc::Banc, commande: &[String]) -> Result<Mesure, Echec> {
    let rate = |e: String| Echec::new("R1729", format!("nouvel export : {e}"));
    let (lecture, ecriture) = tube()?;
    let fin = banc.exporter(commande, ecriture).map_err(rate)?;
    let lire = async {
        let mut c = Controle::new();
        let mut lecture = tokio::net::unix::pipe::Receiver::from_owned_fd(lecture)?;
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match lecture.read(&mut buf).await? {
                0 => return Ok::<_, io::Error>(c.finir()),
                n => c.lire(&buf[..n]),
            }
        }
    };
    let (lu, fin) = tokio::join!(lire, fin);
    match fin.map_err(rate)? {
        (0, _) => lu.map_err(|e| rate(e.to_string())),
        (code, _) => Err(rate(format!("code {code}"))),
    }
}

fn ligne(
    service: &str,
    mut voulus: Vec<String>,
    copies: &BTreeMap<String, Suivi>,
    local: &impl Fn(&str) -> bool,
) -> Value {
    for d in copies.keys() {
        if !voulus.contains(d) {
            voulus.push(d.clone());
        }
    }
    let copies: Vec<Value> = voulus
        .iter()
        .map(|d| {
            let mut v = json!({ "disque": d, "local": local(d) });
            let Some(s) = copies.get(d) else {
                v["etat"] = json!("jamais");
                return v;
            };
            let (etat, raison) = match &s.essai {
                Essai::EnCours(_) => ("en-cours", None),
                Essai::Faite(c) if s.bonne.as_ref() == Some(c) => ("bonne", None),
                Essai::Faite(_) => ("incomplete", None),
                Essai::Manquee(_, e) => ("manquee", Some(e.to_string())),
            };
            v["etat"] = json!(etat);
            v["raison"] = json!(raison);
            let c = derniere(s);
            v["date"] = json!(c.map(|c| c.date));
            v["octets"] = json!(c.map(|c| c.octets));
            v["bonne"] = json!(s.bonne.as_ref().map(|c| c.date));
            v
        })
        .collect();
    json!({ "service": service, "copies": copies })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_disks_come_last() {
        let h = 3600;
        let r = |v: Vec<(&'static str, Option<u64>)>| ranger(v);
        assert_eq!(
            r(vec![("a", Some(100 * h)), ("b", Some(101 * h))]),
            ["a", "b"]
        );
        let v = vec![
            ("a", Some(50 * h)),
            ("b", None),
            ("c", Some(101 * h)),
            ("d", Some(60 * h)),
        ];
        assert_eq!(r(v), ["c", "d", "a", "b"]);
        assert_eq!(r(vec![("a", None), ("b", None)]), ["a", "b"]);
    }

    /// Deux restaurations à la fois : la place promise à l'une n'est plus libre pour
    /// l'autre, et ce qui est écrit ne compte plus deux fois.
    #[test]
    fn space_of_running_restores_adds_up() {
        let e = EnCours::default();
        let _places = ["a", "b"].map(|n| e.inscrire(n).unwrap());
        let (_, a) = e.reserver("a", 60, || Ok(100)).unwrap();
        let a = a.unwrap();
        let (libre, b) = e.reserver("b", 60, || Ok(100)).unwrap();
        assert!(libre == 40 && b.is_none());
        a.avance(50);
        let (libre, b) = e.reserver("b", 40, || Ok(50)).unwrap();
        assert!(libre == 40 && b.is_some());
        drop(b);
        drop(a);
        assert_eq!(e.reserver("b", 1, || Ok(50)).unwrap().0, 50);
    }

    /// `--annuler` arrive entre l'accord et l'échange : l'un des deux gagne.
    #[test]
    fn a_cancelled_restore_does_not_start() {
        let e = EnCours::default();
        let (place, _) = e.inscrire("a").unwrap();
        assert_eq!(e.annuler("a"), Some(Ok(())));
        assert_eq!(place.lancer(), Err(arretee()));
        let (place, _) = e.inscrire("b").unwrap();
        assert_eq!(place.lancer(), Ok(()));
        assert!(e.annuler("b").unwrap().is_err());
    }

    #[test]
    fn cut_lists_say_how_many_are_left() {
        let noms: Vec<String> = (0..100).map(|n| format!("dossier-{n}")).collect();
        let q = quelques(&noms);
        assert!(q.starts_with("dossier-0, dossier-1"), "{q}");
        assert!(q.ends_with("autre(s)") && q.len() < LONGUEUR, "{q}");
        assert_eq!(quelques(&noms[..2]), "dossier-0, dossier-1");
        let d = dites(&noms, 3);
        assert_eq!((d.len(), &d[3]), (4, &json!("… et 97 autre(s)")));
        assert_eq!(dites(&noms[..3], 3).len(), 3);
        assert!(court(&"é".repeat(301)).ends_with('…'));
    }

    /// `pg_dump` change ces mots à chaque fois : la même base serait dite
    /// différente. Découpé n'importe où, le résultat est le même.
    #[test]
    fn dumps_are_compared_without_their_random_lines() {
        let de = |t: &str, pas: usize| {
            let mut c = Controle::new();
            t.as_bytes().chunks(pas).for_each(|b| c.lire(b));
            c.finir()
        };
        let a = "\\restrict abc\nSET x;\n\nCOPY t;\n1\t\\N\n\\.\n\\unrestrict abc\nfin";
        let b = a.replace("abc", "zyx");
        let voulu = de("SET x;\n\nCOPY t;\n1\t\\N\n\\.\nfin", 1);
        for pas in [1, 3, 7, 1000] {
            assert_eq!(de(a, pas), voulu, "{pas}");
            assert_eq!(de(&b, pas), voulu, "{pas}");
        }
        assert_ne!(de(&a.replace("1\t", "2\t"), 5), voulu);
        assert_ne!(de("a\\restrict b\n", 5), de("a\n", 5));
        assert_ne!(de("fin\\", 5), de("fin", 5));
        assert_ne!(de("\\restr", 5), de("", 5));
        // La version de l'outil change avec l'image, pas la base.
        assert_eq!(
            de("-- Dumped by pg_dump version 17.1\nx\n", 4),
            de("x\n", 1)
        );
        assert_eq!((voulu.lignes, voulu.octets), (6, 27));
    }

    /// Hors de l'en-tête, une ligne qui ressemble à une version est une donnée.
    #[test]
    fn version_lines_are_skipped_only_in_headers() {
        let de = |t: &str| {
            let mut c = Controle::new();
            t.as_bytes().chunks(3).for_each(|b| c.lire(b));
            c.finir()
        };
        let meme = |t: &str, de_: &str, vers: &str| {
            assert!(t.contains(de_));
            de(t) == de(&t.replace(de_, vers))
        };
        let pg = "--\n-- PostgreSQL database dump\n--\n\n\\restrict abc\n\n-- Dumped from database version 17.1\n-- Dumped by pg_dump version 17.1\n\nSET x = 0;\n\nCOPY public.notes (texte) FROM stdin;\n-- Server version A\n-- Dumped by pg_dump version B\n-- Dump completed on C\n\\restrict D\n\\unrestrict E\n\\.\n\n\\unrestrict abc\n\n";
        assert!(meme(pg, "17.1", "17.2") && meme(pg, "abc", "xyz"));
        for perdue in [
            "version A",
            "version B",
            "on C",
            "restrict D",
            "unrestrict E",
        ] {
            assert!(!meme(pg, perdue, "perdue"), "{perdue}");
        }
        // Une ligne à elle seule aussi.
        assert!(!meme(pg, "-- Server version A\n", ""));
        // `pg_dumpall` : un en-tête par base.
        let tous = format!("{pg}\\connect b\n\n{}", pg.replace("17.1", "17.9"));
        assert!(meme(&tous, "17.9", "18.0") && !meme(&tous, "on C", "on F"));

        let my = "/*M!999999\\- enable the sandbox mode */ \n-- MariaDB dump 10.19  Distrib 11.4.2\n--\n-- Host: localhost    Database: b\n-- ------------------------------------------------------\n-- Server version\t11.4.2-MariaDB\n\n/*!40101 SET NAMES utf8mb4 */;\nINSERT INTO `t` VALUES (1);\n-- Server version 5\n\n-- Dump completed on 2026-12-28  3:01:02\n";
        assert!(meme(my, "11.4.2", "11.4.3") && meme(my, "3:01:02", "4:05:06"));
        assert!(!meme(my, "version 5", "version 6"));
    }

    /// Les mêmes lignes dans un autre ordre : pas le même export, mais la même base.
    #[test]
    fn shuffled_lines_are_recognized() {
        let de = |t: &str, pas: usize| {
            let mut c = Controle::new();
            t.as_bytes().chunks(pas).for_each(|b| c.lire(b));
            c.finir()
        };
        let (a, b) = (de("un\ndeux\ntrois\n", 1), de("trois\nun\ndeux\n", 5));
        assert!(!a.pareille(&b) && a.memes_lignes(&b));
        assert!(!a.memes_lignes(&de("un\ndeux\nTrois\n", 5)));
        assert!(!a.memes_lignes(&de("un\ndeux\n", 5)));
    }
}
