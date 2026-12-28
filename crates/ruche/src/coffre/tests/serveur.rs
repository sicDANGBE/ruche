//! Un serveur remonté depuis ses copies, sur des dossiers ordinaires : l'ancien est un
//! [`Essais`], le neuf vient de `ruche install`. Le reste : `tests/coffre.rs`, et
//! `tests/coffre_vm.rs` avec de vrais conteneurs.

use std::collections::BTreeMap;

use ruche_lien::{ClePublique, Identite};
use ruche_state::{Forme, Registre, StateNode, VolumeKey};

use super::restaurer::suite;
use super::*;
use crate::coffre::serveur::{
    Avancement, Contenu, Etape, PAR, Place, Suite, Volumes, cluster_refuse, d_un_cluster, trouver,
};
use crate::keyring::Keyring;

/// Un Ruche installé, encore sans service.
struct Neuf {
    dir: tempfile::TempDir,
    /// Parts données par `ruche install`.
    parts: Vec<String>,
}

/// Le même, démarré.
struct Marche {
    state: Arc<StateNode>,
    ring: Arc<Keyring>,
    local: Arc<Local>,
    hote: Arc<Faux>,
    coffre: Arc<Coffre>,
}

impl Neuf {
    async fn new() -> Neuf {
        let dir = tempfile::tempdir().unwrap();
        let parts = crate::daemon::create(dir.path()).await.unwrap();
        Neuf { dir, parts }
    }

    async fn place(&self) -> Place {
        Place::ouvrir(self.dir.path()).await.unwrap()
    }

    /// Pose l'état de l'ancien, comme la commande.
    async fn poser(&self, e: &Essais, c: &Contenu, perdu: bool) -> Result<Vec<String>, Echec> {
        let p = self.place().await;
        let mut fait = p.poser(c, perdu, "uid:0").await;
        if fait.is_ok() {
            let parts = crate::keyring::parse(&e.env.shares[1..]).unwrap();
            let refusees = p.images(&Lanceur::Fil, &parts, c).await;
            if let Err(x) = refusees {
                fait = Err(x);
            }
        }
        p.fermer().await;
        fait
    }

    async fn demarrer(&self) -> Marche {
        let d = self.dir.path();
        let dossier = d.join("state");
        let state = StateNode::open(&dossier, 1, crate::cluster::options());
        let state = Arc::new(state.await.unwrap());
        if state.en_cluster() {
            state.signer_avec(Arc::new(Identite::ouvrir(d).unwrap()));
        }
        state.wait_applied(Duration::from_secs(30)).await.unwrap();
        let local = Arc::new(Local::ouvrir(d, &state.read()).unwrap());
        let journal = d.join("audit.log");
        let audit = FileTrail::open(&journal, state.clone(), local.clone());
        let audit = audit.await.unwrap();
        let ring = Keyring::new(
            state.clone(),
            d.join("master.check"),
            ruche_reprise::Reserve::aucune().into(),
        );
        let hote = Arc::new(Faux {
            volumes: d.join("volumes"),
            prete: true.into(),
            ..Faux::default()
        });
        std::fs::create_dir_all(&hote.volumes).unwrap();
        let images = crate::driver::Paths::under(d).images;
        let ici = Ici {
            data: d.to_owned(),
            local: local.clone(),
            images: ruche_image::ImageStore::open(images).unwrap(),
            audit,
            reglages: reglages(),
            acme_racine: None,
        };
        let coffre = Coffre::new(
            state.clone(),
            ring.clone(),
            ici,
            Box::new(hote.clone()),
            Lanceur::Fil,
            delais(),
        );
        Marche {
            state,
            ring,
            local,
            hote,
            coffre,
        }
    }
}

impl Marche {
    async fn eteindre(self) {
        let Marche {
            state,
            ring,
            local,
            hote,
            coffre,
        } = self;
        // Tous ceux-ci tiennent l'état.
        drop((ring, local, hote, coffre));
        crate::coffre::serveur::fermer(state).await;
    }

    async fn suite(&self, demande: Value) -> (Value, i32) {
        let mut l = self.coffre.clone().remonter(demande);
        let (v, code) = suite(&mut l).await;
        (v, code.expect("sans question"))
    }

    fn lu(&self, service: &str) -> Option<String> {
        let f = self.hote.volumes.join(format!("m_{service}/v/page"));
        std::fs::read_to_string(f).ok()
    }

    fn arrete(&self, service: &str) -> Option<String> {
        let state = self.state.read();
        let par = state.stopped(&"m".parse().unwrap(), &service.parse().unwrap());
        par.map(ToOwned::to_owned)
    }

    async fn ordre(&self, c: Command) {
        self.state.write(c).await.unwrap();
    }
}

impl Essais {
    /// Un service `m/<nom>`, avec ses propres fichiers, copié.
    async fn garni(&self, nom: &str, texte: &str) {
        self.fichiers(nom, "").await;
        let v = self.hote.volumes.join(format!("m_{nom}/v"));
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("page"), texte).unwrap();
        self.copier(nom).await.unwrap();
    }

    async fn etat_copie(&self) -> Instantane {
        let faits = self.coffre.copier_etat().await.unwrap();
        faits.into_iter().next().unwrap().resultat.unwrap()
    }

    /// La copie, lue avec 2 parts de cet ancien serveur.
    async fn contenu(&self, copie: Option<&str>) -> Contenu {
        let r = self.contenu_avec(&self.env.shares[..2], copie).await;
        r.unwrap()
    }

    async fn contenu_avec(&self, p: &[String], copie: Option<&str>) -> Result<Contenu, Echec> {
        let parts = crate::keyring::parse(p).unwrap();
        let depots = trouver(self.disque.path()).unwrap();
        Contenu::lire(&Lanceur::Fil, &depots[0], &parts, copie).await
    }

    fn generation(&self) -> String {
        std::fs::read_to_string(self.depot().join(GENERATION)).unwrap()
    }
}

fn noms(v: &Value) -> Vec<&str> {
    let v = v.as_array().unwrap().iter();
    v.map(|m| m["service"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_server_gets_everything_back() {
    let e = Essais::new().await;
    Identite::ouvrir(e.env.dir.path()).unwrap();
    e.garni("site", "bonjour").await;
    e.garni("range", "vieux").await;
    let arret = Command::stop(&"m".parse().unwrap(), &"range".parse().unwrap(), "marie");
    e.env.state.write(arret).await.unwrap();
    e.etat_copie().await;
    e.relire().await;

    let neuf = Neuf::new().await;
    let c = e.contenu(None).await;
    assert_eq!(c.copies.len(), 2);
    assert_eq!(
        neuf.poser(&e, &c, false).await.unwrap(),
        Vec::<String>::new()
    );
    let m = neuf.demarrer().await;
    assert_eq!(m.arrete("site").as_deref(), Some(PAR));
    // Verrouillé, rien ne revient.
    assert_eq!(m.suite(Value::Null).await.0["code"], "R1400");
    m.ring.unlock(&e.env.shares[1..]).unwrap();
    let vu = m.coffre.serveur();
    assert_eq!(vu["avancement"]["etape"], "Services", "{vu}");

    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(2)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!(m.lu("range").as_deref(), Some("vieux"));
    assert_eq!(m.arrete("site"), None);
    assert_eq!(m.arrete("range").as_deref(), Some("marie"));
    assert_eq!(v["arretes"], json!(["m/range"]));
    assert_eq!(m.coffre.serveur()["avancement"], Value::Null);
    let id = |d: &Path| Identite::ouvrir(d).unwrap().cle();
    assert_eq!(id(neuf.dir.path()), id(e.env.dir.path()));

    // Il continue les copies, dans le même dépôt.
    let faits = m.coffre.copier(&cle_de("site")).await.unwrap();
    assert!(faits[0].resultat.is_ok(), "{faits:?}");
    assert_eq!(e.relire().await.len(), 4);
    let (r, _) = m.suite(Value::Null).await;
    assert_eq!(r["code"], "R1734", "rien à reprendre : {r}");

    let journal = std::fs::read_to_string(neuf.dir.path().join("audit.log")).unwrap();
    let ou = |t: &str| journal.find(t).unwrap_or_else(|| panic!("{t} : {journal}"));
    assert!(ou("restaurer-machine") < ou("audit-coupe"));
    // Ni part, ni clé, nulle part sur le serveur neuf.
    let mot = e.mot().await;
    for f in ["audit.log", "local.redb", "state/raft.redb"] {
        let b = std::fs::read(neuf.dir.path().join(f)).unwrap();
        let secrets = e.env.shares.iter().chain([&mot]);
        for s in secrets {
            assert!(!b.windows(s.len()).any(|w| w == s.as_bytes()), "{f}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_shares_keep_working_and_new_ones_do_not() {
    let e = Essais::new().await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    let r = e.contenu_avec(&neuf.parts[..2], None).await.unwrap_err();
    assert_eq!(r.code, "R1401");
    assert!(r.texte.contains("celles de l'ancien serveur"), "{r}");
    let c = e.contenu(None).await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    assert!(m.ring.unlock(&neuf.parts[..2]).is_err());
    m.ring.unlock(&e.env.shares[..2]).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_if_the_server_already_runs_a_service() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let c = e.contenu(None).await;
    // Le serveur « neuf » a déjà été remonté, et sert.
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    assert_eq!(m.suite(Value::Null).await.1, 0);
    m.eteindre().await;
    let r = neuf.poser(&e, &c, false).await.unwrap_err();
    assert!(r.code == "R1711" && r.texte.contains("m/site"), "{r}");
    assert_eq!(e.generation(), "1\n", "rien n'a été écrit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volume_epochs_go_up() {
    let e = Essais::new().await;
    let volume = VolumeKey {
        namespace: "m".parse().unwrap(),
        service: "site".parse().unwrap(),
        volume: "v".parse().unwrap(),
    };
    for _ in 0..3 {
        e.local.epoque_suivante(&volume).unwrap();
    }
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    // L'ancien a continué après la copie.
    let ancienne = (0..50).map(|_| e.local.epoque_suivante(&volume).unwrap());
    let ancienne = ancienne.max().unwrap();
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    let m = neuf.demarrer().await;
    assert!(m.local.epoque_suivante(&volume).unwrap() > ancienne);
}

/// Coupée à chaque étape, la même commande finit, et ne refait pas ce qui est fait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_restore_resumes() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.garni("autre", "salut").await;
    e.etat_copie().await;
    let c = e.contenu(None).await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();

    // Coupée juste après la pose de l'état, avant de le noter.
    let p = neuf.place().await;
    let mut a = p.avancement().unwrap().unwrap();
    let generation = a.generation;
    p.fermer().await;
    {
        let m = neuf.demarrer().await;
        a.etape = Etape::Etat;
        a.ecrire(&m.local).unwrap();
        // Le démon attend la fin de cette étape.
        m.ring.unlock(&e.env.shares[..2]).unwrap();
        assert_eq!(m.suite(Value::Null).await.0["code"], "R1734");
        m.eteindre().await;
    }
    neuf.poser(&e, &c, false).await.unwrap();
    assert_eq!(e.generation(), format!("{generation}\n"));

    // Coupée entre deux services : le premier est rendu, pas encore relancé.
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let mut a = Avancement::lire(&m.local).unwrap().unwrap();
    a.services.get_mut("m/autre").unwrap().suite = Suite::Rendu(None);
    a.ecrire(&m.local).unwrap();
    let v = m.hote.volumes.join("m_autre/v");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("page"), "deja la").unwrap();
    // Le client parti, tout s'arrête sans rien perdre.
    let gel = e.disque.path().join("gel");
    std::fs::create_dir(&gel).unwrap();
    let mut l = m.coffre.clone().remonter(Value::Null);
    drop(std::mem::replace(
        &mut l.input,
        tokio::sync::mpsc::channel(1).0,
    ));
    let (r, code) = suite(&mut l).await;
    assert_eq!((&r["code"], code), (&json!("R1730"), Some(1)), "{r}");
    std::fs::remove_dir(&gel).unwrap();

    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(2)), "{v}");
    assert_eq!(m.lu("autre").as_deref(), Some("deja la"), "pas refait");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!((m.arrete("site"), m.arrete("autre")), (None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_failed_service_does_not_stop_the_others() {
    let e = Essais::new().await;
    // Une base, essayée d'abord, dont l'export ne se recharge plus.
    e.export("base", "echo donnees").await;
    e.copier("base").await.unwrap();
    e.garni("site", "bonjour").await;
    e.fichiers("jamais", "").await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (1, &json!(1)), "{v}");
    assert_eq!(noms(&v["manques"]), ["m/base", "m/jamais"], "{v}");
    assert_eq!(v["manques"][0]["code"], "R1729", "{v}");
    assert_eq!(v["manques"][1]["code"], "R1726", "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    // Vide, il aurait l'air de marcher : il reste arrêté.
    assert_eq!(m.arrete("jamais").as_deref(), Some(PAR));

    // Relancée, seuls les échecs sont repris.
    let f = m.hote.volumes.join("m_site/v/page");
    std::fs::write(&f, "ecrit depuis").unwrap();
    m.ordre(Command::Delete(cle_de("base"))).await;
    let k = "m".parse().unwrap();
    m.ordre(Command::start(&k, &"jamais".parse().unwrap()))
        .await;
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(2)), "{v}");
    assert_eq!(noms(&v["reserves"]), ["m/jamais"], "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("ecrit depuis"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_that_does_not_come_up_is_named() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    m.hote.prete.store(false, SeqCst);
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, noms(&v["pas_prets"])), (1, vec!["m/site"]), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_server_stops_writing() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    e.coffre.copier_etat().await.unwrap();
    assert!(!e.coffre.remplacee());

    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    // Sur chaque disque branché, avant toute copie du neuf.
    let g = std::fs::read_to_string(usb.path().join("machine-1-1").join(GENERATION));
    assert_eq!(
        (e.generation().as_str(), g.unwrap().as_str()),
        ("1\n", "1\n")
    );
    assert_eq!(code(e.copier("site").await), "R1713");
    assert!(e.coffre.remplacee());

    // Remonté encore une fois : le premier remplaçant est remplacé à son tour.
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    assert_eq!(m.suite(Value::Null).await.1, 0);
    assert!(m.coffre.copier_etat().await.unwrap()[0].resultat.is_ok());
    let troisieme = Neuf::new().await;
    troisieme
        .poser(&e, &e.contenu(None).await, false)
        .await
        .unwrap();
    assert_eq!(e.generation(), "2\n");
    let faits = m.coffre.copier_etat().await.unwrap();
    assert_eq!(code(faits[0].resultat.clone()), "R1713");
}

/// `--copie` : les services reviennent à la même époque que l'état.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_state_brings_older_services() {
    let e = Essais::new().await;
    let attendre = || tokio::time::sleep(Duration::from_millis(1100));
    e.garni("site", "un").await;
    let premiere = e.etat_copie().await.id.to_string();
    attendre().await;
    e.etat_copie().await;
    attendre().await;
    e.garni("site", "deux").await;
    let neuf = Neuf::new().await;
    let c = e.contenu(Some(&premiere[..8])).await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    assert_eq!(m.suite(Value::Null).await.1, 0);
    assert_eq!(m.lu("site").as_deref(), Some("un"));
    assert_eq!(
        code(e.contenu_avec(&e.env.shares[..2], Some("00ff")).await),
        "R1726"
    );
}

/// Le disque est monté ailleurs que sur l'ancien serveur.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_mounted_elsewhere_is_followed() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let ailleurs = tempfile::tempdir_in("/dev/shm").unwrap();
    std::fs::rename(e.depot(), ailleurs.path().join("machine-1-1")).unwrap();
    let parts = crate::keyring::parse(&e.env.shares[..2]).unwrap();
    // Le dossier du dépôt vaut celui du disque.
    let d = trouver(&ailleurs.path().join("machine-1-1")).unwrap();
    assert_eq!(d, trouver(ailleurs.path()).unwrap());
    let c = Contenu::lire(&Lanceur::Fil, &d[0], &parts, None).await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c.unwrap(), false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, fini) = m.suite(Value::Null).await;
    assert_eq!(fini, 0, "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    let faits = m.coffre.copier(&cle_de("site")).await.unwrap();
    assert!(faits[0].resultat.is_ok(), "{faits:?}");

    let vide = tempfile::tempdir().unwrap();
    assert_eq!(code(trouver(vide.path())), "R1726");
    std::fs::create_dir_all(ailleurs.path().join("machine-2-1")).unwrap();
    std::fs::write(ailleurs.path().join("machine-2-1/config"), "").unwrap();
    let r = trouver(ailleurs.path()).unwrap_err();
    assert!(r.texte.contains("machine-2-1"), "{r}");
}

impl Essais {
    /// Entre dans un cluster avec « dsm01 », qui n'existe pas.
    async fn en_cluster(&self) -> Registre {
        let moi = Identite::ouvrir(self.env.dir.path()).unwrap();
        let mut r = Registre::nouveau("ici".parse().unwrap(), moi.cle(), vec![]);
        let mut dsm = r.machines[0].clone();
        (dsm.id, dsm.nom) = (2, "dsm01".parse().unwrap());
        dsm.cle = ClePublique::depuis([7; 32]);
        r.machines.push(dsm);
        self.env.state.write(r.ecriture()).await.unwrap();
        let forme = Forme::Cluster { temoin: false };
        self.env.state.changer_forme(forme).await.unwrap();
        r
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_cluster_comes_back_on_one_machine() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.en_cluster().await;
    e.etat_copie().await;
    let c = e.contenu(None).await;
    assert!(d_un_cluster(&c));
    let r = cluster_refuse(&c);
    assert!(r.code == "R1733" && r.texte.contains("dsm01"), "{r}");
    assert!(r.aide().contains("--cluster-perdu"));
    assert_eq!((c.eteintes(false).len(), c.eteintes(true).len()), (1, 2));

    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, true).await.unwrap();
    let m = neuf.demarrer().await;
    let r = Registre::lire(&m.state.read()).unwrap();
    assert_eq!((r.machines.len(), r.fondateur), (1, 1));
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!(code, 0, "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
}

/// Le cluster a gardé son état : il n'est pas touché, seuls les volumes perdus
/// reviennent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_state_wins() {
    volumes_d_un_cluster(false).await;
}

/// Un `ruche rekey` depuis la dernière copie : le `ruche.cle` du disque ne s'ouvre plus
/// avec la clé maître en service, l'état du cluster a la bonne enveloppe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_come_back_after_a_later_rekey() {
    volumes_d_un_cluster(true).await;
}

async fn volumes_d_un_cluster(rekey: bool) {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.garni("vivant", "vieux").await;
    e.etat_copie().await;
    let c = e.contenu(None).await;
    if rekey {
        let neuves = e.env.ring.rekey_begin(&e.env.shares[..2]).unwrap();
        e.env.ring.rekey_confirm(&neuves[..2]).await.unwrap();
    }

    // Depuis la copie : le cluster a repris les services, l'un sans ses volumes.
    e.en_cluster().await;
    let k: NamespacePath = "m".parse().unwrap();
    for (n, par) in [("site", "node evict"), ("range", "marie")] {
        if n == "range" {
            e.fichiers(n, "").await;
        }
        let c = Command::stop(&k, &n.parse().unwrap(), par);
        e.env.state.write(c).await.unwrap();
    }
    std::fs::remove_dir_all(e.hote.volumes.join("m_site")).unwrap();
    let vivant = e.hote.volumes.join("m_vivant/v/page");
    std::fs::write(&vivant, "neuf").unwrap();
    let vu = e.coffre.serveur();
    assert_eq!(vu["cluster"], true);
    assert_eq!(vu["sans_volumes"], json!(["m/range", "m/site"]), "{vu}");

    let epoques = BTreeMap::from([("m/site/v".to_owned(), 41)]);
    let volumes = Volumes {
        nom: c.relue.entete.nom.clone(),
        copie: c.copie.id.to_string(),
        source: c.source.clone(),
        limite: c.limite,
        generation: c.generation(),
        epoques,
    };
    let demande = json!({ "volumes": volumes });
    let mut l = e.coffre.clone().remonter(demande.clone());
    let (v, code) = suite(&mut l).await;
    assert_eq!(noms(&v["manques"]), ["m/range"], "jamais copié : {v}");
    assert_eq!((code, &v["rendus"]), (Some(1), &json!(1)), "{v}");
    let site = std::fs::read_to_string(e.volume("site").join("page"));
    assert_eq!(site.unwrap(), "bonjour");
    assert_eq!(std::fs::read_to_string(vivant).unwrap(), "neuf");
    let state = e.env.state.read();
    assert_eq!(state.stopped(&k, &"site".parse().unwrap()), None);
    assert_eq!(state.blob("coffre/generation"), Some(&b"1"[..]));
    assert_eq!(Registre::lire(&state).unwrap().machines.len(), 2);
    assert_eq!(e.generation(), "1\n");
    assert!(e.local.epoques().unwrap()["m/site/v"] > 41);
}

impl Essais {
    fn volume(&self, service: &str) -> PathBuf {
        self.hote.volumes.join(format!("m_{service}/v"))
    }
}
