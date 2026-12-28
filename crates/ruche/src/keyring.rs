//! Trousseau : clé maître (en mémoire après `unlock`), clés de namespace
//! enveloppées dans l'état. Sert l'API (scellement), le réconciliateur
//! (lecture des secrets), le proxy (certificats) et les volumes.
//!
//! Dans un cluster, une machine sans clé maître (un témoin, ou une autre pas
//! encore déverrouillée) se sert de ce qu'une machine déverrouillée lui a
//! remis : voir [`crate::remise`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{EtatReprise, Locked, RekeyError, Sealer};
use ruche_config::{Kind, Object, ObjectKey, SecretSource};
use ruche_core::{Name, NamespacePath};
use ruche_reconcile::SecretError;
use ruche_reprise::{CLE, Coffre, Contenu, Reserve};
use ruche_secrets::{MasterCheck, MasterKey, Sealed, Share, WrappedKey};
use ruche_state::{Command, StateNode};
use tokio::sync::watch;
use zeroize::Zeroizing;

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
    /// Pris par ce qui écrit des clés de namespace.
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

fn parse(shares: &[String]) -> Result<Vec<Share>, String> {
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
        Arc::new(Keyring {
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

    /// Cherche en réserve la clé qui ouvre cet état, et jette les autres.
    pub fn trouver(&self) -> Trouve {
        // Devenue témoin, cette machine ne doit plus rien ouvrir.
        let preuve = self
            .ns_key(&platform_ns())
            .filter(|_| !self.state.est_temoin());
        let mut trouve = Trouve::Rien;
        for (nom, coffre) in self.reserve.coffres() {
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
                    self.oublier(&nom);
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
        // Changement de clé coupé après l'écriture, ou état restauré : les
        // traces d'une autre clé sont peut-être encore là.
        if !MasterCheck::load(&self.check).is_ok_and(|c| c.matches(&master)) {
            let (state, key, check) = (self.state.clone(), master.clone(), self.check.clone());
            tokio::spawn(async move {
                match forget_old_master(&state, &key, &check).await {
                    Ok(()) => ruche_journal::info!("traces de l'ancienne clé maître effacées"),
                    Err(e) => ruche_journal::error!(
                        "traces de l'ancienne clé maître encore sur le disque, nouvel essai au prochain `ruche unlock` : {e}"
                    ),
                }
            });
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
        let masters = self.masters();
        let wrapped = self.ns_key(ns).filter(|_| !self.state.est_temoin())?;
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
        WrappedKey::from_bytes(self.state.read().blob(&nskey_blob(ns))?).ok()
    }

    /// Clé du namespace, créée et enregistrée au besoin (déverrouillé seulement).
    pub async fn ensure_ns_key(&self, ns: &NamespacePath) -> Result<WrappedKey, Locked> {
        if let Some(k) = self.ns_key(ns) {
            return Ok(k);
        }
        // Une clé enveloppée par l'ancienne clé maître pendant qu'on en change
        // serait perdue.
        let _writing = self.writing.lock().await;
        if let Some(k) = self.ns_key(ns) {
            return Ok(k);
        }
        let master = self.master().ok_or(Locked)?;
        let k = ruche_secrets::new_namespace_key(&master).map_err(|_| Locked)?;
        self.state
            .write(Command::PutBlob {
                key: nskey_blob(ns),
                value: k.to_bytes(),
            })
            .await
            .map_err(|_| Locked)?;
        Ok(k)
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
    /// changent d'enveloppe en une seule écriture, donc une coupure laisse
    /// tout sous l'ancienne clé ou tout sous la nouvelle.
    async fn swap(&self, new: &MasterKey) -> Result<(), RekeyError> {
        let _writing = self.writing.lock().await;
        let old = self.master().ok_or(RekeyError::Locked)?;
        let wrapped = {
            let state = self.state.read();
            let all = state.blob_keys(NSKEY).map(|k| {
                let w = WrappedKey::from_bytes(state.blob(k).unwrap_or_default())?;
                let w = ruche_secrets::rewrap(&old, new, &w)?;
                Ok((k.to_owned(), w.to_bytes()))
            });
            all.collect::<Result<Vec<_>, ruche_secrets::SecretError>>()
        };
        // Rien n'est encore écrit : l'ancienne clé reste seule en service.
        let wrapped = wrapped.map_err(|e| RekeyError::Unchanged(e.to_string()))?;
        // Les deux en réserve pendant l'écriture : après un plantage, l'état dit
        // laquelle sert.
        let neuf = self.confier(new);
        self.set_masters(vec![old, new.clone()]);
        // En cas d'erreur on ne sait pas si l'écriture a eu lieu : on garde
        // les deux clés en mémoire, et l'état dira laquelle sert.
        let done = self.state.write(Command::PutBlobs(wrapped)).await;
        done.map_err(|e| RekeyError::Unknown(e.to_string()))?;
        self.set_masters(vec![new.clone()]);
        self.remplacer_depot(neuf);
        Ok(())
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
mod tests {
    use ruche_reprise::essai::Systemd;
    use ruche_state::Options;

    use super::*;

    struct Env {
        dir: tempfile::TempDir,
        state: Arc<StateNode>,
        ring: Arc<Keyring>,
        shares: Vec<String>,
        systemd: Systemd,
    }

    fn ns(s: &str) -> NamespacePath {
        s.parse().unwrap()
    }

    impl Env {
        async fn new() -> Env {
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
        fn restarted(&self) -> Arc<Keyring> {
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

        fn on_disk(&self, needle: &[u8]) -> bool {
            let b = std::fs::read(self.dir.path().join("state/raft.redb")).unwrap();
            b.windows(needle.len()).any(|w| w == needle)
        }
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
