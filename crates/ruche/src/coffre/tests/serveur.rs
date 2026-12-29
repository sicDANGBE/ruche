//! Un serveur remonté depuis ses copies, sur des dossiers ordinaires : l'ancien est un
//! [`Essais`], le neuf vient de `ruche install`. Le reste : `tests/coffre.rs`, et
//! `tests/coffre_vm.rs` avec de vrais conteneurs.

use std::collections::BTreeMap;

use ruche_config::Object;
use ruche_lien::{ClePublique, Identite, Role};
use ruche_state::{Command, Forme, Registre, StateNode, Store, VolumeKey};

use super::restaurer::suite;
use super::*;
use crate::coffre::serveur::{
    Avancement, Contenu, Etape, PAR, Place, Suite, Volumes, attendus, cluster_refuse, d_un_cluster,
    magasin, trouver,
};
use crate::keyring::Keyring;

/// Un Ruche installé, encore sans service.
pub(super) struct Neuf {
    dir: tempfile::TempDir,
    /// Parts données par `ruche install`.
    pub(super) parts: Vec<String>,
}

/// Le même, démarré.
pub(super) struct Marche {
    pub(super) state: Arc<StateNode>,
    pub(super) ring: Arc<Keyring>,
    pub(super) local: Arc<Local>,
    pub(super) hote: Arc<Faux>,
    pub(super) coffre: Arc<Coffre>,
}

impl Neuf {
    pub(super) async fn new() -> Neuf {
        let dir = tempfile::tempdir().unwrap();
        let parts = crate::daemon::create(dir.path()).await.unwrap();
        Neuf { dir, parts }
    }

    pub(super) async fn place(&self) -> Place {
        Place::ouvrir(self.dir.path()).await.unwrap()
    }

    /// Pose l'état de l'ancien, comme la commande.
    pub(super) async fn poser(
        &self,
        e: &Essais,
        c: &Contenu,
        perdu: bool,
    ) -> Result<Vec<String>, Echec> {
        self.poser_coupee(e, c, perdu, 0).await
    }

    /// De même, tué juste avant sa `coupure`-ième écriture.
    pub(super) async fn poser_coupee(
        &self,
        e: &Essais,
        c: &Contenu,
        perdu: bool,
        coupure: usize,
    ) -> Result<Vec<String>, Echec> {
        let p = self.place().await;
        p.coupure.store(coupure, SeqCst);
        let fait = async {
            p.poser(c, perdu, "uid:0").await?;
            let parts = crate::keyring::parse(&e.env.shares[1..]).unwrap();
            p.images(&Lanceur::Fil, &parts, c).await?;
            p.marquer()
        };
        let fait = fait.await;
        p.fermer().await;
        fait
    }

    pub(super) async fn demarrer(&self) -> Marche {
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
    pub(super) async fn eteindre(self) {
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

    pub(super) async fn suite(&self, demande: Value) -> (Value, i32) {
        let mut l = self.coffre.clone().remonter(demande);
        let (v, code) = suite(&mut l).await;
        (v, code.expect("sans question"))
    }

    pub(super) fn lu(&self, service: &str) -> Option<String> {
        let f = self.hote.volumes.join(format!("m_{service}/v/page"));
        std::fs::read_to_string(f).ok()
    }

    pub(super) fn arrete(&self, service: &str) -> Option<String> {
        let state = self.state.read();
        let par = state.stopped(&"m".parse().unwrap(), &service.parse().unwrap());
        par.map(ToOwned::to_owned)
    }

    pub(super) async fn ordre(&self, c: Command) {
        self.state.write(c).await.unwrap();
    }
}

impl Essais {
    /// Un service `m/<nom>`, avec ses propres fichiers, copié.
    pub(super) async fn garni(&self, nom: &str, texte: &str) {
        self.fichiers(nom, "").await;
        let v = self.hote.volumes.join(format!("m_{nom}/v"));
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("page"), texte).unwrap();
        self.copier(nom).await.unwrap();
    }

    pub(super) async fn etat_copie(&self) -> Instantane {
        let faits = self.coffre.copier_etat().await.unwrap();
        faits.into_iter().next().unwrap().resultat.unwrap()
    }

    /// La copie, lue avec 2 parts de cet ancien serveur.
    pub(super) async fn contenu(&self, copie: Option<&str>) -> Contenu {
        let r = self.contenu_avec(&self.env.shares[..2], copie).await;
        r.unwrap()
    }

    pub(super) async fn contenu_avec(
        &self,
        p: &[String],
        copie: Option<&str>,
    ) -> Result<Contenu, Echec> {
        let parts = crate::keyring::parse(p).unwrap();
        let depots = trouver(self.disque.path()).unwrap();
        Contenu::lire(&Lanceur::Fil, &depots[0], &parts, copie).await
    }

    pub(super) fn generation(&self) -> String {
        std::fs::read_to_string(self.depot().join(GENERATION)).unwrap()
    }
}

pub(super) fn noms(v: &Value) -> Vec<&str> {
    let v = v.as_array().unwrap().iter();
    v.map(|m| m["service"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_server_gets_everything_back() {
    let e = Essais::new().await;
    Identite::ouvrir(e.env.dir.path()).unwrap();
    e.garni("site", "bonjour").await;
    e.garni("range", "vieux").await;
    // Ce que l'administration à distance et les `config` mettent dans l'état.
    let cle = ruche_core::CleAdmin::depuis([7; 32]);
    e.poser(&format!("api = \"ruche/v1\"\nkind = \"personne\"\nname = \"marie\"\nnamespace = \"plateforme\"\nuid = 1000\ncles = [\"{cle}\"]\n")).await;
    e.poser("api = \"ruche/v1\"\nkind = \"config\"\nname = \"pages\"\nnamespace = \"m\"\n[fichiers]\n\"a.conf\" = \"x = 1\"\n").await;
    let zeros = "0".repeat(64);
    e.poser(&format!("api = \"ruche/v1\"\nkind = \"service\"\nname = \"site\"\nnamespace = \"m\"\n[image]\nref = \"exemple.org/site@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\nstart_period = \"1s\"\n[volumes.v]\npath = \"/v\"\n[configs]\npages = \"/etc/pages\"\n[sauvegarde]\nvers = [\"coffre\"]\n")).await;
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
    let objet = |kind, ns: &str, nom: &str| {
        let k = ObjectKey {
            kind,
            namespace: ns.parse().unwrap(),
            name: nom.parse().unwrap(),
        };
        m.state.read().get(&k).map(|v| v.value.clone())
    };
    let Some(Object::Personne(p)) = objet(Kind::Personne, "plateforme", "marie") else {
        panic!("marie absente");
    };
    assert_eq!(p.cles, [cle]);
    let Some(Object::Service(s)) = objet(Kind::Service, "m", "site") else {
        panic!("site absent");
    };
    let s = s.with_configs(|n| match objet(Kind::Config, "m", n.as_str()) {
        Some(Object::Config(c)) => Some(c),
        _ => None,
    });
    let fichiers = s.unwrap().config_files;
    assert_eq!(fichiers["/etc/pages/a.conf"], "x = 1");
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
        assert!(crate::coffre::serveur::demarrage(&m.state, &m.local).is_err());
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
    // Il tourne, sans données, et aucune copie n'y changera rien.
    assert_eq!((code, &v["rendus"]), (1, &json!(2)), "{v}");
    assert_eq!(noms(&v["incomplets"]), ["m/jamais"], "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("ecrit depuis"));
    assert_eq!(m.coffre.serveur()["avancement"], Value::Null);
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
    pub(super) async fn en_cluster(&self) -> Registre {
        let moi = Identite::ouvrir(self.env.dir.path()).unwrap();
        let mut r = Registre::nouveau("ici".parse().unwrap(), moi.cle(), vec![]);
        let mut dsm = r.machines[0].clone();
        (dsm.id, dsm.nom) = (2, "dsm01".parse().unwrap());
        dsm.cle = ClePublique::depuis([7; 32]);
        r.machines.push(dsm);
        self.env.state.write(r.ecriture()).await.unwrap();
        let forme = Forme::Cluster { temoin: false };
        self.env.state.changer_forme(forme).await.unwrap();
        let annonce = ruche_state::Annonce::ici().ecriture(2);
        self.env.state.write(annonce).await.unwrap();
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

/// Celui que Ruche avait placé ailleurs n'y tient pas : il vient sur le serveur
/// neuf, sans nommer la machine perdue.
#[test]
fn a_service_placed_by_ruche_comes_to_the_new_server() {
    let k = |b| ClePublique::depuis([b; 32]);
    let mut r = Registre::nouveau("ici".parse().unwrap(), k(1), vec![]);
    r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
    r.fondateur = 2;
    let mut s = Store::new(ruche_state::Bus::new(4));
    s.apply(r.ecriture());
    let lire = |nom: &str, fin: &str| {
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"a/x\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        );
        ruche_config::load(Path::new("t"), &t).unwrap().object
    };
    let tache = |nom: &str, fin: &str| {
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"{nom}\"\nnamespace = \"a/x\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[horaire]\ntoutes_les = \"1h\"\n{fin}",
            "0".repeat(64)
        );
        ruche_config::load(Path::new("t"), &t).unwrap().object
    };
    for o in [
        lire("web", ""),
        lire("base", "[volumes.d]\npath = \"/d\"\n"),
        tache("menage", ""),
        tache("copie", "[volumes.d]\npath = \"/d\"\n"),
    ] {
        s.apply(Command::Put(Box::new(o)));
    }
    let (ns, web) = ("a/x".parse().unwrap(), "web".parse().unwrap());
    s.apply(Command::choisir(&ns, &web, Some(2)));
    let etat = s.snapshot();
    let siens = attendus(&etat, 1);
    assert_eq!(siens.keys().collect::<Vec<_>>(), ["a/x/web"]);
    let mut etat = etat;
    etat.nommer_machine(&"pc".parse().unwrap());
    let node = |nom: &str| {
        let s = crate::coffre::serveur::services(&etat)
            .find(|s| s.name.as_str() == nom)
            .unwrap();
        s.node.as_ref().map(ToString::to_string)
    };
    assert_eq!((node("web"), node("base")), (None, Some("pc".into())));
    // Une tâche sans volume tourne ici ; les données de l'autre sont restées là-bas.
    let machine = |nom: &str| {
        let m = magasin(&etat);
        let t = m.programmes(None).find(|s| s.name.as_str() == nom);
        t.unwrap().node.as_ref().map(ToString::to_string)
    };
    assert_eq!(machine("menage"), None);
    assert_eq!(machine("copie"), Some("pc".into()));
}

/// Le cluster a gardé son état : il n'est pas touché, seuls les volumes perdus
/// reviennent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_state_wins() {
    volumes_d_un_cluster(false, false).await;
}

/// Un `ruche rekey` depuis la dernière copie : le `ruche.cle` du disque ne s'ouvre plus
/// avec la clé maître en service, l'état du cluster a la bonne enveloppe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_come_back_after_a_later_rekey() {
    volumes_d_un_cluster(true, false).await;
}

/// Le dossier donné par `--depuis` est ici : le bilan ne le cherche pas ailleurs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn given_folder_is_on_this_machine() {
    volumes_d_un_cluster(false, true).await;
}

async fn volumes_d_un_cluster(rekey: bool, inconnu: bool) {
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
    let mut r = e.en_cluster().await;
    if inconnu {
        r.machines[0].nom = "neuf".parse().unwrap();
        e.env.state.write(r.ecriture()).await.unwrap();
    }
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
        generation: c.generation().unwrap(),
        epoques,
    };
    let demande = json!({ "volumes": volumes });
    if inconnu {
        // Rendu d'ailleurs : aucun disque déclaré ne mène à ce dossier.
        let k = ObjectKey {
            kind: Kind::Disque,
            namespace: "plateforme".parse().unwrap(),
            name: "coffre".parse().unwrap(),
        };
        e.env.state.write(Command::Delete(k)).await.unwrap();
    }
    let mut l = e.coffre.clone().remonter(demande.clone());
    let (v, code) = suite(&mut l).await;
    assert!(!v.to_string().contains("pas dans le cluster"), "{v}");
    assert_eq!(v["pannes"], json!([]), "{v}");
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
    pub(super) fn volume(&self, service: &str) -> PathBuf {
        self.hote.volumes.join(format!("m_{service}/v"))
    }
}

impl Essais {
    /// Un service sans volume, d'une image faite ici, avec une grosse couche.
    pub(super) async fn image_locale(&self) -> String {
        let images = crate::driver::Paths::under(self.env.dir.path()).images;
        let poser = |octets: &[u8]| {
            use sha2::Digest;
            let h = hex::encode(sha2::Sha256::digest(octets));
            std::fs::write(images.join("blobs/sha256").join(&h), octets).unwrap();
            format!("sha256:{h}")
        };
        // Au hasard, pour qu'elle prenne plusieurs paquets.
        let mut couche = vec![0u8; 48 << 20];
        let source = ring::rand::SystemRandom::new();
        ring::rand::SecureRandom::fill(&source, &mut couche).unwrap();
        let couche = poser(&couche);
        let config = poser(br#"{"config":{"Cmd":["srv"]}}"#);
        let m = json!({ "config": { "digest": config }, "layers": [{ "digest": couche, "size": 48 << 20 }] });
        let digest = poser(m.to_string().as_bytes());
        let fiche =
            json!({ "manifest": digest, "config": config, "layers": [couche], "local": ["m"] });
        let hex = &digest["sha256:".len()..];
        let nom = images.join("images/sha256").join(format!("{hex}.json"));
        std::fs::write(nom, fiche.to_string()).unwrap();
        self.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"m\"\n[image]\nref = \"local/m@{digest}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        ))
        .await;
        digest
    }

    /// Abîme la fin des gros paquets : celle des images, qui suivent l'état.
    pub(super) fn abimer_images(&self) {
        let mut n = 0;
        for d in std::fs::read_dir(self.depot().join("data")).unwrap() {
            for f in std::fs::read_dir(d.unwrap().path()).unwrap() {
                let p = f.unwrap().path();
                let mut b = std::fs::read(&p).unwrap();
                if b.len() > 4 << 20 {
                    let ou = b.len() * 3 / 4;
                    b[ou] ^= 0xff;
                    std::fs::remove_file(&p).unwrap();
                    std::fs::write(&p, b).unwrap();
                    n += 1;
                }
            }
        }
        assert!(n > 0);
    }
}

/// Des images perdues se disent ; tout le reste revient.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_image_archive_does_not_stop_the_restore() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    let image = e.image_locale().await;
    let s = e.coffre.service(&cle_de("site")).unwrap();
    let versions = |etat: &StateNode| ruche_state::historique::lire(&etat.read(), &cle_de("site"));
    let ecrite = ruche_state::historique::noter(
        &e.env.state.read(),
        &s,
        "alice",
        std::time::SystemTime::now(),
    );
    let (key, value) = ecrite.unwrap();
    let blob = Command::PutBlob { key, value };
    e.env.state.write(blob).await.unwrap();
    e.etat_copie().await;
    e.abimer_images();
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (1, &json!(2)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert!(v["perdues"][&image].is_string(), "{v}");
    // Les anciennes versions des services aussi.
    let revenues = versions(&m.state);
    assert_eq!(revenues.len(), 1);
    assert_eq!(revenues, versions(&e.env.state));
}

/// Un lien sur le disque de sauvegarde ne fait rien écrire ailleurs, et rien lire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_on_the_backup_disk_are_never_followed() {
    use std::os::unix::fs::symlink;
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let c = e.contenu(None).await;
    let victime = e.env.dir.path().join("victime");
    std::fs::write(&victime, "7\n").unwrap();
    let g = e.depot().join(GENERATION);
    std::fs::remove_file(&g).unwrap();
    symlink(&victime, &g).unwrap();
    symlink(&victime, e.depot().join("ruche.generation.neuf")).unwrap();
    // Le dépôt d'à côté est tout entier un lien.
    let ailleurs = e.env.dir.path().join("ailleurs");
    std::fs::create_dir(&ailleurs).unwrap();
    std::fs::write(ailleurs.join("config"), "").unwrap();
    symlink(&ailleurs, e.disque.path().join("machine-1-9")).unwrap();
    assert_eq!(trouver(e.disque.path()).unwrap().len(), 1);

    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(&victime).unwrap(), "7\n");
    assert!(!ailleurs.join(GENERATION).exists());
    assert!(g.symlink_metadata().unwrap().is_file());
    assert_eq!(e.generation(), "1\n", "le lien n'a pas été lu");
}

/// Tuée avant chacune de ses écritures, seule ou pour un cluster perdu : tant que l'état
/// n'est pas posé, les disques sont intacts et une autre copie est permise ; ensuite, la
/// même commande finit, et l'abandon rend ses disques à l'ancien serveur.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_at_any_write_it_finishes_or_gives_up() {
    for perdu in [false, true] {
        let e = Essais::new().await;
        Identite::ouvrir(e.env.dir.path()).unwrap();
        e.garni("site", "bonjour").await;
        if perdu {
            e.en_cluster().await;
        }
        let ancienne = e.etat_copie().await.id.to_string();
        e.etat_copie().await;
        let (c, autre) = (e.contenu(None).await, e.contenu(Some(&ancienne)).await);
        let (mut coupure, mut avant, mut apres) = (1, 0, 0);
        loop {
            let ou = format!("cluster {perdu}, écriture {coupure}");
            let [finie, laissee] = [Neuf::new().await, Neuf::new().await];
            let r = finie.poser_coupee(&e, &c, perdu, coupure).await;
            if r.is_ok() {
                e.regler_generation(0);
                break;
            }
            let p = finie.place().await;
            let engagee = p.engagee().unwrap();
            p.fermer().await;
            match engagee {
                None => {
                    avant += 1;
                    assert_eq!(e.generation(), "0\n", "{ou}");
                    finie.poser(&e, &autre, perdu).await.expect(&ou);
                }
                Some(_) => {
                    apres += 1;
                    let r = finie.poser(&e, &autre, perdu).await;
                    // Une fois tout posé, il n'y a plus rien à refuser.
                    let fini = r.is_ok();
                    assert!(fini || r.unwrap_err().texte.contains("elle seule"), "{ou}");
                    finie.poser(&e, &c, perdu).await.expect(&ou);
                }
            }
            assert_eq!(e.generation(), "1\n", "{ou}");
            let m = finie.demarrer().await;
            crate::coffre::serveur::demarrage(&m.state, &m.local).expect(&ou);
            m.ring.unlock(&e.env.shares[..2]).expect(&ou);
            let (v, fin) = m.suite(Value::Null).await;
            assert_eq!(fin, 0, "{ou} : {v}");
            assert_eq!(m.lu("site").as_deref(), Some("bonjour"), "{ou}");
            let id = |d: &Path| Identite::ouvrir(d).unwrap().cle();
            assert_eq!(id(finie.dir.path()), id(e.env.dir.path()), "{ou}");
            m.eteindre().await;
            // Trop tard : `site` a repris.
            let p = finie.place().await;
            assert_eq!(code(p.abandonnable()), "R1734", "{ou}");
            p.fermer().await;

            e.regler_generation(0);
            laissee
                .poser_coupee(&e, &c, perdu, coupure)
                .await
                .unwrap_err();
            let p = laissee.place().await;
            let engagee = p.engagee().unwrap().is_some();
            if p.avancement().unwrap().is_some() {
                assert_eq!(p.abandonner().unwrap(), Vec::<String>::new(), "{ou}");
            }
            let reste = p.avancement().unwrap().map(|a| a.etape);
            assert_eq!(reste, engagee.then_some(Etape::Abandonnee), "{ou}");
            p.fermer().await;
            assert_eq!(e.generation(), "0\n", "{ou}");
            assert!(
                e.coffre.copier(&cle_de("site")).await.unwrap()[0]
                    .resultat
                    .is_ok()
            );
            if engagee {
                // Ce Ruche-ci n'est plus à personne.
                assert_eq!(code(laissee.poser(&e, &c, perdu).await), "R1739");
                let m = laissee.demarrer().await;
                m.ring.unlock(&e.env.shares[..2]).unwrap();
                assert_eq!(m.suite(Value::Null).await.0["code"], "R1739", "{ou}");
                let faits = m.coffre.copier_etat().await.unwrap();
                assert_eq!(code(faits[0].resultat.clone()), "R1739", "{ou}");
            }
            coupure += 1;
        }
        assert!(avant >= 3 && apres >= 6, "{avant} avant, {apres} après");
    }
}

impl Essais {
    pub(super) fn regler_generation(&self, n: u64) {
        std::fs::write(self.depot().join(GENERATION), format!("{n}\n")).unwrap();
    }
}

/// Un numéro abîmé n'est pas un autre serveur ; un numéro impossible ne se suit pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn odd_generation_is_not_a_replacement() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let f = e.depot().join(GENERATION);
    std::fs::write(&f, "18446744073709551615\n").unwrap();
    assert_eq!(code(e.copier("site").await), "R1737");
    assert!(!e.coffre.remplacee());
    let c = e.contenu(None).await;
    assert_eq!(c.generation().unwrap(), 1);
    std::fs::write(&f, "abime").unwrap();
    assert_eq!(code(e.copier("site").await), "R1737");
    assert!(!e.coffre.remplacee());
    assert_eq!(c.generation().unwrap(), 1);
    assert!(c.a_savoir()[0].contains("illisible"), "{:?}", c.a_savoir());
    std::fs::remove_file(&f).unwrap();
    e.copier("site").await.unwrap();
}

/// Un disque de l'ancien serveur, pas branché : dit avant, et à la fin.
/// Un disque hostile annonce un numéro énorme : il n'est ni suivi, ni gardé, et les
/// restaurations suivantes marchent encore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn huge_generation_on_a_disk_closes_no_door() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    for faux in [999_999, 1_000_000, 1_000_001, 1 << 41] {
        e.regler_generation(faux);
        let c = e.contenu(None).await;
        assert_eq!(c.generation().unwrap(), 1, "{faux}");
        let dit = c.a_savoir().join(" ; ");
        assert!(dit.contains(&faux.to_string()) || faux > 1 << 40, "{dit}");
        assert!(dit.contains("il sera refait"), "{dit}");
    }
    // Un peu d'avance : cet état est d'avant une restauration, et le numéro est suivi.
    e.regler_generation(40);
    assert_eq!(e.contenu(None).await.generation().unwrap(), 41);

    e.regler_generation(999_999);
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    assert_eq!(e.generation(), "1\n");
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    assert_eq!(m.suite(Value::Null).await.1, 0);
    m.coffre.copier_etat().await.unwrap()[0]
        .resultat
        .as_ref()
        .unwrap();
}

/// Un état déjà empoisonné, avec un ancien Ruche, se remonte et copie.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poisoned_state_still_comes_back() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    let put = Command::PutBlob {
        key: "coffre/generation".into(),
        value: b"1000000".to_vec(),
    };
    e.env.state.write(put).await.unwrap();
    e.etat_copie().await;
    assert_eq!(e.generation(), "1000000\n");
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    assert_eq!(e.generation(), "1000001\n");
    // L'ancien n'y écrit plus, le neuf si.
    assert_eq!(code(e.copier("site").await), "R1713");
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    assert_eq!(m.suite(Value::Null).await.1, 0);
    let faits = m.coffre.copier_etat().await.unwrap();
    faits[0].resultat.as_ref().unwrap();
    assert_eq!(e.contenu(None).await.generation().unwrap(), 1_000_002);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_disk_is_named() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    e.coffre.copier_etat().await.unwrap();
    e.coffre.copier_etat().await.unwrap();
    let c = e.contenu(None).await;
    assert_eq!(c.a_savoir(), Vec::<String>::new());
    std::fs::remove_dir_all(usb.path().join("machine-1-1")).unwrap();
    assert!(c.a_savoir()[0].contains("« usb »"), "{:?}", c.a_savoir());
    let neuf = Neuf::new().await;
    let rates = neuf.poser(&e, &c, false).await.unwrap();
    assert!(rates[0].contains("« usb »"), "{rates:?}");
    // La panne d'un autre disque se nomme, et n'est pas un échec.
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!(code, 0, "{v}");
    assert!(v["pannes"][0].as_str().unwrap().contains("« usb »"), "{v}");
}

/// Relancé à la main : ses volumes ne sont pas remis, et la commande ne dit pas « ✓ ».
/// Arrêté, il les retrouve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_started_by_hand_is_not_called_restored() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.garni("autre", "salut").await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (k, site): (NamespacePath, ruche_core::Name) =
        ("m".parse().unwrap(), "site".parse().unwrap());
    m.ordre(Command::start(&k, &site)).await;
    for _ in 0..2 {
        let (v, code) = m.suite(Value::Null).await;
        assert_eq!((code, noms(&v["non_remis"])), (1, vec!["m/site"]), "{v}");
        assert_eq!(v["rendus"], 1, "{v}");
        assert_eq!(m.lu("site"), None);
        assert_ne!(m.coffre.serveur()["avancement"], Value::Null);
    }
    m.ordre(Command::stop(&k, &site, "marie")).await;
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(2)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!(v["arretes"], json!(["m/site"]), "à relancer par marie");
    assert_eq!(m.coffre.serveur()["avancement"], Value::Null);
}

/// Relancé pendant que ses volumes se préparent : vu juste avant l'échange.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_started_during_its_restore_keeps_what_it_wrote() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    // Une copie tient son tour : l'échange attend, volumes prêts.
    let tour = m.coffre.file("service m/site").lock_owned().await;
    let mut l = m.coffre.clone().remonter(Value::Null);
    super::restaurer::avis(&mut l, "attente de sa fin").await;
    m.ordre(Command::start(
        &"m".parse().unwrap(),
        &"site".parse().unwrap(),
    ))
    .await;
    drop(tour);
    let (v, code) = suite(&mut l).await;
    assert_eq!(
        (code, noms(&v["non_remis"])),
        (Some(1), vec!["m/site"]),
        "{v}"
    );
    assert_eq!(m.lu("site"), None);
}

/// Des fichiers manquent dans la copie : le service revient, la commande le dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_copy_is_not_a_success() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    super::restaurer::abimer_contenu(&e).await;
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, noms(&v["incomplets"])), (1, vec!["m/site"]), "{v}");
}

/// La dernière copie d'un service, et même de l'état, est d'avant un
/// `cle --renouveler`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_from_before_a_renewal_come_back() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.garni("autre", "vieux").await;
    e.coffre.renouveler().await.unwrap();
    e.garni("autre", "neuf").await;
    e.etat_copie().await;
    let parts = crate::keyring::parse(&e.env.shares[..2]).unwrap();
    let depots = trouver(e.disque.path()).unwrap();
    assert_eq!((depots.len(), depots[0].numero), (2, 2));
    let mut c = Contenu::lire(&Lanceur::Fil, &depots[0], &parts, None)
        .await
        .unwrap();
    assert!(!c.copies.contains_key("m/site"));
    c.completer(&Lanceur::Fil, &depots[1], &parts)
        .await
        .unwrap();
    assert!(c.copies.contains_key("m/site"));
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(2)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!(m.lu("autre").as_deref(), Some("neuf"));
}
