//! Une machine copie sur le disque d'une autre. Le lien est un tube d'ici, qui se coupe sur
//! demande ; le vrai est dans `tests/restaurer_cluster`.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::task::{Context, Poll};

use ruche_api::Tuyau;
use ruche_lien::{ClePublique, Identite, Machine, Role};
use ruche_state::{Forme, Registre};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, duplex,
};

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
    /// Le fil, qui ne porte qu'une chose à la fois, et ses octets par seconde ; 0 : sans
    /// limite.
    fil: Arc<tokio::sync::Mutex<()>>,
    porte: AtomicU64,
}

/// Fait passer par le fil ce qui va de `ici` à `la`.
async fn fil(mut ici: impl AsyncRead + Unpin, mut la: impl AsyncWrite + Unpin, l: Fil) {
    let mut b = vec![0; 64 << 10];
    while let Ok(n @ 1..) = ici.read(&mut b).await {
        let _tour = l.0.lock().await;
        tokio::time::sleep(Duration::from_secs_f64(n as f64 / l.1 as f64)).await;
        if la.write_all(&b[..n]).await.is_err() {
            return;
        }
    }
    let _ = la.shutdown().await;
}

struct Fil(Arc<tokio::sync::Mutex<()>>, u64);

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
            let porte = self.porte.load(SeqCst);
            let la = match porte {
                0 => la,
                _ => {
                    let (nous, bout) = duplex(64 << 10);
                    let ((r1, w1), (r2, w2)) = (tokio::io::split(la), tokio::io::split(nous));
                    let l = || Fil(self.fil.clone(), porte);
                    tokio::spawn(fil(r1, w2, l()));
                    tokio::spawn(fil(r2, w1, l()));
                    bout
                }
            };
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

async fn declarer(e: &Essais, dossier: &Path, fin: &str) {
    let dossier = dossier.display();
    e.poser(&format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"pc\"\ndossier = \"{dossier}\"\nusage = \"sauvegarde\"\n{fin}",
    ))
    .await;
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
    let annonce = ruche_state::Annonce::ici().ecriture(2);
    e.env.state.write(annonce).await.unwrap();
    r
}

impl Deux {
    /// Déclare le disque sur les deux, avec ces lignes de plus.
    async fn disque(&self, fin: &str) {
        for e in [&self.a, &self.b] {
            declarer(e, self.b.disque.path(), fin).await;
        }
    }

    async fn new() -> Deux {
        let (a, b) = (Essais::new().await, Essais::new().await);
        relier(&a, "ici", "pc").await;
        let r = relier(&b, "pc", "ici").await;
        for e in [&a, &b] {
            declarer(e, b.disque.path(), "").await;
        }
        let lien = Arc::new(Lien {
            la_bas: b.coffre.clone(),
            de: Mutex::new(r.machines[1].clone()),
            reste: Arc::new(AtomicI64::new(TOUJOURS)),
            absente: false.into(),
            ouverts: 0.into(),
            fil: Arc::default(),
            porte: 0.into(),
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

/// Pendant une longue copie, le fil est libre au moins la moitié du temps, une fois mesuré.
/// Avec `debit_max`, dès le premier octet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sites_stay_fast_during_a_copy() {
    let d = Deux::new().await;
    let porte = 20 << 20;
    d.lien.porte.store(porte, SeqCst);
    // Un site qui veut passer trouve-t-il le fil libre ? À compter de `apres` octets.
    let regarder = async |apres: u64| {
        let (mut libre, mut vus) = (0, 0);
        loop {
            tokio::time::sleep(Duration::from_millis(3)).await;
            if arrives(&d.depot()) >= apres {
                vus += 1;
                libre += u32::from(d.lien.fil.try_lock().is_ok());
            }
            if arrives(&d.depot()) >= apres + (40 << 20) {
                return f64::from(libre) / f64::from(vus);
            }
        }
    };
    std::fs::write(d.page(), hasard(80 << 20)).unwrap();
    let (fait, libre) = tokio::join!(d.a.copier("site"), regarder(17 << 20));
    fait.unwrap();
    assert!(libre > 0.4, "sans réglage : {libre}");

    d.disque("debit_max = \"5Mi\"\npart_max = 95\n").await;
    let la = arrives(&d.depot());
    std::fs::write(d.page(), hasard(20 << 20)).unwrap();
    let debut = std::time::Instant::now();
    d.a.copier("site").await.unwrap();
    let dure = debut.elapsed().as_secs_f64();
    assert!(
        dure > 3.5 && arrives(&d.depot()) > la + (19 << 20),
        "{dure}"
    );

    // Restaurer n'attend pas.
    d.lien.porte.store(0, SeqCst);
    let debut = std::time::Instant::now();
    assert_eq!(d.restaurer(None).await.1, 0);
    assert!(debut.elapsed().as_secs_f64() < dure);
}

/// Octets des paquets déjà rangés.
fn arrives(depot: &Path) -> u64 {
    let Ok(dossiers) = std::fs::read_dir(depot.join("data")) else {
        return 0;
    };
    let fichiers = dossiers.flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap());
    fichiers
        .map(|f| f.unwrap().metadata().map_or(0, |m| m.len()))
        .sum()
}

/// La source est perdue : la machine qui a le disque rend son dépôt, d'aujourd'hui ou
/// d'avant, et restic le lit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receiver_gives_the_repository_back_without_the_source() {
    use super::super::rendre::commande;
    let d = Deux::new().await;
    d.a.copier("site").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let avant = maintenant();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    d.jeter_tout().await;
    let vers = tempfile::tempdir().unwrap();
    let mot = d.a.mot().await;
    let bien = |c: std::process::ExitCode| {
        format!("{c:?}") == format!("{:?}", std::process::ExitCode::SUCCESS)
    };
    let perdu = vers.path().join("perdu");
    assert!(bien(commande(&d.depot(), &perdu, Some(avant))));
    d.a.restic(&perdu, &mot, &["check", "--read-data"]);
    let rendu = tempfile::tempdir().unwrap();
    let la = rendu.path().to_str().unwrap();
    d.a.restic(&perdu, &mot, &["restore", "latest", "--target", la]);
    let page = walk(rendu.path()).into_iter().find(|p| p.ends_with("page"));
    assert_eq!(std::fs::read(page.unwrap()).unwrap(), b"bonjour");
    // Jamais par-dessus autre chose, ni dans le dépôt, ni un dépôt vide.
    assert!(!bien(commande(&d.depot(), &perdu, Some(avant))));
    assert!(!bien(commande(&d.depot(), &d.depot().join("ici"), None)));
    assert!(!bien(commande(
        &d.depot(),
        &vers.path().join("rien"),
        Some(1_000_000)
    )));
    assert!(!vers.path().join("rien").exists());
    assert!(!bien(commande(
        d.b.disque.path(),
        &vers.path().join("rien"),
        None
    )));
}
