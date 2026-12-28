//! Échange des volumes d'une restauration : où ils sont, où en est l'échange, et
//! comment le finir ou le défaire après une coupure.
//!
//! ```text
//! volumes/<projet_service>/<volume>               en place
//! volumes/_neufs/<projet_service>/<e>/<volume>    en préparation, essai e
//! volumes/_gardes/<projet_service>/<n>/<volume>   gardé 7 jours
//! volumes/_corbeille/<n>                          à effacer
//! ```
//!
//! Un projet ne commence jamais par `_`. Un volume qui a servi n'est jamais dans
//! `_neufs`, qu'un démarrage efface sans rien lire d'autre.
//!
//! Un échange se note une seule fois, **avant** de toucher aux volumes : la garde, et
//! l'inode de chaque volume avant et après. Ensuite :
//!
//! 1. le dossier des neufs devient la garde `n`, d'un seul renommage ;
//! 2. chaque volume en place s'échange avec celui de la garde, d'un coup aussi.
//!
//! `--annuler` fait seulement 2, avec une garde qui existe. Refaire 2 le défait.
//!
//! Où en est l'échange se lit donc sur le disque, pas dans la note : tous échangés, il
//! est fini, et les volumes restaurés restent ; un seul ne l'est pas, tout est défait.
//! Seule exception : le service n'est pas reparti, et la note dit de revenir. Si elle
//! n'a pas pu le dire, il garde un volume entier, et `--annuler` revient.
//! Rien d'écrit après les volumes ne peut manquer. Et ce qui quitte la place va
//! toujours dans une garde, qui ne s'efface qu'après 7 jours.
//!
//! Les notes sont dans l'état propre à la machine, comme les volumes : elles ne
//! dépendent pas des autres machines, et aucune copie de l'état ne les emporte.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use ruche_config::{Kind, ObjectKey};
use ruche_runtime::{RuntimeError, volume};
use ruche_state::Local;
use serde::{Deserialize, Serialize};

use super::Echec;
use super::etat::secondes;

/// Ce que dure la garde d'un volume remplacé.
pub const GARDE: Duration = Duration::from_secs(7 * 24 * 3600);
/// Préfixe des notes, dans l'état local.
const PREFIXE: &str = "coffre/reprise/";

/// Un volume à échanger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mouvement {
    /// Son nom.
    pub volume: String,
    /// Inode de celui qui est en place avant ; `None` : il n'y en a pas.
    pub ancien: Option<u64>,
    /// Inode de celui qui le remplace ; `None` : aucun, l'ancien est seulement
    /// retiré.
    pub neuf: Option<u64>,
}

/// Échange commencé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echange {
    /// Garde d'où viennent les neufs, et où vont les anciens.
    pub garde: u64,
    /// Volumes.
    pub mouvements: Vec<Mouvement>,
    /// Le service n'est pas reparti : à défaire, même allé au bout.
    pub retour: bool,
}

/// Un volume d'une garde.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Garde {
    /// Son nom.
    pub volume: String,
    /// Il existait : il doit être dans le dossier.
    pub existait: bool,
}

/// Volumes retirés de leur place, gardés quelques jours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gardee {
    /// Son dossier.
    pub numero: u64,
    /// Heure de l'échange, en secondes, pour la montrer.
    pub date: u64,
    /// Secondes comptées depuis, Ruche en marche.
    pub age: u64,
    /// Volumes échangés, même ceux qui n'existaient pas avant.
    pub volumes: Vec<Garde>,
    /// Des volumes restaurés qui n'ont pas été retenus : `--annuler` n'y va pas.
    pub ecartee: bool,
}

/// Ce qui est noté pour un service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reprise {
    /// Échange commencé.
    pub echange: Option<Echange>,
    /// Du plus ancien au plus récent.
    pub gardes: Vec<Gardee>,
}

/// Ce qu'est devenu un échange commencé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issue {
    /// Il était allé au bout : les volumes restaurés restent.
    Fini,
    /// Il est défait : les volumes d'avant sont en place.
    Defait,
}

/// Les notes de cette machine.
#[derive(Debug)]
pub struct Notes {
    local: Arc<Local>,
    /// Écritures à rater, dans l'ordre : `Some(vrai)` écrit quand même.
    #[cfg(test)]
    pub pannes: Mutex<std::collections::VecDeque<Option<bool>>>,
}

impl Notes {
    /// Celles de cet état local.
    pub fn new(local: Arc<Local>) -> Self {
        Notes {
            local,
            #[cfg(test)]
            pannes: Mutex::default(),
        }
    }

    /// Ce qui est noté pour `projet/service`.
    pub fn lire(&self, service: &str) -> Result<Reprise, Echec> {
        let lu = self.local.lire(&format!("{PREFIXE}{service}"));
        let lu = lu.and_then(|b| match b.unwrap_or_default() {
            b if b.is_empty() => Ok(Reprise::default()),
            b => Ok(serde_json::from_slice(&b)?),
        });
        lu.map_err(|e| {
            Echec::new(
                "R1728",
                format!("suivi des restaurations de `{service}` illisible : {e}"),
            )
        })
    }

    /// L'enregistre : sur le disque quand elle rend la main.
    pub fn ecrire(&self, service: &str, r: &Reprise) -> Result<(), Echec> {
        let octets = match *r == Reprise::default() {
            true => vec![],
            false => serde_json::to_vec(r).expect("sérialisation sans échec"),
        };
        let rate = |e| Echec::new("R1728", format!("restauration non enregistrée : {e}"));
        #[cfg(test)]
        let panne = self.pannes.lock().unwrap().pop_front().flatten();
        #[cfg(test)]
        if panne == Some(false) {
            return Err(rate(io::Error::other("panne")));
        }
        self.local
            .ecrire(&format!("{PREFIXE}{service}"), &octets)
            .map_err(rate)?;
        #[cfg(test)]
        if panne == Some(true) {
            return Err(rate(io::Error::other("panne")));
        }
        Ok(())
    }

    /// Services notés.
    pub fn services(&self) -> Vec<String> {
        let cles = self.local.cles(PREFIXE).unwrap_or_else(|e| {
            ruche_journal::error!("suivi des restaurations illisible : {e}");
            vec![]
        });
        let noms = cles.iter().filter_map(|k| k.strip_prefix(PREFIXE));
        noms.map(str::to_owned).collect()
    }
}

/// Les dossiers d'un service.
#[derive(Debug, Clone)]
pub struct Lieux {
    racine: PathBuf,
    /// `projet_service`.
    service: PathBuf,
}

/// Volumes en préparation. Les abandonner les efface ; échangés, ils n'y sont plus.
#[derive(Debug)]
pub struct Neufs {
    racine: PathBuf,
    /// Leur dossier.
    pub dossier: PathBuf,
}

impl Drop for Neufs {
    fn drop(&mut self) {
        if let Err(e) = jeter(&self.racine, &self.dossier) {
            ruche_journal::warn!("{} non effacé : {e}", self.dossier.display());
        }
        // Refusé s'il reste un autre essai, et c'est voulu.
        let _ = self.dossier.parent().map(std::fs::remove_dir);
    }
}

fn introuvable(v: &str) -> Echec {
    Echec::new(
        "R1735",
        format!("le volume `{v}` d'avant n'est ni en place, ni gardé"),
    )
}

fn rate(e: RuntimeError) -> Echec {
    Echec::new("R1728", format!("échange des volumes : {e}"))
}

impl Lieux {
    /// Ceux de `projet/service`, sous le dossier des volumes.
    pub fn new(racine: &Path, service: &str) -> Self {
        let dossier = volume::volume_dir(Path::new(""), service, "");
        Lieux {
            racine: racine.to_owned(),
            service: dossier.components().collect(),
        }
    }

    /// Un dossier pour des volumes neufs, à cet essai seulement.
    pub fn neufs(&self) -> Neufs {
        static ESSAI: AtomicU64 = AtomicU64::new(0);
        let tous = self.racine.join("_neufs").join(&self.service);
        loop {
            let dossier = tous.join(ESSAI.fetch_add(1, SeqCst).to_string());
            if !dossier.exists() {
                let racine = self.racine.clone();
                return Neufs { racine, dossier };
            }
        }
    }

    /// Sa garde `n`.
    pub fn garde(&self, n: u64) -> PathBuf {
        let gardes = self.racine.join("_gardes").join(&self.service);
        gardes.join(n.to_string())
    }

    fn deux(&self, e: &Echange, volume: &str) -> [PathBuf; 2] {
        [
            self.racine.join(&self.service).join(volume),
            self.garde(e.garde).join(volume),
        ]
    }

    /// Volumes de cette garde qui ont disparu.
    pub fn disparus(&self, g: &Gardee) -> Vec<String> {
        let la = |v: &str| self.garde(g.numero).join(v).is_dir();
        let attendus = g.volumes.iter().filter(|v| v.existait);
        let absents = attendus.filter(|v| !la(&v.volume));
        absents.map(|v| v.volume.clone()).collect()
    }

    /// Prépare l'échange de ces volumes avec ceux de `de`. Un volume qui doit y être
    /// et n'y est pas arrête tout : rien ne remplace un volume par du vide.
    pub fn prevoir(&self, volumes: &[Garde], de: &Path, garde: u64) -> Result<Echange, Echec> {
        let mut mouvements = vec![];
        for v in volumes {
            let en_place = self.racine.join(&self.service).join(&v.volume);
            let neuf = volume::numero(&de.join(&v.volume)).map_err(rate)?;
            if v.existait != neuf.is_some() {
                return Err(Echec::new(
                    "R1728",
                    format!("le volume `{}` à remettre a disparu", v.volume),
                ));
            }
            mouvements.push(Mouvement {
                volume: v.volume.clone(),
                ancien: volume::numero(&en_place).map_err(rate)?,
                neuf,
            });
        }
        Ok(Echange {
            garde,
            mouvements,
            retour: false,
        })
    }

    /// Met les volumes neufs en place. `de` : leur dossier, qui devient la garde ;
    /// absent, ils y sont déjà.
    pub fn echanger(&self, e: &Echange, de: Option<&Path>) -> Result<(), RuntimeError> {
        // Une coupure de courant ne doit pas laisser des noms sans contenu.
        volume::confirmer(&self.racine)?;
        if let Some(d) = de {
            volume::deplacer(d, &self.garde(e.garde))?;
        }
        for m in &e.mouvements {
            let [place, garde] = self.deux(e, &m.volume);
            volume::echanger(&place, &garde)?;
        }
        Ok(())
    }

    /// Vrai si ce volume est échangé ; `None` s'il n'y en a ni avant, ni après.
    fn echange(&self, e: &Echange, m: &Mouvement) -> Result<Option<bool>, Echec> {
        let [place, garde] = self.deux(e, &m.volume);
        let (place, garde) = (
            volume::numero(&place).map_err(rate)?,
            volume::numero(&garde).map_err(rate)?,
        );
        // D'abord la garde : le service a pu recréer depuis ce qui n'est plus en place.
        match (m.ancien, m.neuf) {
            (None, None) => Ok(None),
            (None, neuf) => Ok(Some(garde != neuf && place.is_some())),
            (ancien, _) if garde == ancien => Ok(Some(true)),
            (ancien, _) if place == ancien => Ok(Some(false)),
            (_, neuf) if neuf.is_some() && place == neuf => Ok(Some(true)),
            _ => Err(introuvable(&m.volume)),
        }
    }

    /// Vrai si l'échange est allé au bout.
    pub fn fini(&self, e: &Echange) -> Result<bool, Echec> {
        for m in &e.mouvements {
            if self.echange(e, m)? == Some(false) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Vrai si au moins un volume est échangé.
    fn entame(&self, e: &Echange) -> Result<bool, Echec> {
        for m in &e.mouvements {
            if self.echange(e, m)? == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Vrai s'il faut arrêter le service pour régler cet échange.
    pub fn a_defaire(&self, e: &Echange) -> Result<bool, Echec> {
        Ok(self.entame(e)? && (e.retour || !self.fini(e)?))
    }

    /// Remet les anciens, où que l'échange se soit arrêté. Le refaire ne change rien.
    pub fn defaire(&self, e: &Echange) -> Result<(), Echec> {
        let mut faits = vec![];
        for m in &e.mouvements {
            if self.echange(e, m)? == Some(true) {
                let [place, garde] = self.deux(e, &m.volume);
                // Rien ne quitte la place sans l'ancien pour l'y remplacer.
                if m.ancien != volume::numero(&garde).map_err(rate)? {
                    return Err(introuvable(&m.volume));
                }
                faits.push((place, garde));
            }
        }
        for (place, garde) in faits {
            volume::echanger(&place, &garde).map_err(rate)?;
        }
        Ok(())
    }
}

impl Reprise {
    /// La garde que `--annuler` remet.
    pub fn a_remettre(&self) -> Option<&Gardee> {
        self.gardes.iter().rfind(|g| !g.ecartee)
    }

    /// Un numéro de garde qui n'a jamais servi à ce service.
    pub fn numero_libre(&self, lieux: &Lieux) -> u64 {
        let mut n = secondes(SystemTime::now());
        while self.gardes.iter().any(|g| g.numero >= n) || lieux.garde(n).exists() {
            n += 1;
        }
        n
    }

    /// Règle l'échange commencé, d'après ce qui est sur le disque : fini s'il est
    /// allé au bout et devait y rester, défait sinon. `None` : il n'y en a pas. En cas d'erreur, le
    /// service ne doit pas tourner, et la note reste.
    pub fn regler(&mut self, lieux: &Lieux) -> Result<Option<Issue>, Echec> {
        let Some(e) = &self.echange else {
            return Ok(None);
        };
        if !e.retour && lieux.fini(e)? {
            self.finir();
            return Ok(Some(Issue::Fini));
        }
        self.defaire(lieux)?;
        Ok(Some(Issue::Defait))
    }

    /// L'échange a réussi : ce qu'il a remplacé est gardé.
    pub fn finir(&mut self) {
        let Some(e) = self.echange.take() else { return };
        let mouvements = e.mouvements.iter();
        let volumes: Vec<Garde> = mouvements
            .map(|m| Garde {
                volume: m.volume.clone(),
                existait: m.ancien.is_some(),
            })
            .collect();
        self.gardes.retain(|g| g.numero != e.garde);
        // Sans aucun volume avant, il n'y a rien à remettre.
        let ecartee = !volumes.iter().any(|v| v.existait);
        self.garder(e.garde, volumes, ecartee);
    }

    /// Remet les volumes d'avant l'échange commencé. Les autres vont en garde, à part.
    pub fn defaire(&mut self, lieux: &Lieux) -> Result<(), Echec> {
        let Some(e) = &self.echange else {
            return Ok(());
        };
        lieux.defaire(e)?;
        let n = e.garde;
        self.echange = None;
        // Une garde remise puis défaite est de nouveau comme avant.
        if lieux.garde(n).exists() && !self.gardes.iter().any(|g| g.numero == n) {
            self.garder(n, vec![], true);
        }
        Ok(())
    }

    fn garder(&mut self, numero: u64, volumes: Vec<Garde>, ecartee: bool) {
        self.gardes.push(Gardee {
            numero,
            date: secondes(SystemTime::now()),
            age: 0,
            volumes,
            ecartee,
        });
    }
}

/// Dossiers en cours d'effacement.
static EFFACES: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

fn effaces() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    EFFACES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Met un dossier de côté tout de suite, et l'efface en arrière-plan. Absent, il
/// n'y a rien à faire.
fn jeter(racine: &Path, dossier: &Path) -> io::Result<()> {
    static SUITE: AtomicU64 = AtomicU64::new(0);
    if !dossier.exists() {
        return Ok(());
    }
    let corbeille = racine.join("_corbeille");
    std::fs::create_dir_all(&corbeille)?;
    let heure = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let nanos = heure.map_or(0, |d| d.as_nanos());
    let vers = corbeille.join(format!("{nanos}-{}", SUITE.fetch_add(1, SeqCst)));
    std::fs::rename(dossier, &vers)?;
    effaces().push(vers.clone());
    std::thread::spawn(move || {
        if let Err(e) = std::fs::remove_dir_all(&vers) {
            ruche_journal::warn!("{} non effacé : {e}", vers.display());
        }
        effaces().retain(|d| *d != vers);
    });
    Ok(())
}

/// Efface un seul volume d'une préparation, qui ne sert plus.
pub fn jeter_un(n: &Neufs, volume: &str) {
    if let Err(e) = jeter(&n.racine, &n.dossier.join(volume)) {
        ruche_journal::warn!("volume `{volume}` en préparation non effacé : {e}");
    }
}

/// Attend la fin des effacements : la place libre lue avant serait trop petite.
pub async fn attendre_effacements(racine: &Path) {
    while effaces().iter().any(|d| d.starts_with(racine)) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Règle ce qu'une coupure a laissé, avant de lancer un service : chacun doit
/// trouver un volume entier. Rend ceux qui n'en ont pas, et pourquoi : ils ne
/// doivent pas démarrer.
pub fn reprendre(notes: &Notes, racine: &Path) -> Vec<(ObjectKey, String)> {
    let mut bloques = vec![];
    for service in notes.services() {
        let lieux = Lieux::new(racine, &service);
        let regle = notes.lire(&service).and_then(|mut r| {
            let issue = r.regler(&lieux)?;
            // Refaire tout cela ne change rien : une écriture manquée n'est pas grave.
            if issue.is_some()
                && let Err(e) = notes.ecrire(&service, &r)
            {
                ruche_journal::warn!("{service} : {e}");
            }
            Ok(issue)
        });
        match regle {
            Ok(None) => {}
            Ok(Some(Issue::Defait)) => ruche_journal::warn!(
                "{service} : restauration coupée pendant l'échange des volumes, l'ancien est remis ; ce qui était restauré est gardé 7 jours"
            ),
            Ok(Some(Issue::Fini)) => ruche_journal::warn!(
                "{service} : restauration coupée après l'échange des volumes, les volumes restaurés restent ; `ruche restaurer --annuler` remet l'ancien"
            ),
            Err(e) => {
                ruche_journal::error!("{service} : pas démarré : {e}");
                if let Some(k) = cle(&service) {
                    bloques.push((k, raison(&e)));
                }
            }
        }
    }
    // Ce qui y reste n'a jamais servi.
    if let Err(e) = jeter_restes(racine) {
        ruche_journal::warn!("volumes d'une restauration coupée non effacés : {e}");
    }
    bloques
}

/// Ce que `ruche status` montre d'un service qui ne doit pas démarrer.
pub fn raison(e: &Echec) -> String {
    format!(
        "arrêté : ses volumes d'avant une restauration ne sont pas remis ({e}) ; rien n'est effacé, `ruche restaurer … --annuler` réessaie"
    )
}

fn jeter_restes(racine: &Path) -> io::Result<()> {
    // Un effacement coupé : son contenu, repris un par un.
    let restes = std::fs::read_dir(racine.join("_corbeille"));
    let restes: Vec<_> = restes.into_iter().flatten().flatten().collect();
    for e in restes {
        jeter(racine, &e.path())?;
    }
    jeter(racine, &racine.join("_neufs"))
}

/// Fait vieillir les gardes d'un service, et efface celles de plus de 7 jours. Le
/// temps est compté d'un passage à l'autre : une horloge qui saute ne l'abrège pas.
/// À faire quand rien d'autre ne touche à ce service. Faux si ses volumes ne sont
/// pas encore les bons.
pub fn vieillir(notes: &Notes, racine: &Path, service: &str, ecoule: Duration) -> bool {
    let lieux = Lieux::new(racine, service);
    let mut r = match notes.lire(service) {
        Ok(r) => r,
        Err(e) => {
            ruche_journal::warn!("{e}");
            return false;
        }
    };
    if let Some(e) = &r.echange {
        // Sa fin n'a pas pu s'écrire ; à défaire, il attend l'arrêt du service.
        if !matches!(lieux.a_defaire(e), Ok(false)) || r.regler(&lieux).is_err() {
            return false;
        }
    }
    let avant = r.clone();
    for g in &mut r.gardes {
        g.age = g.age.saturating_add(ecoule.as_secs());
    }
    // D'abord les volumes : coupé ici, `--annuler` voit qu'ils ont disparu. Dans
    // l'autre ordre, plus rien ne saurait les effacer.
    r.gardes.retain(|g| {
        if g.age < GARDE.as_secs() {
            return true;
        }
        let d = lieux.garde(g.numero);
        if let Err(e) = jeter(racine, &d) {
            ruche_journal::warn!("{service} : volume gardé non effacé : {e}");
            return true;
        }
        let _ = d.parent().map(std::fs::remove_dir);
        ruche_journal::info!("{service} : volume gardé effacé (7 jours)");
        false
    });
    if (r != avant || !ecoule.is_zero())
        && let Err(e) = notes.ecrire(service, &r)
    {
        ruche_journal::warn!("{service} : {e}");
    }
    true
}

/// `projet/service`.
pub fn nom(k: &ObjectKey) -> String {
    debug_assert_eq!(k.kind, Kind::Service);
    format!("{}/{}", k.namespace, k.name)
}

/// L'inverse.
pub fn cle(service: &str) -> Option<ObjectKey> {
    let (ns, nom) = service.rsplit_once('/')?;
    Some(ObjectKey {
        kind: Kind::Service,
        namespace: ns.parse().ok()?,
        name: nom.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use ruche_state::{Bus, Store};

    use super::*;

    fn poser(d: &Path, texte: &str) {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("quoi"), texte).unwrap();
    }

    fn lu(d: &Path) -> Option<String> {
        std::fs::read_to_string(d.join("quoi")).ok()
    }

    struct Essai {
        d: tempfile::TempDir,
        notes: Notes,
        lieux: Lieux,
    }

    impl Essai {
        fn new() -> Essai {
            let d = tempfile::tempdir().unwrap();
            let local = Local::ouvrir(d.path(), &Store::new(Bus::new(1))).unwrap();
            let lieux = Lieux::new(d.path(), "m/base");
            let notes = Notes::new(local.into());
            Essai { d, notes, lieux }
        }

        /// `a` et `b` en place, `a`, `b` et `c` neufs, et l'échange noté.
        fn prets(&self) -> (Neufs, Echange) {
            let neufs = self.lieux.neufs();
            for v in ["a", "b"] {
                poser(&self.place(v), "ancien");
            }
            for v in ["a", "b", "c"] {
                poser(&neufs.dossier.join(v), "neuf");
            }
            let volumes = ["a", "b", "c"].map(|v| Garde {
                volume: v.into(),
                existait: true,
            });
            let e = self.lieux.prevoir(&volumes, &neufs.dossier, 5).unwrap();
            let r = Reprise {
                echange: Some(e.clone()),
                gardes: vec![],
            };
            self.notes.ecrire("m/base", &r).unwrap();
            (neufs, e)
        }

        fn place(&self, v: &str) -> PathBuf {
            self.d.path().join("m_base").join(v)
        }

        fn note(&self) -> Reprise {
            self.notes.lire("m/base").unwrap()
        }

        fn places(&self) -> [Option<String>; 3] {
            ["a", "b", "c"].map(|v| lu(&self.place(v)))
        }
    }

    const ANCIENS: [Option<&str>; 3] = [Some("ancien"), Some("ancien"), None];
    const NEUFS: [Option<&str>; 3] = [Some("neuf"); 3];

    fn textes(t: [Option<&str>; 3]) -> [Option<String>; 3] {
        t.map(|t| t.map(str::to_owned))
    }

    /// Ruche meurt après chaque renommage, à l'aller comme au retour : au démarrage
    /// suivant, le service a tous ses volumes d'avant, ou tous ceux d'après ; les
    /// autres sont gardés.
    #[test]
    fn cut_at_any_step_ends_on_whole_volumes() {
        for retour in [false, true] {
            for etapes in 0..=4 {
                let e = Essai::new();
                let (neufs, x) = e.prets();
                let l = &e.lieux;
                let mut faites = 0;
                let mut faire = |f: &dyn Fn()| {
                    if retour || faites < etapes {
                        f();
                    }
                    faites += 1;
                };
                faire(&|| volume::deplacer(&neufs.dossier, &l.garde(5)).unwrap());
                let echanger = |v: &str| {
                    let [p, g] = l.deux(&x, v);
                    volume::echanger(&p, &g).unwrap();
                };
                for v in ["a", "b", "c"] {
                    faire(&|| echanger(v));
                }
                // Au retour, 0 : rien n'est encore défait.
                if retour {
                    ["a", "b", "c"]
                        .iter()
                        .take(etapes)
                        .for_each(|v| echanger(v));
                }
                // Coupé : rien ne se range.
                std::mem::forget(neufs);
                let entier = etapes == if retour { 0 } else { 4 };
                let voulu = textes(if entier { NEUFS } else { ANCIENS });
                // Deux fois : la première n'a pas pu s'enregistrer.
                e.notes.pannes.lock().unwrap().push_back(Some(false));
                for _ in 0..2 {
                    assert!(reprendre(&e.notes, e.d.path()).is_empty());
                    assert_eq!(e.places(), voulu, "{retour} {etapes}");
                    assert!(!e.d.path().join("_neufs").exists());
                }
                let r = e.note();
                assert_eq!(r.echange, None);
                assert_eq!(r.a_remettre().is_some(), entier);
                // Rien n'était parti de `_neufs` : rien à garder.
                let vide = !retour && etapes == 0;
                assert_eq!(r.gardes.len(), usize::from(!vide), "{retour} {etapes}");
                if !vide {
                    let autre = if entier { "ancien" } else { "neuf" };
                    assert_eq!(lu(&l.garde(5).join("a")).as_deref(), Some(autre));
                }
            }
        }
    }

    /// La fin n'a pas pu s'écrire : le service a servi des mois sur le volume
    /// restauré, et a recréé un volume.
    #[test]
    fn served_volume_stays_when_the_end_was_not_written() {
        let e = Essai::new();
        let (neufs, x) = e.prets();
        e.lieux.echanger(&x, Some(&neufs.dossier)).unwrap();
        poser(&e.place("a"), "servi");
        std::fs::remove_dir_all(e.place("b")).unwrap();
        poser(&e.place("b"), "recree");
        assert!(reprendre(&e.notes, e.d.path()).is_empty());
        assert_eq!(
            e.places(),
            textes([Some("servi"), Some("recree"), Some("neuf")])
        );
        assert_eq!(lu(&e.lieux.garde(5).join("a")).as_deref(), Some("ancien"));
        assert_eq!(e.note().a_remettre().unwrap().numero, 5);
    }

    /// Un volume qui ne se remet pas : le service ne démarre pas, rien n'est effacé, et
    /// le démarrage suivant réessaie.
    #[test]
    fn volume_not_put_back_blocks_its_service() {
        let e = Essai::new();
        let (neufs, x) = e.prets();
        volume::deplacer(&neufs.dossier, &e.lieux.garde(5)).unwrap();
        let [p, g] = e.lieux.deux(&x, "a");
        volume::echanger(&p, &g).unwrap();
        let ailleurs = e.d.path().join("ailleurs");
        std::fs::rename(&g, &ailleurs).unwrap();
        let bloques = reprendre(&e.notes, e.d.path());
        assert_eq!(nom(&bloques[0].0), "m/base");
        assert!(bloques[0].1.contains("R1735"), "{bloques:?}");
        assert_eq!(e.note().echange, Some(x));
        vieillir(&e.notes, e.d.path(), "m/base", GARDE);
        assert!(e.lieux.garde(5).exists());
        std::fs::rename(&ailleurs, &g).unwrap();
        assert!(reprendre(&e.notes, e.d.path()).is_empty());
        assert_eq!(e.places(), textes(ANCIENS));
    }

    #[test]
    fn missing_new_volume_is_refused() {
        let e = Essai::new();
        let neufs = e.lieux.neufs();
        let v = [Garde {
            volume: "a".into(),
            existait: true,
        }];
        assert!(e.lieux.prevoir(&v, &neufs.dossier, 5).is_err());
    }

    /// Sept jours de marche, comptés d'un passage à l'autre.
    #[test]
    fn old_volume_is_removed_after_7_days() {
        let e = Essai::new();
        let mut r = Reprise::default();
        // L'une vient d'une horloge en avance, l'autre en retard.
        for (n, age) in [(9_000_000_000, 3600), (1, 0)] {
            poser(&e.lieux.garde(n).join("a"), "ancien");
            r.garder(n, vec![], n == 1);
            r.gardes.last_mut().unwrap().age = age;
        }
        e.notes.ecrire("m/base", &r).unwrap();
        let gardes = |secondes: u64| {
            let t = Duration::from_secs(secondes);
            vieillir(&e.notes, e.d.path(), "m/base", t);
            let n: Vec<u64> = e.note().gardes.iter().map(|g| g.numero).collect();
            for g in [9_000_000_000, 1] {
                assert_eq!(e.lieux.garde(g).exists(), n.contains(&g));
            }
            n
        };
        assert_eq!(gardes(0).len(), 2);
        assert_eq!(gardes(GARDE.as_secs() - 3601).len(), 2);
        assert_eq!(gardes(1), [1]);
        assert_eq!(gardes(3599), [1]);
        assert!(gardes(1).is_empty());
        assert_eq!(e.note(), Reprise::default());
    }
}
