//! Trousseau : clé maître (en mémoire après `unlock`), clés de namespace
//! enveloppées dans l'état. Sert l'API (scellement), le réconciliateur
//! (lecture des secrets), le proxy (certificats) et les volumes.
//!
//! Dans un cluster, une machine sans clé maître (un témoin, ou une autre pas
//! encore déverrouillée) se sert de ce qu'une machine déverrouillée lui a
//! remis : voir [`crate::remise`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{CleCopieError, CopyPassword, EtatReprise, Locked, RekeyError, Sealer};
use ruche_config::{Kind, Object, ObjectKey, SecretSource};
use ruche_core::{Name, NamespacePath};
use ruche_reconcile::SecretError;
use ruche_reprise::{CLE, Coffre, Contenu, Reserve};
use ruche_secrets::{MasterCheck, MasterKey, Sealed, Share, WrappedKey};
use ruche_state::{Command, Registre, Snapshot, StateNode, Store};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::coffre::cle;
use crate::remise::{self, Besoins, Lot, PROXY, Valeur};

/// Namespace de la plateforme (certificats, compte ACME).
pub const PLATFORM: &str = "plateforme";

/// Temps laissé pour ranger les nouvelles parts avant de les confirmer.
const REKEY_TTL: Duration = Duration::from_secs(30 * 60);

/// Clé maître proposée, pas encore en service.
struct Pending {
    key: MasterKey,
    check: MasterCheck,
    since: Instant,
}

/// La clé en service, confiée à systemd.
#[derive(Debug)]
struct Depot {
    nom: String,
    coffre: Coffre,
}

/// Clé retrouvée en réserve, pas encore en service.
#[derive(Debug)]
pub struct Reprise {
    depot: Depot,
    contenu: Contenu,
}

impl Reprise {
    /// Plantages depuis `ruche unlock` si Ruche revient d'un plantage, `None`
    /// s'il s'était arrêté de lui-même (mise à jour).
    pub fn plantage(&self) -> Option<u32> {
        (!self.contenu.propre).then_some(self.contenu.plantages)
    }
}

/// Ce que la réserve contient au démarrage.
#[derive(Debug)]
pub enum Trouve {
    /// Aucune clé : premier démarrage, machine redémarrée ou arrêt voulu.
    Rien,
    /// Une clé, mais qui n'ouvre pas cet état : jetée.
    Refusee,
    /// La clé de cet état.
    Cle(Reprise),
}

/// Le trousseau.
///
/// L'état fait foi : la clé maître est celle qui ouvre la clé du namespace
/// plateforme. Le témoin sur disque dit seulement pour quelle clé les traces
/// de la précédente ont été effacées.
pub struct Keyring {
    check: PathBuf,
    /// Vide si verrouillé. Deux clés le temps d'un changement : l'ancienne et
    /// la nouvelle. Un lecteur garde ce verrou pendant qu'il lit l'état, pour
    /// ne jamais tomber entre les deux.
    masters: RwLock<Vec<MasterKey>>,
    pending: Mutex<Option<Pending>>,
    /// Pris par ce qui écrit des clés enveloppées.
    writing: tokio::sync::Mutex<()>,
    state: Arc<StateNode>,
    unlocked: watch::Sender<bool>,
    /// Reçu d'une machine déverrouillée, pour les services d'ici.
    recu: RwLock<Lot>,
    /// Certificats et compte obtenus sans clé maître : une machine
    /// déverrouillée doit encore les ranger dans l'état.
    confies: Mutex<BTreeMap<String, Zeroizing<Vec<u8>>>>,
    reserve: Arc<Reserve>,
    /// Vide si la clé en service ne survivrait pas à un plantage.
    depot: Mutex<Option<Depot>>,
    /// Clés de la réserve qui n'ouvrent plus l'état, gardées avec leur nom tant
    /// que le changement coupé n'est pas fini : elles seules ouvrent peut-être
    /// une clé restée en arrière.
    anciennes: Mutex<Vec<(String, MasterKey)>>,
    moi: Weak<Keyring>,
}

impl std::fmt::Debug for Keyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keyring")
            .field("verrouille", &self.is_locked())
            .finish_non_exhaustive()
    }
}

/// Préfixe des clés de namespace enveloppées.
const NSKEY: &str = "nskey/";

fn nskey_blob(ns: &NamespacePath) -> String {
    format!("{NSKEY}{ns}")
}

/// Vrai si d'autres namespaces que celui de la plateforme ont une clé : ils
/// ont, ou ont eu, des secrets ou des volumes.
pub(crate) fn a_des_cles(etat: &ruche_state::Store) -> bool {
    let plateforme = nskey_blob(&platform_ns());
    etat.blob_keys(NSKEY).any(|k| k != plateforme)
}

fn platform_ns() -> NamespacePath {
    PLATFORM.parse().expect("nom valide")
}

/// Préfixe des clés de copie enveloppées : `<machine>` pour son premier dépôt,
/// puis `<machine>/<numéro du dépôt>`. Une écriture en retard qui porte une clé
/// remplacée ne touche donc jamais la clé en service : seul [`NUMERO`] dit laquelle
/// l'est. Les autres restent, et suivent `ruche rekey` : elles ouvrent les anciens
/// dépôts.
const COPIE: &str = "coffre/cle/";

fn copie_blob(machine: u64, numero: u64) -> String {
    match numero {
        1 => format!("{COPIE}{machine}"),
        n => format!("{COPIE}{machine}/{n}"),
    }
}

/// Vrai si `blob` est une clé de copie de `machine`, quel que soit son dépôt.
fn copie_de(blob: &str, machine: u64) -> bool {
    let m = blob.strip_prefix(COPIE).and_then(|b| b.split('/').next());
    m.is_some_and(|m| m == machine.to_string())
}

/// Préfixe du numéro de dépôt d'une machine : 1 tant que sa clé de copie n'a pas
/// été renouvelée.
const NUMERO: &str = "coffre/numero/";

/// `None` : illisible. Le prendre pour 1 ferait écrire dans un ancien dépôt.
fn numero(state: &Store, machine: u64) -> Option<u64> {
    lire_numero(state.blob(&format!("{NUMERO}{machine}")))
}

fn lire_numero(b: Option<&[u8]>) -> Option<u64> {
    match b.unwrap_or_default() {
        [] => Some(1),
        b => std::str::from_utf8(b).ok()?.parse().ok(),
    }
}

fn numero_illisible(machine: u64) -> String {
    format!("{NUMERO}{machine} : le numéro du dépôt est illisible")
}

/// Machine et numéro de dépôt d'une clé de copie, d'après son nom.
fn rang(blob: &str) -> Option<(u64, u64)> {
    let reste = blob.strip_prefix(COPIE)?;
    let (m, n) = reste.split_once('/').unwrap_or((reste, "1"));
    Some((m.parse().ok()?, n.parse().ok()?))
}

/// Vrai si `k` est la clé d'un ancien dépôt : perdue, elle ne ferme que lui.
fn ancienne<'a>(k: &str, blob: impl FnOnce(&str) -> Option<&'a [u8]>) -> bool {
    rang(k).is_some_and(|(m, n)| {
        let service = lire_numero(blob(&format!("{NUMERO}{m}")));
        service.is_some_and(|s| s != n)
    })
}

/// Nom de la clé de copie en service d'une machine, d'après cet état.
fn copie_en_service(state: &Store, machine: u64) -> Option<String> {
    Some(copie_blob(machine, numero(state, machine)?))
}

/// Clé de copie d'une machine, telle qu'elle est dans l'état.
#[derive(Debug)]
pub struct CleCopie {
    /// Clé maître qui l'ouvre.
    pub maitre: MasterKey,
    /// La clé, enveloppée.
    pub cle: WrappedKey,
    /// Numéro du dépôt qu'elle ouvre.
    pub numero: u64,
}

/// Un changement de clé maître n'a pas fini de ré-emballer. Contient le numéro
/// de la machine qui le fait : elle seule le reprend. Une autre, pendant qu'il
/// avance encore, pourrait lui laisser remettre une clé déjà remplacée.
const EN_COURS: &str = "rekey/en-cours";

/// Tours laissés à une clé pour être créée, ou rattrapée par un changement.
const ESSAIS: usize = 4;

/// Entre deux essais de finir un changement de clé maître coupé.
const REPRISE: Duration = Duration::from_secs(5);

/// Préfixe de la marque d'une clé neuve.
const NEUVE: &str = "neuve/";

/// Marque d'une clé créée en cluster, tant qu'elle n'a pas servi.
fn neuve(blob: &str) -> String {
    format!("{NEUVE}{blob}")
}

fn plein(state: &Store, blob: &str) -> bool {
    state.blob(blob).is_some_and(|b| !b.is_empty())
}

fn lue(state: &Store, blob: &str) -> Option<WrappedKey> {
    WrappedKey::from_bytes(state.blob(blob)?).ok()
}

/// La clé, si elle peut servir : une clé neuve sera peut-être refaite.
fn posee(state: &Store, blob: &str) -> Option<WrappedKey> {
    lue(state, blob).filter(|_| !plein(state, &neuve(blob)))
}

/// Numéro du dépôt où vont les copies d'une machine ; `None` s'il est illisible.
pub fn numero_copie(state: &StateNode, machine: u64) -> Option<u64> {
    numero(&state.read(), machine)
}

/// Clé de copie enveloppée d'une machine ; `None` si l'état lu ici n'en a pas.
pub fn copie_enveloppee(state: &StateNode, machine: u64) -> Option<WrappedKey> {
    let state = state.read();
    posee(&state, &copie_en_service(&state, machine)?)
}

/// Vrai si l'état garde la clé de copie d'une machine.
pub fn a_une_copie(state: &Store) -> bool {
    state.blob_keys(COPIE).any(|k| plein(state, k))
}

/// Clé de copie d'une machine pour un de ses anciens dépôts, telle que l'état l'a.
#[derive(Debug)]
pub struct CleAncienne {
    /// Clé maître qui l'ouvre.
    pub maitre: MasterKey,
    /// La clé, enveloppée.
    pub cle: WrappedKey,
}

/// Dépôts d'une machine dont l'état a la clé, sauf celui en service ; du plus
/// récent au plus ancien.
pub fn anciens_depots(state: &Store, machine: u64) -> Vec<u64> {
    let service = numero(state, machine);
    let cles = state.blob_keys(COPIE).filter(|k| plein(state, k));
    let numeros = cles.filter_map(rang).filter(|(m, _)| *m == machine);
    let numeros = numeros.map(|(_, n)| n);
    let mut numeros: Vec<u64> = numeros.filter(|n| Some(*n) != service).collect();
    numeros.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
    numeros
}

/// Vrai si la donnée `blob` est une clé de copie de `machine`, ou sa marque. Une
/// copie de l'état n'est pas à refaire pour elle : si elle change, son numéro ou les
/// clés de projet changent aussi.
pub fn hors_copie(blob: &str, machine: u64) -> bool {
    copie_de(blob.strip_prefix(NEUVE).unwrap_or(blob), machine)
}

/// Clés de projet et de copie de cet état.
fn cles_enveloppees(etat: &Snapshot) -> Vec<String> {
    let mut cles = [etat.cles(NSKEY), etat.cles(COPIE)].concat();
    cles.retain(|k| etat.blob(k).is_some_and(|b| !b.is_empty()));
    cles
}

/// Rend à la clé maître l'état d'une copie, fait par [`Keyring::pour_copie`].
/// `cle` est la clé de copie de `machine`, tirée du `ruche.cle` du dépôt ; `maitre`
/// vient de 2 parts. Une clé qui ne s'ouvre pas arrête tout.
pub fn depuis_copie(
    mut etat: Snapshot,
    machine: u64,
    maitre: &MasterKey,
    cle: &WrappedKey,
) -> Result<Snapshot, String> {
    let copie = ruche_secrets::cle_de_copie(maitre, cle).map_err(|e| e.to_string())?;
    let cles = cles_enveloppees(&etat);
    let numero = lire_numero(etat.blob(&format!("{NUMERO}{machine}")));
    let numero = numero.ok_or_else(|| numero_illisible(machine))?;
    let propre = copie_blob(machine, numero);
    if cles.contains(&propre) {
        return Err(format!("{propre} ne devrait pas être dans une copie"));
    }
    if !cles.contains(&nskey_blob(&platform_ns())) {
        return Err("la clé du namespace plateforme manque".into());
    }
    for k in cles {
        let w = WrappedKey::from_bytes(etat.blob(&k).unwrap_or_default());
        let w = w.and_then(|w| ruche_secrets::rewrap(&copie, maitre, &w));
        let w = w.map_err(|e| format!("{k} : {e}"))?;
        etat.poser(&k, Some(w.to_bytes()));
    }
    etat.poser(&propre, Some(cle.to_bytes()));
    Ok(etat)
}

/// Lit des parts recopiées ; l'erreur dit laquelle est illisible.
pub fn parse(shares: &[String]) -> Result<Vec<Share>, String> {
    let one =
        |(i, s): (usize, &String)| Share::from_text(s).map_err(|e| format!("part {} : {e}", i + 1));
    shares.iter().enumerate().map(one).collect()
}

/// Efface du disque ce que l'ancienne clé maître ouvrait, puis note que c'est
/// fait en écrivant le témoin de `key`.
async fn forget_old_master(state: &StateNode, key: &MasterKey, check: &Path) -> Result<(), String> {
    state.forget_past().await.map_err(|e| e.to_string())?;
    MasterCheck::of(key).save(check).map_err(|e| e.to_string())
}

impl Keyring {
    /// Trousseau verrouillé ; `check` est le chemin du témoin.
    pub fn new(state: Arc<StateNode>, check: PathBuf, reserve: Arc<Reserve>) -> Arc<Self> {
        Arc::new_cyclic(|moi| Keyring {
            moi: moi.clone(),
            anciennes: Mutex::default(),
            check,
            masters: RwLock::default(),
            pending: Mutex::default(),
            writing: tokio::sync::Mutex::default(),
            state,
            unlocked: watch::Sender::new(false),
            recu: RwLock::default(),
            confies: Mutex::default(),
            reserve,
            depot: Mutex::default(),
        })
    }

    fn depot(&self) -> std::sync::MutexGuard<'_, Option<Depot>> {
        self.depot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Confie `key` à systemd. Sans réserve possible, Ruche marche quand même :
    /// il faudra `ruche unlock` après un plantage.
    fn confier(&self, key: &MasterKey) -> Option<Depot> {
        if !self.reserve.possible() {
            return None;
        }
        let avant = self.depot().as_ref().and_then(|d| d.coffre.lire());
        let contenu = Contenu {
            cle: Zeroizing::new(*key.octets()),
            propre: false,
            plantages: avant.as_ref().map_or(0, |c| c.plantages),
            dernier: avant.as_ref().map_or(0, |c| c.dernier),
        };
        let nom = format!("{CLE}{}", key.empreinte());
        match self.reserve.deposer(&nom, &contenu) {
            Ok(coffre) => Some(Depot { nom, coffre }),
            Err(e) => {
                ruche_journal::warn!(
                    "clé maître non gardée en réserve, `ruche unlock` sera nécessaire si Ruche plante : {e}"
                );
                // Peut-être gardée quand même : ne pas laisser de clé oubliée.
                let _ = self.reserve.retirer(&nom);
                None
            }
        }
    }

    fn oublier(&self, nom: &str) {
        if let Err(e) = self.reserve.retirer(nom) {
            ruche_journal::warn!("ancienne clé maître encore en réserve : {e}");
        }
    }

    fn remplacer_depot(&self, neuf: Option<Depot>) {
        let nom = neuf.as_ref().map(|d| d.nom.clone());
        let vieux = std::mem::replace(&mut *self.depot(), neuf);
        if let Some(d) = vieux.filter(|d| Some(&d.nom) != nom.as_ref()) {
            self.oublier(&d.nom);
        }
    }

    fn anciennes(&self) -> std::sync::MutexGuard<'_, Vec<(String, MasterKey)>> {
        self.anciennes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Vrai si cette machine a commencé un changement de clé maître et ne l'a
    /// pas fini.
    fn a_finir(&self) -> bool {
        let id = self.state.vue().map_or(0, |v| v.id).to_be_bytes();
        !self.state.est_temoin() && self.state.read().blob(EN_COURS) == Some(&id[..])
    }

    /// Finit le changement de clé maître que cette machine a commencé, dès que
    /// le cluster répond.
    async fn finir(moi: Weak<Keyring>, new: MasterKey, anciennes: Vec<MasterKey>) {
        let mut attend = false;
        loop {
            let Some(ring) = moi.upgrade() else { return };
            let writing = ring.writing.lock().await;
            // Fini par un autre essai, ou clé maître encore changée depuis.
            let ouvre = |k: &WrappedKey| ruche_secrets::opens(&new, k);
            if !ring.a_finir() || !ring.ns_key(&platform_ns()).as_ref().is_some_and(ouvre) {
                return;
            }
            match ring.state.barriere().await {
                Ok(()) => {
                    ring.set_masters([std::slice::from_ref(&new), &anciennes].concat());
                    if let Err(e) = ring.rattraper(&new).await {
                        ruche_journal::error!("changement de clé maître à finir : {e}");
                        drop(writing);
                        ring.effacer_traces(&new).await;
                        return;
                    }
                    ring.set_masters(vec![new.clone()]);
                    let finies = std::mem::take(&mut *ring.anciennes());
                    finies.iter().for_each(|(nom, _)| ring.oublier(nom));
                    drop(writing);
                    ruche_journal::info!("changement de clé maître repris et fini");
                    ring.effacer_traces(&new).await;
                    return;
                }
                Err(e) if !attend => {
                    ruche_journal::warn!("changement de clé maître à finir, en attente : {e}");
                    attend = true;
                }
                Err(_) => {}
            }
            drop(writing);
            drop(ring);
            tokio::time::sleep(REPRISE).await;
        }
    }

    async fn effacer_traces(&self, key: &MasterKey) {
        match forget_old_master(&self.state, key, &self.check).await {
            Ok(()) => ruche_journal::info!("traces de l'ancienne clé maître effacées"),
            Err(e) => ruche_journal::error!(
                "traces de l'ancienne clé maître encore sur le disque, nouvel essai au prochain `ruche unlock` : {e}"
            ),
        }
    }

    /// Cherche en réserve la clé qui ouvre cet état, et jette les autres, sauf
    /// si un changement de clé maître reste à finir.
    pub fn trouver(&self) -> Trouve {
        // Devenue témoin, cette machine ne doit plus rien ouvrir.
        let preuve = self
            .ns_key(&platform_ns())
            .filter(|_| !self.state.est_temoin());
        let a_finir = self.a_finir();
        let mut trouve = Trouve::Rien;
        for (nom, coffre) in self.reserve.coffres() {
            let lue = coffre.lire().map(|c| MasterKey::depuis(&c.cle));
            let bon = coffre.lire().filter(|c| {
                let key = MasterKey::depuis(&c.cle);
                preuve
                    .as_ref()
                    .is_some_and(|p| ruche_secrets::opens(&key, p))
            });
            match (bon, &trouve) {
                (Some(mut contenu), Trouve::Rien | Trouve::Refusee) => {
                    if !contenu.propre {
                        contenu.plantages = contenu.plantages.saturating_add(1);
                        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
                        contenu.dernier = now.map_or(0, |d| d.as_secs());
                    }
                    let depot = Depot { nom, coffre };
                    trouve = Trouve::Cle(Reprise { depot, contenu });
                }
                // Déposée deux fois : retirer ce nom retirerait la bonne aussi.
                (Some(_), Trouve::Cle(_)) => {}
                (None, _) => {
                    match lue.filter(|_| a_finir) {
                        Some(key) => self.anciennes().push((nom, key)),
                        None => self.oublier(&nom),
                    }
                    if matches!(trouve, Trouve::Rien) {
                        trouve = Trouve::Refusee;
                    }
                }
            }
        }
        trouve
    }

    /// Déverrouille avec une clé trouvée en réserve.
    pub fn reprendre(&self, r: Reprise) {
        let Reprise { depot, mut contenu } = r;
        contenu.propre = false;
        depot.coffre.ecrire(&contenu);
        let master = MasterKey::depuis(&contenu.cle);
        *self.depot() = Some(depot);
        self.ouvrir(master);
    }

    /// Ruche s'arrête de lui-même : la prochaine reprise ne suit pas un plantage.
    pub fn cloturer(&self) {
        if let Some(d) = self.depot().as_ref()
            && let Some(mut c) = d.coffre.lire()
        {
            c.propre = true;
            d.coffre.ecrire(&c);
        }
    }

    /// Met `master`, déjà vérifiée, en service.
    fn ouvrir(&self, master: MasterKey) {
        if self.a_finir() {
            let mut vieilles = self.masters().clone();
            vieilles.extend(self.anciennes().iter().map(|(_, k)| k.clone()));
            tokio::spawn(Self::finir(self.moi.clone(), master.clone(), vieilles));
        } else if !MasterCheck::load(&self.check).is_ok_and(|c| c.matches(&master)) {
            // Changement de clé coupé après l'écriture, ou état restauré : les
            // traces d'une autre clé sont peut-être encore là.
            if let Some(ring) = self.moi.upgrade() {
                let key = master.clone();
                tokio::spawn(async move { ring.effacer_traces(&key).await });
            }
        }
        // Un second `unlock` pendant un changement ne retire aucune clé.
        let perdue = self.is_locked();
        let mut masters = self.masters.write().unwrap_or_else(|e| e.into_inner());
        if perdue {
            masters.clear();
            masters.push(master);
        }
        drop(masters);
        self.unlocked.send_replace(true);
    }

    /// Passe à vrai au déverrouillage ; change aussi à chaque remise.
    pub fn watch(&self) -> watch::Receiver<bool> {
        self.unlocked.subscribe()
    }

    fn masters(&self) -> std::sync::RwLockReadGuard<'_, Vec<MasterKey>> {
        self.masters.read().unwrap_or_else(|e| e.into_inner())
    }

    fn set_masters(&self, keys: Vec<MasterKey>) {
        *self.masters.write().unwrap_or_else(|e| e.into_inner()) = keys;
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Option<Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clé enveloppée du namespace, et la clé maître qui l'ouvre.
    fn keys(&self, ns: &NamespacePath) -> Option<(MasterKey, WrappedKey)> {
        self.keys_at(&nskey_blob(ns))
    }

    /// Comme [`Keyring::keys`], pour la clé rangée dans `blob`.
    fn keys_at(&self, blob: &str) -> Option<(MasterKey, WrappedKey)> {
        let masters = self.masters();
        let wrapped = self.wrapped(blob).filter(|_| !self.state.est_temoin())?;
        let master = masters.iter().find(|m| ruche_secrets::opens(m, &wrapped))?;
        Some((master.clone(), wrapped))
    }

    /// La clé maître en service.
    fn master(&self) -> Option<MasterKey> {
        self.keys(&platform_ns()).map(|(m, _)| m)
    }

    fn opens(&self, k: &WrappedKey) -> bool {
        self.masters().iter().any(|m| ruche_secrets::opens(m, k))
    }

    fn ns_key(&self, ns: &NamespacePath) -> Option<WrappedKey> {
        self.wrapped(&nskey_blob(ns))
    }

    fn wrapped(&self, blob: &str) -> Option<WrappedKey> {
        lue(&self.state.read(), blob)
    }

    /// Clé du namespace, créée et enregistrée au besoin (déverrouillé seulement).
    pub async fn ensure_ns_key(&self, ns: &NamespacePath) -> Result<WrappedKey, Locked> {
        let blob = nskey_blob(ns);
        self.ensure(|_| Some(blob.clone())).await
    }

    /// En cluster, une autre machine change peut-être la clé maître pendant
    /// cette création : la clé naît marquée « neuve », et ne sert qu'une fois
    /// relue sous la clé maître en service. Sinon elle est refaite. `nom` la
    /// désigne, dans la même lecture de l'état qu'elle ; `None` : rien n'est créé.
    async fn ensure(&self, nom: impl Fn(&Store) -> Option<String>) -> Result<WrappedKey, Locked> {
        {
            let state = self.state.read();
            if let Some(k) = posee(&state, &nom(&state).ok_or(Locked)?) {
                return Ok(k);
            }
        }
        // Une clé enveloppée par l'ancienne clé maître pendant qu'on en change
        // serait perdue.
        let _writing = self.writing.lock().await;
        for _ in 0..ESSAIS {
            self.master().ok_or(Locked)?;
            // Absente ici ne veut pas dire jamais créée.
            self.state.barriere().await.map_err(|_| Locked)?;
            // Avant l'état : le prendre d'abord bloquerait un lecteur.
            let masters = self.masters().clone();
            let (blob, master, marquee, en_cours) = {
                let state = self.state.read();
                let blob = nom(&state).ok_or(Locked)?;
                if let Some(k) = posee(&state, &blob) {
                    return Ok(k);
                }
                let preuve = lue(&state, &nskey_blob(&platform_ns())).ok_or(Locked)?;
                let mut ouvre = masters.iter().filter(|m| ruche_secrets::opens(m, &preuve));
                let master = ouvre.next().cloned().ok_or(Locked)?;
                let marquee = lue(&state, &blob);
                (blob, master, marquee, plein(&state, EN_COURS))
            };
            match marquee {
                Some(k) if ruche_secrets::opens(&master, &k) => {
                    let ordre = Command::PutBlob {
                        key: neuve(&blob),
                        value: Vec::new(),
                    };
                    self.state.write(ordre).await.map_err(|_| Locked)?;
                    return Ok(k);
                }
                // Peut-être sur le point d'être ré-emballée : ne pas la remplacer.
                Some(_) if en_cours => return Err(Locked),
                _ => {}
            }
            let k = ruche_secrets::new_namespace_key(&master).map_err(|_| Locked)?;
            let mut ordre = vec![(blob.clone(), k.to_bytes())];
            let seule = !self.state.en_cluster();
            if !seule {
                ordre.push((neuve(&blob), vec![1]));
            }
            let ordre = Command::PutBlobs(ordre);
            self.state.write(ordre).await.map_err(|_| Locked)?;
            if seule {
                return Ok(k);
            }
        }
        Err(Locked)
    }

    /// Clé de copie d'une machine, créée et enregistrée au besoin. Un témoin n'en
    /// a jamais.
    pub async fn copie(&self, machine: u64) -> Result<CleCopie, Locked> {
        self.ensure(|s| copie_en_service(s, machine)).await?;
        let masters = self.masters();
        // La clé et son numéro dans la même lecture : ils changent ensemble.
        let temoin = self.state.est_temoin();
        let state = self.state.read();
        let numero = numero(&state, machine).ok_or(Locked)?;
        let cle = posee(&state, &copie_blob(machine, numero));
        let cle = cle.filter(|_| !temoin);
        let cle = cle.ok_or(Locked)?;
        let mut ouvre = masters.iter().filter(|m| ruche_secrets::opens(m, &cle));
        Ok(CleCopie {
            maitre: ouvre.next().cloned().ok_or(Locked)?,
            numero,
            cle,
        })
    }

    /// La clé du dépôt `numero` d'une machine, même remplacée depuis. `None` si l'état
    /// ne l'a pas, ou si Ruche est verrouillé.
    pub fn copie_ancienne(&self, machine: u64, numero: u64) -> Option<CleAncienne> {
        let masters = self.masters();
        let cle = posee(&self.state.read(), &copie_blob(machine, numero))?;
        let maitre = masters.iter().find(|m| ruche_secrets::opens(m, &cle))?;
        Some(CleAncienne {
            maitre: maitre.clone(),
            cle,
        })
    }

    /// L'état, prêt à entrer dans le dépôt numéro `depot` de `machine`. Ses clés
    /// sont remises sous la clé de copie : les parts en vigueur les rouvriront,
    /// même après un `ruche rekey`. Celles des anciens dépôts en sont. La clé de copie
    /// elle-même n'y est pas, elle est dans `ruche.cle`. [`depuis_copie`] fait l'inverse.
    /// La clé d'un ancien dépôt qui ne s'ouvre pas n'y entre pas : rend de quoi le dire.
    pub fn pour_copie(&self, machine: u64, depot: u64) -> Result<(Snapshot, Vec<String>), String> {
        let (masters, mut etat) = {
            // Avant l'état : le prendre d'abord bloquerait un lecteur. Gardé jusqu'au
            // bout : un `ruche rekey` ne passe pas entre les clés et l'état.
            let masters = self.masters();
            let state = self.state.read();
            let numero = numero(&state, machine);
            if numero.ok_or_else(|| numero_illisible(machine))? != depot {
                return Err("la clé des copies vient d'être renouvelée".into());
            }
            (masters.clone(), state.snapshot())
        };
        let ouvre = |k: &str, w: &WrappedKey| {
            let m = masters.iter().find(|m| ruche_secrets::opens(m, w));
            m.ok_or_else(|| format!("{k} : la clé maître en service ne l'ouvre pas"))
        };
        let lire = |k: &str, b: &[u8]| WrappedKey::from_bytes(b).map_err(|e| format!("{k} : {e}"));
        let propre = copie_blob(machine, depot);
        let copie = lire(&propre, etat.blob(&propre).unwrap_or_default())?;
        let copie = ruche_secrets::cle_de_copie(ouvre(&propre, &copie)?, &copie);
        let copie = copie.map_err(|e| e.to_string())?;
        etat.poser(&neuve(&propre), None);
        etat.poser(&propre, None);
        let mut alertes = vec![];
        for k in cles_enveloppees(&etat) {
            let marque = neuve(&k);
            // Une clé neuve n'a jamais servi : elle sera refaite.
            let jamais = etat.blob(&marque).is_some_and(|b| !b.is_empty());
            etat.poser(&marque, None);
            if jamais {
                etat.poser(&k, None);
                continue;
            }
            let remise = lire(&k, etat.blob(&k).unwrap_or_default()).and_then(|w| {
                let w = ruche_secrets::rewrap(ouvre(&k, &w)?, &copie, &w);
                w.map_err(|e| format!("{k} : {e}"))
            });
            match remise {
                Ok(w) => etat.poser(&k, Some(w.to_bytes())),
                Err(e) if ancienne(&k, |b| etat.blob(b)) => {
                    alertes.push(format!("clé d'un ancien dépôt illisible, pas copiée : {e}"));
                    etat.poser(&k, None);
                }
                Err(e) => return Err(e),
            }
        }
        etat.poser(EN_COURS, None);
        Ok((etat, alertes))
    }

    /// Remplace la clé de copie de cette machine, et rend le numéro du dépôt
    /// neuf que la prochaine copie créera : après celui en service, et après `deja`, le
    /// plus grand que portent ses disques. Un état remonté peut en avoir
    /// oublié. La clé de l'ancien dépôt reste dans l'état : elle ne sert plus qu'à le
    /// relire.
    pub async fn renouveler_copie(&self, machine: u64, deja: u64) -> Result<u64, String> {
        let verrouille = || "Ruche est verrouillé".to_owned();
        numero_copie(&self.state, machine).ok_or_else(|| numero_illisible(machine))?;
        self.ensure(|s| copie_en_service(s, machine))
            .await
            .map_err(|_| verrouille())?;
        let _writing = self.writing.lock().await;
        (self.state.barriere().await).map_err(|e| e.to_string())?;
        let master = self.master().ok_or_else(verrouille)?;
        let suivant = {
            let state = self.state.read();
            if plein(&state, EN_COURS) {
                return Err(
                    "un `ruche rekey` n'est pas fini : rien n'a changé, relancez dans une minute"
                        .into(),
                );
            }
            let n = numero(&state, machine).ok_or_else(|| numero_illisible(machine))?;
            n.max(deja) + 1
        };
        let cle = ruche_secrets::new_namespace_key(&master).map_err(|e| e.to_string())?;
        let blob = copie_blob(machine, suivant);
        let mut ordre = vec![
            (blob.clone(), cle.to_bytes()),
            (
                format!("{NUMERO}{machine}"),
                suivant.to_string().into_bytes(),
            ),
        ];
        if self.state.en_cluster() {
            ordre.push((neuve(&blob), vec![1]));
        }
        let fait = self.state.write(Command::PutBlobs(ordre)).await;
        fait.map(|_| suivant).map_err(|e| e.to_string())
    }

    /// Clé de volume (fscrypt, 64 octets) dérivée de la clé du namespace.
    pub async fn volume_key(
        &self,
        ns: &NamespacePath,
        label: &str,
    ) -> Result<Zeroizing<[u8; 64]>, Locked> {
        if self.is_locked() {
            let recu = self.recu.read().unwrap_or_else(|e| e.into_inner());
            let k = recu.volumes.get(&ns.to_string()).ok_or(Locked)?;
            let k = <[u8; 64]>::try_from(&k.clair[..]).map_err(|_| Locked)?;
            return Ok(Zeroizing::new(k));
        }
        self.cle_volume(self.state.vue().ok().map(|v| v.id), ns, label)
            .await
    }

    /// Clé des volumes de `machine` : celle qu'elle avait avant d'entrer dans
    /// le cluster, sinon celle dérivée de la clé du namespace.
    async fn cle_volume(
        &self,
        machine: Option<u64>,
        ns: &NamespacePath,
        label: &str,
    ) -> Result<Zeroizing<[u8; 64]>, Locked> {
        if let Some(k) = self.cle_confiee(machine, ns)? {
            return Ok(k);
        }
        self.ensure_ns_key(ns).await?;
        let (master, k) = self.keys(ns).ok_or(Locked)?;
        ruche_secrets::derive_key(&master, &k, label).map_err(|_| Locked)
    }

    /// Illisible n'est pas absente : une autre clé rendrait les volumes
    /// illisibles.
    fn cle_confiee(
        &self,
        machine: Option<u64>,
        ns: &NamespacePath,
    ) -> Result<Option<Zeroizing<[u8; 64]>>, Locked> {
        let Some(label) = machine.map(|id| remise::cle_confiee(id, ns)) else {
            return Ok(None);
        };
        let Some(scelle) = self.state.read().blob(&label).map(<[u8]>::to_vec) else {
            return Ok(None);
        };
        let (m, k) = self.platform().map_err(|_| Locked)?;
        let clair = ruche_secrets::open_labeled(&m, &k, &scelle, &label).map_err(|_| Locked)?;
        let clair = <[u8; 64]>::try_from(&clair[..]).map_err(|_| Locked)?;
        Ok(Some(Zeroizing::new(clair)))
    }

    /// Clé des volumes de chaque namespace de cette machine, pour les confier
    /// au cluster où elle entre. N'écrit rien.
    pub(crate) fn cles_de_volumes(&self) -> Result<BTreeMap<String, Vec<u8>>, Locked> {
        let noms: Vec<String> = {
            let etat = self.state.read();
            let cles = etat.blob_keys(NSKEY);
            cles.map(|k| k[NSKEY.len()..].to_owned()).collect()
        };
        let moi = self.state.vue().ok().map(|v| v.id);
        let une = |nom: String| {
            let ns: NamespacePath = nom.parse().map_err(|_| Locked)?;
            let cle = match self.cle_confiee(moi, &ns)? {
                Some(k) => k,
                None => {
                    let (master, k) = self.keys(&ns).ok_or(Locked)?;
                    let label = crate::driver::VOLUME_LABEL;
                    ruche_secrets::derive_key(&master, &k, label).map_err(|_| Locked)?
                }
            };
            Ok((nom, cle.to_vec()))
        };
        noms.into_iter().map(une).collect()
    }

    /// Certificat ou compte rangé dans l'état, en clair.
    pub(crate) fn ouvrir_proxy(&self, label: &str) -> Option<Zeroizing<Vec<u8>>> {
        let cle = format!("{PROXY}{label}");
        let scelle = self.state.read().blob(&cle).map(<[u8]>::to_vec)?;
        let (m, k) = self.platform().ok()?;
        ruche_secrets::open_labeled(&m, &k, &scelle, label).ok()
    }

    /// Scelle une donnée du proxy avec la clé du namespace plateforme.
    pub(crate) fn sceller(&self, label: &str, clair: &[u8]) -> Result<Vec<u8>, String> {
        let (m, k) = self.platform()?;
        ruche_secrets::seal_labeled(&m, &k, clair, label).map_err(|e| e.to_string())
    }

    fn platform(&self) -> Result<(MasterKey, WrappedKey), String> {
        self.keys(&platform_ns())
            .ok_or_else(|| "Ruche est verrouillé".into())
    }

    /// Garde ce qu'une machine déverrouillée a remis ; vide : rien à garder.
    pub(crate) fn recevoir(&self, lot: Lot) {
        let mut recu = self.recu.write().unwrap_or_else(|e| e.into_inner());
        if *recu == lot {
            return;
        }
        let rangees = |label: &str, v: &[u8]| {
            let r = lot.valeurs.get(&format!("{PROXY}{label}"));
            r.is_some_and(|r| r.clair == v)
        };
        self.confies().retain(|label, v| !rangees(label, v));
        *recu = lot;
        drop(recu);
        self.unlocked.send_modify(|_| {});
    }

    /// Ce qui manque encore aux services de cette machine : rien si elle est
    /// déverrouillée, ou seule.
    pub(crate) fn manque(&self) -> Vec<String> {
        if !self.is_locked() || !self.state.en_cluster() {
            return Vec::new();
        }
        let etat = self.state.read();
        let besoins = remise::besoins(&etat, &self.state.placement(&etat));
        besoins.manque(&self.recu.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Valeur remise, si elle correspond toujours à l'état.
    fn remise(&self, cle: &str, empreinte: &str) -> Option<Zeroizing<Vec<u8>>> {
        let recu = self.recu.read().unwrap_or_else(|e| e.into_inner());
        let v = recu.valeurs.get(cle).filter(|v| v.empreinte == empreinte)?;
        Some(Zeroizing::new(v.clair.clone()))
    }

    /// Ouvre ce dont une autre machine a besoin. Ce qui manque à l'état manque
    /// à la réponse.
    pub(crate) async fn remettre(&self, b: &Besoins) -> Result<Lot, Locked> {
        if self.is_locked() {
            return Err(Locked);
        }
        let mut lot = Lot::default();
        for (cle, empreinte) in &b.valeurs {
            let clair = match cle.strip_prefix(PROXY) {
                Some(label) => self.ouvrir_proxy(label),
                None => {
                    let (ns, nom) = cle
                        .strip_prefix("secret/")
                        .and_then(|c| c.rsplit_once('/'))
                        .ok_or(Locked)?;
                    let (ns, nom) = (ns.parse(), nom.parse());
                    ns.ok()
                        .zip(nom.ok())
                        .and_then(|(ns, nom)| self.lire_secret(&ns, &nom).ok())
                }
            };
            if let Some(clair) = clair {
                let valeur = Valeur {
                    empreinte: empreinte.clone(),
                    clair: clair.to_vec(),
                };
                lot.valeurs.insert(cle.clone(), valeur);
            }
        }
        for ns in &b.volumes {
            let label = crate::driver::VOLUME_LABEL;
            let k = self.cle_volume(b.machine, ns, label).await?;
            let valeur = Valeur {
                empreinte: String::new(),
                clair: k.to_vec(),
            };
            lot.volumes.insert(ns.to_string(), valeur);
        }
        Ok(lot)
    }

    /// Secret en clair, avec la clé maître.
    pub(crate) fn lire_secret(
        &self,
        ns: &NamespacePath,
        nom: &Name,
    ) -> Result<Zeroizing<Vec<u8>>, SecretError> {
        let cle = remise::cle_secret(ns, nom);
        // Lâché aussitôt : `keys` relit l'état.
        let (nonce, chiffre, empreinte) = {
            let etat = self.state.read();
            let s = remise::scelle(&etat, &cle).ok_or(SecretError::Missing)?;
            (s.0.to_vec(), s.1.to_vec(), s.2)
        };
        let Some((master, nsk)) = self.keys(ns) else {
            let remis = self.remise(&cle.to_string(), &empreinte);
            return remis.ok_or(match self.state.est_temoin() {
                true => SecretError::Awaited,
                false => SecretError::Locked,
            });
        };
        let scelle = Sealed {
            nonce: nonce.try_into().map_err(|_| SecretError::Missing)?,
            ciphertext: chiffre,
        };
        ruche_secrets::open(&master, &nsk, &scelle, &cle).map_err(|_| SecretError::Missing)
    }

    fn confies(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Zeroizing<Vec<u8>>>> {
        self.confies.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ce qu'une machine déverrouillée doit encore ranger dans l'état.
    pub(crate) fn a_confier(&self) -> Vec<(String, Zeroizing<Vec<u8>>)> {
        let c = self.confies();
        c.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// Un nom que cette machine ne sert plus : personne ne le rangera.
    pub(crate) fn ne_plus_confier(&self, label: &str) {
        self.confies().remove(label);
    }

    /// Vrai si l'état garde déjà cette donnée du proxy.
    pub(crate) fn deja_scelle(&self, label: &str, clair: &[u8]) -> bool {
        let scelle = self
            .state
            .read()
            .blob(&format!("{PROXY}{label}"))
            .map(<[u8]>::to_vec);
        let ouvert = scelle
            .zip(self.platform().ok())
            .and_then(|(s, (m, k))| ruche_secrets::open_labeled(&m, &k, &s, label).ok());
        ouvert.is_some_and(|o| o[..] == *clair)
    }

    /// Devenue témoin, cette machine ne garde pas la clé maître : ni en
    /// mémoire, ni chez systemd.
    pub(crate) fn rendre_la_cle(&self) {
        if !self.state.est_temoin() {
            return;
        }
        let vide = self.masters().is_empty() && self.depot().is_none();
        if vide && self.pending().is_none() {
            return;
        }
        self.set_masters(Vec::new());
        *self.pending() = None;
        self.remplacer_depot(None);
        ruche_journal::info!("machine devenue témoin : clé maître oubliée");
    }

    /// Vrai si `label` attend d'être rangé dans l'état.
    pub(crate) fn confie(&self, label: &str) -> bool {
        self.confies().contains_key(label)
    }

    /// Reconstitue la clé maître de l'état.
    fn combine(&self, shares: &[String]) -> Result<MasterKey, String> {
        let proof = self
            .ns_key(&platform_ns())
            .ok_or("clé du namespace plateforme absente : état incomplet")?;
        ruche_secrets::unlock_wrapped(&parse(shares)?, &proof).map_err(|e| e.to_string())
    }

    /// Met en service la clé maître proposée : toutes les clés de namespace
    /// et de copie changent d'enveloppe en une seule écriture, donc une coupure
    /// laisse tout sous l'ancienne clé ou tout sous la nouvelle.
    async fn swap(&self, new: &MasterKey) -> Result<(), RekeyError> {
        let _writing = self.writing.lock().await;
        self.master().ok_or(RekeyError::Locked)?;
        // Rien n'est encore écrit : l'ancienne clé reste seule en service.
        let inchange = |e: String| RekeyError::Unchanged(e);
        // Une clé pas encore lue ici resterait sous l'ancienne clé maître.
        (self.state.barriere().await).map_err(|e| inchange(e.to_string()))?;
        let old = self.master().ok_or(RekeyError::Locked)?;
        let mut wrapped = self.emballer(new).map_err(inchange)?;
        let cluster = self.state.en_cluster();
        if cluster {
            let id = self.state.vue().map_err(|e| inchange(e.to_string()))?.id;
            wrapped.push((EN_COURS.into(), id.to_be_bytes().to_vec()));
        }
        // Les deux en réserve pendant l'écriture : après un plantage, l'état dit
        // laquelle sert.
        let neuf = self.confier(new);
        self.set_masters(vec![old, new.clone()]);
        // En cas d'erreur on ne sait pas si l'écriture a eu lieu : on garde
        // les deux clés en mémoire, et l'état dira laquelle sert.
        let done = self.state.write(Command::PutBlobs(wrapped)).await;
        done.map_err(|e| RekeyError::Unknown(e.to_string()))?;
        if cluster {
            self.rattraper(new).await.map_err(RekeyError::Unknown)?;
        }
        self.set_masters(vec![new.clone()]);
        self.remplacer_depot(neuf);
        Ok(())
    }

    /// Les clés de l'état sous une clé maître connue ici, ré-emballées par
    /// `new`. Une clé que rien n'ouvre arrête tout, sauf si elle est neuve :
    /// elle n'a jamais servi et sera refaite.
    fn emballer(&self, new: &MasterKey) -> Result<Vec<(String, Vec<u8>)>, String> {
        let masters = self.masters().clone();
        let state = self.state.read();
        let mut faites = Vec::new();
        for k in state.blob_keys(NSKEY).chain(state.blob_keys(COPIE)) {
            let octets = state.blob(k).unwrap_or_default();
            if octets.is_empty() {
                continue;
            }
            let remise = || {
                let w = WrappedKey::from_bytes(octets).map_err(|e| format!("{k} : {e}"))?;
                if ruche_secrets::opens(new, &w) {
                    return Ok(None);
                }
                let Some(old) = masters.iter().find(|m| ruche_secrets::opens(m, &w)) else {
                    if plein(&state, &neuve(k)) {
                        return Ok(None);
                    }
                    return Err(format!("{k} : la clé maître en service ne l'ouvre pas"));
                };
                let w = ruche_secrets::rewrap(old, new, &w);
                w.map(Some).map_err(|e| format!("{k} : {e}"))
            };
            match remise() {
                Ok(w) => faites.extend(w.map(|w| (k.to_owned(), w.to_bytes()))),
                // Déjà perdue : elle ne retient pas les autres sous l'ancienne clé maître.
                Err(e) if ancienne(k, |b| state.blob(b)) => ruche_journal::warn!(
                    "clé d'un ancien dépôt illisible, laissée telle quelle : {e}"
                ),
                Err(e) => return Err(e),
            }
        }
        Ok(faites)
    }

    /// Après l'écriture de `new` : ré-emballe les clés qu'une autre machine a
    /// créées entre la lecture et l'écriture. Celles qui arrivent plus tard ne
    /// servent pas : leur machine voit que la clé maître a changé.
    async fn rattraper(&self, new: &MasterKey) -> Result<(), String> {
        let mut echec = String::new();
        for _ in 0..ESSAIS {
            if let Err(e) = self.state.barriere().await {
                echec = e.to_string();
                continue;
            }
            let preuve = self.ns_key(&platform_ns());
            if !preuve.is_some_and(|p| ruche_secrets::opens(new, &p)) {
                return Err("une autre machine a changé la clé maître en même temps".into());
            }
            let mut reste = self.emballer(new)?;
            reste.push((EN_COURS.into(), Vec::new()));
            match self.state.write(Command::PutBlobs(reste)).await {
                Ok(_) => return Ok(()),
                Err(e) => echec = e.to_string(),
            }
        }
        Err(echec)
    }
}

impl Sealer for Keyring {
    fn seal(&self, key: &ObjectKey, plaintext: &[u8]) -> Result<SecretSource, Locked> {
        let (master, ns) = self.keys(&key.namespace).ok_or(Locked)?;
        let s = ruche_secrets::seal(&master, &ns, plaintext, key).map_err(|_| Locked)?;
        Ok(SecretSource::Sealed {
            nonce: s.nonce.to_vec(),
            ciphertext: s.ciphertext,
        })
    }

    /// Une clé d'avant l'arrivée dans un cluster, ou changée depuis une autre
    /// machine, n'ouvre plus rien.
    fn is_locked(&self) -> bool {
        self.state.est_temoin()
            || self.masters().is_empty()
            || (self.ns_key(&platform_ns())).is_some_and(|k| !self.opens(&k))
    }

    fn temoin(&self) -> bool {
        self.state.est_temoin()
    }

    fn manque(&self) -> Vec<String> {
        self.manque()
    }

    fn prepare<'a>(
        &'a self,
        ns: &'a NamespacePath,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Locked>> + Send + 'a>> {
        Box::pin(async move { self.ensure_ns_key(ns).await.map(|_| ()) })
    }

    fn seal_label(&self, ns: &NamespacePath, label: &str, plain: &[u8]) -> Result<Vec<u8>, Locked> {
        let (master, k) = self.keys(ns).ok_or(Locked)?;
        ruche_secrets::seal_labeled(&master, &k, plain, label).map_err(|_| Locked)
    }

    fn open_label(
        &self,
        ns: &NamespacePath,
        label: &str,
        sealed: &[u8],
    ) -> Result<Vec<u8>, Locked> {
        let (master, k) = self.keys(ns).ok_or(Locked)?;
        ruche_secrets::open_labeled(&master, &k, sealed, label)
            .map(|z| z.to_vec())
            .map_err(|_| Locked)
    }

    fn unlock(&self, shares: &[String]) -> Result<(), String> {
        if self.state.est_temoin() {
            return Err("cette machine est témoin : elle n'ouvre pas les secrets".into());
        }
        let master = self.combine(shares)?;
        // Clé d'avant l'arrivée dans un cluster, ou changée depuis une autre
        // machine : celle en réserve ne sert plus.
        if self.is_locked() || self.depot().is_none() {
            let neuf = self.confier(&master);
            self.remplacer_depot(neuf);
        }
        self.ouvrir(master);
        Ok(())
    }

    fn copy_machine(&self, shares: &[String], autre: Option<&Name>) -> Result<u64, CleCopieError> {
        if self.state.est_temoin() {
            return Err(CleCopieError::Temoin);
        }
        self.combine(shares).map_err(CleCopieError::Parts)?;
        let vue = self.state.vue();
        let ici = vue.map_err(|e| CleCopieError::Echec(e.to_string()))?.id;
        let Some(nom) = autre else {
            if copie_enveloppee(&self.state, ici).is_some() {
                return Ok(ici);
            }
            // Sans disque déclaré, rien n'entre dans l'état.
            if self.state.read().list(Kind::Disque, None).is_empty() {
                return Err(CleCopieError::SansDisque);
            }
            if self.is_locked() {
                return Err(CleCopieError::Verrouille);
            }
            return Ok(ici);
        };
        let registre = Registre::lire(&self.state.read());
        let nommee = registre.and_then(|r| r.nommee(nom.as_str()).map(|m| m.id));
        // Sortie du cluster, une machine n'a plus que son numéro.
        nommee
            .or_else(|| nom.as_str().parse().ok())
            .filter(|n| copie_enveloppee(&self.state, *n).is_some())
            .ok_or_else(|| CleCopieError::Machine(nom.to_string()))
    }

    fn copy_password<'a>(&'a self, shares: &'a [String], machine: u64) -> CopyPassword<'a> {
        Box::pin(async move {
            let echec = |e: String| CleCopieError::Echec(e);
            let ici = self.state.vue().map_err(|e| echec(e.to_string()))?.id;
            // Chaque machine crée sa clé elle-même : deux en feraient deux.
            if copie_enveloppee(&self.state, machine).is_none() && machine == ici {
                let faite = self.copie(machine).await;
                faite.map_err(|_| echec("elle n'a pas pu être enregistrée".into()))?;
            }
            let master = self.combine(shares).map_err(CleCopieError::Parts)?;
            let cle = copie_enveloppee(&self.state, machine)
                .ok_or_else(|| echec("elle vient de disparaître".into()))?;
            cle::deriver(&master, &cle).map_err(|e| echec(e.to_string()))
        })
    }

    fn reprise(&self) -> Option<EtatReprise> {
        let depot = self.depot();
        let c = depot.as_ref().and_then(|d| d.coffre.lire());
        Some(EtatReprise {
            reserve: depot.is_some(),
            plantages: c.as_ref().map_or(0, |c| c.plantages),
            dernier: c.as_ref().map_or(0, |c| c.dernier),
        })
    }

    fn rekey_begin(&self, shares: &[String]) -> Result<Vec<String>, RekeyError> {
        if self.is_locked() {
            return Err(RekeyError::Locked);
        }
        self.combine(shares).map_err(RekeyError::Shares)?;
        let (key, shares, check) =
            ruche_secrets::init_master().map_err(|e| RekeyError::Unchanged(e.to_string()))?;
        *self.pending() = Some(Pending {
            key,
            check,
            since: Instant::now(),
        });
        Ok(shares.iter().map(Share::to_text).collect())
    }

    fn rekey_confirm<'a>(
        &'a self,
        shares: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, RekeyError>> + Send + 'a>>
    {
        Box::pin(async move {
            let new = {
                let mut pending = self.pending();
                if pending
                    .as_ref()
                    .is_some_and(|p| p.since.elapsed() > REKEY_TTL)
                {
                    *pending = None;
                }
                let p = pending.as_ref().ok_or(RekeyError::NotPending)?;
                let parsed = parse(shares).map_err(RekeyError::Shares)?;
                ruche_secrets::unlock(&parsed, &p.check).map_err(|e| {
                    RekeyError::Shares(match e {
                        ruche_secrets::SecretError::WrongShares => {
                            "ces parts ne sont pas les nouvelles".into()
                        }
                        e => e.to_string(),
                    })
                })?;
                // Prise ici : deux confirmations ne font qu'un changement.
                pending.take().ok_or(RekeyError::NotPending)?.key
            };
            self.swap(&new).await?;
            match forget_old_master(&self.state, &new, &self.check).await {
                Ok(()) => Ok(true),
                Err(e) => {
                    ruche_journal::error!("traces de l'ancienne clé maître non effacées : {e}");
                    Ok(false)
                }
            }
        })
    }
}

/// Lecture des secrets par le réconciliateur.
#[derive(Debug, Clone)]
pub struct SecretReader(pub Arc<Keyring>);

impl ruche_reconcile::Secrets for SecretReader {
    fn resolve(&self, ns: &NamespacePath, name: &Name) -> Result<String, SecretError> {
        let clair = self.0.lire_secret(ns, name)?;
        String::from_utf8(clair.to_vec()).map_err(|_| SecretError::Missing)
    }

    fn config(&self, ns: &NamespacePath, name: &Name) -> Option<ruche_config::ConfigSpec> {
        let key = ObjectKey {
            kind: Kind::Config,
            namespace: ns.clone(),
            name: name.clone(),
        };
        match self.0.state.read().get(&key).map(|v| &v.value) {
            Some(Object::Config(c)) => Some(c.clone()),
            _ => None,
        }
    }
}

/// Coffre des certificats (clé du namespace plateforme).
#[derive(Debug, Clone)]
pub struct PlatformVault(pub Arc<Keyring>);

impl ruche_proxy::acme::Vault for PlatformVault {
    /// Vide : sans clé maître, la donnée reste en mémoire jusqu'à ce qu'une
    /// machine déverrouillée la range. Voir [`crate::edge`], qui n'écrit rien.
    fn seal(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
        match self.0.sceller(label, plain) {
            Ok(s) => Ok(s),
            Err(e) if !self.0.state.est_temoin() => Err(e),
            Err(_) => {
                let clair = Zeroizing::new(plain.to_vec());
                self.0.confies().insert(label.to_owned(), clair);
                Ok(Vec::new())
            }
        }
    }

    fn open(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>, String> {
        if let Some(v) = self.0.confies().get(label) {
            return Ok(v.to_vec());
        }
        match self.0.platform() {
            Ok((m, k)) => ruche_secrets::open_labeled(&m, &k, sealed, label)
                .map(|z| z.to_vec())
                .map_err(|e| e.to_string()),
            Err(e) => {
                let cle = format!("{PROXY}{label}");
                let remis = self.0.remise(&cle, &remise::empreinte(&[sealed]));
                remis.map(|z| z.to_vec()).ok_or(e)
            }
        }
    }
}

/// Initialise la clé maître et la clé du namespace plateforme ; renvoie les parts.
pub async fn init_keys(state: &StateNode) -> Result<([Share; 3], MasterCheck), String> {
    let (master, shares, check) = ruche_secrets::init_master().map_err(|e| e.to_string())?;
    let k = ruche_secrets::new_namespace_key(&master).map_err(|e| e.to_string())?;
    state
        .write(Command::PutBlob {
            key: nskey_blob(&platform_ns()),
            value: k.to_bytes(),
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok((shares, check))
}

#[cfg(test)]
mod croise;

#[cfg(test)]
pub(crate) mod tests {
    use ruche_reprise::essai::Systemd;
    use ruche_state::Options;

    use super::*;

    /// Trousseau ouvert, sur un état réel.
    pub(crate) struct Env {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) state: Arc<StateNode>,
        pub(crate) ring: Arc<Keyring>,
        pub(crate) shares: Vec<String>,
        systemd: Systemd,
    }

    fn ns(s: &str) -> NamespacePath {
        s.parse().unwrap()
    }

    impl Env {
        pub(crate) async fn new() -> Env {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state");
            let state = StateNode::open(&path, 1, Options::default());
            let state = Arc::new(state.await.unwrap());
            let (shares, check) = init_keys(&state).await.unwrap();
            let path = dir.path().join("master.check");
            check.save(&path).unwrap();
            let shares: Vec<String> = shares.iter().map(Share::to_text).collect();
            let systemd = Systemd::new();
            let ring = Keyring::new(state.clone(), path, systemd.reserve().into());
            ring.unlock(&shares[..2]).unwrap();
            Env {
                dir,
                state,
                ring,
                shares,
                systemd,
            }
        }

        /// Un trousseau neuf, comme après un redémarrage de la machine.
        pub(crate) fn restarted(&self) -> Arc<Keyring> {
            self.with(Reserve::aucune())
        }

        fn with(&self, r: Reserve) -> Arc<Keyring> {
            Keyring::new(
                self.state.clone(),
                self.dir.path().join("master.check"),
                r.into(),
            )
        }

        /// Ruche relancé par systemd.
        fn relance(&self) -> Arc<Keyring> {
            let ring = self.with(self.systemd.reserve());
            if let Trouve::Cle(r) = ring.trouver() {
                ring.reprendre(r);
            }
            ring
        }

        pub(crate) fn on_disk(&self, needle: &[u8]) -> bool {
            let b = std::fs::read(self.dir.path().join("state/raft.redb")).unwrap();
            b.windows(needle.len()).any(|w| w == needle)
        }
    }

    const DISQUE: &str = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/coffre\"\nusage = \"sauvegarde\"\n";

    /// Coupure avant l'écriture, puis après : la clé de copie suit les clés de
    /// namespace, et le mot de passe ne change jamais.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_key_moves_in_the_same_write_as_the_project_keys() {
        let e = Env::new().await;
        e.ring.ensure_ns_key(&ns("a")).await.unwrap();
        let mot = cle::tests::mot_de_passe(&e.ring, 1).await.unwrap();
        cle::tests::mot_de_passe(&e.ring, 3).await.unwrap();
        let blobs = || {
            [
                "nskey/a",
                "nskey/plateforme",
                "coffre/cle/1",
                "coffre/cle/3",
            ]
            .map(|k| e.state.read().blob(k).unwrap().to_vec())
        };
        let avant = blobs();
        // Ce compteur suit l'état avec un peu de retard.
        let appliquees = async || {
            tokio::time::sleep(Duration::from_millis(200)).await;
            e.state.vue().unwrap().appliquee
        };

        // Avant : rien n'est écrit, les anciennes parts donnent le mot de passe.
        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        assert_eq!(blobs(), avant);
        let ring = e.restarted();
        ring.unlock(&e.shares[..2]).unwrap();
        assert_eq!(cle::tests::mot_de_passe(&ring, 1).await.unwrap(), mot);

        // Après l'écriture, sans le nettoyage : seules les nouvelles.
        let key = e.ring.pending().take().unwrap().key;
        let ecrites = appliquees().await;
        e.ring.swap(&key).await.unwrap();
        assert_eq!(appliquees().await, ecrites + 1, "une seule écriture");
        for (a, b) in avant.iter().zip(blobs()) {
            assert_ne!(*a, b);
            let b = WrappedKey::from_bytes(&b).unwrap();
            assert!(ruche_secrets::opens(&key, &b));
        }
        let ring = e.restarted();
        ring.unlock(&e.shares[..2]).unwrap_err();
        ring.unlock(&new[..2]).unwrap();
        assert_eq!(cle::tests::mot_de_passe(&ring, 1).await.unwrap(), mot);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_password_needs_a_disk_and_two_right_shares() {
        let e = Env::new().await;
        // Sans disque déclaré, rien n'entre dans l'état.
        let r = e.ring.copy_machine(&e.shares[..2], None);
        assert_eq!(r, Err(CleCopieError::SansDisque));
        assert!(copie_enveloppee(&e.state, 1).is_none());

        let o = ruche_config::load(Path::new("d.toml"), DISQUE).unwrap();
        let put = Command::Put(Box::new(o.object));
        e.state.write(put).await.unwrap();
        // Des parts fausses ne créent rien non plus.
        let r = e.ring.copy_machine(&e.shares[..1], None);
        assert!(matches!(r, Err(CleCopieError::Parts(_))), "{r:?}");
        let r = e.restarted().copy_machine(&e.shares[..2], None);
        assert_eq!(r, Err(CleCopieError::Verrouille), "clé à créer");
        assert!(copie_enveloppee(&e.state, 1).is_none());

        assert_eq!(e.ring.copy_machine(&e.shares[..2], None), Ok(1));
        assert!(
            copie_enveloppee(&e.state, 1).is_none(),
            "vérifier ne crée rien"
        );
        let mot = e.ring.copy_password(&e.shares[..2], 1).await.unwrap();
        assert_eq!(mot, cle::tests::mot_de_passe(&e.ring, 1).await.unwrap());
        // La clé existe : les parts suffisent, même verrouillé.
        let ferme = e.restarted();
        assert_eq!(ferme.copy_machine(&e.shares[1..], None), Ok(1));
        let r = ferme.copy_password(&e.shares[1..], 1).await;
        assert_eq!(r, Ok(mot));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn witness_neither_makes_nor_opens_the_copy_key() {
        let e = Env::new().await;
        cle::tests::mot_de_passe(&e.ring, 1).await.unwrap();
        let forme = ruche_state::Forme::Cluster { temoin: true };
        e.state.changer_forme(forme).await.unwrap();
        for machine in [1, 2] {
            assert_eq!(
                cle::tests::mot_de_passe(&e.ring, machine).await,
                Err(Locked)
            );
        }
        let r = e.ring.copy_machine(&e.shares[..2], None);
        assert_eq!(r, Err(CleCopieError::Temoin));
        assert!(copie_enveloppee(&e.state, 2).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rekey_keeps_the_content_and_drops_the_old_shares() {
        let e = Env::new().await;
        let a = ns("a");
        let volume = e.ring.volume_key(&a, "volume/pg").await.unwrap();
        let sealed = e.ring.seal_label(&a, "x", b"valeur").unwrap();
        let old: Vec<Vec<u8>> = ["nskey/a", "nskey/plateforme"]
            .map(|k| e.state.read().blob(k).unwrap().to_vec())
            .into();
        assert!(old.iter().all(|w| e.on_disk(w)));

        let new = e.ring.rekey_begin(&e.shares[1..]).unwrap();
        assert_eq!(new.len(), 3);
        // Tant que rien n'est confirmé, seules les anciennes parts servent.
        e.restarted().unlock(&e.shares[..2]).unwrap();
        e.restarted().unlock(&new[..2]).unwrap_err();
        for wrong in [
            &e.shares[..2],
            &new[..1],
            &[new[0].clone(), "RUCHE1-x".into()],
        ] {
            let r = e.ring.rekey_confirm(wrong).await;
            assert!(matches!(r, Err(RekeyError::Shares(_))), "{r:?}");
        }

        assert_eq!(e.ring.rekey_confirm(&new[1..]).await, Ok(true));
        let again = e.ring.rekey_confirm(&new[1..]).await;
        assert_eq!(again, Err(RekeyError::NotPending));
        for ring in [e.ring.clone(), e.restarted()] {
            ring.unlock(&e.shares[..2]).unwrap_err();
            ring.unlock(&[e.shares[0].clone(), new[1].clone()])
                .unwrap_err();
            ring.unlock(&[new[0].clone(), new[2].clone()]).unwrap();
            assert_eq!(ring.open_label(&a, "x", &sealed).unwrap(), b"valeur");
            assert_eq!(*ring.volume_key(&a, "volume/pg").await.unwrap(), *volume);
        }
        assert!(
            !old.iter().any(|w| e.on_disk(w)),
            "ancienne enveloppe lisible"
        );
        assert_eq!(e.ring.masters().len(), 1);
    }

    /// Clé changée depuis une autre machine : les anciennes parts, gardées en
    /// mémoire ici, ne servent plus à rien.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rekey_locks_the_other_machines_until_the_new_shares() {
        let e = Env::new().await;
        let autre = e.restarted();
        autre.unlock(&e.shares[..2]).unwrap();
        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        assert!(!autre.is_locked());
        assert_eq!(e.ring.rekey_confirm(&new[..2]).await, Ok(true));
        assert!(!e.ring.is_locked() && autre.is_locked());
        assert!(autre.volume_key(&ns("a"), "volume/pg").await.is_err());
        autre.unlock(&e.shares[..2]).unwrap_err();
        autre.unlock(&new[1..]).unwrap();
        assert!(!autre.is_locked());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rekey_needs_the_current_shares_and_an_open_vault() {
        let e = Env::new().await;
        let r = e.ring.rekey_begin(&e.shares[..1]);
        assert!(matches!(r, Err(RekeyError::Shares(_))));
        let r = e.restarted().rekey_begin(&e.shares);
        assert_eq!(r, Err(RekeyError::Locked));
        // Trop tard : la clé préparée est oubliée.
        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        e.ring.pending().as_mut().unwrap().since -= REKEY_TTL + Duration::from_secs(1);
        let r = e.ring.rekey_confirm(&new).await;
        assert_eq!(r, Err(RekeyError::NotPending));
        assert!(e.ring.pending().is_none());
        e.restarted().unlock(&e.shares[..2]).unwrap();
    }

    /// Coupure après l'écriture, avant le nettoyage : `unlock` le termine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unlock_finishes_an_interrupted_cleanup() {
        let e = Env::new().await;
        let old = e.state.read().blob("nskey/plateforme").unwrap().to_vec();
        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        let key = e.ring.pending().take().unwrap().key;
        e.ring.swap(&key).await.unwrap();
        assert!(e.on_disk(&old), "pas encore nettoyé");

        let ring = e.restarted();
        ring.unlock(&e.shares[..2]).unwrap_err();
        ring.unlock(&new[..2]).unwrap();
        let clean = || MasterCheck::load(&ring.check).unwrap().matches(&key);
        for _ in 0..100 {
            if clean() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(clean());
        assert!(!e.on_disk(&old));
    }

    /// Pendant un changement de clé maître, une clé neuve naîtrait peut-être sous
    /// l'ancienne.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_key_is_not_renewed_during_a_rekey() {
        let e = Env::new().await;
        let marque = |v: Vec<u8>| Command::PutBlob {
            key: EN_COURS.into(),
            value: v,
        };
        e.state.write(marque(vec![2])).await.unwrap();
        let r = e.ring.renouveler_copie(1, 0).await;
        assert!(r.unwrap_err().contains("ruche rekey"));
        assert_eq!(numero_copie(&e.state, 1), Some(1));
        e.state.write(marque(vec![])).await.unwrap();
        assert_eq!(e.ring.renouveler_copie(1, 0).await, Ok(2));
    }

    /// Un numéro illisible n'est pas 1 : rien ne s'écrit, et aucune clé n'est créée.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unreadable_repository_number_is_refused() {
        let e = Env::new().await;
        cle::tests::mot_de_passe(&e.ring, 1).await.unwrap();
        assert_eq!(e.ring.renouveler_copie(1, 0).await, Ok(2));
        let abime = Command::PutBlob {
            key: format!("{NUMERO}1"),
            value: b"deux".to_vec(),
        };
        e.state.write(abime).await.unwrap();
        let avant = e.state.read().blob_keys(COPIE).count();
        assert!(e.ring.copie(1).await.is_err());
        assert!(copie_enveloppee(&e.state, 1).is_none());
        for r in [
            e.ring.renouveler_copie(1, 0).await.map(|_| ()),
            e.ring.pour_copie(1, 1).map(|_| ()),
        ] {
            assert!(r.unwrap_err().contains("illisible"));
        }
        assert_eq!(e.state.read().blob_keys(COPIE).count(), avant);
        // Relire, si : toutes les clés sont là.
        assert_eq!(anciens_depots(&e.state.read(), 1), [2, 1]);
    }

    /// La clé perdue d'un ancien dépôt n'arrête ni `rekey` ni la copie de l'état ; celle
    /// en service, si.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unreadable_old_copy_key_is_told_and_blocks_nothing() {
        let e = Env::new().await;
        cle::tests::mot_de_passe(&e.ring, 1).await.unwrap();
        assert_eq!(e.ring.renouveler_copie(1, 0).await, Ok(2));
        let abimer = |k: &str| Command::PutBlob {
            key: k.into(),
            value: vec![7; 72],
        };
        e.state.write(abimer("coffre/cle/1")).await.unwrap();
        let (etat, alertes) = e.ring.pour_copie(1, 2).unwrap();
        assert!(alertes[0].contains("coffre/cle/1"), "{alertes:?}");
        assert!(etat.cles(COPIE).is_empty(), "{:?}", etat.cles(COPIE));
        let neuves = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        assert_eq!(e.ring.rekey_confirm(&neuves[..2]).await, Ok(true));
        assert!(e.ring.copie(1).await.is_ok());

        e.state.write(abimer("coffre/cle/1/2")).await.unwrap();
        assert!(e.ring.pour_copie(1, 2).is_err());
        let neuves = e.ring.rekey_begin(&neuves[..2]).unwrap();
        assert!(e.ring.rekey_confirm(&neuves[..2]).await.is_err());
    }

    /// Lire, sceller et créer des namespaces pendant des changements de clé :
    /// aucune erreur, aucune clé perdue.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nothing_fails_while_the_key_changes() {
        let e = Env::new().await;
        let a = ns("a");
        e.ring.ensure_ns_key(&a).await.unwrap();
        let sealed = e.ring.seal_label(&a, "x", b"v").unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (ring, a, stop) = (e.ring.clone(), a.clone(), stop.clone());
            tokio::task::spawn_blocking(move || {
                let mut n = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    ring.open_label(&a, "x", &sealed).unwrap();
                    n += 1;
                }
                n
            })
        };
        let writer = {
            let (ring, stop) = (e.ring.clone(), stop.clone());
            tokio::spawn(async move {
                let mut n = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    ring.ensure_ns_key(&ns(&format!("n{n}"))).await.unwrap();
                    n += 1;
                }
                n
            })
        };
        let mut shares = e.shares.clone();
        for _ in 0..10 {
            shares = e.ring.rekey_begin(&shares[..2]).unwrap();
            assert_eq!(e.ring.rekey_confirm(&shares[..2]).await, Ok(true));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let (read, made) = (reader.await.unwrap(), writer.await.unwrap());
        assert!(read > 0 && made > 0, "{read} lectures, {made} namespaces");
        for n in 0..made {
            let name = ns(&format!("n{n}"));
            assert!(e.ring.keys(&name).is_some(), "clé de {name} perdue");
        }
    }

    /// Les clés et l'état d'une copie sont du même instant : personne ne change la
    /// liste des clés tant que l'état n'est pas pris.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copied_state_and_its_keys_are_read_together() {
        let e = Env::new().await;
        let depot = e.ring.copie(1).await.unwrap().numero;
        let attendre = || std::thread::sleep(std::time::Duration::from_millis(200));
        let copie = {
            // Une écriture qui attend ce lecteur fait attendre les suivants.
            let _lecteur = e.state.read();
            let state = e.state.clone();
            tokio::spawn(async move {
                let ordre = Command::PutBlob {
                    key: "x".into(),
                    value: vec![1],
                };
                state.write(ordre).await.unwrap();
            });
            attendre();
            let ring = e.ring.clone();
            let copie = std::thread::spawn(move || ring.pour_copie(1, depot));
            attendre();
            assert!(!copie.is_finished(), "l'état n'est pas encore pris");
            assert!(e.ring.masters.try_write().is_err());
            copie
        };
        copie.join().unwrap().unwrap();
        assert!(e.ring.masters.try_write().is_ok());
    }

    fn plantages(ring: &Keyring) -> (bool, u32) {
        let r = ring.reprise().unwrap();
        (r.reserve, r.plantages)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crash_does_not_lock_the_vault() {
        let e = Env::new().await;
        let sealed = e.ring.seal_label(&platform_ns(), "x", b"v").unwrap();
        assert_eq!(plantages(&e.ring), (true, 0));
        for n in 1..=2 {
            let ring = e.relance();
            assert!(!ring.is_locked() && *ring.watch().borrow());
            assert_eq!(ring.open_label(&platform_ns(), "x", &sealed).unwrap(), b"v");
            assert_eq!(plantages(&ring), (true, n));
        }
        // Mise à jour : une reprise, pas un plantage de plus.
        let ring = e.relance();
        ring.cloturer();
        let suivant = e.with(e.systemd.reserve());
        let Trouve::Cle(r) = suivant.trouver() else {
            panic!("clé perdue");
        };
        assert_eq!(r.plantage(), None);
        suivant.reprendre(r);
        assert_eq!(plantages(&suivant), (true, 3));
        assert_eq!(e.systemd.noms().len(), 1);
    }

    /// Un plantage en plein changement de clé, avant puis après l'écriture.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crash_during_rekey_finds_the_right_key() {
        let e = Env::new().await;
        let vieux = e.systemd.noms();
        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        let key = e.ring.pending().take().unwrap().key;
        // Déposée, rien d'écrit : l'ancienne sert, l'autre est jetée.
        e.ring.confier(&key).unwrap();
        assert_eq!(e.systemd.noms().len(), 2);
        let ring = e.relance();
        ring.unlock(&e.shares[..2]).unwrap();
        assert_eq!(e.systemd.noms(), vieux);

        // Écrit, ancienne clé encore là.
        ring.swap(&key).await.unwrap();
        let neuf = e.systemd.noms();
        assert!(neuf.len() == 1 && neuf != vieux);
        assert_eq!(plantages(&ring), (true, 1), "compte gardé");
        let ring = e.relance();
        assert!(!ring.is_locked());
        ring.unlock(&new[..2]).unwrap();
        ring.unlock(&e.shares[..2]).unwrap_err();
    }

    /// Ruche relancé avec les deux clés en réserve, avant puis après
    /// l'écriture : la clé de copie s'ouvre, et n'est jamais refaite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crash_during_rekey_keeps_the_copy_password() {
        let e = Env::new().await;
        let mot = cle::tests::mot_de_passe(&e.ring, 1).await.unwrap();
        e.ring.rekey_begin(&e.shares[..2]).unwrap();
        let key = e.ring.pending().take().unwrap().key;
        let vieille = e.ring.master().unwrap();
        e.ring.confier(&key).unwrap();
        assert_eq!(e.systemd.noms().len(), 2);
        let ring = e.relance();
        assert_eq!(cle::tests::mot_de_passe(&ring, 1).await.unwrap(), mot);

        ring.swap(&key).await.unwrap();
        ring.confier(&vieille).unwrap();
        assert_eq!(e.systemd.noms().len(), 2);
        let ring = e.relance();
        assert_eq!(cle::tests::mot_de_passe(&ring, 1).await.unwrap(), mot);
    }

    /// Clé changée depuis une autre machine du cluster : la réserve suit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_changed_elsewhere_replaces_the_kept_one() {
        let e = Env::new().await;
        let vieux = e.systemd.noms();
        let ailleurs = e.restarted();
        ailleurs.unlock(&e.shares[..2]).unwrap();
        let new = ailleurs.rekey_begin(&e.shares[..2]).unwrap();
        ailleurs.rekey_confirm(&new[..2]).await.unwrap();
        assert!(e.ring.is_locked());
        e.ring.unlock(&new[..2]).unwrap();
        let neuf = e.systemd.noms();
        assert!(!e.ring.is_locked() && neuf.len() == 1 && neuf != vieux);
        assert!(!e.relance().is_locked());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_from_another_state_is_thrown_away() {
        let (e, autre) = (Env::new().await, Env::new().await);
        let ring = e.with(autre.systemd.reserve());
        assert!(matches!(ring.trouver(), Trouve::Refusee));
        assert!(ring.is_locked() && autre.systemd.noms().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_reserve_nothing_changes() {
        let e = Env::new().await;
        let ring = e.restarted();
        assert!(matches!(ring.trouver(), Trouve::Rien) && ring.is_locked());
        ring.unlock(&e.shares[..2]).unwrap();
        assert_eq!(plantages(&ring), (false, 0));
        ring.cloturer();
    }
}
