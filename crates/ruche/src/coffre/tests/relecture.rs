//! La relecture de nuit vue du démon : ce qui est relu, réparé, dit, et qui passe devant.

use super::super::relecture::Etape;
use super::super::service::{Coffre, Delais, Lanceur};
use super::horaire::Fausse;
use super::loin::Deux;
use super::s3::{Loin, PREFIXE};
use super::*;

const JOUR: i64 = 20_000;
const DEUX: &str = "[sauvegarde]\nvers = [\"coffre\", \"second\"]\n";

/// Du contenu qui ne se compresse pas.
fn hasard(n: usize) -> Vec<u8> {
    let mut o = vec![0; n];
    let source = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&source, &mut o).unwrap();
    o
}

/// Tous les paquets d'un dépôt.
fn donnees(depot: &Path) -> Vec<PathBuf> {
    let mut tous = vec![];
    for d in std::fs::read_dir(depot.join("data")).unwrap() {
        let d = std::fs::read_dir(d.unwrap().path()).unwrap();
        tous.extend(d.map(|f| f.unwrap().path()));
    }
    tous.sort_by_key(|f| std::fs::metadata(f).unwrap().len());
    tous
}

fn abimer(octets: &mut [u8]) {
    octets.iter_mut().step_by(1000).for_each(|o| *o ^= 1);
}

/// Un secteur change sous le plus gros paquet.
pub(super) fn gater(depot: &Path) -> PathBuf {
    let f = donnees(depot).pop().unwrap();
    let mut o = std::fs::read(&f).unwrap();
    abimer(&mut o);
    std::fs::write(&f, o).unwrap();
    f
}

pub(super) fn codes(c: &Coffre, code: &str) -> Vec<String> {
    let siens = c.problemes().into_iter().filter(|p| p["code"] == code);
    siens
        .map(|p| format!("{} : {}", p["titre"], p["detail"]))
        .collect()
}

/// Trente nuits de suite, sans rien qui les gêne.
async fn mois(c: &Coffre, de: i64) {
    for j in de..de + 30 {
        attendre_nuit(c, j).await;
    }
}

/// Un ménage, demandé par une réparation, passe devant : la nuit reprend après.
pub(super) async fn attendre_nuit(c: &Coffre, jour: i64) {
    for _ in 0..200 {
        if c.nuit(jour).await == Etape::Finie {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("la nuit {jour} ne finit pas");
}

/// Le ménage passe l'ancien paquet à la corbeille, une fois ce qui le remplace relu.
async fn range(f: &Path) {
    for _ in 0..200 {
        if !f.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("toujours là");
}

impl Essais {
    pub(super) fn page(&self) -> PathBuf {
        self.hote.volumes.join("m_site/v/page")
    }

    pub(super) async fn remplir(&self, sauvegarde: &str, taille: usize) {
        self.service("site", "exemple.org/site", sauvegarde).await;
        std::fs::create_dir_all(self.page().parent().unwrap()).unwrap();
        std::fs::write(self.page(), hasard(taille)).unwrap();
        self.tout_copier().await;
    }

    pub(super) async fn tout_copier(&self) {
        for f in self.coffre.copier(&cle_de("site")).await.unwrap() {
            f.resultat.unwrap();
        }
    }

    pub(super) fn regle(&self, delais: Delais) -> Arc<Coffre> {
        let ici = ici(&self.env, &self.local, &self.audit);
        let hote = Box::new(self.hote.clone());
        let (state, ring) = (self.env.state.clone(), self.env.ring.clone());
        Coffre::new(state, ring, ici, hote, Lanceur::Fil, delais)
    }
}

/// Le disque qui s'use perd des blocs ; l'autre les rend, et `restic` relit tout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damage_is_repaired_from_the_other_disk() {
    let e = Essais::avec_menage().await;
    let second = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("second", second.path()).await;
    e.remplir(DEUX, 9_000_000).await;
    let f = gater(&e.depot());
    // Le volume a changé depuis : seule l'autre copie a encore ces blocs.
    std::fs::write(e.page(), "autre chose").unwrap();
    mois(&e.coffre, JOUR).await;
    assert_eq!(codes(&e.coffre, "W1690"), [""; 0]);
    range(&f).await;
    assert_eq!(e.relire().await.len(), 1);
}

/// Un seul disque : rien ne rend ces blocs, et c'est dit, avec le service et ses copies.
/// Une nouvelle copie les renvoie, et l'alerte part.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unrepairable_damage_names_the_service_and_goes_away() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 3_000_000)
        .await;
    mois(&e.coffre, JOUR).await;
    assert_eq!(codes(&e.coffre, "W1690"), [""; 0]);
    gater(&e.depot());
    mois(&e.coffre, JOUR + 30).await;
    let dits = codes(&e.coffre, "W1690");
    assert_eq!(dits.len(), 1, "{dits:?}");
    assert!(
        dits[0].contains("m/site : copies abîmées sur « coffre »"),
        "{dits:?}"
    );
    assert!(
        dits[0].contains(" du ") && dits[0].contains("aucun autre disque"),
        "{dits:?}"
    );
    // Le même fichier, réécrit : son contenu est relu et renvoyé.
    let page = std::fs::read(e.page()).unwrap();
    std::fs::write(e.page(), page).unwrap();
    e.tout_copier().await;
    mois(&e.coffre, JOUR + 60).await;
    assert_eq!(codes(&e.coffre, "W1690"), [""; 0]);
}

/// Celui qui tient les copies d'une autre machine les relit sans clé, ne dit que des
/// nombres, et la source répare depuis son propre disque.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receiver_rereads_and_the_source_repairs() {
    let vite = Delais {
        menage_apres: Duration::from_millis(50),
        ..delais()
    };
    let d = Deux::avec(vite.clone(), vite).await;
    let vers = "[sauvegarde]\nvers = [\"coffre\", \"loin\"]\n";
    d.a.service("site", "exemple.org/site", vers).await;
    std::fs::write(d.page(), hasard(9_000_000)).unwrap();
    d.a.tout_copier().await;
    attendre_nuit(&d.a.coffre, JOUR).await;
    let f = gater(&d.depot());
    let nom = f.file_name().unwrap().to_str().unwrap().to_owned();
    let avant = donnees(&d.depot()).len();
    mois(&d.b.coffre, JOUR).await;
    let dits = codes(&d.b.coffre, "W1690");
    assert_eq!(dits.len(), 1, "{dits:?}");
    assert!(
        dits[0].contains("les copies de « ici »") && dits[0].contains("1 fichier"),
        "{dits:?}"
    );
    assert!(!dits[0].contains("site"), "{dits:?}");
    assert!(
        d.depot()
            .join(format!("corbeille/.relus/data/{}/{nom}", &nom[..2]))
            .exists()
    );
    attendre_nuit(&d.a.coffre, JOUR + 1).await;
    assert_eq!(codes(&d.a.coffre, "W1690"), [""; 0]);
    assert!(donnees(&d.depot()).len() > avant);
    range(&f).await;
    let mot = d.a.mot().await;
    d.a.restic(&d.depot(), &mot, &["check", "--read-data"]);
}

/// Une copie qui commence, une restauration ou l'arrêt : la nuit s'arrête, et reprend où
/// elle en était, même après un redémarrage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reread_gives_way_and_resumes() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 40_000_000)
        .await;
    let paquets = donnees(&e.depot());
    let total: u64 = paquets
        .iter()
        .map(|f| std::fs::metadata(f).unwrap().len())
        .sum();
    // Trente jours de retard : tout est dû, et demande deux secondes et demie.
    e.coffre.nuit(JOUR).await;
    let lus = |quoi: &str| -> u64 {
        let o = e.local.lire("coffre/relecture").unwrap().unwrap();
        let v: Value = serde_json::from_slice(&o).unwrap();
        v["depots"]["coffre/machine-1-1"]["relu"][quoi]
            .as_u64()
            .unwrap()
    };
    let avant = lus("fichiers");
    let lent = || {
        e.regle(Delais {
            relecture_debit: total * 2 / 5,
            ..delais()
        })
    };
    let c = lent();
    let occupe = c.occuper();
    assert_eq!(c.nuit(JOUR + 30).await, Etape::Remise);
    drop(occupe);
    let nuit = tokio::spawn({
        let c = c.clone();
        async move { c.nuit(JOUR + 30).await }
    });
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let debut = Instant::now();
    let occupe = c.occuper();
    assert_eq!(nuit.await.unwrap(), Etape::Remise);
    assert!(
        debut.elapsed() < Duration::from_secs(3),
        "{:?}",
        debut.elapsed()
    );
    drop(occupe);
    let deja = lus("octets");
    assert!(deja > total / 10, "{deja} sur {total}");
    // Redémarré, il ne relit pas ce qui l'était : chaque fichier est fini une fois.
    attendre_nuit(&lent(), JOUR + 30).await;
    let autres = ["index", "snapshots", "keys"];
    let autres = autres.map(|d| std::fs::read_dir(e.depot().join(d)).unwrap().count());
    let tous = paquets.len() + autres.iter().sum::<usize>();
    assert_eq!(lus("fichiers") - avant, tous as u64);
}

/// Sans disque, rien ne tourne et rien ne s'écrit. Débranché, il n'est pas dit abîmé.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_runs_without_a_disk() {
    let e = Essais::new().await;
    let k = ObjectKey {
        kind: Kind::Disque,
        namespace: "plateforme".parse().unwrap(),
        name: "coffre".parse().unwrap(),
    };
    e.env.state.write(Command::Delete(k)).await.unwrap();
    assert_eq!(e.coffre.nuit(JOUR).await, Etape::Finie);
    assert_eq!(e.local.lire("coffre/relecture").unwrap(), None);
    e.declarer_disque("coffre", Path::new("/nulle/part")).await;
    assert_eq!(e.coffre.nuit(JOUR).await, Etape::Ratee);
    assert_eq!(codes(&e.coffre, "W1690"), [""; 0]);
}

/// Un S3 : la liste et une petite part suffisent à voir, et la réparation y écrit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s3_is_sampled_and_repaired() {
    let l = Loin::new().await;
    let vers = "[sauvegarde]\nvers = [\"coffre\", \"loin\"]\n";
    l.e.remplir(vers, 5_000_000).await;
    attendre_nuit(&l.e.coffre, JOUR).await;
    // Ce que la référence annonce.
    l.faux.recues();
    attendre_nuit(&l.e.coffre, JOUR + 1).await;
    let requetes = l.faux.recues();
    let combien = |m: &str| requetes.iter().filter(|r| r.methode == m).count();
    // Le verrou : posé, puis rendu.
    assert_eq!((combien("PUT"), combien("DELETE")), (1, 1));
    assert!(requetes.len() <= 25, "{}", requetes.len());
    // Un objet s'abîme.
    {
        let mut etat = l.faux.etat();
        let data = format!("{PREFIXE}/machine-1-1/data/");
        let mut siens: Vec<_> = etat.objets.iter_mut().collect();
        siens.retain(|(k, _)| k.starts_with(&data));
        let gros = siens
            .into_iter()
            .max_by_key(|(_, v)| v.last().unwrap().octets.as_ref().map(Vec::len));
        let v = gros.unwrap().1.last_mut().unwrap();
        abimer(v.octets.as_mut().unwrap());
    }
    attendre_nuit(&l.e.coffre, JOUR + 2).await;
    assert_eq!(codes(&l.e.coffre, "W1690"), [""; 0]);
    let d = tempfile::tempdir().unwrap();
    l.faux
        .verser_de(&format!("{PREFIXE}/machine-1-1"), d.path());
    let mot = l.e.mot().await;
    let lu = l.e.restic(d.path(), &mot, &["dump", "latest", "/v/page"]);
    assert_eq!(lu, std::fs::read(l.e.page()).unwrap());
}

/// Un essai de restauration occupe déjà la machine : la nuit attend, et celle en cours lui
/// laisse la place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trial_goes_before_the_night() {
    let e = Essais::new().await;
    let [dedans, va] = e.lente().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 40_000_000)
        .await;
    e.coffre.nuit(JOUR).await;
    let c = e.regle(Delais {
        relecture_debit: 10_000_000,
        ..delais()
    });
    let nuit = tokio::spawn({
        let c = c.clone();
        async move { c.nuit(JOUR + 30).await }
    });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(!nuit.is_finished());
    let base = cle_de("base");
    let (r, ()) = tokio::join!(c.essayer_base(&base, None, 1), async {
        attendre(|| dedans.exists()).await;
        assert_eq!(nuit.await.unwrap(), Etape::Remise);
        assert_eq!(c.nuit(JOUR + 30).await, Etape::Remise);
        std::fs::write(va, "").unwrap();
    });
    assert_eq!(r.unwrap().json()["resultat"], "identique");
    let c = e.regle(delais());
    attendre_nuit(&c, JOUR + 30).await;
}

/// L'heure est celle de l'horloge donnée : une nuit par jour, et trente jours sans relire
/// se disent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_night_has_its_turn() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 1000).await;
    let debut = JOUR * 86_400 + 3 * 3600;
    let h = Fausse::new(debut);
    let tache = tokio::spawn({
        let (c, h) = (e.coffre.clone(), h.clone());
        async move { c.relire_la_nuit(&*h).await }
    });
    let fini = |e: &Essais| -> Option<i64> {
        let o = e.local.lire("coffre/relecture").unwrap()?;
        let v: Value = serde_json::from_slice(&o).unwrap();
        v["finis"]["coffre"].as_i64()
    };
    let attendre = async |jour: i64| {
        for _ in 0..200 {
            if fini(&e) == Some(jour) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{:?} au lieu de {jour}", fini(&e));
    };
    attendre(JOUR).await;
    h.passe(debut + 2 * 3600);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fini(&e), Some(JOUR));
    h.passe(debut + 86_400);
    attendre(JOUR + 1).await;
    e.coffre.arreter().await;
    tokio::time::timeout(Duration::from_secs(5), tache)
        .await
        .unwrap()
        .unwrap();
    let disques = std::collections::BTreeSet::from(["coffre".to_owned()]);
    let dits = |jours: i64| {
        let quand = u64::try_from(debut + jours * 86_400).unwrap();
        let tous = e.coffre.abimes(&disques, quand);
        tous.iter().map(|s| s.code).collect::<Vec<_>>()
    };
    assert_eq!(dits(30), [""; 0]);
    assert_eq!(dits(31), ["W1691"]);
}

const UN: &str = "[sauvegarde]\nvers = [\"coffre\"]\n";

/// Une copie par contenu, chacune avec un fichier de plus : un paquet de données par copie.
async fn copies(e: &Essais, sauvegarde: &str, contenus: &[Vec<u8>]) {
    e.service("site", "exemple.org/site", sauvegarde).await;
    std::fs::create_dir_all(e.page().parent().unwrap()).unwrap();
    for (n, c) in contenus.iter().enumerate() {
        std::fs::write(e.page().with_file_name(format!("f{n}")), c).unwrap();
        e.tout_copier().await;
    }
}

/// Les paquets de plus de 90 000 octets : les fichiers, pas leurs listes.
fn gros(depot: &Path) -> Vec<PathBuf> {
    let gros = |f: &PathBuf| std::fs::metadata(f).unwrap().len() > 90_000;
    donnees(depot).into_iter().filter(gros).collect()
}

fn six() -> Vec<Vec<u8>> {
    (0..6).map(|_| hasard(100_000)).collect()
}

fn casser(f: &Path) {
    let mut o = std::fs::read(f).unwrap();
    abimer(&mut o);
    std::fs::write(f, o).unwrap();
}

/// Un paquet disparaît sans bruit : la relecture ne voit que ce qui est là. Il est repris de
/// l'autre disque ; sans autre disque, il est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vanished_pack_is_repaired_or_told() {
    for deux in [true, false] {
        let e = Essais::avec_menage().await;
        let second = tempfile::tempdir_in("/dev/shm").unwrap();
        e.declarer_disque("second", second.path()).await;
        e.remplir(if deux { DEUX } else { UN }, 9_000_000).await;
        std::fs::write(e.page(), "autre chose").unwrap();
        e.tout_copier().await;
        mois(&e.coffre, JOUR).await;
        std::fs::remove_file(donnees(&e.depot()).pop().unwrap()).unwrap();
        mois(&e.coffre, JOUR + 30).await;
        let dits = codes(&e.coffre, "W1690");
        match deux {
            true => {
                assert_eq!(dits, [""; 0]);
                assert_eq!(e.relire().await.len(), 2);
            }
            false => assert!(dits[0].contains("m/site : copies abîmées"), "{dits:?}"),
        }
    }
}

/// Le fichier d'une copie ne s'ouvre plus : c'est dit, chez soi et chez celui qui le tient.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_copy_file_is_told() {
    let d = Deux::new().await;
    let vers = "[sauvegarde]\nvers = [\"coffre\", \"loin\"]\n";
    d.a.service("site", "exemple.org/site", vers).await;
    d.a.tout_copier().await;
    attendre_nuit(&d.a.coffre, JOUR).await;
    for depot in [d.a.depot(), d.depot()] {
        let mut copies = std::fs::read_dir(depot.join("snapshots")).unwrap();
        casser(&copies.next().unwrap().unwrap().path());
    }
    mois(&d.b.coffre, JOUR).await;
    mois(&d.a.coffre, JOUR + 1).await;
    let dits = codes(&d.b.coffre, "W1690");
    assert!(
        dits.len() == 1 && dits[0].contains("1 fichier(s)"),
        "{dits:?}"
    );
    let dits = codes(&d.a.coffre, "W1690");
    for disque in ["coffre", "loin"] {
        let quoi = format!("dépôt abîmé sur « {disque} »");
        let dit = dits.iter().find(|d| d.contains(&quoi));
        assert!(dit.is_some_and(|d| d.contains("1 copie(s)")), "{dits:?}");
    }
}

/// Un verrou illisible dans un S3 : un essai par jour, et rien de retéléchargé.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_s3_is_not_paid_again_and_again() {
    let l = Loin::new().await;
    l.e.remplir("[sauvegarde]\nvers = [\"loin\"]\n", 5_000_000)
        .await;
    attendre_nuit(&l.e.coffre, JOUR).await;
    let lus = |requetes: &[super::s3::faux_s3::Recue]| {
        let data = requetes.iter().filter(|r| r.methode == "GET");
        data.filter(|r| r.cle.contains("/data/")).count()
    };
    l.faux.recues();
    attendre_nuit(&l.e.coffre, JOUR + 1).await;
    assert!(lus(&l.faux.recues()) > 0);
    let config = format!("{PREFIXE}/machine-1-1/config");
    let mut mauvais = l.faux.etat().actuel(&config).unwrap().clone();
    let verrou = format!("{PREFIXE}/machine-1-1/locks/{}", "ab".repeat(32));
    mauvais.octets = Some(b"?".to_vec());
    l.faux.etat().objets.insert(verrou.clone(), vec![mauvais]);
    for passage in 0..5 {
        l.e.coffre.nuit(JOUR + 2).await;
        let requetes = l.faux.recues();
        assert_eq!(lus(&requetes), 0, "{passage}");
        assert!(
            passage == 0 || requetes.is_empty(),
            "{passage} : {}",
            requetes.len()
        );
    }
    // Dérangée pendant son tirage, la nuit ne le refait pas non plus.
    l.faux.etat().objets.remove(&verrou);
    l.faux.etat().debit = Some(4_000_000);
    let nuit = tokio::spawn({
        let c = l.e.coffre.clone();
        async move { c.nuit(JOUR + 3).await }
    });
    attendre(|| lus(&l.faux.etat().recues) > 0).await;
    let occupe = l.e.coffre.occuper();
    assert_eq!(nuit.await.unwrap(), Etape::Remise);
    drop(occupe);
    l.faux.etat().debit = None;
    l.faux.recues();
    attendre_nuit(&l.e.coffre, JOUR + 3).await;
    assert_eq!(lus(&l.faux.recues()), 0);
}

/// L'essai de fichiers d'un S3, coupé en route, n'est pas repayé avant le lendemain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_file_trial_waits_for_the_next_day() {
    let l = Loin::new().await;
    l.e.remplir("[sauvegarde]\nvers = [\"loin\"]\n", 5_000_000)
        .await;
    let c = &l.e.coffre;
    let siens = c.disques_a_nous().into_iter();
    let d = siens
        .filter_map(|(_, d)| d)
        .find(|d| d.name.as_str() == "loin");
    let d = d.unwrap();
    let essayer = async |jour: i64| {
        let quand = jour * 86_400 + 10 * 3600;
        c.essayer_fichiers(&d, "m/site", &[], quand).await
    };
    let combien = || l.faux.recues().len();
    l.faux.etat().debit = Some(4_000_000);
    let data = || {
        let etat = l.faux.etat();
        let mut lus = etat.recues.iter().filter(|r| r.methode == "GET");
        lus.any(|r| r.cle.contains("/data/"))
    };
    combien();
    let (r, ()) = tokio::join!(essayer(JOUR), async {
        attendre(data).await;
        let occupe = c.occuper();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        drop(occupe);
    });
    assert!(r.is_err());
    l.faux.etat().debit = None;
    combien();
    let e = essayer(JOUR).await.unwrap_err();
    assert!(e.to_string().contains("demain"), "{e}");
    assert_eq!(combien(), 0);
    // Au bout, il peut se refaire quand on veut.
    for _ in 0..2 {
        assert_eq!(essayer(JOUR + 1).await.unwrap().0.differents, 0);
        assert!(combien() > 0);
    }
}

/// Celle qui garde une lecture ouverte chez son hôte ne suspend que ses propres copies, et
/// pas longtemps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_visit_only_holds_its_own_copies() {
    let recoit = Delais {
        visite: Duration::from_secs(4),
        ..delais()
    };
    let d = Deux::avec(delais(), recoit).await;
    d.a.tout_copier().await;
    d.b.remplir("[sauvegarde]\nvers = [\"loin\"]\n", 1_000_000)
        .await;
    let b = &d.b.coffre;
    attendre_nuit(b, JOUR).await;
    // Le dépôt de l'hôte s'abîme ; celui de l'autre machine aussi.
    casser(&gros(&d.b.disque.path().join("machine-1-1"))[0]);
    casser(&donnees(&d.depot())[0]);
    let siens = d.a.coffre.disques_a_nous().into_iter();
    let loin = siens
        .filter_map(|(_, d)| d)
        .find(|d| d.name.as_str() == "loin");
    let depuis = super::super::restaurer::Depuis {
        disque: loin.unwrap(),
        depot: super::super::restaurer::Ou::Ici,
        avant: None,
    };
    let usage = super::super::processus::Usage::Lire;
    let visite =
        d.a.coffre
            .relire(&depuis, usage, vec![], None)
            .await
            .unwrap();
    let debut = Instant::now();
    assert_eq!(b.nuit(JOUR + 30).await, Etape::Remise);
    let dits = codes(b, "W1690");
    assert!(
        dits.len() == 1 && dits[0].contains("m/site : copies abîmées"),
        "{dits:?}"
    );
    // Toujours ouverte, elle n'attend plus.
    attendre_nuit(b, JOUR + 30).await;
    assert!(debut.elapsed() >= Duration::from_secs(4));
    let dits = codes(b, "W1690");
    assert!(
        dits.iter().any(|d| d.contains("les copies de « ici »")),
        "{dits:?}"
    );
    drop(visite);
}

/// Une réparation trop longue pour une nuit continue les suivantes, et le dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_repair_goes_on_night_after_night() {
    let mut e = Essais::new().await;
    e.coffre = e.regle(Delais {
        soin: (250_000, 250_000),
        ..delais()
    });
    let contenus = six();
    copies(&e, UN, &contenus).await;
    e.coffre.nuit(JOUR).await;
    let paquets = gros(&e.depot());
    paquets.iter().for_each(|f| casser(f));
    // Un essai les a vus, pas encore la relecture.
    let nom = |f: &PathBuf| f.file_name().unwrap().to_str().unwrap().to_owned();
    let suspects = paquets
        .iter()
        .map(|f| ruche_coffre::Empreinte::lire(&nom(f)).unwrap());
    let depot = Some("machine-1-1".to_owned());
    let essai = super::super::relecture::EssaiFichiers::default();
    let relectures = &e.coffre.relectures;
    relectures.garder_essai("coffre", depot, "m/site", essai, suspects.collect());
    e.coffre.nuit(JOUR + 1).await;
    let dits = codes(&e.coffre, "W1690");
    assert!(
        dits[0].contains("2 bloc(s)") && dits[0].contains("pas encore été regardé"),
        "{dits:?}"
    );
    // Chacun a son tour, et ceux d'avant restent dits.
    for (nuit, blocs) in [(2, 4), (3, 6), (4, 6)] {
        e.coffre.nuit(JOUR + nuit).await;
        let dits = codes(&e.coffre, "W1690");
        assert!(
            dits[0].contains(&format!("{blocs} bloc(s)")),
            "{nuit} : {dits:?}"
        );
    }
}

/// Un ménage, une lecture ou une restauration en cours, ici ou sur l'autre disque : la nuit
/// attend. Et pendant qu'elle répare, elle le dit aux autres.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn night_and_the_others_wait_for_each_other() {
    let e = Essais::new().await;
    let second = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("second", second.path()).await;
    e.remplir(DEUX, 3_000_000).await;
    let c = &e.coffre;
    attendre_nuit(c, JOUR).await;
    let (ici, autre) = (c.menages.acces("coffre"), c.menages.acces("second"));
    // Rien à réparer encore : seul le disque relu compte.
    ici.menage.send_replace(true);
    assert_eq!(c.nuit(JOUR + 30).await, Etape::Remise);
    ici.menage.send_replace(false);
    let f = gater(&e.depot());
    std::fs::write(e.page(), "autre chose").unwrap();
    let avant = donnees(&e.depot()).len();
    autre.menage.send_replace(true);
    assert_eq!(c.nuit(JOUR + 30).await, Etape::Remise);
    autre.menage.send_replace(false);
    autre.veulent.send_replace(1);
    assert_eq!(c.nuit(JOUR + 30).await, Etape::Remise);
    autre.veulent.send_replace(0);
    assert_eq!(donnees(&e.depot()).len(), avant);
    // L'autre disque se fige : la réparation dure, et se voit.
    let mut range = ici.menage.subscribe();
    let nuit = tokio::spawn({
        let c = c.clone();
        async move { c.nuit(JOUR + 31).await }
    });
    range.wait_for(|m| *m).await.unwrap();
    nuit.await.unwrap();
    assert!(!*ici.menage.borrow());
    assert!(f.exists() && donnees(&e.depot()).len() > avant);
}

/// Le disque où la réparation cherche répond mal, et une copie le veut : elle n'attend pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_to_the_source_disk_stops_a_repair() {
    let e = Essais::new().await;
    let second = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("second", second.path()).await;
    e.remplir(DEUX, 3_000_000).await;
    let c = e.regle(Delais {
        muet: Duration::from_secs(60),
        ..delais()
    });
    attendre_nuit(&c, JOUR).await;
    gater(&e.depot());
    let gel = second.path().join("gel");
    std::fs::create_dir(&gel).unwrap();
    let (ici, autre) = (c.menages.acces("coffre"), c.menages.acces("second"));
    let mut range = ici.menage.subscribe();
    let nuit = tokio::spawn({
        let c = c.clone();
        async move { c.nuit(JOUR + 30).await }
    });
    range.wait_for(|m| *m).await.unwrap();
    let mut veulent = autre.veulent.subscribe();
    veulent.wait_for(|n| *n == 1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let copie = c.menages.appeler("second");
    let fini = tokio::time::timeout(Duration::from_secs(15), range.wait_for(|m| !*m));
    let fini = fini.await.is_ok();
    std::fs::remove_dir(&gel).unwrap();
    drop(copie);
    assert!(fini, "elle attend toujours");
    nuit.await.unwrap();
}

/// Verrouillée au départ, une machine n'attend pas une heure de plus une fois ouverte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unlocking_wakes_the_night() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 1000).await;
    let ring = e.env.restarted();
    let c = e.avec(ici(&e.env, &e.local, &e.audit), ring.clone());
    let h = Fausse::new(JOUR * 86_400 + 3 * 3600);
    let tache = tokio::spawn({
        let c = c.clone();
        async move { c.relire_la_nuit(&*h).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let fini = || {
        let o = e.local.lire("coffre/relecture").unwrap();
        o.is_some_and(|o| {
            let v: Value = serde_json::from_slice(&o).unwrap();
            v["finis"]["coffre"] == JOUR
        })
    };
    assert!(!fini());
    ring.unlock(&e.env.shares[..2]).unwrap();
    attendre(fini).await;
    tache.abort();
}

/// Une machine sans la confiance de tous, ou un disque que personne n'a confirmé ici : ses
/// copies ne se relisent pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_trusted_copies_on_a_confirmed_disk_are_reread() {
    let d = Deux::new().await;
    d.a.tout_copier().await;
    casser(&donnees(&d.depot())[0]);
    let b = &d.b.coffre;
    let vus = || {
        let o = d.b.local.lire("coffre/relecture").unwrap();
        o.is_some_and(|o| String::from_utf8(o).unwrap().contains("machine-2-1"))
    };
    let places = d.b.local.lire("coffre/places").unwrap().unwrap();
    d.b.local.ecrire("coffre/places", b"{}").unwrap();
    attendre_nuit(b, JOUR).await;
    assert!(!vus());
    d.b.local.ecrire("coffre/places", &places).unwrap();
    let registre = ruche_state::Registre::lire(&d.b.env.state.read()).unwrap();
    let mut mefiant = registre.clone();
    mefiant.machines[1].role = ruche_lien::Role::Temoin;
    d.b.env.state.write(mefiant.ecriture()).await.unwrap();
    attendre_nuit(b, JOUR + 1).await;
    assert!(!vus());
    d.b.env.state.write(registre.ecriture()).await.unwrap();
    attendre_nuit(b, JOUR + 2).await;
    assert!(vus());
}

/// Un très gros dépôt ne prend pas toute la nuit aux autres.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_repository_does_not_take_the_whole_night() {
    let e = Essais::new().await;
    e.remplir(UN, 20_000_000).await;
    e.coffre.nuit(JOUR).await;
    let c = e.regle(Delais {
        relecture_debit: 1_000_000,
        relecture_temps: Duration::from_secs(2),
        ..delais()
    });
    let debut = Instant::now();
    assert_eq!(c.nuit(JOUR + 30).await, Etape::Remise);
    let pris = debut.elapsed();
    assert!(pris < Duration::from_secs(8), "{pris:?}");
}
