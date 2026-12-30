//! Relire ce qui dort, chaque nuit : le démon choisit le moment, `ruche __coffre` lit.
//!
//! Sur un disque que cette machine joint par un dossier, un trentième de chaque dépôt est
//! comparé à ses noms, sans clé : les siens, et ceux des machines dont elle tient les
//! copies. Un S3 fait payer chaque lecture : la liste de ses fichiers, et quelques-uns
//! tirés au sort. Le disque d'une autre machine est relu par elle, qui note ce qui ne va
//! pas dans le dépôt.
//!
//! Chaque semaine, une part des fichiers de chaque service est récupérée et comparée à ce
//! que la copie annonce : [`super::essai`] en choisit le moment. Ce qui est abîmé est repris
//! d'un autre disque, puis le ménage range l'ancien. Copies, ménage, restaurations et essais
//! passent toujours devant.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ruche_coffre::{
    CoffreError, Dossier, Empreinte, Manque, Relu, Soin, lire_relus, noter_relus, paquets, sonder,
};
use ruche_config::{DisqueSpec, Lieu};
use ruche_lien::Role;
use ruche_state::{Local, Registre};
use serde::{Deserialize, Serialize};

use super::Echec;
use super::estimation::Mesuree;
use super::etat::{interrompue, secondes};
use super::horaire::Horloge;
use super::menage::{Abimee, EnCours, SORTIE};
use super::processus::{
    Mission, Nouvelle, Ordre, Place, Usage, Voix, coupure, interne, lire, ouvrir_depot, rate,
};
use super::restaurer::{Depuis, Ou, lister};
use super::service::{BATTEMENT, Coffre, Enfant, Fiche, lieu, nom_depot, refus};
use super::veille::{Battement, Surveille};

/// Clé dans l'état local.
const CLE: &str = "coffre/relecture";
const JOUR: i64 = 24 * 3600;
/// Heure où la nuit commence, en temps universel.
const DEBUT: i64 = 2 * 3600;
/// Entre deux regards : rien à faire, ou quelqu'un avait besoin du disque.
const REGARD: Duration = Duration::from_secs(3600);
const REPRISE: Duration = Duration::from_secs(5 * 60);
/// Entre deux nouvelles du processus, et entre deux avancées gardées.
const RYTHME: Duration = Duration::from_secs(5);
const GARDER: Duration = Duration::from_secs(60);
/// Morceau par trame.
const TRANCHE: usize = 1 << 20;
/// Lu par semaine dans les fichiers d'un service : ici, chez une autre machine, dans un S3.
const ESSAI: u64 = 1 << 30;
const ESSAI_LOIN: u64 = 256 << 20;
const ESSAI_S3: u64 = 64 << 20;
/// Ouvertures d'un dépôt par jour pour le soigner. Chacune relit son index : dérangé plus
/// souvent, le reste attend la nuit suivante, comme après un échec.
const OUVERTURES: u8 = 3;
/// Jours entre deux regards à un dépôt d'ici où rien ne semble abîmé : un paquet absent ne
/// se voit pas en relisant ceux qui sont là.
const CONTROLE: i64 = 7;
/// Relu au hasard chaque nuit dans un S3 : 2 Go par mois.
const HASARD_S3: u64 = 64 << 20;
/// Jours sans que la relecture avance, avant de le dire.
const RETARD: i64 = 30;
/// Services gardés par dépôt soigné, blocs tous ensemble, et copies par service.
const DITS: usize = 200;
const BLOCS: usize = 10_000;
const COPIES: usize = 100;

/// Ce qu'il faut relire.
#[derive(Debug, Serialize, Deserialize)]
pub struct ARelire {
    relu: Relu,
    jour: i64,
    debit: u64,
    /// Ce dépôt est à une autre machine : lui laisser les noms de ce qui ne va pas.
    noter: bool,
}

/// Ce qu'il faut soigner.
#[derive(Debug, Serialize, Deserialize)]
pub struct ASoigner {
    suspects: BTreeSet<Empreinte>,
    /// Octets regardés, puis remis, au plus.
    max: u64,
    /// Une autre machine tient ce dépôt : lire ce qu'elle a noté.
    notes: bool,
    /// Tirage, et octets relus au hasard.
    hasard: (u64, u64),
    /// Dernier paquet regardé la fois d'avant.
    apres: Option<Empreinte>,
}

/// Fichiers à récupérer et à comparer.
#[derive(Debug, Serialize, Deserialize)]
pub struct APrelever {
    pub(super) copie: String,
    pub(super) graine: u64,
    pub(super) max: u64,
    pub(super) debit: u64,
    /// À mesurer en passant : `demarrer_apres`.
    pub(super) dossiers: Vec<String>,
}

/// Attend ce qu'il faut pour rester sous un débit.
pub(super) struct Pas(u64, Instant);

impl Pas {
    pub(super) fn new(debit: u64) -> Self {
        Pas(debit.max(1), Instant::now())
    }

    /// `fait` : octets lus depuis le début.
    pub(super) fn attendre(&mut self, fait: u64) {
        let voulu = Duration::from_secs_f64(fait as f64 / self.0 as f64);
        let trop_tot = voulu.saturating_sub(self.1.elapsed());
        std::thread::sleep(trop_tot.min(Duration::from_secs(1)));
    }
}

/// Un morceau peut dépasser une trame ; vide, il en fait une quand même.
pub(super) fn en_tranches(
    clair: &[u8],
    mut dire: impl FnMut(&[u8], bool) -> Result<(), Echec>,
) -> Result<(), Echec> {
    let mut reste = clair;
    loop {
        let (t, suite) = reste.split_at(reste.len().min(TRANCHE));
        dire(t, suite.is_empty())?;
        if suite.is_empty() {
            return Ok(());
        }
        reste = suite;
    }
}

/// Relit ce qui est dû, côté processus.
pub(super) fn relire(
    canal: &UnixStream,
    place: &Place,
    voix: &Voix,
    battement: &Battement,
) -> Result<(), Echec> {
    let rate = |e| rate(&place.nom, e);
    let Ordre::Relire(ordre) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let support = Surveille::ouvrir(place, battement).map_err(rate)?;
    let arret = Arc::new(AtomicBool::new(false));
    let ecoute = canal.try_clone().map_err(interne)?;
    let (vu, coupe) = (arret.clone(), place.coupe);
    std::thread::spawn(move || {
        let demande = matches!(lire(&ecoute), Ok(Ordre::Arreter));
        vu.store(true, SeqCst);
        if !demande {
            coupe();
        }
    });
    let mut relu = ordre.relu;
    let mut dite = Instant::now();
    let fait = ruche_coffre::relire(&support, &mut relu, ordre.jour, ordre.debit, &mut |r| {
        if arret.load(SeqCst) {
            return ControlFlow::Break(());
        }
        if dite.elapsed() >= RYTHME {
            dite = Instant::now();
            if voix.dire(&Nouvelle::Relit(Box::new(r.clone()))).is_err() {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    let note = match ordre.noter {
        true => battement.compter(|| noter_relus(&Dossier::ouvrir(&place.depot)?, &relu.abimes)),
        false => Ok(()),
    };
    // Même si le disque lâche, ce qui est déjà relu compte.
    voix.dire(&Nouvelle::Relu(Box::new(relu)))?;
    fait.and(note).map_err(rate)
}

/// Soigne un dépôt, côté processus. Il doit exister, et être le nôtre.
pub(super) fn soigner(
    canal: &UnixStream,
    place: &Place,
    voix: &Voix,
    battement: &Battement,
) -> Result<(), Echec> {
    let Ordre::Ouvrir(ouvrir) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    if ouvrir.attendu.is_none() {
        return Err(interne("soin d'un dépôt inconnu"));
    }
    let (mut depot, support) = ouvrir_depot(place, &ouvrir, battement)?;
    drop(ouvrir);
    voix.dire(&Nouvelle::Pret(depot.id().to_owned()))?;
    let Ordre::Soigner(ordre) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let arret = Arc::new(AtomicBool::new(false));
    let ecoute = canal.try_clone().map_err(interne)?;
    let (tx, trouves) = channel();
    let (vu, coupe) = (arret.clone(), place.coupe);
    std::thread::spawn(move || {
        let demande = loop {
            match lire(&ecoute) {
                Ok(Ordre::Arreter) => break true,
                Ok(o) => drop(tx.send(o)),
                Err(_) => break false,
            }
        };
        vu.store(true, SeqCst);
        // Un morceau attendu ne viendra plus.
        drop(tx);
        if !demande {
            // Le démon n'est plus là : rendre d'abord le verrou.
            std::thread::sleep(SORTIE);
            coupe();
        }
    });
    let suivi = || match arret.load(SeqCst) {
        true => ControlFlow::Break(()),
        false => ControlFlow::Continue(()),
    };
    let rate = |e| rate(&place.nom, e);
    let mut suspects = ordre.suspects;
    // Le verrou d'abord : sans lui, rien de ce qui suit ne servirait.
    depot.verrouiller().map_err(|e| echec(&e))?;
    if ordre.notes {
        suspects.extend(paquets(&lire_relus(&*support).map_err(rate)?).0);
    }
    let (graine, octets) = ordre.hasard;
    if octets > 0 {
        let tires = sonder(&*support, graine, octets, &mut { suivi }).map_err(rate)?;
        voix.dire(&Nouvelle::Tires(tires.clone()))?;
        suspects.extend(tires);
    }
    let mut chercher = |m: &Manque| {
        let demande = voix.dire(&Nouvelle::Cherche(Box::new(m.clone())));
        demande.map_err(|_| CoffreError::Annule)?;
        let mut clair = vec![];
        loop {
            match trouves.recv() {
                Ok(Ordre::Morceau(t, fin)) if (clair.len() + t.len()) as u64 <= m.taille => {
                    clair.extend(t);
                    if fin {
                        return Ok(Some(clair));
                    }
                }
                Ok(Ordre::Introuvable) => return Ok(None),
                _ => return Err(CoffreError::Annule),
            }
        }
    };
    let fait = depot.soigner(&suspects, (ordre.max, ordre.apres), &mut chercher, &mut {
        suivi
    });
    let mut fait = fait.map_err(|e| coupure(&e).unwrap_or_else(|| echec(&e)))?;
    // Tout doit tenir dans une trame ; le reste se dira une fois ceci réglé.
    let mut reste = BLOCS;
    fait.restent.truncate(DITS);
    fait.restent.retain_mut(|a| {
        a.blocs.truncate(reste);
        a.copies.truncate(COPIES);
        reste -= a.blocs.len();
        !a.blocs.is_empty()
    });
    fait.copies.truncate(COPIES);
    voix.dire(&Nouvelle::Soin(Box::new(fait)))
}

fn echec(e: &CoffreError) -> Echec {
    let code = match e {
        CoffreError::Annule => return interrompue(),
        CoffreError::Occupe { .. }
        | CoffreError::Verrouille { .. }
        | CoffreError::VerrouAbime(_) => "R1740",
        _ => "R1723",
    };
    Echec::new(code, format!("réparation des copies : {e}"))
}

/// Ce que l'on sait d'un dépôt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Suivi {
    /// Machine dont on le tient ; rien : il est à nous.
    de: Option<String>,
    relu: Relu,
    /// Dernier jour où tout ce qui était dû a été relu ; au début, le premier jour.
    a_jour: i64,
    echec: Option<Echec>,
    /// Paquets à regarder de près.
    suspects: BTreeSet<Empreinte>,
    /// Ce qui n'a été retrouvé nulle part.
    restent: Vec<Abimee>,
    /// Copies dont le fichier ne se lit pas.
    copies: u64,
    /// Le dernier soin n'a pas tout regardé.
    reste: bool,
    /// Disques qui n'ont pas pu être regardés.
    muets: BTreeSet<String>,
    /// Dernier paquet regardé, s'il en restait après lui.
    vu: Option<Empreinte>,
    /// Dernier jour où la relecture a échoué en route.
    rate: i64,
    /// Dernier jour où tout le dépôt a été comparé à son index.
    controle: i64,
    /// Dernier jour où un tirage a été payé dans un S3.
    tire: i64,
    /// Jour du dernier soin, et combien de fois le dépôt a été ouvert ce jour-là.
    ouvert: (i64, u8),
}

/// Fichiers d'un service récupérés d'une copie, et comparés à ce qu'elle annonce.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct EssaiFichiers {
    /// Quand, en secondes Unix.
    pub(super) fait: u64,
    /// La copie : son numéro, et son heure.
    pub(super) copie: String,
    pub(super) date: u64,
    /// Fichiers et octets comparés ; aucun : la copie est un export.
    pub(super) fichiers: u64,
    pub(super) octets: u64,
    /// Taille de tous les fichiers de la copie.
    pub(super) sur: u64,
    /// Ceux qui ne correspondent pas. Leurs noms n'en sortent pas.
    pub(super) differents: u64,
}

/// Gardé d'une nuit à l'autre.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Carnet {
    /// Par `disque/dépôt`.
    depots: BTreeMap<String, Suivi>,
    /// Par disque, puis par service.
    essais: BTreeMap<String, BTreeMap<String, EssaiFichiers>>,
    /// Dernier jour où un disque n'a plus rien eu à faire.
    finis: BTreeMap<String, i64>,
    /// Essais de fichiers commencés et pas finis sur un disque d'ailleurs : par
    /// `disque/service`, le jour.
    entames: BTreeMap<String, i64>,
}

/// Relectures de cette machine.
#[derive(Debug)]
pub(super) struct Relectures {
    local: Arc<Local>,
    carnet: Mutex<Carnet>,
    /// Depuis quand une visite fait attendre la relecture de chaque dépôt, et quel jour.
    attentes: Mutex<BTreeMap<String, (i64, Instant)>>,
}

impl Relectures {
    pub(super) fn ouvrir(local: Arc<Local>) -> Self {
        let lu = local.lire(CLE).ok().flatten();
        // Illisible, tout est relu un peu plus tôt : rien d'autre n'en dépend.
        let carnet = lu.and_then(|b| serde_json::from_slice(&b).ok());
        Relectures {
            local,
            carnet: Mutex::new(carnet.unwrap_or_default()),
            attentes: Mutex::default(),
        }
    }

    fn carnet(&self) -> MutexGuard<'_, Carnet> {
        self.carnet.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changer(&self, f: impl FnOnce(&mut Carnet)) {
        let mut c = self.carnet();
        let avant = c.clone();
        f(&mut c);
        if *c == avant {
            return;
        }
        let octets = serde_json::to_vec(&*c).expect("sérialisation sans échec");
        if let Err(e) = self.local.ecrire(CLE, &octets) {
            ruche_journal::error!("suivi de la relecture de nuit non enregistré : {e}");
        }
    }

    fn suivi(&self, depot: &str) -> Suivi {
        self.carnet().depots.get(depot).cloned().unwrap_or_default()
    }

    fn noter(&self, depot: &str, f: impl FnOnce(&mut Suivi)) {
        self.changer(|c| f(c.depots.entry(depot.to_owned()).or_default()));
    }

    /// Vrai si une visite peut encore faire attendre ce dépôt aujourd'hui.
    fn patiente(&self, depot: &str, jour: i64, max: Duration) -> bool {
        let attentes = self.attentes.lock();
        let mut attentes = attentes.unwrap_or_else(PoisonError::into_inner);
        attentes.retain(|_, (j, _)| *j == jour);
        let debut = attentes.entry(depot.to_owned());
        debut.or_insert((jour, Instant::now())).1.elapsed() < max
    }

    /// Un essai de ce disque a trouvé des fichiers abîmés.
    fn differe(&self, disque: &str) -> bool {
        let c = self.carnet();
        let siens = c.essais.get(disque).into_iter().flatten();
        siens.into_iter().any(|(_, e)| e.differents > 0)
    }

    /// Dernier essai des fichiers de chaque service, par disque.
    pub(super) fn essais(&self) -> BTreeMap<String, BTreeMap<String, EssaiFichiers>> {
        self.carnet().essais.clone()
    }

    /// Retient un essai, et ce que la nuit suivante doit réparer.
    pub(super) fn garder_essai(
        &self,
        disque: &str,
        depot: Option<String>,
        service: &str,
        essai: EssaiFichiers,
        suspects: Vec<Empreinte>,
    ) {
        self.changer(|c| {
            if let Some(depot) = depot.filter(|_| !suspects.is_empty()) {
                let suivi = c.depots.entry(format!("{disque}/{depot}"));
                suivi.or_default().suspects.extend(suspects);
            }
            let siens = c.essais.entry(disque.to_owned()).or_default();
            siens.insert(service.to_owned(), essai);
        });
    }

    /// Oublie les essais des services qui n'ont plus de fichiers à essayer ici.
    pub(super) fn oublier_essais(&self, garder: impl Fn(&str) -> bool) {
        self.changer(|c| {
            for siens in c.essais.values_mut() {
                siens.retain(|s, _| garder(s));
            }
        });
    }
}

/// Ce qu'il faut dire d'un dépôt.
pub(super) struct Souci {
    pub(super) code: &'static str,
    pub(super) titre: String,
    pub(super) detail: String,
    pub(super) remede: &'static str,
}

/// Comment une étape a fini.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Etape {
    /// Plus rien à faire aujourd'hui.
    Finie,
    /// Un disque ne répond pas : plus tard.
    Ratee,
    /// Quelqu'un avait besoin du disque : bientôt.
    Remise,
}

/// Jour d'une nuit, compté depuis 1970. Une machine éteinte à cette heure rattrape ensuite.
fn jour(maintenant: i64) -> i64 {
    (maintenant - DEBUT).div_euclid(JOUR)
}

/// Personne ne peut deviner ce qui sera regardé.
fn hasard() -> u64 {
    let mut o = [0; 8];
    let source = ring::rand::SystemRandom::new();
    // Sans hasard, un tirage par jour suffit.
    if ring::rand::SecureRandom::fill(&source, &mut o).is_err() {
        return secondes(std::time::SystemTime::now()) / 86_400;
    }
    u64::from_be_bytes(o)
}

/// Un autre disque où chercher ce qui manque.
struct Source {
    disque: DisqueSpec,
    lecteur: Option<Enfant>,
    /// Vrai dès que nous y lisons : `lecteur` ne se regarde pas pendant ce temps.
    lue: Arc<AtomicBool>,
    muette: bool,
}

impl Coffre {
    /// Relit chaque nuit, jusqu'à l'arrêt.
    pub async fn relire_la_nuit(&self, horloge: &dyn Horloge) {
        let mut arret = self.arret.subscribe();
        let mut cle = self.keyring.watch();
        loop {
            let ouvert = *cle.borrow_and_update();
            let attente = match self.nuit(jour(horloge.maintenant())).await {
                Etape::Remise => REPRISE,
                _ => REGARD,
            };
            tokio::select! {
                _ = arret.wait_for(|a| *a) => return,
                () = horloge.pendant(attente) => {}
                // Verrouillée, elle n'a pas pu tout faire.
                _ = cle.wait_for(|ouvert| *ouvert), if !ouvert => {}
            }
        }
    }

    /// Fait ce qui est dû ce jour-là, un disque après l'autre.
    pub(super) async fn nuit(&self, jour: i64) -> Etape {
        let ici = self.disques_ici().into_iter();
        let ici: BTreeSet<_> = ici.map(|(n, _)| n).collect();
        let disques = self.disques_a_nous();
        if disques.is_empty() && self.relectures.carnet().finis.is_empty() {
            return Etape::Finie;
        }
        let noms: BTreeSet<&str> = disques.iter().map(|(n, _)| n.as_str()).collect();
        self.relectures.changer(|c| {
            let sien = |d: &str| noms.contains(d);
            c.depots
                .retain(|k, _| k.split_once('/').is_some_and(|(d, _)| sien(d)));
            c.essais.retain(|d, _| sien(d));
            c.finis.retain(|d, _| sien(d));
            c.entames.retain(|_, j| *j == jour);
        });
        let mut tout = Etape::Finie;
        for d in disques.iter().filter_map(|(_, d)| d.as_ref()) {
            let nom = d.name.as_str();
            let fini = self.relectures.carnet().finis.get(nom).copied();
            if fini.is_some_and(|f| f == jour) {
                continue;
            }
            let Ok(_en_cours) = self.entrer().await else {
                return Etape::Finie;
            };
            let etape = self.nuit_du_disque(d, ici.contains(&d.name), jour).await;
            if etape == Etape::Finie {
                self.relectures.changer(|c| {
                    c.finis.insert(nom.to_owned(), jour);
                });
            }
            tout = tout.max(etape);
        }
        tout
    }

    async fn nuit_du_disque(&self, d: &DisqueSpec, ici: bool, jour: i64) -> Etape {
        let mut tout = Etape::Finie;
        if ici && !matches!(d.lieu, Lieu::S3 { .. }) {
            match self.depots_a_relire(d).await {
                Ok(depots) => {
                    // Un dépôt mis de côté n'est plus à relire.
                    self.relectures.changer(|c| {
                        c.depots.retain(|k, _| match k.split_once('/') {
                            Some((n, depot)) if n == d.name.as_str() => {
                                depots.iter().any(|(la, _)| la == depot)
                            }
                            _ => true,
                        });
                    });
                    for (depot, de) in depots {
                        tout = tout.max(self.relire_depot(d, &depot, de, jour).await);
                    }
                }
                // Un disque qu'on débranche entre deux copies : sa part attend.
                Err(_) => return Etape::Ratee,
            }
        }
        let Some(sien) = self.depot_soigne(d) else {
            return tout;
        };
        // La suite veut la clé du dépôt.
        if ruche_api::Sealer::is_locked(&*self.keyring) {
            return tout.max(Etape::Ratee);
        }
        tout.max(self.soigner(d, &sien, ici, jour).await)
    }

    /// Dépôt où cette machine copie sur ce disque, s'il est déjà écrit.
    pub(super) fn depot_soigne(&self, d: &DisqueSpec) -> Option<String> {
        let ici = self.ici_id().ok()?;
        let f = Fiche::de(&self.state.read(), d, ici);
        (f.id.is_some() && f.machine == ici).then(|| nom_depot(ici, f.numero))
    }

    /// Dépôts de ce disque, et à qui ils sont s'ils ne sont pas à nous. Un serveur NFS sert
    /// à toutes : chacune y relit les siens.
    async fn depots_a_relire(
        &self,
        d: &DisqueSpec,
    ) -> Result<Vec<(String, Option<(u64, String)>)>, Echec> {
        let ici = self.ici_id()?;
        let mut depots = vec![];
        for n in self.presents_ici(d, ici).await? {
            depots.push((nom_depot(ici, n), None));
        }
        // Personne n'a confirmé ce disque ici : rien n'y arrive d'ailleurs.
        if self.confirme(&d.name).is_ok() {
            let autres = Registre::lire(&self.state.read()).map(|r| r.machines);
            for m in autres.unwrap_or_default() {
                if m.id == ici || m.role != Role::Confiance {
                    continue;
                }
                for n in self.presents_ici(d, m.id).await? {
                    depots.push((nom_depot(m.id, n), Some((m.id, m.nom.to_string()))));
                }
            }
        }
        Ok(depots)
    }

    /// Rend la main quand quelqu'un a besoin de ce disque, ou que Ruche s'arrête. Un essai de
    /// restauration passe avant la nuit, même sans lire : il occupe déjà la machine. `permis` :
    /// lectures qui sont les nôtres ; seul un essai en a. `menage` : le regarder aussi.
    ///
    /// Une autre machine en visite n'arrête rien ici : elle pourrait rester des jours.
    async fn derange(&self, disque: &str, permis: usize, menage: bool) {
        let acces = self.menages.acces(disque);
        let mut arret = self.arret.subscribe();
        let mut veulent = acces.veulent.subscribe();
        let mut range = acces.menage.subscribe();
        loop {
            let pris = *arret.borrow_and_update()
                || *veulent.borrow_and_update() > permis
                || (menage && *range.borrow_and_update())
                || self.occupee()
                || (permis == 0 && self.essais.en_cours());
            if pris {
                return;
            }
            tokio::select! {
                _ = arret.changed() => {}
                _ = veulent.changed() => {}
                _ = range.changed(), if menage => {}
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    /// De même, et quand la machine à qui sont ces copies s'en sert, un temps par jour.
    async fn derange_chez(&self, disque: &str, cle: &str, de: Option<u64>, jour: i64) {
        let visite = async {
            let Some(de) = de else {
                return std::future::pending().await;
            };
            while !self.visites.chez(disque, de)
                || !self.relectures.patiente(cle, jour, self.delais.visite)
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::select! {
            biased;
            () = self.derange(disque, 0, true) => {}
            () = visite => {}
        }
    }

    async fn est_pris(&self, occupe: impl Future<Output = ()>) -> bool {
        tokio::select! {
            biased;
            () = occupe => true,
            () = std::future::ready(()) => false,
        }
    }

    async fn relire_depot(
        &self,
        d: &DisqueSpec,
        depot: &str,
        de: Option<(u64, String)>,
        jour: i64,
    ) -> Etape {
        let disque = d.name.as_str();
        let cle = format!("{disque}/{depot}");
        let (qui, de) = de.unzip();
        self.relectures.noter(&cle, |s| {
            s.de = de;
            if s.a_jour == 0 {
                s.a_jour = jour;
            }
        });
        let suivi = self.relectures.suivi(&cle);
        if !suivi.relu.ronde.due(jour) {
            self.relectures.noter(&cle, |s| s.a_jour = jour);
            return Etape::Finie;
        }
        // Après un échec en route, la nuit suivante.
        if suivi.rate == jour {
            return Etape::Finie;
        }
        let occupe = self.derange_chez(disque, &cle, qui, jour);
        if self.est_pris(occupe).await {
            return Etape::Remise;
        }
        let avant = suivi.relu.abimes.clone();
        let (etape, echec) = match self.relire_un(d, depot, (suivi, qui), jour).await {
            Ok(true) => (Etape::Finie, None),
            Ok(false) => (Etape::Remise, None),
            Err(e) => {
                ruche_journal::warn!("relecture de `{depot}` sur « {disque} » : {e}");
                (Etape::Ratee, Some(e.sans_detail()))
            }
        };
        let abimes = self.relectures.suivi(&cle).relu.abimes;
        let neufs = abimes.difference(&avant).count();
        if neufs > 0 {
            ruche_journal::warn!(
                "« {disque} » a abîmé {neufs} fichier(s) de `{depot}` : leur contenu n'est plus celui de leur nom"
            );
        }
        self.relectures.noter(&cle, |s| {
            s.echec = echec;
            if etape == Etape::Finie {
                s.a_jour = jour;
            }
        });
        etape
    }

    /// Vrai si tout ce qui était dû est relu.
    async fn relire_un(
        &self,
        d: &DisqueSpec,
        depot: &str,
        (suivi, qui): (Suivi, Option<u64>),
        jour: i64,
    ) -> Result<bool, Echec> {
        let disque = d.name.as_str();
        let cle = format!("{disque}/{depot}");
        let tour = self.file(&format!("relecture {disque}")).lock_owned().await;
        let (dossier, distant) = lieu(d);
        let mut mission = Mission::seule(Usage::Relire, disque, dossier, distant, depot.into());
        mission.battement = BATTEMENT.min(self.delais.muet / 5);
        let mut e = self.lancer_vers(None, mission, None, tour).await?;
        match e.lire().await {
            Ok(Nouvelle::Disque) => e.muet = self.delais.muet,
            r => return Err(refus(r)),
        }
        let ordre = Ordre::Relire(ARelire {
            relu: suivi.relu,
            jour,
            debit: self.delais.relecture_debit,
            noter: suivi.de.is_some(),
        });
        e.dire(&ordre).await?;
        let mut garde = Instant::now();
        let lire = async {
            loop {
                match e.lire().await {
                    Ok(Nouvelle::Relit(r)) if garde.elapsed() >= GARDER => {
                        garde = Instant::now();
                        self.relectures.noter(&cle, |s| s.relu = *r);
                    }
                    Ok(Nouvelle::Relit(_)) => {}
                    r => return r,
                }
            }
        };
        let fini = tokio::select! {
            r = lire => Some(r),
            () = self.derange_chez(disque, &cle, qui, jour) => None,
            () = tokio::time::sleep(self.delais.relecture_temps) => None,
        };
        let fini = match fini {
            Some(r) => r,
            None => {
                e.dire(&Ordre::Arreter).await?;
                loop {
                    match e.lire().await {
                        Ok(Nouvelle::Relit(_)) => {}
                        r => break r,
                    }
                }
            }
        };
        let Ok(Nouvelle::Relu(r)) = fini else {
            self.relectures.noter(&cle, |s| s.rate = jour);
            return Err(refus(fini));
        };
        let tout = r.fini;
        self.relectures.noter(&cle, |s| s.relu = *r);
        // Il dit ensuite si le disque a lâché, ou rien.
        let suite = match e.lire().await {
            Ok(Nouvelle::Echec(x)) => {
                self.relectures.noter(&cle, |s| s.rate = jour);
                Err(x)
            }
            _ => Ok(tout),
        };
        e.sortir().await;
        suite
    }

    /// Récupère une part des fichiers de la dernière copie d'un service sur ce disque, et
    /// les compare à ce que la copie annonce, jamais au volume. 3 % au plus, et moins s'il
    /// est loin. Rend aussi les paquets à regarder de près. Laisse la place dès que quelqu'un
    /// la veut. Sans copie de fichiers, `copie` est vide. `dossiers` : ceux que
    /// `demarrer_apres` demande, à mesurer.
    pub(super) async fn essayer_fichiers(
        &self,
        d: &DisqueSpec,
        service: &str,
        dossiers: &[String],
        maintenant: i64,
    ) -> Result<(EssaiFichiers, Vec<Empreinte>), Echec> {
        let max = match (
            &d.lieu,
            self.disques_ici().iter().any(|(n, _)| *n == d.name),
        ) {
            (Lieu::S3 { .. }, _) => ESSAI_S3,
            (_, true) => ESSAI,
            (_, false) => ESSAI_LOIN,
        };
        // Lire ailleurs coûte : ce qui n'est pas allé au bout n'est pas repayé le jour même.
        let entame = (max < ESSAI).then(|| format!("{}/{service}", d.name));
        let jour = jour(maintenant);
        if let Some(cle) = &entame
            && self.relectures.carnet().entames.get(cle) == Some(&jour)
        {
            return Err(Echec::new(
                "R1720",
                format!(
                    "la lecture de « {} » a été coupée aujourd'hui : elle reprendra demain",
                    d.name
                ),
            ));
        }
        let depuis = Depuis {
            disque: d.clone(),
            depot: Ou::Ici,
            avant: None,
        };
        let mut essai = EssaiFichiers {
            fait: u64::try_from(maintenant).unwrap_or(0),
            ..EssaiFichiers::default()
        };
        let ceder = async || {
            tokio::select! {
                () = self.derange(d.name.as_str(), 1, false) => interrompue(),
                pourquoi = self.ceder(false) => Echec::new(&interrompue().code, pourquoi),
            }
        };
        let mut e = tokio::select! {
            r = self.relire(&depuis, Usage::Essayer, vec![], None) => r?,
            pourquoi = ceder() => return Err(pourquoi),
        };
        let mener = async {
            let copies = lister(&mut e, service).await?.0;
            // Un export est rechargé à part : ce ne sont pas des fichiers.
            let derniere = copies.into_iter().next_back();
            let export = format!("/{}", super::processus::EXPORT);
            let Some(i) = derniere.filter(|i| i.chemins != [export.as_str()]) else {
                return Ok(vec![]);
            };
            essai.copie = i.id.to_string();
            essai.date = secondes(i.date);
            let ordre = APrelever {
                copie: essai.copie.clone(),
                graine: hasard(),
                max,
                debit: self.delais.relecture_debit,
                dossiers: dossiers.to_vec(),
            };
            if let Some(cle) = &entame {
                self.relectures
                    .changer(|c| c.entames.extend([(cle.clone(), jour)]));
            }
            e.dire(&Ordre::Prelever(ordre)).await?;
            loop {
                match e.lire().await {
                    Ok(Nouvelle::Avancement(..)) => {}
                    Ok(Nouvelle::Preleve(p, lu)) => {
                        self.essais.mesurer(service, |m| {
                            m.noter(d.name.as_str(), Mesuree::new(p.octets, lu, false));
                            if let Some(dedans) = p.dedans {
                                m.noter_premiers(dossiers, dedans);
                            }
                        });
                        if let Some(cle) = &entame {
                            self.relectures
                                .changer(|c| c.entames.retain(|c, _| c != cle));
                        }
                        (essai.fichiers, essai.octets) = (p.fichiers, p.octets);
                        essai.differents = p.differents.len() as u64;
                        essai.sur = p.sur.1;
                        return Ok(p.paquets);
                    }
                    r => return Err(refus(r)),
                }
            }
        };
        let fait = tokio::select! {
            r = mener => r,
            pourquoi = ceder() => Err(pourquoi),
        };
        e.sortir().await;
        fait.map(|suspects| (essai, suspects))
    }

    /// Remet dans le dépôt de cette machine ce qui ne s'y lit plus, repris d'un autre disque.
    async fn soigner(&self, d: &DisqueSpec, depot: &str, ici: bool, jour: i64) -> Etape {
        let disque = d.name.as_str();
        let dossier = ici && !matches!(d.lieu, Lieu::S3 { .. });
        let cle = format!("{disque}/{depot}");
        let suivi = self.relectures.suivi(&cle);
        let mut suspects = paquets(&suivi.relu.abimes).0;
        suspects.extend(&suivi.suspects);
        // Ce qu'une autre machine a noté, ou ce qu'un S3 a perdu, ne se sait que là-bas.
        let malade = !suspects.is_empty()
            || !suivi.relu.abimes.is_empty()
            || !suivi.restent.is_empty()
            || suivi.copies > 0
            || suivi.reste
            || self.relectures.differe(disque)
            || self.menages.abimes(disque).0;
        let controle = (0..CONTROLE).contains(&(jour - suivi.controle));
        if dossier && !malade && controle {
            return Etape::Finie;
        }
        if !dossier && suivi.a_jour == 0 {
            self.relectures.noter(&cle, |s| s.a_jour = jour);
        }
        if suivi.ouvert.0 == jour && suivi.ouvert.1 >= OUVERTURES {
            return Etape::Finie;
        }
        let ouvert = |n: u8| self.relectures.noter(&cle, |s| s.ouvert = (jour, n));
        let r = self.soigner_un(d, (&cle, suspects), ici, jour).await;
        let (soin, muets) = match r {
            Ok(Some(s)) => s,
            Ok(None) => return Etape::Finie,
            Err(e) if e.code == interrompue().code => {
                // Ailleurs la prochaine fois : une suite de coupures finit par tout voir.
                let vu = Empreinte::de(&hasard().to_be_bytes());
                self.relectures.noter(&cle, |s| s.vu = Some(vu));
                return Etape::Remise;
            }
            Err(e) => {
                ruche_journal::warn!("réparation des copies sur « {disque} » : {e}");
                self.relectures
                    .noter(&cle, |s| s.echec = Some(e.sans_detail()));
                // Le disque ne s'est pas ouvert : rien n'a été lu, il peut revenir.
                if self.relectures.suivi(&cle).ouvert.0 == jour {
                    ouvert(OUVERTURES);
                }
                return Etape::Ratee;
            }
        };
        if soin.repris > 0 {
            ruche_journal::info!(
                "copies sur « {disque} » : {} bloc(s) abîmé(s) remis ({})",
                soin.repris,
                ruche_core::human(soin.octets)
            );
        }
        let restent: Vec<Abimee> = soin.restent.into_iter().map(Abimee::from).collect();
        let change = restent != suivi.restent;
        let mut refaire = vec![];
        self.relectures.changer(|c| {
            let s = c.depots.entry(cle).or_default();
            if !soin.reste {
                s.suspects.clear();
            }
            s.echec = None;
            if !dossier {
                s.a_jour = jour;
            }
            s.reste = soin.reste;
            s.vu = soin.vu;
            if !soin.reste {
                s.controle = jour;
            }
            s.copies = soin.copies.len() as u64;
            s.muets = muets;
            s.restent = restent;
            // Réparée, une copie se compare de nouveau.
            if s.restent.is_empty()
                && !s.reste
                && (soin.repris > 0 || !suivi.suspects.is_empty())
                && let Some(e) = c.essais.get_mut(disque)
            {
                let repares = e.extract_if(.., |_, e| e.differents > 0);
                refaire.extend(repares.map(|(service, _)| service));
            }
        });
        for service in &refaire {
            self.essais.refaire(service);
        }
        // Il range l'ancien paquet, ou cesse d'effacer les copies d'avant.
        if soin.repris > 0 || change {
            self.demander_menage(&d.name, true);
        }
        Etape::Finie
    }

    /// Rend aussi les disques qui n'ont pas pu être regardés. Rien si le dépôt n'est plus
    /// celui où cette machine copie.
    async fn soigner_un(
        &self,
        d: &DisqueSpec,
        (cle, suspects): (&str, BTreeSet<Empreinte>),
        ici: bool,
        jour: i64,
    ) -> Result<Option<(Soin, BTreeSet<String>)>, Echec> {
        let disque = d.name.as_str();
        let Ok(tour) = self.file(&format!("disque {disque}")).try_lock_owned() else {
            return Err(interrompue());
        };
        if self.est_pris(self.derange(disque, 0, true)).await {
            return Err(interrompue());
        }
        let acces = self.menages.acces(disque);
        // Qui arrive maintenant attendra la fin, comme pour un ménage.
        acces.menage.send_replace(true);
        let _actif = EnCours(acces.menage);
        // Compté avant de lire : coupé n'importe où, ce qui est payé l'est une fois.
        let compter = || {
            self.relectures.noter(cle, |s| {
                let deja = if s.ouvert.0 == jour { s.ouvert.1 } else { 0 };
                s.ouvert = (jour, deja + 1);
            });
        };
        let siens = self.ouvrir_le_sien(d, Usage::Soigner, tour, compter);
        let Some((mut e, _)) = siens.await? else {
            return Ok(None);
        };
        let s3 = matches!(d.lieu, Lieu::S3 { .. });
        let suivi = self.relectures.suivi(cle);
        let tirer = s3 && suivi.tire != jour;
        if tirer {
            self.relectures.noter(cle, |s| s.tire = jour);
        }
        let ordre = Ordre::Soigner(ASoigner {
            suspects,
            max: if ici && !s3 {
                self.delais.soin.0
            } else {
                self.delais.soin.1
            },
            notes: !ici,
            hasard: (hasard(), if tirer { HASARD_S3 } else { 0 }),
            apres: suivi.vu,
        });
        let mut sources = self.sources(d);
        let lues: Vec<_> = (sources.iter())
            .map(|s| (self.menages.acces(s.disque.name.as_str()), s.lue.clone()))
            .collect();
        let source_voulue = async {
            while !lues
                .iter()
                .any(|(a, lue)| lue.load(SeqCst) && a.voulu(true))
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        // Un S3 a déjà dit qu'il n'a pas ces blocs : le lui redemander se paie. Une fois par
        // semaine suffit, une copie a pu les y mettre.
        let demandes = suivi.restent.iter().flat_map(|a| &a.blocs);
        let refuses: BTreeSet<_> = demandes
            .filter(|_| jour % 7 != 0 && suivi.muets.is_empty())
            .collect();
        let mener = async {
            e.dire(&ordre).await?;
            loop {
                match e.lire().await {
                    Ok(Nouvelle::Cherche(m)) => match self
                        .trouver(&mut sources, &m, refuses.contains(&m.id))
                        .await?
                    {
                        Some(tranches) => {
                            let fin = tranches.len();
                            for (n, t) in (1..).zip(tranches) {
                                e.dire(&Ordre::Morceau(t, n == fin)).await?;
                            }
                        }
                        None => e.dire(&Ordre::Introuvable).await?,
                    },
                    Ok(Nouvelle::Tires(p)) => {
                        self.relectures.noter(cle, |s| s.suspects.extend(p));
                    }
                    Ok(Nouvelle::Soin(s)) => return Ok(*s),
                    r => return Err(refus(r)),
                }
            }
        };
        let fait = tokio::select! {
            r = mener => r,
            () = self.derange(disque, 0, false) => Err(interrompue()),
            () = source_voulue => Err(interrompue()),
            () = tokio::time::sleep(self.delais.relecture_temps) => Err(interrompue()),
        };
        if fait.is_err() {
            // Les autres disques d'abord : eux ont fini.
            sources.iter_mut().for_each(|s| s.lecteur = None);
            e.congedier(SORTIE).await;
        }
        e.sortir().await;
        let mut muets = BTreeSet::new();
        for s in sources {
            if s.muette {
                muets.insert(s.disque.name.to_string());
            }
            if let Some(mut e) = s.lecteur {
                e.sortir().await;
            }
        }
        fait.map(|s| Some((s, muets)))
    }

    /// Les autres disques où cette machine a déjà copié : ceux d'ici d'abord, un S3 à la fin.
    fn sources(&self, d: &DisqueSpec) -> Vec<Source> {
        let tous = self.disques_a_nous().into_iter().filter_map(|(_, d)| d);
        let mut autres: Vec<_> = tous
            .filter(|a| a.name != d.name && self.depot_soigne(a).is_some())
            .collect();
        autres.sort_by_key(|a| match a.lieu {
            Lieu::Vm { .. } => 0,
            Lieu::Nfs { .. } => 1,
            Lieu::S3 { .. } => 2,
        });
        let source = |disque| Source {
            disque,
            lecteur: None,
            lue: Arc::default(),
            muette: false,
        };
        autres.into_iter().map(source).collect()
    }

    /// Demande ce morceau à chaque autre disque. Le processus qui le remet en vérifie
    /// l'empreinte : un disque qui ment n'y gagne rien. `refuse` : pas aux S3, qui ne l'ont
    /// pas.
    async fn trouver(
        &self,
        sources: &mut [Source],
        m: &Manque,
        refuse: bool,
    ) -> Result<Option<Vec<Vec<u8>>>, Echec> {
        for s in sources.iter_mut().filter(|s| !s.muette) {
            if refuse && matches!(s.disque.lieu, Lieu::S3 { .. }) {
                continue;
            }
            let nom = s.disque.name.as_str();
            // Une restauration ou un ménage y passe d'abord.
            let acces = self.menages.acces(nom);
            if acces.voulu(s.lue.load(SeqCst)) {
                return Err(interrompue());
            }
            s.lue.store(true, SeqCst);
            match self.demander_a(s, m).await {
                Ok(Some(t)) => return Ok(Some(t)),
                Ok(None) => {}
                Err(e) => {
                    let nom = &s.disque.name;
                    ruche_journal::warn!("rien à reprendre de « {nom} » : {e}");
                    (s.muette, s.lecteur) = (true, None);
                    s.lue.store(false, SeqCst);
                }
            }
        }
        Ok(None)
    }

    async fn demander_a(&self, s: &mut Source, m: &Manque) -> Result<Option<Vec<Vec<u8>>>, Echec> {
        let e = match &mut s.lecteur {
            Some(e) => e,
            None => {
                let depuis = Depuis {
                    disque: s.disque.clone(),
                    depot: Ou::Ici,
                    avant: None,
                };
                let e = self.relire(&depuis, Usage::Lire, vec![], None).await?;
                s.lecteur.insert(e)
            }
        };
        e.dire(&Ordre::Trouver(Box::new(m.clone()))).await?;
        let (mut tranches, mut total) = (vec![], 0);
        loop {
            match e.lire().await {
                Ok(Nouvelle::Morceau(t, fin)) => {
                    total += t.len();
                    if total as u64 > m.taille {
                        return Err(interne("morceau trop long"));
                    }
                    tranches.push(t);
                    if fin {
                        return Ok(Some(tranches));
                    }
                }
                Ok(Nouvelle::Introuvable) => return Ok(None),
                r => return Err(refus(r)),
            }
        }
    }

    /// Ce qui est abîmé sur ces disques et ne se répare pas, et ce qui n'est plus relu.
    pub(super) fn abimes(&self, disques: &BTreeSet<String>, maintenant: u64) -> Vec<Souci> {
        let jour = jour(i64::try_from(maintenant).unwrap_or(0));
        let ici = self.ici_id().unwrap_or_default();
        let carnet = self.relectures.carnet().clone();
        let mut tous = vec![];
        for (cle, s) in &carnet.depots {
            let Some((disque, depot)) = cle.split_once('/') else {
                continue;
            };
            if !disques.contains(disque) {
                continue;
            }
            let fichiers = s.relu.abimes.len();
            if let Some(de) = &s.de {
                if fichiers > 0 {
                    tous.push(Souci {
                        code: "W1690",
                        titre: format!("le disque « {disque} » abîme les copies de « {de} »"),
                        detail: format!("{fichiers} fichier(s) ne se relisent plus comme ils ont été écrits ; « {de} » les répare si elle a une autre copie"),
                        remede: "ce disque s'use sans doute : regardez-le avec `smartctl -a`, et prévoyez-en un autre",
                    });
                }
            } else if !self.en_service(disque, depot, ici) {
                if fichiers > 0 {
                    tous.push(Souci {
                        code: "W1690",
                        titre: format!("ancien dépôt abîmé sur « {disque} »"),
                        detail: format!("{fichiers} fichier(s) de `{depot}`, d'avant un changement de clé, ne se relisent plus ; Ruche n'y écrit plus et ne le répare pas"),
                        remede: "`ruche restaurer` sait encore y lire ce qui est sain ; ce disque s'use peut-être : `smartctl -a` le dit",
                    });
                }
            } else {
                tous.extend(self.abime_ici(disque, s));
            }
            let retard = jour - s.a_jour;
            if s.a_jour > 0 && retard >= RETARD {
                let cause = s.echec.as_ref();
                let cause = cause.map_or(String::new(), |e| format!(" ; dernière cause : {e}"));
                tous.push(Souci {
                    code: "W1691",
                    titre: format!("`{depot}` n'est plus relu sur « {disque} »"),
                    detail: format!("depuis {retard} jours : une copie abîmée ne se verrait pas{cause}"),
                    remede: "laissez ce disque branché et cette machine allumée quelques heures ; la relecture reprend où elle en était",
                });
            }
        }
        for (disque, essais) in carnet.essais.iter().filter(|(d, _)| disques.contains(*d)) {
            let mal = essais.iter().filter(|(_, e)| e.differents > 0);
            // Déjà dit, bloc par bloc.
            let dits: BTreeSet<&String> = (carnet.depots.iter())
                .filter(|(k, _)| k.split_once('/').is_some_and(|(d, _)| d == disque))
                .flat_map(|(_, s)| s.restent.iter().map(|a| &a.service))
                .collect();
            for (service, e) in mal.filter(|(s, _)| !dits.contains(s)) {
                tous.push(Souci {
                    code: "W1690",
                    titre: format!("{service} : sa copie sur « {disque} » ne rend pas les bons fichiers"),
                    detail: match e.fichiers {
                        0 => "la dernière ne se lit pas".to_owned(),
                        n => format!(
                            "{} fichier(s) sur {n} comparés, dans la copie {} du {}",
                            e.differents,
                            e.copie.get(..8).unwrap_or_default(),
                            ruche_core::utc(e.date * 1000)
                        ),
                    },
                    remede: "Ruche essaie de la réparer chaque nuit ; `ruche sauvegarde lancer` en fait une autre",
                });
            }
        }
        tous
    }

    fn en_service(&self, disque: &str, depot: &str, ici: u64) -> bool {
        let state = self.state.read();
        let d = super::service::disques(&state).find(|d| d.name.as_str() == disque);
        d.is_some_and(|d| {
            let f = Fiche::de(&state, d, ici);
            f.machine == ici && nom_depot(ici, f.numero) == depot
        })
    }

    fn abime_ici(&self, disque: &str, s: &Suivi) -> Vec<Souci> {
        let mut tous = vec![];
        let autres = paquets(&s.relu.abimes).1;
        let suite_demain = " ; tout n'a pas encore été regardé, la suite la nuit prochaine";
        let renonces = self.menages.abimes(disque).1;
        let (mut dits, mut services) = (vec![], vec![]);
        for a in &s.restent {
            let nom = a.service.clone();
            let blocs = a.blocs.iter();
            let blocs = blocs.filter(|b| !renonces.contains(&(nom.clone(), **b)));
            let n = blocs.count();
            if n == 0 {
                continue;
            }
            let quoi = match &nom[..] {
                "" => "des copies d'un autre programme",
                n => n,
            };
            let copies = a.copies.iter().rev().take(3);
            let copies: Vec<_> = copies
                .map(|(id, d)| format!("{id} du {}", ruche_core::utc(d * 1000)))
                .collect();
            let plus = match a.copies.len().saturating_sub(3) {
                0 => String::new(),
                n => format!(", et {n} plus anciennes"),
            };
            dits.push(format!(
                "{quoi} : {n} bloc(s), dans {}{plus}",
                copies.join(", ")
            ));
            services.push(quoi.to_owned());
        }
        if !dits.is_empty() {
            let suite = match dits.len().saturating_sub(5) {
                0 => String::new(),
                n => format!(" ; et {n} autres services"),
            };
            dits.truncate(5);
            let muets: Vec<_> = s.muets.iter().map(|m| format!("« {m} »")).collect();
            let muets = match muets.is_empty() {
                true => String::new(),
                false => format!(" ; pas pu regarder {}", muets.join(", ")),
            };
            tous.push(Souci {
                code: "W1690",
                titre: match &services[..] {
                    [seul] => format!("{seul} : copies abîmées sur « {disque} »"),
                    _ => format!("copies abîmées sur « {disque} »"),
                },
                detail: format!(
                    "{}{suite} ; aucun autre disque ne les a à l'identique{muets}{}",
                    dits.join(" ; "),
                    if s.reste { suite_demain } else { "" }
                ),
                remede: "`ruche sauvegarde lancer` renvoie ce que le service a encore ; voir « Un disque qui abîme ses copies » dans docs/reference-sauvegarde.md",
            });
        }
        if dits.is_empty() && s.reste {
            tous.push(Souci {
                code: "W1690",
                titre: format!("copies abîmées sur « {disque} », réparation en cours"),
                detail: format!("des blocs ne se lisent plus{suite_demain}"),
                remede: "rien à faire si la suite se répare ; ce disque s'use peut-être : `smartctl -a` le dit",
            });
        }
        let copies = s.relu.abimes.iter().filter(|n| n.starts_with("snapshots/"));
        // La relecture en trouve avant le soin.
        let copies = s.copies.max(copies.count() as u64);
        let index = autres.len() as u64;
        if copies + index > 0 {
            let mut quoi = vec![];
            if copies > 0 {
                quoi.push(format!("{copies} copie(s) que rien ne peut plus ouvrir"));
            }
            if index > 0 {
                quoi.push(format!("{index} fichier(s) d'index ou de clé"));
            }
            tous.push(Souci {
                code: "W1690",
                titre: format!("dépôt abîmé sur « {disque} »"),
                detail: quoi.join(" ; "),
                remede: "les autres copies ne sont pas touchées ; `restic check` dit quoi, et `restic repair index` refait un index : voir « Un disque qui abîme ses copies » dans docs/reference-sauvegarde.md",
            });
        }
        tous
    }
}
