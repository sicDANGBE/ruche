//! Tenir sur un disque d'ici le dépôt d'une autre machine du cluster.
//!
//! ```text
//! autre machine ── lien ── démon d'ici ── canal ── `ruche __coffre`, enfermé
//! ```
//!
//! Le démon sait qui parle par le lien, jamais par ce qui est dit : il choisit d'après
//! cela le seul dossier que le processus verra. Les règles sont dans
//! [`ruche_coffre::Depositaire`] : rien ne s'efface, et la corbeille se vide à l'heure
//! d'ici. Cette machine n'a pas la clé de ces copies.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruche_api::Tuyau;
use ruche_coffre::{Calendrier, Depositaire, Dossier, Droit, Recu, Regles, occupe, retenir};
use ruche_config::{DisqueSpec, Lieu};
use ruche_core::{Name, human};
use ruche_lien::{Machine, Role};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Semaphore, watch};

use super::Echec;
use super::cle;
use super::loin::{Accueil, Compte, Demande, Receveur, entete};
use super::processus::{
    But, Disque, GENERATION, Mission, Nouvelle, Place, Tenir, Usage, Voix, dire, interne,
    sur_le_systeme,
};
use super::service::{
    BATTEMENT, Coffre, Enfant, Fiche, Tour, generation, lieu, nom_depot, nom_machine, refus,
};
use super::veille::Battement;

/// Nos deux fichiers, à la racine d'un dépôt : les seuls qui changent.
pub(super) const A_NOUS: &[&str] = &[cle::FICHIER, GENERATION];
/// Clé de l'état local : la place confirmée pour chaque disque d'ici.
const PLACES: &str = "coffre/places";
/// Clé dans l'état local.
const CLE: &str = "coffre/recu";
/// Dépôts d'une machine sur un disque : chaque `cle --renouveler` en ajoute un.
const DEPOTS: usize = 1000;
/// Lectures d'une machine à la fois.
const LECTURES: usize = 2;
/// Entre deux regards à une visite.
const REGARD: Duration = Duration::from_secs(5);

/// Ce que le processus doit savoir avant de s'enfermer.
#[derive(Debug)]
pub struct Tenu {
    but: But,
    /// Place des autres dépôts de cette machine.
    autres: u64,
    regles: Tenir,
}

/// Compte ce que la machine occupe déjà ailleurs sur ce disque : enfermé, le processus ne
/// verra plus qu'un dépôt.
pub(super) fn avant(canal: &UnixStream, m: &Mission, but: But) -> Result<Tenu, Echec> {
    let mut autres = 0;
    if matches!(but, But::Copier | But::Menage) {
        // Compter peut durer : `mettre-de-cote` attend. Rendu avant l'enfermement, où un
        // dossier ouvert serait une porte de sortie ; la visite le reprend aussitôt.
        let depot = m.disque.dossier.join(&m.disque.depot);
        let _tenu = retenir(&depot).map_err(|e| super::processus::rate(&m.disque.nom, e))?;
        let (debut, _) = m.disque.depot.rsplit_once('-').unwrap_or_default();
        let mut vivant = Instant::now();
        let mut pas = || {
            if vivant.elapsed() >= m.battement {
                let _ = dire(canal, &Nouvelle::Avance);
                vivant = Instant::now();
            }
            Ok(())
        };
        let mut combien = 0;
        let mut compter = || -> io::Result<()> {
            for e in std::fs::read_dir(&m.disque.dossier)? {
                let nom = e?.file_name().into_string().unwrap_or_default();
                let sien = nom.rsplit_once('-').is_some_and(|(d, _)| d == debut);
                if sien && nom != m.disque.depot {
                    autres += occupe(&Dossier::ouvrir(&m.disque.dossier.join(nom))?, &mut pas)?;
                    combien += 1;
                }
            }
            Ok(())
        };
        compter().map_err(|e| super::processus::rate(&m.disque.nom, e))?;
        if combien >= DEPOTS {
            return Err(Echec::new(
                "R1723",
                format!(
                    "{combien} dépôts de cette machine sur « {} » : c'est trop ; mettez-les de côté là-bas (`sudo ruche disque mettre-de-cote`)",
                    m.disque.nom
                ),
            ));
        }
    }
    Ok(Tenu {
        but,
        autres,
        regles: m.tenir.clone(),
    })
}

/// Répond à l'autre machine, jusqu'à ce qu'elle s'en aille.
pub(super) fn servir(
    canal: &UnixStream,
    place: Place,
    voix: &Arc<Voix>,
    battement: &Battement,
) -> Result<(), Echec> {
    let (Some((prise, _)), Some(tenu)) = (place.loin, place.tenu) else {
        return Err(interne("canal absent"));
    };
    let ecoute = canal.try_clone().map_err(interne)?;
    let coupe = place.coupe;
    std::thread::spawn(move || {
        // Rien ne vient plus par là : sa fin, si.
        let _ = io::copy(&mut &ecoute, &mut io::sink());
        coupe();
    });
    let droit = match tenu.but {
        But::Copier | But::Menage => Droit::Copier,
        But::Lire | But::Essayer => Droit::Lire,
        But::Avant(t) => Droit::Avant(UNIX_EPOCH + Duration::from_secs(t)),
    };
    let dire = voix.clone();
    let regles = Regles {
        droit,
        remplacables: A_NOUS,
        part: tenu.regles.part,
        autres: tenu.autres,
        jours: tenu.regles.jours,
        // Perdu, le compte repart de plus loin : rien n'est vidé trop tôt.
        garder: Box::new(move |c| drop(dire.dire(&Nouvelle::Jours(c.clone())))),
        vider: tenu.regles.vider,
        horloge: Arc::new(SystemTime::now),
        signe: place.battement,
    };
    let mut client = battement.client(&prise);
    let recu = Depositaire::ouvrir(&place.depot, battement.avance(), regles)
        .and_then(|mut d| d.servir(&mut client));
    drop(client);
    match recu {
        Ok(r) => voix.dire(&Nouvelle::Recu(r)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            Err(Echec::new("R1742", "elle est partie au milieu d'un envoi"))
        }
        Err(e) => Err(super::processus::rate(&place.nom, e)),
    }
}

/// Ce que quelqu'un a confirmé sur cette machine pour un de ses disques. L'état du cluster
/// peut dire autre chose : une autre machine, piratée, sait l'écrire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Confirmee {
    dossier: String,
    /// Part laissée à chaque autre machine, en centièmes.
    part: u64,
    /// Le dossier était, ce jour-là, sur le disque du système ou des données.
    systeme: bool,
}

fn part(d: &DisqueSpec) -> u64 {
    d.part().into()
}

/// Visites en cours.
#[derive(Debug, Default)]
pub(super) struct Visites {
    suivante: AtomicU64,
    /// De quoi renvoyer celle qui écrit, par disque et machine.
    ecrivent: Mutex<BTreeMap<(Name, u64), watch::Sender<bool>>>,
    lisent: Mutex<BTreeMap<u64, Arc<Semaphore>>>,
    /// Combien chaque machine en a sur chaque disque.
    chez: Arc<Mutex<BTreeMap<(Name, u64), usize>>>,
    /// Compte des jours : un seul écrit à la fois.
    jours: Mutex<()>,
}

fn tenir<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Une machine est chez elle, tant qu'on la garde.
struct Chez(Arc<Mutex<BTreeMap<(Name, u64), usize>>>, (Name, u64));

impl Drop for Chez {
    fn drop(&mut self) {
        let mut c = tenir(&self.0);
        if let Some(n) = c.get_mut(&self.1) {
            *n -= 1;
        }
        c.retain(|_, n| *n > 0);
    }
}

impl Visites {
    fn entrer(&self, disque: &Name, de: u64) -> Chez {
        let ou = (disque.clone(), de);
        *tenir(&self.chez).entry(ou.clone()).or_default() += 1;
        Chez(self.chez.clone(), ou)
    }

    /// Vrai si cette machine se sert de ses copies sur ce disque.
    pub(super) fn chez(&self, disque: &str, de: u64) -> bool {
        let c = tenir(&self.chez);
        c.keys().any(|(d, m)| d.as_str() == disque && *m == de)
    }

    /// Processus lancés pour des visites.
    #[cfg(test)]
    pub(super) fn lances(&self) -> u64 {
        self.suivante.load(SeqCst)
    }

    fn lecteurs(&self, de: u64) -> Arc<Semaphore> {
        let mut l = tenir(&self.lisent);
        l.entry(de)
            .or_insert_with(|| Arc::new(Semaphore::new(LECTURES)))
            .clone()
    }

    /// Prend la place de celle qui écrit : son lien est sans doute mort, et sa machine
    /// revient par un autre.
    fn ecrire(&self, disque: &Name, de: u64) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        if let Some(avant) = tenir(&self.ecrivent).insert((disque.clone(), de), tx) {
            avant.send_replace(true);
        }
        rx
    }
}

impl Coffre {
    /// Ce disque de sauvegarde, s'il est sur cette machine.
    fn a_moi(&self, nom: &Name) -> Result<DisqueSpec, Echec> {
        let ici = self.ici_id()?;
        let state = self.state.read();
        let d = super::service::disques(&state).find(|d| d.name == *nom);
        let machine = nom_machine(&state, ici);
        // Un stockage que toutes joignent n'est à personne.
        d.filter(|d| d.lieu.machine().is_some_and(|m| m.as_str() == machine))
            .cloned()
            .ok_or_else(|| {
                Echec::new(
                    "R1720",
                    format!("« {machine} » n'a pas de disque de sauvegarde « {nom} »"),
                )
            })
    }

    fn places(&self) -> BTreeMap<Name, Confirmee> {
        let lu = self.ici.local.lire(PLACES).ok().flatten();
        lu.and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Retient le dossier et la part de ce disque d'ici, tels que quelqu'un les accepte.
    pub(super) async fn confirmer(&self, d: &DisqueSpec) -> Result<Value, Echec> {
        // Toutes le joignent elles-mêmes : il n'y a pas de place à ouvrir ici.
        let Lieu::Vm { dossier, .. } = &d.lieu else {
            return Ok(json!({}));
        };
        let (la, donnees) = (PathBuf::from(dossier), self.donnees());
        // Un disque figé ne retient pas la commande.
        let vu = tokio::task::spawn_blocking(move || sur_le_systeme(&la, &donnees));
        let vu = tokio::time::timeout(self.delais.reponse, vu).await;
        let systeme = matches!(vu, Ok(Ok(Ok(true))));
        let c = Confirmee {
            dossier: dossier.clone(),
            part: part(d),
            systeme,
        };
        let dit = json!({ "dossier": c.dossier, "part": c.part, "systeme": c.systeme });
        let _seul = tenir(&self.visites.jours);
        let mut toutes = self.places();
        toutes.insert(d.name.clone(), c);
        let octets = serde_json::to_vec(&toutes).map_err(interne)?;
        self.ici.local.ecrire(PLACES, &octets).map_err(interne)?;
        Ok(dit)
    }

    /// Ce que l'autre machine doit garder à part de ses copies.
    fn donnees(&self) -> Vec<PathBuf> {
        let volumes = crate::driver::Paths::under(&self.ici.data).volumes;
        vec![self.ici.data.clone(), volumes]
    }

    /// Ce disque, si quelqu'un a confirmé ici sa place telle que l'état la dit.
    pub(super) fn confirme(&self, nom: &Name) -> Result<(DisqueSpec, Confirmee), Echec> {
        let d = self.a_moi(nom)?;
        let Lieu::Vm { dossier, machine } = &d.lieu else {
            return Err(super::processus::mauvais_disque(nom.as_str()));
        };
        let c = self.places().remove(nom);
        match c.filter(|c| c.dossier == *dossier && c.part == part(&d)) {
            Some(c) => Ok((d, c)),
            None => Err(Echec::new(
                "R1745",
                format!(
                    "personne n'a confirmé sur « {machine} » le disque « {nom} » : dossier {dossier}, {} % au plus pour chaque autre machine",
                    part(&d)
                ),
            )),
        }
    }

    fn jours_recus(&self) -> BTreeMap<String, Calendrier> {
        let lu = self.ici.local.lire(CLE).ok().flatten();
        lu.and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn garder_jours(&self, depot: &str, c: Calendrier) {
        let _seul = tenir(&self.visites.jours);
        let mut tous = self.jours_recus();
        tous.insert(depot.to_owned(), c);
        let octets = serde_json::to_vec(&tous).expect("sérialisation sans échec");
        if let Err(e) = self.ici.local.ecrire(CLE, &octets) {
            ruche_journal::error!("corbeille d'une autre machine, jours non enregistrés : {e}");
        }
    }

    /// Lance le processus qui tiendra ce dépôt, et attend que le disque réponde.
    async fn tenir_depot(
        &self,
        de: &Machine,
        q: &Demande,
        (d, confirmee): &(DisqueSpec, Confirmee),
        prise: UnixStream,
        tour: Tour,
    ) -> Result<Enfant, Echec> {
        let (dossier, distant) = lieu(d);
        let (fiche, generation) = {
            let state = self.state.read();
            (Fiche::de(&state, d, de.id), generation(&state))
        };
        let depot = nom_depot(de.id, q.numero);
        let connue = fiche.id.is_some() && fiche.machine == de.id;
        let courante = connue && fiche.numero == q.numero;
        let mut jours = self.jours_recus();
        let libres = tenir(&self.visites.lisent)
            .get(&de.id)
            .is_none_or(|s| s.available_permits() == LECTURES);
        let mission = Mission {
            usage: Usage::Recevoir(q.but),
            cgroup: None,
            disque: Disque {
                nom: d.name.to_string(),
                dossier,
                distant,
                depot: depot.clone(),
                connu: courante,
                precedent: (connue && !courante).then(|| nom_depot(de.id, fiche.numero)),
                accepte: confirmee.systeme,
                generation,
            },
            volumes: vec![],
            donnees: self.donnees(),
            battement: BATTEMENT.min(self.delais.muet / 5),
            loin: None,
            tenir: Tenir {
                numero: self.visites.suivante.fetch_add(1, SeqCst),
                part: confirmee.part,
                jours: jours
                    .remove(&format!("{}/{depot}", d.name))
                    .unwrap_or_default(),
                // Ce que quelqu'un relit ne disparaît pas sous lui.
                vider: libres,
            },
            cache: None,
        };
        let reponse = self.delais.reponse;
        let lance = self
            .lanceur
            .lancer(mission, None, Some(prise), tour, reponse);
        let mut e = lance.await?;
        match e.lire().await {
            Ok(Nouvelle::Disque) => {
                e.muet = self.delais.muet;
                Ok(e)
            }
            r => Err(refus(r)),
        }
    }

    /// Une visite, du début à la fin. `admise` : l'autre machine le sait.
    async fn visite(
        &self,
        de: &Machine,
        q: &Demande,
        flux: &mut dyn Tuyau,
        admise: &mut bool,
    ) -> Result<Recu, Echec> {
        let _en_cours = self.entrer().await?;
        // Un ménage ou un essai coupé reprendra.
        let _occupe = (!matches!(q.but, But::Menage | But::Essayer)).then(|| self.recevoir());
        let _chez = self.visites.entrer(&q.disque, de.id);
        let place = self.confirme(&q.disque)?;
        let d = &place.0;
        let ecrit = matches!(q.but, But::Copier | But::Menage);
        let (_place, mut chasse, file) = if ecrit {
            let file = self.file(&format!("recu {} {}", d.name, de.id));
            (None, self.visites.ecrire(&d.name, de.id), file)
        } else {
            let place = self.visites.lecteurs(de.id).try_acquire_owned();
            let place = place.map_err(|_| {
                Echec::new("R1720", "trop de lectures à la fois depuis cette machine")
            })?;
            // Personne ne la chasse, et elle n'attend personne.
            (Some(place), watch::channel(false).1, Arc::default())
        };
        let tour = file.lock_owned().await;
        let coupee = |quoi: &str| Err(Echec::new("R1742", quoi));
        const REVENUE: &str = "elle est revenue par ailleurs";
        // Une rafale de demandes ne lance qu'un processus : celui de la dernière.
        if *chasse.borrow() {
            return coupee(REVENUE);
        }
        let (nous, lui) = UnixStream::pair().map_err(interne)?;
        nous.set_nonblocking(true).map_err(interne)?;
        let mut nous = tokio::net::UnixStream::from_std(nous).map_err(interne)?;
        let mut enfant = {
            let ouvrir = self.tenir_depot(de, q, &place, lui, tour);
            tokio::pin!(ouvrir);
            // Compter ce qu'elle occupe déjà peut être long : elle doit le savoir.
            let mut signe = tokio::time::interval(self.delais.reponse / 4);
            signe.tick().await;
            loop {
                tokio::select! {
                    e = &mut ouvrir => break e?,
                    _ = signe.tick() => {
                        let attends = entete(&Accueil::Attends).map_err(interne)?;
                        flux.write_all(&attends).await.map_err(interne)?;
                        flux.flush().await.map_err(interne)?;
                    }
                    true = async { chasse.wait_for(|c| *c).await.is_ok() } => {
                        return coupee(REVENUE);
                    }
                }
            }
        };
        let bienvenue = entete(&Accueil::Ouvert).map_err(interne)?;
        flux.write_all(&bienvenue).await.map_err(interne)?;
        flux.flush().await.map_err(interne)?;
        *admise = true;

        let depot = format!("{}/{}", d.name, nom_depot(de.id, q.numero));
        let nouvelles = async {
            loop {
                match enfant.lire().await {
                    Ok(Nouvelle::Jours(c)) => self.garder_jours(&depot, c),
                    Ok(Nouvelle::Recu(r)) => return Ok(r),
                    r => return Err(refus(r)),
                }
            }
        };
        let passes = AtomicU64::new(0);
        let mut flux = Compte::nouveau(flux, &passes);
        let porter = async {
            let _ = tokio::io::copy_bidirectional(&mut flux, &mut nous).await;
            // Le lien peut mourir sans fin propre : sans cela, le processus l'attendrait.
            drop(nous);
            // Le processus finit, et le dit.
            std::future::pending::<()>().await;
        };
        let partie = async {
            let (mut vu, mut quand) = (0, Instant::now());
            loop {
                tokio::time::sleep(REGARD.min(self.delais.oisive / 4)).await;
                let n = passes.load(SeqCst);
                if n != vu {
                    (vu, quand) = (n, Instant::now());
                }
                if quand.elapsed() >= self.delais.oisive || self.partie(de.id) {
                    return;
                }
            }
        };
        let mut arret = self.arret.subscribe();
        let fait = tokio::select! {
            r = nouvelles => r,
            () = porter => coupee("lien coupé"),
            () = partie => coupee("elle ne donne plus signe de vie"),
            Ok(_) = chasse.wait_for(|c| *c) => coupee(REVENUE),
            _ = arret.wait_for(|a| *a) => Err(super::etat::interrompue()),
        };
        if fait.is_ok() {
            enfant.sortir().await;
        }
        fait
    }
}

impl Receveur for Coffre {
    fn occupation(&self) -> Option<&'static str> {
        Coffre::occupation(self)
    }

    fn tenir(
        self: Arc<Self>,
        de: Machine,
        demande: Vec<u8>,
        mut flux: Box<dyn Tuyau>,
    ) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move {
            // Un témoin n'a pas de copies : il n'a rien à faire ici.
            if de.role != Role::Confiance {
                return;
            }
            let Ok(q) = serde_json::from_slice::<Demande>(&demande) else {
                return;
            };
            let mut admise = false;
            match self.visite(&de, &q, &mut *flux, &mut admise).await {
                Ok(r) if r != Recu::default() => ruche_journal::info!(
                    "« {} » sur « {} » : {} fichiers reçus ({}), {} mis à la corbeille, {} rendus au disque",
                    de.nom,
                    q.disque,
                    r.fichiers,
                    human(r.octets),
                    r.jetes,
                    human(r.rendus)
                ),
                Ok(_) => {}
                Err(e) => {
                    ruche_journal::warn!("« {} » sur « {} » : {e}", de.nom, q.disque);
                    if !admise && let Ok(t) = entete(&Accueil::Refus(e.code, e.texte)) {
                        let _ = flux.write_all(&t).await;
                    }
                }
            }
            let _ = flux.shutdown().await;
        })
    }

    fn presents(
        self: Arc<Self>,
        de: Machine,
        demande: Vec<u8>,
    ) -> futures::future::BoxFuture<'static, Result<Vec<u8>, String>> {
        Box::pin(async move {
            if de.role != Role::Confiance {
                return Err("un témoin n'a pas de copies".into());
            }
            let nom = std::str::from_utf8(&demande).unwrap_or_default();
            let nom: Name = nom.parse().map_err(|_| "nom de disque refusé")?;
            let siens = async {
                let _en_cours = self.entrer().await?;
                let (d, _) = self.confirme(&nom)?;
                Coffre::presents_ici(&self, &d, de.id).await
            };
            let siens: Result<Vec<u64>, (String, String)> =
                siens.await.map_err(|e| (e.code, e.texte));
            serde_json::to_vec(&siens).map_err(|e| e.to_string())
        })
    }
}
