//! Copies de bout en bout, relues par le vrai `restic`.

mod echange;
mod essai;
mod etat;
mod horaire;
mod loin;
mod machines;
mod menage;
mod nas;
mod pertes;
mod projet;
mod relecture;
mod restaurer;
mod reste;
mod s3;
mod serveur;

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use ruche_api::FileTrail;
use ruche_api::{Disques, Sauvegardes, Sealer};
use ruche_coffre::Instantane;
use ruche_config::{Kind, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_state::{Command, Local};
use serde_json::{Value, json};

use super::etat::{Essai, Suivi, Suivis};
use super::hote::{Export, Garde, Hote, Volumes};
use super::machine::{Ici, Reglages};
use super::mesure::{Mesureur, Sonde, mesurer};
use super::nfs::{self, Distant};
use super::processus::{
    GENERATION, Lieu, Mission, Nouvelle, Place, Usage, chercher, servir, trame,
};
use super::s3::Attente;
use super::service::{Coffre, Delais, Fait, Lanceur};
use super::{Echec, cle};
use crate::keyring::tests::Env;

/// `ruche __coffre` dans un fil : tout, sauf l'enfermement.
pub fn fil(canal: UnixStream, mut m: Mission, tube: Option<OwnedFd>, prise: Option<UnixStream>) {
    std::thread::spawn(move || {
        let mener = || {
            let s3 = m.disque.distant.as_ref().and_then(Distant::s3).cloned();
            // Pas de vrai montage ici : l'export est un dossier de cette machine.
            if let Some(Distant::Nfs(c)) = &m.disque.distant {
                m.disque.dossier = c.export.clone().into();
                if nfs::repondre(&canal, &m)? {
                    return Ok(());
                }
            }
            if let (Usage::Chercher(machine), None) = (m.usage, &s3) {
                return chercher(&canal, &m, machine);
            }
            if let Usage::Recevoir(_) = m.usage {
                attendre_le_disque(&m.disque.dossier.join(&m.disque.depot));
            }
            let (prise, lieu) = match (s3, prise) {
                (Some(c), Some(p)) => {
                    let a = Attente::preparer(&m, c, p, m.cache.clone())?;
                    (None, Lieu::Attendu(Box::new(a)))
                }
                (_, prise) => (prise, Lieu::Dossier),
            };
            if m.loin.is_none() && matches!(lieu, Lieu::Dossier) {
                m.ouvrir()?;
            }
            let tenu = match m.usage {
                Usage::Recevoir(but) => Some(super::recevoir::avant(&canal, &m, but)?),
                _ => None,
            };
            let place = Place {
                usage: m.usage,
                nom: m.disque.nom.clone(),
                distant: m.disque.distant.is_some(),
                depot: m.disque.dossier.join(&m.disque.depot),
                volumes: m.volumes.clone(),
                tube,
                battement: m.battement,
                coupe: || (),
                loin: prise.map(|p| (p, m.loin.unwrap_or_default())),
                tenu,
                lieu,
            };
            servir(&canal, place)
        };
        if let Err(e) = mener() {
            use std::io::Write;
            let t = trame(&Nouvelle::Echec(e)).unwrap();
            let _ = (&canal).write_all(&t);
        }
        let _ = canal.shutdown(std::net::Shutdown::Both);
    });
}

/// Un dossier `gel` à côté du dépôt : le disque ne répond plus.
pub fn attendre_le_disque(depot: &Path) {
    while depot.with_file_name("gel").exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Un fichier `debranche` à côté du dépôt : le disque rend encore autant de bouts de paquets
/// qu'il le dit, puis plus rien, comme un disque débranché.
pub fn debrancher(depot: &Path, nom: &str) -> std::io::Result<()> {
    let fil = depot.with_file_name("debranche");
    let Ok(reste) = std::fs::read_to_string(&fil) else {
        return Ok(());
    };
    let reste: u32 = reste.trim().parse().unwrap_or(0);
    if reste == 0 {
        return Err(std::io::Error::from_raw_os_error(5));
    }
    if nom.starts_with("data") {
        std::fs::write(&fil, (reste - 1).to_string())?;
    }
    Ok(())
}

/// Un fichier `gel` à côté d'un volume : le disque des données ne répond plus.
pub fn attendre_la_source(volume: &Path) {
    while volume.with_file_name("gel").exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Plus courts que les vrais, mais assez longs pour une machine chargée.
fn delais() -> Delais {
    Delais {
        muet: Duration::from_secs(3),
        muet_arret: Duration::from_secs(1),
        arret: Duration::from_secs(5),
        reste: Duration::from_secs(2),
        export: Duration::from_secs(8),
        reprise: Duration::from_secs(1),
        suite: Duration::from_millis(50),
        suite_fin: Duration::from_secs(8),
        ..Delais::default()
    }
}

/// Une machine en dossiers : les exports sont des commandes d'ici.
#[derive(Default)]
struct Faux {
    volumes: PathBuf,
    prete: AtomicBool,
    marche: Arc<AtomicBool>,
    /// Relancé par quelqu'un d'autre pendant sa copie.
    tetu: AtomicBool,
    /// Premières réponses à « tourne-t-il ? » ; `marche` ensuite.
    reponses: Mutex<VecDeque<bool>>,
    /// Arrêts et relances, dans l'ordre.
    arrets: Arc<Mutex<Vec<&'static str>>>,
    /// Dossier créé une fois le service arrêté.
    gele: Mutex<Option<PathBuf>>,
    /// Exports lancés.
    exports: AtomicUsize,
    /// Place libre annoncée ; 0 : beaucoup.
    libre: AtomicU64,
    /// Taille du disque ; 0 : inconnue.
    taille: AtomicU64,
    /// Mémoire disponible, sur 1000 ; 0 : inconnue.
    memoire: AtomicU64,
    /// Instances lancées à part.
    a_part: AtomicUsize,
    /// Aucune image ne s'obtient.
    sans_image: AtomicBool,
    /// Projets lancés à part.
    ensembles: Mutex<projet::Ensembles>,
    /// Fichier sans lequel `v` ne permet pas d'être prêt.
    exige: Mutex<Option<&'static str>>,
    /// Volumes neufs créés, et le numéro de celui qui échoue.
    neufs: AtomicUsize,
    neufs_rate: AtomicUsize,
    /// Aucune suite de restauration ne commence.
    retenue: AtomicBool,
    /// Pourquoi le service doit rester arrêté.
    bloque: Mutex<Option<String>>,
    /// Ce que fait le service quand il est relancé.
    depart: Depart,
}

impl Faux {
    /// Volumes d'un service, rangés comme les vrais ; sinon, ceux de tous.
    fn volume(&self, s: &str, n: &str) -> PathBuf {
        let sien = ruche_runtime::volume::volume_dir(&self.volumes, s, n);
        match sien.is_dir() {
            true => sien,
            false => self.volumes.join(n),
        }
    }
}

type Action = Box<dyn Fn() + Send>;

#[derive(Default, Clone)]
struct Depart(Arc<Mutex<Option<Action>>>);

impl std::fmt::Debug for Depart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Depart")
    }
}

#[derive(Debug)]
struct Relance(Arc<Mutex<Vec<&'static str>>>, Arc<AtomicBool>, Depart);

impl Drop for Relance {
    fn drop(&mut self) {
        self.1.store(true, SeqCst);
        self.0.lock().unwrap().push("relancé");
        if let Some(f) = &*self.2.0.lock().unwrap() {
            f();
        }
    }
}

impl Hote for Arc<Faux> {
    fn volumes<'a>(
        &'a self,
        s: &'a ServiceSpec,
        noms: Vec<String>,
    ) -> BoxFuture<'a, Result<Volumes, Echec>> {
        let qui = format!("{}/{}", s.namespace, s.name);
        let noms = noms.into_iter();
        let tous = noms.map(|n| (n.clone(), self.volume(&qui, &n)));
        let dossiers = tous.filter(|(_, p)| p.is_dir()).collect();
        Box::pin(async move {
            Ok(Volumes {
                dossiers,
                base_uid: 0,
            })
        })
    }

    fn prete(&self, ns: &NamespacePath, service: &Name) -> Option<String> {
        let v = self.volume(&format!("{ns}/{service}"), "v");
        let exige = *self.exige.lock().unwrap();
        let bon = exige.is_none_or(|f| v.join(f).exists());
        (bon && self.prete.load(SeqCst)).then(|| "instance-1".into())
    }

    fn en_marche(&self, _: &NamespacePath, _: &Name) -> bool {
        let prevue = self.reponses.lock().unwrap().pop_front();
        prevue.unwrap_or_else(|| self.marche.load(SeqCst))
    }

    fn exporter(&self, _: &str, commande: &[String], sortie: OwnedFd) -> Result<Export, String> {
        self.exports.fetch_add(1, SeqCst);
        let enfant = tokio::process::Command::new(&commande[0])
            .args(&commande[1..])
            .stdout(Stdio::from(sortie))
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(Box::pin(async move {
            let o = enfant.wait_with_output().await.map_err(|e| e.to_string())?;
            let code = o.status.code().unwrap_or(137);
            Ok((code, String::from_utf8_lossy(&o.stderr).into_owned()))
        }))
    }

    fn arreter<'a>(&'a self, _: &'a ServiceSpec) -> BoxFuture<'a, Result<Garde, Echec>> {
        self.arrets.lock().unwrap().push("arrêté");
        self.marche.store(self.tetu.load(SeqCst), SeqCst);
        if let Some(d) = self.gele.lock().unwrap().take() {
            std::fs::create_dir(d).unwrap();
        }
        let relance = Relance(
            self.arrets.clone(),
            self.marche.clone(),
            self.depart.clone(),
        );
        Box::pin(async { Ok(Box::new(relance) as Garde) })
    }

    fn racine(&self) -> PathBuf {
        self.volumes.clone()
    }

    fn lance(&self) -> bool {
        true
    }

    fn instances(&self, _: &NamespacePath, _: &Name) -> Vec<String> {
        vec![]
    }

    fn bloquer(&self, _: &ObjectKey, raison: Option<String>) {
        *self.bloque.lock().unwrap() = raison;
    }

    fn neufs<'a>(
        &'a self,
        _: &'a ServiceSpec,
        noms: Vec<String>,
        vers: &'a Path,
    ) -> BoxFuture<'a, Result<Volumes, Echec>> {
        if self.neufs.fetch_add(1, SeqCst) + 1 == self.neufs_rate.load(SeqCst) {
            return Box::pin(async { Err(Echec::new("R1727", "plus de place")) });
        }
        let dossiers = noms.into_iter().map(|n| {
            let d = vers.join(&n);
            std::fs::create_dir_all(&d).unwrap();
            (n, d)
        });
        let dossiers = dossiers.collect();
        Box::pin(async move {
            Ok(Volumes {
                dossiers,
                base_uid: 0,
            })
        })
    }

    fn ateliers<'a>(
        &'a self,
        _: &'a ServiceSpec,
        volumes: Vec<super::hote::Atelier>,
    ) -> BoxFuture<'a, Result<u32, Echec>> {
        if self.retenue.load(SeqCst) {
            return Box::pin(async { Err(Echec::new("R1728", "suite retenue")) });
        }
        for a in volumes {
            assert!(a.volume.is_dir());
            std::fs::create_dir_all(a.atelier).unwrap();
        }
        Box::pin(async { Ok(0) })
    }

    fn libre(&self) -> Result<u64, Echec> {
        Ok(match self.libre.load(SeqCst) {
            0 => u64::MAX,
            n => n,
        })
    }

    fn disque(&self) -> Option<(u64, u64)> {
        let taille = self.taille.load(SeqCst);
        (taille > 0).then(|| (self.libre().unwrap(), taille))
    }

    fn memoire(&self) -> Option<(u64, u64)> {
        let libre = self.memoire.load(SeqCst);
        (libre > 0).then_some((libre << 30, 1000 << 30))
    }

    fn occupe<'a>(&'a self, _: &'a ServiceSpec, _: Vec<String>) -> BoxFuture<'a, u64> {
        Box::pin(async { 0 })
    }

    fn epoque(&self, _: &ServiceSpec, _: &[String]) -> Result<(), Echec> {
        Ok(())
    }

    fn a_part<'a>(
        &'a self,
        _: &'a ServiceSpec,
        volumes: Volumes,
        _: bool,
    ) -> BoxFuture<'a, Result<Box<dyn super::banc::Banc>, Echec>> {
        self.a_part.fetch_add(1, SeqCst);
        let v = volumes.dossiers[0].1.clone();
        if self.sans_image.load(SeqCst) {
            return Box::pin(async { Err(super::banc::sans_image("R0838")) });
        }
        Box::pin(async move { Ok(Box::new(restaurer::FauxBanc(v)) as _) })
    }

    fn ensemble<'a>(
        &'a self,
        projet: &'a NamespacePath,
        services: Vec<(ServiceSpec, Volumes)>,
    ) -> BoxFuture<'a, Result<Vec<super::banc::Releve>, Echec>> {
        if self.sans_image.load(SeqCst) {
            return Box::pin(async { Err(super::banc::sans_image("R0838")) });
        }
        Box::pin(projet::ensemble(self, projet, services))
    }
}

/// Un trousseau ouvert, un disque monté (un tmpfs : pas le disque de `/`) et un
/// volume `v` avec un fichier.
struct Essais {
    env: Env,
    coffre: Arc<Coffre>,
    hote: Arc<Faux>,
    local: Arc<Local>,
    audit: Arc<FileTrail>,
    disque: tempfile::TempDir,
}

fn cle_de(service: &str) -> ObjectKey {
    ObjectKey {
        kind: Kind::Service,
        namespace: "m".parse().unwrap(),
        name: service.parse().unwrap(),
    }
}

fn reglages() -> Reglages {
    Reglages {
        https: "0.0.0.0:443".into(),
        http: "0.0.0.0:80".into(),
        miroirs: vec![],
        acme_annuaire: "https://exemple.org/annuaire".into(),
        acme_contact: None,
        acme_racine: None,
        cgroup: "/sys/fs/cgroup/ruche".into(),
        admin: "30005".into(),
    }
}

/// Ce que la machine de test garde hors de l'état.
fn ici(env: &Env, local: &Arc<Local>, audit: &Arc<FileTrail>) -> Ici {
    let d = env.dir.path();
    let images = crate::driver::Paths::under(d).images;
    Ici {
        data: d.to_owned(),
        local: local.clone(),
        images: ruche_image::ImageStore::open(images).unwrap(),
        audit: audit.clone(),
        reglages: reglages(),
        acme_racine: Some(d.join("racine.pem")),
    }
}

impl Essais {
    async fn new() -> Essais {
        let env = Env::new().await;
        let disque = tempfile::tempdir_in("/dev/shm").unwrap();
        let hote = Arc::new(Faux {
            volumes: env.dir.path().join("volumes"),
            prete: true.into(),
            marche: Arc::new(true.into()),
            ..Faux::default()
        });
        std::fs::create_dir_all(hote.volumes.join("v")).unwrap();
        std::fs::write(hote.volumes.join("v/page"), "bonjour").unwrap();
        let local = Local::ouvrir(env.dir.path(), &env.state.read()).unwrap();
        let local = Arc::new(local);
        let journal = env.dir.path().join("audit.log");
        let audit = FileTrail::open(&journal, env.state.clone(), local.clone());
        let audit = audit.await.unwrap();
        std::fs::write(env.dir.path().join("racine.pem"), "PEM").unwrap();
        let coffre = Coffre::new(
            env.state.clone(),
            env.ring.clone(),
            ici(&env, &local, &audit),
            Box::new(hote.clone()),
            Lanceur::Fil,
            delais(),
        );
        let e = Essais {
            env,
            coffre,
            hote,
            local,
            audit,
            disque,
        };
        e.declarer_disque("coffre", e.disque.path()).await;
        e
    }

    /// Un autre coffre, sur le même état et la même machine.
    fn avec(&self, ici: Ici, ring: Arc<crate::keyring::Keyring>) -> Arc<Coffre> {
        Coffre::new(
            self.env.state.clone(),
            ring,
            ici,
            Box::new(self.hote.clone()),
            Lanceur::Fil,
            delais(),
        )
    }

    async fn poser(&self, toml: &str) {
        let o = ruche_config::load(Path::new("x.toml"), toml);
        let put = Command::Put(Box::new(o.unwrap().object));
        self.env.state.write(put).await.unwrap();
    }

    /// Comme `ruche delete`, ou comme `ruche apply --ensemble --retirer`.
    async fn supprimer(&self, service: &str, ensemble: bool) {
        let cle = cle_de(service);
        let attendu = self.env.state.read().revision();
        let ordre = match ensemble {
            false => Command::Delete(cle),
            true => Command::Lot {
                attendu,
                objets: vec![],
                retires: vec![cle],
                blobs: vec![],
            },
        };
        let fait = self.env.state.write(ordre).await.unwrap();
        assert!(!matches!(fait, ruche_state::Applied::Perime { .. }));
    }

    async fn declarer_disque(&self, nom: &str, dossier: &Path) {
        let dossier = dossier.display();
        self.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"{dossier}\"\nusage = \"sauvegarde\"\n",
        ))
        .await;
    }

    /// Déclare un service `m/<nom>` avec le volume `v`.
    async fn service(&self, nom: &str, image: &str, sauvegarde: &str) {
        let zeros = "0".repeat(64);
        self.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"m\"\n[image]\nref = \"{image}@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\nstart_period = \"1s\"\n[volumes.v]\npath = \"/v\"\n{sauvegarde}",
        ))
        .await;
    }

    /// Un service dont l'export est ce script.
    async fn export(&self, nom: &str, script: &str) {
        let export = json!(["/bin/sh", "-c", script]);
        let s = format!("[sauvegarde]\nvers = [\"coffre\"]\nexport = {export}\n");
        self.service(nom, "exemple.org/site", &s).await;
    }

    async fn fichiers(&self, nom: &str, plus: &str) {
        let s = format!("[sauvegarde]\nvers = [\"coffre\"]\n{plus}");
        self.service(nom, "exemple.org/site", &s).await;
    }

    async fn copier(&self, service: &str) -> Result<Instantane, Echec> {
        let faits = self.coffre.copier(&cle_de(service)).await?;
        assert_eq!(faits.len(), 1);
        faits.into_iter().next().unwrap().resultat
    }

    fn depot(&self) -> PathBuf {
        self.disque.path().join("machine-1-1")
    }

    fn restic(&self, depot: &Path, mot: &str, args: &[&str]) -> Vec<u8> {
        let o = std::process::Command::new("restic")
            .args(["--no-cache", "-r"])
            .arg(depot)
            .args(args)
            .env("RESTIC_PASSWORD", mot)
            .output()
            .expect("le programme `restic` doit être installé (apt install restic)");
        let dit = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.success(), "restic {args:?} : {dit}");
        o.stdout
    }

    async fn mot(&self) -> String {
        let mot = cle::tests::mot_de_passe(&self.env.ring, 1).await;
        mot.unwrap().to_string()
    }

    /// Vérifie le dépôt avec restic, et rend les instantanés.
    async fn relire(&self) -> Vec<Value> {
        let mot = self.mot().await;
        self.restic(&self.depot(), &mot, &["check", "--read-data"]);
        let j = self.restic(&self.depot(), &mot, &["snapshots", "--json"]);
        serde_json::from_slice(&j).unwrap()
    }

    fn essai(&self, service: &str) -> Suivi {
        let table = self.coffre.suivis().lire();
        table[&format!("m/{service}")]["coffre"].clone()
    }
}

fn vide(d: &Path) -> bool {
    std::fs::read_dir(d).unwrap().next().is_none()
}

fn code<T: std::fmt::Debug>(r: Result<T, Echec>) -> String {
    r.unwrap_err().code
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_are_copied_and_the_result_is_kept() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let i = e.copier("site").await.unwrap();
    assert!(i.complet && i.alertes.is_empty(), "{i:?}");
    assert_eq!((i.service.as_str(), i.octets), ("m/site", 7));
    assert_eq!(e.relire().await.len(), 1);
    let mot = e.mot().await;
    let lu = e.restic(&e.depot(), &mot, &["dump", "latest", "/v/page"]);
    assert_eq!(lu, b"bonjour");
    let s = e.essai("site");
    let Essai::Faite(c) = &s.essai else {
        panic!("{s:?}")
    };
    assert_eq!(Some(c), s.bonne.as_ref());
    assert_eq!(c.instantane, i.id.to_string());
    // Le mot de passe n'est écrit nulle part, ni ici ni sur le disque.
    assert!(!e.env.on_disk(mot.as_bytes()));
    let cle = std::fs::read(e.depot().join(cle::FICHIER)).unwrap();
    assert_eq!(cle, cle::acces(&e.env.ring, 1).await.unwrap().fichier);
    let g = std::fs::read(e.depot().join(GENERATION)).unwrap();
    assert_eq!(g, b"0\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stderr_never_enters_the_copy() {
    let e = Essais::new().await;
    e.export("base", "echo ligne1; echo ATTENTION >&2; echo ligne2")
        .await;
    let i = e.copier("base").await.unwrap();
    assert_eq!(i.chemins, ["/export"]);
    e.relire().await;
    let lu = e.restic(&e.depot(), &e.mot().await, &["dump", "latest", "/export"]);
    assert_eq!(String::from_utf8_lossy(&lu), "ligne1\nligne2\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_export_leaves_no_copy() {
    let e = Essais::new().await;
    e.export("base", "echo bon").await;
    let bonne = e.copier("base").await.unwrap();
    e.export(
        "base",
        "head -c 1000000 /dev/zero; echo 'pas de base' >&2; exit 1",
    )
    .await;
    let r = e.copier("base").await.unwrap_err();
    assert_eq!(r.code, "R1722");
    assert!(r.texte.contains("code 1"), "{r}");
    assert_eq!(r.detail.as_deref(), Some("pas de base"));
    assert_eq!(e.relire().await.len(), 1, "la bonne copie seulement");
    let s = e.essai("base");
    assert!(
        matches!(&s.essai, Essai::Manquee(_, x) if x.texte == r.texte),
        "{s:?}"
    );
    assert_eq!(s.bonne.unwrap().instantane, bonne.id.to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_killed_with_its_instance_leaves_no_copy() {
    let e = Essais::new().await;
    e.export("base", "head -c 1000000 /dev/zero; kill -9 $$")
        .await;
    let r = e.copier("base").await.unwrap_err();
    assert!(r.texte.contains("code 137"), "{r}");
    assert_eq!(r.code, "R1722");
    assert!(e.relire().await.is_empty());
}

/// Sinon la copie attendrait pour toujours une fin de tube.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_that_leaves_a_program_behind_is_not_a_copy() {
    let e = Essais::new().await;
    e.export("base", "echo debut; sleep 30 2>/dev/null & exit 0")
        .await;
    let r = e.copier("base").await.unwrap_err();
    assert!(r.texte.contains("tient encore sa sortie"), "{r}");
    assert!(e.relire().await.is_empty());
}

/// Un export vide est une erreur de commande, pas une base vide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_export_is_not_a_copy() {
    let e = Essais::new().await;
    e.export("base", "echo rien >&2").await;
    let r = e.copier("base").await.unwrap_err();
    assert_eq!(r.code, "R1722", "{r}");
    assert!(r.texte.contains("n'a rien écrit"), "{r}");
    assert!(e.relire().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_that_runs_during_its_stopped_copy_is_not_copied() {
    let e = Essais::new().await;
    e.hote.tetu.store(true, SeqCst);
    e.fichiers("site", "arret = true\n").await;
    let r = e.copier("site").await.unwrap_err();
    assert_eq!(r.code, "R1723");
    assert!(r.texte.contains("a tourné pendant sa copie"), "{r}");
    assert!(e.relire().await.is_empty(), "rien n'est gardé");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_started_during_its_copy_is_reported() {
    let e = Essais::new().await;
    let s = "[sauvegarde]\nvers = [\"coffre\"]\n";
    e.service("base", "exemple.org/postgres", s).await;
    e.hote.reponses.lock().unwrap().push_back(false);
    let i = e.copier("base").await.unwrap();
    assert!(i.alertes[0].contains("export"), "{i:?}");
    assert_eq!(e.essai("base").bonne, None);
}

/// Le disque se fige : à l'ouverture, en pleine copie, ou à la clôture. Le
/// service arrêté repart, et la copie suivante passe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frozen_disk_is_given_up_and_the_service_restarts() {
    let e = Essais::new().await;
    e.fichiers("site", "arret = true\n").await;
    e.copier("site").await.unwrap();
    let gel = e.disque.path().join("gel");
    std::fs::create_dir(&gel).unwrap();
    let debut = Instant::now();
    let r = e.copier("site").await.unwrap_err();
    assert_eq!(r.code, "R1720");
    assert!(r.texte.contains("ne répond plus depuis 1 s"), "{r}");
    assert!(debut.elapsed() < Duration::from_secs(5), "{debut:?}");

    // Pendant l'export. Un autre service attend son tour, puis échoue de même.
    std::fs::remove_dir(&gel).unwrap();
    let script = format!("mkdir {}; head -c 40000000 /dev/urandom", gel.display());
    e.export("base", &script).await;
    let (base, site) = tokio::join!(e.copier("base"), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        e.copier("site").await
    });
    let r = base.unwrap_err();
    assert!(r.texte.contains("ne répond plus depuis 3 s"), "{r}");
    assert_eq!(code(site), "R1720");
    std::fs::remove_dir(&gel).unwrap();
    // Figé une fois le service arrêté.
    std::fs::write(e.hote.volumes.join("v/neuf"), "neuf").unwrap();
    *e.hote.gele.lock().unwrap() = Some(gel.clone());
    assert_eq!(code(e.copier("site").await), "R1720");
    let cycle = ["arrêté", "relancé"];
    assert_eq!(*e.hote.arrets.lock().unwrap(), cycle.repeat(2));
    std::fs::remove_dir(&gel).unwrap();
    e.copier("site").await.unwrap();
    assert_eq!(e.relire().await.len(), 2);
}

/// Le disque des données se fige, pas celui des copies : le service ne reste pas
/// arrêté sans fin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frozen_source_does_not_keep_the_service_stopped() {
    let e = Essais::new().await;
    e.fichiers("site", "arret = true\n").await;
    let gel = e.hote.volumes.join("gel");
    std::fs::write(&gel, "").unwrap();
    let copie = tokio::time::timeout(Duration::from_secs(20), e.copier("site"));
    let r = copie.await.expect("arrêté sans fin").unwrap_err();
    assert_eq!(r.code, "R1723");
    assert!(r.texte.contains("arrêté depuis 5 s"), "{r}");
    assert_eq!(*e.hote.arrets.lock().unwrap(), ["arrêté", "relancé"]);
    std::fs::remove_file(&gel).unwrap();
    e.copier("site").await.unwrap();
    assert_eq!(e.relire().await.len(), 1);
}

/// Son temps d'arrêt vaut pour tous ses disques ensemble.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_time_is_shared_by_all_disks() {
    let e = Essais::new().await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    let s = "[sauvegarde]\nvers = [\"coffre\", \"usb\"]\narret = true\n";
    e.service("site", "exemple.org/site", s).await;
    std::fs::write(e.hote.volumes.join("gel"), "").unwrap();
    let site = cle_de("site");
    let copie = tokio::time::timeout(Duration::from_secs(20), e.coffre.copier(&site));
    let faits = copie.await.expect("arrêté sans fin").unwrap();
    std::fs::remove_file(e.hote.volumes.join("gel")).unwrap();
    let textes = faits.iter().map(|f| f.resultat.clone().unwrap_err().texte);
    let textes: Vec<String> = textes.collect();
    assert!(textes[0].contains("arrêté depuis 5 s"), "{textes:?}");
    assert!(textes[1].contains("a déjà été arrêté 5 s"), "{textes:?}");
    assert_eq!(*e.hote.arrets.lock().unwrap(), ["arrêté", "relancé"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endless_export_is_stopped() {
    let e = Essais::new().await;
    // Il écrit : le disque avance, seule la durée totale le borne.
    e.export("base", "while :; do echo x; sleep 0.1; done")
        .await;
    let r = e.copier("base").await.unwrap_err();
    assert_eq!(r.code, "R1722");
    assert!(r.texte.contains("durait depuis 8 s"), "{r}");
}

/// Un enfant qui écrit toujours ne repousse pas l'échéance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chatty_program_left_behind_does_not_hold_the_disk() {
    let e = Essais::new().await;
    let script = "(for i in $(seq 200); do echo x; sleep 0.1; done) 2>/dev/null & exit 0";
    e.export("base", script).await;
    let debut = Instant::now();
    let r = e.copier("base").await.unwrap_err();
    assert_eq!(r.code, "R1722");
    assert!(r.texte.contains("tient encore sa sortie"), "{r}");
    assert!(debut.elapsed() < Duration::from_secs(8), "{debut:?}");
    assert!(e.relire().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_changed_during_their_copy_are_counted() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let mut i = e.copier("site").await.unwrap();
    i.changes = 3;
    e.coffre.suivis().finit("m/site", "coffre", &Ok(i.clone()));
    let Essai::Faite(c) = e.essai("site").essai else {
        panic!("faite")
    };
    assert_eq!(c.changes, 3);
    let fait = Fait {
        service: "m/site".into(),
        disque: "coffre".into(),
        resultat: Ok(i),
        infos: vec![],
    };
    assert_eq!(fait.json()["changes"], 3);
}

/// Un export n'a pas de volume à comparer : les données de Ruche en tiennent lieu.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_to_the_data_disk_needs_a_yes() {
    let e = Essais::new().await;
    let donnees = tempfile::tempdir_in("/dev/shm").unwrap();
    let mut ici = ici(&e.env, &e.local, &e.audit);
    ici.data = donnees.path().to_owned();
    let coffre = e.avec(ici, e.env.ring.clone());
    e.export("base", "echo bon").await;
    let faits = coffre.copier(&cle_de("base")).await.unwrap();
    assert_eq!(code(faits[0].resultat.clone()), "R1721");
    assert!(vide(e.disque.path()));
}

/// Ce qu'une commande dit, ou le nom d'un fichier, n'est montré qu'à celui qui
/// lance la copie.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_words_are_shown_but_never_kept() {
    let e = Essais::new().await;
    e.export("base", "echo mdp=tres-prive >&2; exit 7").await;
    e.fichiers("site", "dossiers = [\"v/tres-prive\"]\n").await;
    for (service, garde) in [("base", "code 7"), ("site", "dossier")] {
        let faits = Sauvegardes::copier(&*e.coffre, &cle_de(service)).await;
        assert!(faits[0].to_string().contains("tres-prive"), "{faits:?}");
        let Essai::Manquee(_, r) = e.essai(service).essai else {
            panic!("manquée")
        };
        assert!(r.to_string().contains(garde), "{r}");
    }
    let local = e.local.lire("coffre/copies").unwrap().unwrap();
    let local = String::from_utf8(local).unwrap();
    assert!(!local.contains("tres-prive"), "{local}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_needs_a_ready_instance() {
    let e = Essais::new().await;
    e.hote.prete.store(false, SeqCst);
    e.export("base", "echo bon").await;
    assert_eq!(code(e.copier("base").await), "R1722");
    assert!(vide(e.disque.path()));
}

/// Un long `[demarrage]` n'est pas une panne : les volumes rendus restent.
#[tokio::test]
async fn a_restored_service_gets_the_time_of_its_start_probe() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let mut s = e.coffre.service(&cle_de("site")).unwrap();
    let c = Coffre::new(
        e.env.state.clone(),
        e.env.ring.clone(),
        ici(&e.env, &e.local, &e.audit),
        Box::new(e.hote.clone()),
        Lanceur::Fil,
        Delais {
            reprise: Duration::from_millis(20),
            regard: Duration::from_millis(5),
            ..delais()
        },
    );
    s.probe_timing.start_period = Duration::ZERO;
    e.hote.prete.store(false, SeqCst);
    assert!(c.repart(&s).await.unwrap_err().contains("pas prêt"));
    s.start = Some(ruche_config::StartProbe {
        probe: s.probe.clone(),
        timeout: Duration::from_secs(1),
        max: Duration::from_secs(60),
    });
    let bientot = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        e.hote.prete.store(true, SeqCst);
    };
    assert_eq!(tokio::join!(c.repart(&s), bientot).0, Ok(true));
}

/// Un export muet attend sans limite, mais s'arrête quand on le demande.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_export_stops_with_the_service_or_ruche() {
    for supprime in [Some(false), Some(true), None] {
        let e = Essais::new().await;
        let pid = e.env.dir.path().join("pid");
        let script = format!("echo $$ > {}; exec sleep 600", pid.display());
        e.export("base", &script).await;
        let (coffre, cle) = (e.coffre.clone(), cle_de("base"));
        let copie = tokio::spawn(async move { coffre.copier(&cle).await });
        attendre(|| std::fs::read_to_string(&pid).is_ok_and(|p| p.ends_with('\n'))).await;
        assert!(matches!(e.essai("base").essai, Essai::EnCours(_)));
        if let Some(ensemble) = supprime {
            e.supprimer("base", ensemble).await;
        } else {
            e.coffre.arreter().await;
            assert_eq!(
                code(e.copier("base").await),
                "R1725",
                "plus de copie ensuite"
            );
        }
        let faits = copie.await.unwrap().unwrap();
        assert_eq!(code(faits[0].resultat.clone()), "R1725");
        let pid = std::fs::read_to_string(&pid).unwrap();
        let proc = format!("/proc/{}/cmdline", pid.trim());
        attendre(|| std::fs::read(&proc).unwrap_or_default().is_empty()).await;
    }
}

async fn attendre(f: impl Fn() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("rien au bout de 10 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_copies_of_one_disk_wait_in_line() {
    let e = Essais::new().await;
    let jeton = e.env.dir.path().join("jeton");
    // Échoue si une autre copie tourne en même temps.
    let script = format!(
        "mkdir {0} || exit 1; sleep 0.3; rmdir {0}; echo ok",
        jeton.display()
    );
    e.export("a", &script).await;
    e.export("b", &script).await;
    let (a, b, c) = tokio::join!(e.copier("a"), e.copier("b"), e.copier("a"));
    for r in [a, b, c] {
        r.unwrap();
    }
    assert_eq!(e.relire().await.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_mode_restarts_even_if_the_copy_fails() {
    let e = Essais::new().await;
    e.fichiers("site", "arret = true\n").await;
    e.copier("site").await.unwrap();
    let cycle = ["arrêté", "relancé"];
    assert_eq!(*e.hote.arrets.lock().unwrap(), cycle);
    // Dossier demandé mais absent : la copie échoue une fois le service arrêté.
    e.fichiers("site", "arret = true\ndossiers = [\"v/absent\"]\n")
        .await;
    assert_eq!(code(e.copier("site").await), "R1723");
    assert_eq!(*e.hote.arrets.lock().unwrap(), cycle.repeat(2));
    // Mauvais disque : le service n'est même pas arrêté.
    std::fs::rename(e.depot(), e.disque.path().join("ailleurs")).unwrap();
    assert_eq!(code(e.copier("site").await), "R1703");
    assert_eq!(e.hote.arrets.lock().unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_without_export_is_reported() {
    let e = Essais::new().await;
    let s = "[sauvegarde]\nvers = [\"coffre\"]\n";
    for image in [
        "docker.io/library/postgres",
        "exemple.org/mysql",
        "a.org/x/mariadb",
    ] {
        e.service("base", image, s).await;
        let i = e.copier("base").await.unwrap();
        assert!(i.alertes[0].contains("export"), "{image} : {i:?}");
        assert_eq!(e.essai("base").bonne, None, "jamais présentée comme bonne");
    }
    e.hote.marche.store(false, SeqCst);
    let i = e.copier("base").await.unwrap();
    assert!(i.alertes.is_empty(), "arrêtée, elle n'écrit plus : {i:?}");
    assert!(e.essai("base").bonne.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_goes_before_files() {
    let e = Essais::new().await;
    e.fichiers("appli", "").await;
    e.export("zbase", "echo x").await;
    // Sans `[sauvegarde]` ni disque par défaut : pas copié.
    e.service("autre", "exemple.org/site", "").await;
    // Copiée par ses fichiers : une base quand même.
    let s = "[sauvegarde]\nvers = [\"coffre\"]\n";
    e.service("ybase", "docker.io/library/postgres", s).await;
    let noms: Vec<_> = e
        .coffre
        .a_copier(None)
        .into_iter()
        .map(|k| k.name)
        .collect();
    assert_eq!(
        noms.iter().map(Name::as_str).collect::<Vec<_>>(),
        ["ybase", "zbase", "appli"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_disk_gets_its_new_key_file_later() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let avant = std::fs::read(e.depot().join(cle::FICHIER)).unwrap();
    let ailleurs = e.disque.path().with_extension("debranche");
    std::fs::rename(e.disque.path(), &ailleurs).unwrap();
    assert_eq!(code(e.copier("site").await), "R1720");

    let parts = e.env.ring.rekey_begin(&e.env.shares[..2]).unwrap();
    assert_eq!(e.env.ring.rekey_confirm(&parts[..2]).await, Ok(true));
    assert_eq!(code(e.copier("site").await), "R1720");
    std::fs::rename(&ailleurs, e.disque.path()).unwrap();
    assert_eq!(std::fs::read(e.depot().join(cle::FICHIER)).unwrap(), avant);
    e.copier("site").await.unwrap();
    let apres = std::fs::read(e.depot().join(cle::FICHIER)).unwrap();
    assert_ne!(apres, avant);
    let nouvelles = crate::keyring::parse(&parts[1..]).unwrap();
    let (_, mot) = cle::depuis_parts(&nouvelles, &apres).unwrap();
    assert_eq!(*mot, *e.mot().await);
    assert_eq!(e.relire().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_mount_point_is_refused() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let ailleurs = e.disque.path().join("ailleurs");
    std::fs::rename(e.depot(), &ailleurs).unwrap();
    let r = e.copier("site").await.unwrap_err();
    assert_eq!(r.to_string(), "R1703 : ce n'est pas le disque « coffre »");
    assert!(!e.depot().exists());
    // Un disque de remplacement, confirmé, repart de zéro.
    std::fs::remove_dir_all(&ailleurs).unwrap();
    let accepter = async |nom: &str| e.coffre.accepter(&nom.parse().unwrap()).await.unwrap();
    assert!(accepter("coffre").await.is_some());
    assert!(accepter("autre").await.is_none());
    e.copier("site").await.unwrap();
    assert_eq!(e.relire().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_repository_is_refused() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let bon = e.disque.path().join("bon");
    std::fs::rename(e.depot(), &bon).unwrap();
    for mot in ["d'un autre".to_owned(), e.mot().await] {
        std::fs::create_dir(e.depot()).unwrap();
        let s = Arc::new(ruche_coffre::Dossier::ouvrir(&e.depot()).unwrap());
        drop(ruche_coffre::Depot::creer(s, &mot).unwrap());
        assert_eq!(code(e.copier("site").await), "R1703");
        assert!(!e.depot().join(cle::FICHIER).exists(), "rien d'écrit");
        assert!(!e.depot().join(GENERATION).exists());
        std::fs::remove_dir_all(e.depot()).unwrap();
    }
    std::fs::rename(&bon, e.depot()).unwrap();
    e.copier("site").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_on_the_system_disk_needs_a_yes() {
    let e = Essais::new().await;
    let d = tempfile::tempdir().unwrap();
    e.declarer_disque("coffre", d.path()).await;
    e.fichiers("site", "").await;
    assert_eq!(code(e.copier("site").await), "R1721");
    assert!(vide(d.path()));
    e.coffre.accepter(&"coffre".parse().unwrap()).await.unwrap();
    e.copier("site").await.unwrap();
    // L'accord n'a servi qu'une fois.
    std::fs::remove_dir_all(d.path().join("machine-1-1")).unwrap();
    assert_eq!(code(e.copier("site").await), "R1703");
}

/// Accepter un disque déjà en service, pour l'ouvrir aux autres machines, ne laisse pas
/// les copies d'ici partir sur le disque du système une fois ce disque débranché.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_disk_is_still_missed_once_unplugged() {
    let e = Essais::new().await;
    let (disque, systeme) = (
        tempfile::tempdir_in("/dev/shm").unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let montage = systeme.path().join("mnt");
    let vers = |cible: &Path| {
        let _ = std::fs::remove_file(&montage);
        std::os::unix::fs::symlink(cible, &montage).unwrap();
    };
    for d in [disque.path(), systeme.path()] {
        std::fs::create_dir(d.join("copies")).unwrap();
    }
    vers(disque.path());
    e.declarer_disque("coffre", &montage.join("copies")).await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let dit = e.coffre.accepter(&"coffre".parse().unwrap()).await;
    assert_eq!(dit.unwrap().unwrap()["systeme"], false);
    vers(systeme.path());
    assert_eq!(code(e.copier("site").await), "R1721");
    assert!(vide(&systeme.path().join("copies")));
    vers(disque.path());
    e.copier("site").await.unwrap();
    assert!(vide(&systeme.path().join("copies")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_restored_elsewhere_are_not_written() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    std::fs::write(e.depot().join(GENERATION), "3\n").unwrap();
    assert_eq!(code(e.copier("site").await), "R1713");
    let g = Command::PutBlob {
        key: "coffre/generation".into(),
        value: b"4".to_vec(),
    };
    e.env.state.write(g).await.unwrap();
    e.copier("site").await.unwrap();
    assert_eq!(std::fs::read(e.depot().join(GENERATION)).unwrap(), b"4\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renewed_key_starts_a_new_repository() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let ancien = e.mot().await;
    assert_eq!(e.coffre.renouveler().await.unwrap(), "machine-1-2");
    assert_ne!(e.mot().await, ancien);
    // Le neuf ne se crée que sur le disque qui porte l'ancien.
    let ailleurs = e.disque.path().join("ailleurs");
    std::fs::rename(e.depot(), &ailleurs).unwrap();
    assert_eq!(code(e.copier("site").await), "R1703");
    std::fs::rename(&ailleurs, e.depot()).unwrap();
    e.copier("site").await.unwrap();
    let neuf = e.disque.path().join("machine-1-2");
    e.restic(&neuf, &e.mot().await, &["check", "--read-data"]);
    // L'ancien se lit encore, avec son propre `ruche.cle`.
    let cle = std::fs::read(e.depot().join(cle::FICHIER)).unwrap();
    let parts = crate::keyring::parse(&e.env.shares[..2]).unwrap();
    assert_eq!(*cle::depuis_parts(&parts, &cle).unwrap().1, *ancien);
    e.restic(&e.depot(), &ancien, &["dump", "latest", "/v/page"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_missing_disk_does_not_stop_the_others() {
    let e = Essais::new().await;
    e.declarer_disque("absent", Path::new("/dev/shm/nulle-part"))
        .await;
    let s = "[sauvegarde]\nvers = [\"absent\", \"coffre\"]\n";
    e.service("site", "exemple.org/site", s).await;
    let faits = e.coffre.copier(&cle_de("site")).await.unwrap();
    assert_eq!(code(faits[0].resultat.clone()), "R1720");
    faits[1].resultat.as_ref().unwrap();
    assert_eq!(e.coffre.suivis().lire()["m/site"].len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_service_is_copied_and_missing_volume_is_told() {
    let e = Essais::new().await;
    e.hote.prete.store(false, SeqCst);
    e.hote.marche.store(false, SeqCst);
    e.fichiers("site", "[volumes.jamais]\npath = \"/j\"\n")
        .await;
    let i = e.copier("site").await.unwrap();
    assert!(i.alertes[0].contains("`jamais` absent"), "{i:?}");
    std::fs::remove_dir_all(&e.hote.volumes).unwrap();
    assert_eq!(code(e.copier("site").await), "R1724");
    assert_eq!(code(e.copier("inconnu").await), "R1724");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_ruche_does_not_copy() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let ferme = e.avec(ici(&e.env, &e.local, &e.audit), e.env.restarted());
    let faits = ferme.copier(&cle_de("site")).await.unwrap();
    assert_eq!(code(faits[0].resultat.clone()), "R1400");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_up_survives_a_restart() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let avant = e.coffre.suivis().lire();
    assert_eq!(Suivis::ouvrir(e.local.clone()).lire(), avant);
    e.coffre.suivis().commence("m/site", "coffre");
    let s = Suivis::ouvrir(e.local.clone()).lire()["m/site"]["coffre"].clone();
    assert!(
        matches!(&s.essai, Essai::Manquee(_, e) if e.code == "R1725"),
        "{s:?}"
    );
    assert_eq!(s.bonne, avant["m/site"]["coffre"].bonne);
    // Un service supprimé est oublié à la copie suivante.
    e.fichiers("autre", "").await;
    let ordre = Command::Delete(cle_de("site"));
    e.env.state.write(ordre).await.unwrap();
    e.copier("autre").await.unwrap();
    assert!(!e.coffre.suivis().lire().contains_key("m/site"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_is_flagged_until_the_next_copy() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let donnees = tempfile::tempdir().unwrap();
    let sonde: Sonde =
        Box::new(|c, _| Box::pin(async move { mesurer(&c.dossier, c.depot.as_deref()) }));
    let m = Mesureur::new(e.env.state.clone(), donnees.path().into(), sonde);
    let remarques = async || {
        let nom = "coffre".parse().unwrap();
        let v = Disques::mesurer(&m, &nom).await.unwrap();
        v["disques"][0]["remarques"].to_string()
    };
    assert!(!remarques().await.contains("ruche.cle"));
    let new = e.env.ring.rekey_begin(&e.env.shares[..2]).unwrap();
    assert_eq!(e.env.ring.rekey_confirm(&new[..2]).await, Ok(true));
    assert!(remarques().await.contains("`ruche.cle` pas à jour"));
    e.copier("site").await.unwrap();
    assert!(!remarques().await.contains("ruche.cle"));
}
