//! La relecture de nuit vue du démon : ce qui est relu, réparé, dit, et qui passe devant.

use super::super::relecture::{Etape, semaine};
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
fn gater(depot: &Path) -> PathBuf {
    let f = donnees(depot).pop().unwrap();
    let mut o = std::fs::read(&f).unwrap();
    abimer(&mut o);
    std::fs::write(&f, o).unwrap();
    f
}

fn codes(c: &Coffre, code: &str) -> Vec<String> {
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
async fn attendre_nuit(c: &Coffre, jour: i64) {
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
    fn page(&self) -> PathBuf {
        self.hote.volumes.join("m_site/v/page")
    }

    async fn remplir(&self, sauvegarde: &str, taille: usize) {
        self.service("site", "exemple.org/site", sauvegarde).await;
        std::fs::create_dir_all(self.page().parent().unwrap()).unwrap();
        std::fs::write(self.page(), hasard(taille)).unwrap();
        self.tout_copier().await;
    }

    async fn tout_copier(&self) {
        for f in self.coffre.copier(&cle_de("site")).await.unwrap() {
            f.resultat.unwrap();
        }
    }

    fn regle(&self, delais: Delais) -> Arc<Coffre> {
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
    // Deux nuits d'une même semaine : l'essai des fichiers n'y est pour rien.
    let semaine = |j| semaine(j, "loin", "m/site");
    let nuit = (JOUR..).find(|j| semaine(*j) == semaine(*j + 1)).unwrap();
    attendre_nuit(&d.a.coffre, nuit).await;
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
    attendre_nuit(&d.a.coffre, nuit + 1).await;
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
    let semaine = |j| semaine(j, "loin", "m/site");
    let nuit = (JOUR..).find(|j| semaine(*j) == semaine(*j + 1)).unwrap();
    attendre_nuit(&l.e.coffre, nuit).await;
    // Une nuit sans essai des fichiers : ce que la référence annonce.
    l.faux.recues();
    attendre_nuit(&l.e.coffre, nuit + 1).await;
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
    attendre_nuit(&l.e.coffre, nuit + 2).await;
    assert_eq!(codes(&l.e.coffre, "W1690"), [""; 0]);
    let d = tempfile::tempdir().unwrap();
    l.faux
        .verser_de(&format!("{PREFIXE}/machine-1-1"), d.path());
    let mot = l.e.mot().await;
    let lu = l.e.restic(d.path(), &mot, &["dump", "latest", "/v/page"]);
    assert_eq!(lu, std::fs::read(l.e.page()).unwrap());
}

/// Chaque semaine, des fichiers sont comparés à ce que la copie annonce : le volume, lui, a
/// changé, et ce n'est pas une erreur. Un export n'en est pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_are_sampled_every_week() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 100_000)
        .await;
    e.export("base", "echo données").await;
    e.copier("base").await.unwrap();
    std::fs::write(e.page(), "modifié").unwrap();
    attendre_nuit(&e.coffre, JOUR).await;
    let essais = |c: &Coffre| c.relectures.essais()["coffre"].clone();
    let premier = essais(&e.coffre);
    let site = &premier["m/site"];
    assert_eq!(
        (site.fichiers, site.octets, site.differents),
        (1, 100_000, 0)
    );
    assert_eq!(premier["m/base"].fichiers, 0);
    // Le lendemain ou la semaine d'après.
    e.tout_copier().await;
    attendre_nuit(&e.coffre, JOUR).await;
    assert_eq!(essais(&e.coffre), premier);
    attendre_nuit(&e.coffre, JOUR + 7).await;
    let second = essais(&e.coffre);
    assert_ne!(second["m/site"].copie, site.copie);
    assert_eq!(codes(&e.coffre, "W1690"), [""; 0]);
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
