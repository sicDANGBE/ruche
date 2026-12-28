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
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruche_api::Tuyau;
use ruche_coffre::{Calendrier, Depositaire, Dossier, Droit, Recu, Regles, occupe};
use ruche_config::DisqueSpec;
use ruche_core::{Name, human};
use ruche_lien::{Machine, Role};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Semaphore, watch};

use super::Echec;
use super::cle;
use super::loin::{Accueil, Compte, Demande, Receveur, entete};
use super::processus::{
    But, Disque, GENERATION, Mission, Nouvelle, Place, Tenir, Usage, Voix, dire, interne,
};
use super::service::{
    BATTEMENT, Coffre, Enfant, Fiche, Tour, generation, lieu, nom_depot, nom_machine, refus,
};
use super::veille::Battement;

/// Nos deux fichiers, à la racine d'un dépôt : les seuls qui changent.
pub(super) const A_NOUS: &[&str] = &[cle::FICHIER, GENERATION];
/// Clé dans l'état local.
const CLE: &str = "coffre/recu";
/// Part d'un disque laissée à une autre machine, en centièmes, sans `part_max`.
const PART: u64 = 50;
/// Dépôts d'une machine sur un disque : chaque `cle --renouveler` en ajoute un.
const DEPOTS: usize = 1000;
/// Lectures d'une machine à la fois.
const LECTURES: usize = 2;
/// Silence au bout duquel une visite est close. La machine revient quand elle veut.
const OISIVE: Duration = Duration::from_secs(30 * 60);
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
    if but == But::Copier {
        let (debut, _) = m.disque.depot.rsplit_once('-').unwrap_or_default();
        let mut vivant = Instant::now();
        let mut pas = || {
            if vivant.elapsed() >= m.battement {
                let _ = dire(canal, &Nouvelle::Avance);
                vivant = Instant::now();
            }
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
                format!("trop de dépôts de cette machine sur « {} »", m.disque.nom),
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
        But::Lire => Droit::Lire,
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

/// Visites en cours.
#[derive(Debug, Default)]
pub(super) struct Visites {
    suivante: AtomicU64,
    /// De quoi renvoyer celle qui écrit, par disque et machine.
    ecrivent: Mutex<BTreeMap<(Name, u64), watch::Sender<bool>>>,
    lisent: Mutex<BTreeMap<u64, Arc<Semaphore>>>,
    /// Compte des jours : un seul écrit à la fois.
    jours: Mutex<()>,
}

fn tenir<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Visites {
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
        d: &DisqueSpec,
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
                accepte: fiche.accepte,
                generation,
            },
            volumes: vec![],
            donnees: vec![
                self.ici.data.clone(),
                crate::driver::Paths::under(&self.ici.data).volumes,
            ],
            battement: BATTEMENT.min(self.delais.muet / 5),
            loin: None,
            tenir: Tenir {
                numero: self.visites.suivante.fetch_add(1, SeqCst),
                part: d.part_max.map_or(PART, u64::from),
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
        let d = self.a_moi(&q.disque)?;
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
        let (nous, lui) = UnixStream::pair().map_err(interne)?;
        nous.set_nonblocking(true).map_err(interne)?;
        let mut nous = tokio::net::UnixStream::from_std(nous).map_err(interne)?;
        let mut enfant = self.tenir_depot(de, q, &d, lui, tour).await?;
        let bienvenue = entete(&Accueil::Ok(())).map_err(interne)?;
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
                tokio::time::sleep(REGARD).await;
                let n = passes.load(SeqCst);
                if n != vu {
                    (vu, quand) = (n, Instant::now());
                }
                if quand.elapsed() >= OISIVE || self.partie(de.id) {
                    return;
                }
            }
        };
        let mut arret = self.arret.subscribe();
        let coupee = |quoi: &str| Err(Echec::new("R1742", quoi));
        let fait = tokio::select! {
            r = nouvelles => r,
            () = porter => coupee("lien coupé"),
            () = partie => coupee("elle ne donne plus signe de vie"),
            Ok(_) = chasse.wait_for(|c| *c) => coupee("elle est revenue par ailleurs"),
            _ = arret.wait_for(|a| *a) => Err(super::etat::interrompue()),
        };
        if fait.is_ok() {
            enfant.sortir().await;
        }
        fait
    }
}

impl Receveur for Coffre {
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
                    if !admise && let Ok(t) = entete(&Accueil::Err((e.code, e.texte))) {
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
                let d = self.a_moi(&nom)?;
                Coffre::presents_ici(&self, &d, de.id).await
            };
            let siens: Result<Vec<u64>, (String, String)> =
                siens.await.map_err(|e| (e.code, e.texte));
            serde_json::to_vec(&siens).map_err(|e| e.to_string())
        })
    }
}
