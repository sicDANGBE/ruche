//! Une machine copie sur le disque d'une autre. Le lien est un tube d'ici, qui se coupe sur
//! demande ; le vrai est dans `tests/restaurer_cluster`.

use std::io;
use std::pin::Pin;
use std::sync::atomic::AtomicI64;
use std::task::{Context, Poll};

use ruche_api::Tuyau;
use ruche_lien::{ClePublique, Identite, Machine, Role};
use ruche_state::{Forme, Registre};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, duplex};

use super::super::loin::{Receveur, Route};
use super::restaurer::{accepter, demande, suite};
use super::*;

const VERS: &str = "[sauvegarde]\nvers = [\"loin\"]\n";
const TOUJOURS: i64 = i64::MAX / 2;

/// Le lien, vu de la source.
struct Lien {
    la_bas: Arc<Coffre>,
    /// Ce que l'autre machine sait de celle qui parle.
    de: Mutex<Machine>,
    /// Octets avant la prochaine coupure.
    reste: Arc<AtomicI64>,
    absente: AtomicBool,
    ouverts: AtomicUsize,
}

struct Bout(DuplexStream, Arc<AtomicI64>);

impl Bout {
    /// Coupé : une fois, puis le lien suivant tient.
    fn passer(&self, n: usize) -> io::Result<()> {
        let n = n as i64;
        if self.1.load(SeqCst) == TOUJOURS || self.1.fetch_sub(n, SeqCst) > n {
            return Ok(());
        }
        self.1.store(TOUJOURS, SeqCst);
        Err(io::ErrorKind::ConnectionReset.into())
    }
}

impl AsyncRead for Bout {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let avant = b.filled().len();
        std::task::ready!(Pin::new(&mut self.0).poll_read(cx, b))?;
        Poll::Ready(self.passer(b.filled().len() - avant))
    }
}

impl AsyncWrite for Bout {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = std::task::ready!(Pin::new(&mut self.0).poll_write(cx, b))?;
        Poll::Ready(self.passer(n).map(|()| n))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl Route for Lien {
    fn ouvrir(
        &self,
        machine: u64,
        demande: Vec<u8>,
    ) -> BoxFuture<'_, Result<Box<dyn Tuyau>, String>> {
        assert_eq!(machine, 2);
        Box::pin(async move {
            if self.absente.load(SeqCst) {
                return Err("machine injoignable".into());
            }
            self.ouverts.fetch_add(1, SeqCst);
            let (ici, la) = duplex(64 << 10);
            let de = self.de.lock().unwrap().clone();
            tokio::spawn(self.la_bas.clone().tenir(de, demande, Box::new(la)));
            Ok(Box::new(Bout(ici, self.reste.clone())) as Box<dyn Tuyau>)
        })
    }

    fn presents(&self, _: u64, disque: Vec<u8>) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        if self.absente.load(SeqCst) {
            return Box::pin(async { Err("machine injoignable".into()) });
        }
        let de = self.de.lock().unwrap().clone();
        Receveur::presents(self.la_bas.clone(), de, disque)
    }

    fn partie(&self, _: u64) -> bool {
        self.absente.load(SeqCst)
    }
}

/// `a` copie chez `b`, sur son disque « loin ».
struct Deux {
    a: Essais,
    b: Essais,
    lien: Arc<Lien>,
}

/// Met cette machine, qui a le numéro 1, dans un cluster avec une autre.
async fn relier(e: &Essais, moi: &str, autre: &str) -> Registre {
    let cle = Identite::ouvrir(e.env.dir.path()).unwrap().cle();
    let mut r = Registre::nouveau(moi.parse().unwrap(), cle, vec![]);
    let mut m = r.machines[0].clone();
    (m.id, m.nom, m.cle) = (2, autre.parse().unwrap(), ClePublique::depuis([7; 32]));
    r.machines.push(m);
    e.env.state.write(r.ecriture()).await.unwrap();
    let forme = Forme::Cluster { temoin: false };
    e.env.state.changer_forme(forme).await.unwrap();
    r
}

impl Deux {
    async fn new() -> Deux {
        let (a, b) = (Essais::new().await, Essais::new().await);
        relier(&a, "ici", "pc").await;
        let r = relier(&b, "pc", "ici").await;
        for e in [&a, &b] {
            let dossier = b.disque.path().display();
            e.poser(&format!(
                "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"pc\"\ndossier = \"{dossier}\"\nusage = \"sauvegarde\"\n",
            ))
            .await;
        }
        let lien = Arc::new(Lien {
            la_bas: b.coffre.clone(),
            de: Mutex::new(r.machines[1].clone()),
            reste: Arc::new(AtomicI64::new(TOUJOURS)),
            absente: false.into(),
            ouverts: 0.into(),
        });
        let route: std::sync::Weak<Lien> = Arc::downgrade(&lien);
        a.coffre.relier(route);
        a.service("site", "exemple.org/site", VERS).await;
        let v = a.hote.volumes.join("m_site/v");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("page"), "bonjour").unwrap();
        Deux { a, b, lien }
    }

    fn page(&self) -> PathBuf {
        self.a.hote.volumes.join("m_site/v/page")
    }

    fn depot(&self) -> PathBuf {
        self.b.disque.path().join("machine-2-1")
    }

    async fn relu(&self) -> usize {
        let mot = self.a.mot().await;
        // Une source coupée laisse son verrou : elle seule le retire, à son retour.
        self.a
            .restic(&self.depot(), &mot, &["check", "--read-data", "--no-lock"]);
        let j = self.a.restic(&self.depot(), &mot, &["snapshots", "--json"]);
        serde_json::from_slice::<Vec<Value>>(&j).unwrap().len()
    }

    async fn restaurer(&self, avant: Option<u64>) -> (Value, i32) {
        let mut r = demande("site");
        r.avant = avant;
        let mut l = self.a.coffre.clone().restaurer(r);
        let (p, fin) = suite(&mut l).await;
        assert!(fin.is_none(), "{p}");
        accepter(&mut l).await
    }
}

fn maintenant() -> u64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    d.unwrap().as_secs()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_goes_to_another_machine_and_comes_back() {
    let d = Deux::new().await;
    let i = d.a.copier("site").await.unwrap();
    assert!(i.complet, "{i:?}");
    assert_eq!(d.relu().await, 1);
    // Rien de lisible chez l'autre, ni mot de passe.
    assert!(!d.b.env.on_disk(d.a.mot().await.as_bytes()));
    std::fs::write(d.page(), "gribouillis").unwrap();
    let (fin, code) = d.restaurer(None).await;
    assert_eq!(code, 0, "{fin}");
    assert_eq!(std::fs::read(d.page()).unwrap(), b"bonjour");
    // Et l'état de Ruche suit le même chemin.
    let faits = d.a.coffre.copier_etat().await.unwrap();
    let loin = faits.iter().find(|f| f.disque == "loin").unwrap();
    loin.resultat.as_ref().unwrap();
    assert_eq!(d.relu().await, 2);
    assert_eq!(d.a.coffre.plus_grand().await, 1);
}

/// Le lien se coupe en pleine copie, puis revient : la copie finit, et elle est entière.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_copy_ends_well_once_the_link_is_back() {
    let d = Deux::new().await;
    std::fs::write(d.page().with_file_name("gros"), hasard(20_000_000)).unwrap();
    for coupure in [100, 5_000, 2_000_000] {
        d.lien.reste.store(coupure, SeqCst);
        let avant = d.lien.ouverts.load(SeqCst);
        d.a.copier("site").await.unwrap();
        assert!(d.lien.ouverts.load(SeqCst) >= avant + 2, "{coupure}");
        d.relu().await;
        std::fs::write(
            d.page().with_file_name(format!("n{coupure}")),
            hasard(3_000_000),
        )
        .unwrap();
    }
}

fn hasard(n: usize) -> Vec<u8> {
    let mut v = vec![0; n];
    let r = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&r, &mut v).unwrap();
    v
}

/// Il ne revient pas : l'erreur le dit, aucune copie n'est dite faite, et la suivante
/// marche.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_machine_is_said_and_no_copy_is_claimed() {
    let d = Deux::new().await;
    d.lien.absente.store(true, SeqCst);
    let e = d.a.copier("site").await.unwrap_err();
    assert!(
        e.code == "R1742" && e.texte.matches("« pc »").count() == 1,
        "{e}"
    );
    d.lien.absente.store(false, SeqCst);
    d.a.copier("site").await.unwrap();

    std::fs::write(d.page().with_file_name("neuf"), hasard(3_000_000)).unwrap();
    d.lien.reste.store(1_000_000, SeqCst);
    let lien = d.lien.clone();
    let couper = async move {
        while lien.reste.load(SeqCst) != TOUJOURS {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        lien.absente.store(true, SeqCst);
    };
    let (e, ()) = tokio::join!(d.a.copier("site"), couper);
    let e = e.unwrap_err();
    assert!(
        e.code == "R1742" && e.texte.matches("« pc »").count() == 1,
        "{e}"
    );
    d.lien.absente.store(false, SeqCst);
    assert_eq!(d.relu().await, 1);
    d.a.copier("site").await.unwrap();
    assert_eq!(d.relu().await, 2);
}

/// Un témoin, une machine sans ce disque, un nom inventé : rien n'est ouvert.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receiver_opens_only_its_backup_disks_to_trusted_machines() {
    let d = Deux::new().await;
    d.lien.de.lock().unwrap().role = Role::Temoin;
    assert_eq!(code(d.a.copier("site").await), "R1742");
    assert!(!d.depot().exists());
    d.lien.de.lock().unwrap().role = Role::Confiance;
    let supprimer = Command::Delete(ObjectKey {
        kind: Kind::Disque,
        namespace: "plateforme".parse().unwrap(),
        name: "loin".parse().unwrap(),
    });
    d.b.env.state.write(supprimer).await.unwrap();
    let e = d.a.copier("site").await.unwrap_err();
    assert!(
        e.code == "R1720" && e.texte.contains("« pc » répond"),
        "{e}"
    );
    assert!(!d.depot().exists());
}

/// La source est piratée : elle jette tout. Avec `--avant`, tout revient.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everything_thrown_away_comes_back_with_a_date() {
    let d = Deux::new().await;
    d.a.copier("site").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let avant = maintenant();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    d.jeter_tout().await;
    let mut l = d.a.coffre.clone().restaurer(demande("site"));
    let (e, fin) = suite(&mut l).await;
    assert!(fin.is_some() && e["code"].is_string(), "{e}");
    std::fs::write(d.page(), "chiffré par un pirate").unwrap();
    let (fin, code) = d.restaurer(Some(avant)).await;
    assert_eq!(code, 0, "{fin}");
    assert_eq!(std::fs::read(d.page()).unwrap(), b"bonjour");
    // Avant la première copie, il n'y avait rien.
    let mut r = demande("site");
    r.avant = Some(1_000_000);
    let mut l = d.a.coffre.clone().restaurer(r);
    let (e, _) = suite(&mut l).await;
    assert_eq!(e["code"], "R1726", "{e}");
}

impl Deux {
    /// Ce que ferait une source piratée, par le lien.
    async fn jeter_tout(&self) {
        use ruche_coffre::distant::Requete;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let q = json!({ "disque": "loin", "numero": 1, "but": "Copier" });
        let mut flux = self.lien.ouvrir(2, q.to_string().into()).await.unwrap();
        let mut noms = vec![];
        for x in walk(&self.depot()) {
            let nom = x.strip_prefix(self.depot()).unwrap().to_str().unwrap();
            noms.push(nom.to_owned());
        }
        let lire = async |flux: &mut Box<dyn Tuyau>| {
            let n = flux.read_u32().await.unwrap();
            let mut t = vec![0; n as usize];
            flux.read_exact(&mut t).await.unwrap();
            String::from_utf8(t).unwrap()
        };
        assert_eq!(lire(&mut flux).await, r#"{"Ok":null}"#);
        for nom in noms {
            let q = ruche_coffre::distant::entete(&Requete::Jeter(nom)).unwrap();
            flux.write_all(&q).await.unwrap();
            lire(&mut flux).await;
        }
        flux.shutdown().await.unwrap();
        let mut fin = vec![];
        let _ = flux.read_to_end(&mut fin).await;
        assert!(vide(&self.depot().join("snapshots")));
    }
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    for e in std::fs::read_dir(d).unwrap() {
        let p = e.unwrap().path();
        match p.is_dir() {
            true => v.extend(walk(&p)),
            false => v.push(p),
        }
    }
    v
}
