//! Trois copies de l'état reliées en mémoire, avec des délais de 1,5 s au lieu
//! de 15.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use ruche_lien::{ClePublique, Identite, Machine, Role};
use ruche_state::{
    Applied, Command, Forme, Options, Pairs, Placement, Registre, StateError, StateNode, Vue,
};
use tempfile::TempDir;

const ELECTION: Duration = Duration::from_millis(1500);
const LONGTEMPS: Duration = Duration::from_secs(15);

fn machine(id: u64, role: Role) -> Machine {
    Machine {
        id,
        nom: format!("m{id}").parse().unwrap(),
        cle: ClePublique::depuis([id as u8; 32]),
        role,
        adresses: vec![],
    }
}

#[derive(Debug, Default)]
struct Reseau {
    noeuds: Mutex<BTreeMap<u64, Arc<StateNode>>>,
    /// Paires qui ne se joignent plus.
    coupes: Mutex<BTreeSet<(u64, u64)>>,
    temoins: BTreeSet<u64>,
    /// Machine qui reçoit abîmés les gros messages, comme si elle ne savait
    /// pas les lire.
    ancienne: Mutex<Option<u64>>,
}

impl Reseau {
    fn role(&self, id: u64) -> Role {
        match self.temoins.contains(&id) {
            true => Role::Temoin,
            false => Role::Confiance,
        }
    }
    fn couper(&self, a: u64, b: u64) {
        self.coupes.lock().unwrap().insert((a.min(b), a.max(b)));
    }
    fn isoler(&self, a: u64) {
        (1..5).filter(|b| *b != a).for_each(|b| self.couper(a, b));
    }
    fn retablir(&self) {
        self.coupes.lock().unwrap().clear();
    }
}

#[derive(Debug)]
struct Depuis(u64, Arc<Reseau>);

impl Pairs for Depuis {
    fn appeler(
        &self,
        id: u64,
        corps: Vec<u8>,
        _: Duration,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let Depuis(moi, r) = self;
            let paire = (id.min(*moi), id.max(*moi));
            let coupe = || r.coupes.lock().unwrap().contains(&paire);
            if coupe() {
                return Err("coupé".into());
            }
            let mut corps = corps;
            if *r.ancienne.lock().unwrap() == Some(id) && corps.len() > 1000 {
                corps.pop();
            }
            let vers = r.noeuds.lock().unwrap().get(&id).cloned();
            let reponse = vers
                .ok_or("éteint")?
                .recevoir(&machine(*moi, r.role(*moi)), &corps)
                .await?;
            if coupe() {
                return Err("coupé".into());
            }
            Ok(reponse)
        })
    }
}

struct Banc {
    reseau: Arc<Reseau>,
    dossiers: BTreeMap<u64, TempDir>,
}

fn opts() -> Options {
    Options {
        election: ELECTION,
        ..Options::default()
    }
}

fn ids<const N: usize>(v: [u64; N]) -> BTreeSet<u64> {
    v.into()
}

fn blob(k: &str, v: impl Into<Vec<u8>>) -> Command {
    Command::PutBlob {
        key: k.into(),
        value: v.into(),
    }
}

impl Banc {
    /// La machine 1 seule, avec déjà une donnée.
    async fn seule(temoins: BTreeSet<u64>) -> Self {
        let b = Banc {
            reseau: Arc::new(Reseau {
                temoins,
                ..Reseau::default()
            }),
            dossiers: (1..=4).map(|i| (i, tempfile::tempdir().unwrap())).collect(),
        };
        b.allumer(1).await;
        b.ecrire(1, "avant", "a").await;
        b
    }

    /// 1 maître, 2 et 3 votants.
    async fn trois(temoins: BTreeSet<u64>) -> Self {
        let b = Self::seule(temoins).await;
        b.n(1)
            .changer_forme(Forme::Cluster { temoin: false })
            .await
            .unwrap();
        b.jusqu_a("1 maître", |b| b.vue(1).chef == Some(1)).await;
        for id in [2, 3] {
            b.arriver(id).await;
        }
        b.n(1).membres(&ids([1]), &ids([2, 3])).await.unwrap();
        b.copie("avant", &[2, 3]).await;
        b.n(1).membres(&ids([1, 2, 3]), &ids([])).await.unwrap();
        b
    }

    fn n(&self, id: u64) -> Arc<StateNode> {
        self.reseau.noeuds.lock().unwrap()[&id].clone()
    }
    fn vue(&self, id: u64) -> Vue {
        self.n(id).vue().unwrap()
    }

    async fn allumer(&self, id: u64) {
        let d = self.dossiers[&id].path().join("state");
        let n = StateNode::open(&d, 1, opts()).await.unwrap();
        n.relier(Some(Arc::new(Depuis(id, self.reseau.clone()))));
        self.reseau.noeuds.lock().unwrap().insert(id, Arc::new(n));
    }

    /// Une machine neuve prend sa place de copie.
    async fn arriver(&self, id: u64) {
        self.allumer(id).await;
        let temoin = self.reseau.temoins.contains(&id);
        self.n(id).copie_neuve(id, temoin).await.unwrap();
    }

    async fn eteindre(&self, id: u64) {
        let mut n = self.reseau.noeuds.lock().unwrap().remove(&id).unwrap();
        loop {
            match Arc::try_unwrap(n) {
                Ok(n) => return n.shutdown().await,
                Err(x) => n = x,
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn ecrire(&self, id: u64, k: &str, v: &str) {
        let debut = Instant::now();
        // Juste après une élection, le nouveau maître refuse un instant.
        while let Err(e) = self.n(id).write(blob(k, v)).await {
            assert!(debut.elapsed() < LONGTEMPS, "{k} : {e}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn lit(&self, id: u64, k: &str) -> Option<String> {
        let n = self.n(id);
        let s = n.read();
        s.blob(k).map(|b| String::from_utf8_lossy(b).into_owned())
    }

    async fn jusqu_a(&self, quoi: &str, f: impl Fn(&Self) -> bool) {
        let debut = Instant::now();
        while !f(self) {
            if debut.elapsed() > LONGTEMPS {
                let vues: Vec<_> = self
                    .reseau
                    .noeuds
                    .lock()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect();
                let vues: Vec<_> = vues.iter().map(|n| n.vue()).collect();
                panic!("toujours pas : {quoi}\n{vues:#?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn copie(&self, k: &str, vers: &[u64]) {
        self.jusqu_a(&format!("{k} copié"), |b| {
            vers.iter().all(|i| b.lit(*i, k).is_some())
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn second_takes_over_and_returning_master_catches_up() {
    let b = Banc::trois(ids([3])).await;
    b.ecrire(1, "k1", "a").await;
    b.eteindre(1).await;
    b.jusqu_a("2 maître", |b| b.vue(2).chef == Some(2)).await;
    b.ecrire(2, "k2", "b").await;
    b.allumer(1).await;
    b.copie("k2", &[1, 3]).await;
    assert_eq!(b.vue(1).chef, Some(2), "l'ancien maître n'impose rien");
    assert_eq!(b.lit(1, "avant").as_deref(), Some("a"));
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_master_loses_its_pending_write() {
    let b = Banc::trois(ids([3])).await;
    b.reseau.isoler(1);
    let n = b.n(1);
    let perdue = tokio::spawn(async move { n.write(blob("perdue", "x")).await });
    b.jusqu_a("2 maître", |b| b.vue(2).chef == Some(2)).await;
    assert_eq!(b.vue(1).chef, Some(1), "isolée, elle se croit maître");
    assert!(b.vue(1).accord.unwrap() > ELECTION);
    b.ecrire(2, "gardee", "y").await;
    b.reseau.retablir();
    b.copie("gardee", &[1]).await;
    assert!(perdue.await.unwrap().is_err());
    for i in 1..=3 {
        assert_eq!(b.lit(i, "perdue"), None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_election_while_witness_sees_master() {
    let b = Banc::trois(ids([3])).await;
    b.reseau.couper(1, 2);
    tokio::time::sleep(ELECTION * 4).await;
    assert_eq!((b.vue(1).chef, b.vue(3).chef), (Some(1), Some(1)));
    b.ecrire(1, "k", "v").await;
    b.reseau.retablir();
    b.copie("k", &[2, 3]).await;
    assert_eq!(b.vue(2).chef, Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn witness_never_leads_by_itself() {
    let b = Banc::trois(ids([3])).await;
    b.eteindre(1).await;
    b.reseau.isoler(2);
    tokio::time::sleep(ELECTION * 3).await;
    assert_ne!(b.vue(3).chef, Some(3));
    b.reseau.retablir();
    b.jusqu_a("2 maître", |b| b.vue(3).chef == Some(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn witness_takes_over_when_asked_then_hands_over() {
    let b = Banc::signees().await;
    // Seul le témoin a la dernière écriture.
    b.reseau.isoler(2);
    b.ecrire(1, "derniere", "v").await;
    b.eteindre(1).await;
    b.reseau.retablir();
    tokio::time::sleep(ELECTION * 3).await;
    assert_eq!(b.lit(2, "derniere"), None);
    b.n(3).se_presenter().await.unwrap();
    b.copie("derniere", &[2]).await;
    assert_eq!(b.vue(3).chef, Some(3));
    b.n(3).ceder(2).await.unwrap();
    b.jusqu_a("2 maître", |b| b.vue(2).chef == Some(2)).await;
    b.ecrire(2, "suite", "v").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn quick_restart_loses_nothing() {
    let b = Banc::trois(ids([3])).await;
    b.eteindre(1).await;
    b.allumer(1).await;
    // Il attend une élection comme les autres, et peut la perdre.
    let accord = |b: &Banc| {
        let v = b.vue(2);
        v.accord.is_some() || v.silence.is_some_and(|s| s < ELECTION / 5)
    };
    tokio::time::sleep(ELECTION).await;
    b.jusqu_a("un maître", accord).await;
    b.ecrire(b.vue(2).chef.unwrap(), "k", "v").await;
    b.copie("k", &[1, 2, 3]).await;
}

/// Son journal s'arrête avant ce que les autres ont accepté de lui, du même
/// mandat : il ne doit pas réécrire la suite autrement.
#[tokio::test(flavor = "multi_thread")]
async fn a_master_restored_from_a_backup_loses_nothing() {
    let b = Banc::trois(ids([3])).await;
    b.eteindre(1).await;
    let sauvegarde = tempfile::tempdir().unwrap();
    let copier = |de: &std::path::Path, vers: &std::path::Path| {
        let mut c = std::process::Command::new("cp");
        assert!(c.arg("-aT").args([de, vers]).status().unwrap().success());
    };
    copier(b.dossiers[&1].path(), sauvegarde.path());
    b.allumer(1).await;
    // Depuis, il a repris la main sous un mandat que la sauvegarde ignore.
    let chef = |id| move |b: &Banc| b.vue(2).chef == Some(id) && b.vue(1).chef == Some(id);
    b.jusqu_a("un maître", |b| {
        b.vue(2).chef.is_some_and(|_| b.vue(1).chef.is_some())
    })
    .await;
    for (de, vers) in [(1, 2), (2, 1)] {
        if b.vue(2).chef == Some(de) {
            b.ecrire(de, "tenu", "v").await;
            b.n(de).ceder(vers).await.unwrap();
        }
        b.jusqu_a("la relève", chef(vers)).await;
    }
    b.ecrire(1, "acceptee", "v").await;
    b.copie("acceptee", &[1, 2, 3]).await;
    b.eteindre(1).await;
    let etat = b.dossiers[&1].path().join("state");
    std::fs::remove_dir_all(&etat).unwrap();
    copier(sauvegarde.path(), b.dossiers[&1].path());
    b.allumer(1).await;
    let ecrire = async {
        while b.n(1).write(blob("autre", "v")).await.is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let _ = tokio::time::timeout(ELECTION * 4, ecrire).await;
    b.copie("acceptee", &[1, 2, 3]).await;
    let a_refaire = |i| *b.n(i).perimee().borrow();
    assert!(
        !a_refaire(2) && !a_refaire(3),
        "leurs copies seraient effacées"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_machines_do_not_vote() {
    let b = Banc::seule(ids([])).await;
    let forme = Forme::Cluster { temoin: false };
    b.n(1).changer_forme(forme).await.unwrap();
    b.jusqu_a("1 maître", |b| b.vue(1).chef == Some(1)).await;
    b.arriver(2).await;
    b.n(1).membres(&ids([1]), &ids([2])).await.unwrap();
    b.copie("avant", &[2]).await;
    b.eteindre(2).await;
    b.ecrire(1, "k", "v").await;
    b.eteindre(1).await;
    // Seul votant : il repart sans attendre d'élection.
    let debut = Instant::now();
    b.allumer(1).await;
    b.ecrire(1, "k2", "v").await;
    assert!(debut.elapsed() < ELECTION, "{:?}", debut.elapsed());
    b.allumer(2).await;
    b.copie("k2", &[2]).await;
    assert_eq!(b.vue(2).copies, ids([2]));
}

#[tokio::test(flavor = "multi_thread")]
async fn large_state_goes_by_snapshot() {
    let b = Banc::seule(ids([])).await;
    let gros = "x".repeat(1 << 20);
    for i in 0..20 {
        b.ecrire(1, &format!("gros{i}"), &gros).await;
    }
    // Le journal du début n'existe plus : seul un instantané peut servir.
    b.n(1).forget_past().await.unwrap();
    let forme = Forme::Cluster { temoin: false };
    b.n(1).changer_forme(forme).await.unwrap();
    b.jusqu_a("1 maître", |b| b.vue(1).chef == Some(1)).await;
    b.arriver(2).await;
    b.n(1).membres(&ids([1]), &ids([2])).await.unwrap();
    b.copie("gros19", &[2]).await;
    assert_eq!(b.lit(2, "gros0").unwrap().len(), 1 << 20);
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_machine_no_longer_counts() {
    let b = Banc::trois(ids([])).await;
    b.eteindre(3).await;
    b.n(1).membres(&ids([1]), &ids([2])).await.unwrap();
    b.jusqu_a("3 sortie", |b| {
        (b.vue(1).votants, b.vue(1).copies) == (ids([1]), ids([2]))
    })
    .await;
    b.eteindre(2).await;
    b.ecrire(1, "k", "v").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn single_machine_starts_as_before() {
    let b = Banc::seule(ids([])).await;
    b.eteindre(1).await;
    let debut = Instant::now();
    b.allumer(1).await;
    b.ecrire(1, "k", "v").await;
    assert!(debut.elapsed() < Duration::from_secs(1));
    assert_eq!(b.vue(1).forme, Forme::Seule);
}

/// Les lecteurs ne voient jamais un état plus ancien pendant le changement.
#[tokio::test(flavor = "multi_thread")]
async fn changing_shape_loses_nothing() {
    let b = Banc::seule(ids([])).await;
    let n = b.n(1);
    let mut abonne = n.bus().subscribe(ruche_state::NamespaceFilter::All);
    let ecritures = tokio::spawn({
        let n = n.clone();
        async move {
            for i in 0..100u32 {
                n.write(blob("compteur", i.to_string())).await.unwrap();
            }
        }
    });
    n.changer_forme(Forme::Cluster { temoin: false })
        .await
        .unwrap();
    n.changer_forme(Forme::Seule).await.unwrap();
    ecritures.await.unwrap();
    assert_eq!(b.lit(1, "compteur").as_deref(), Some("99"));
    let relu = tokio::time::timeout(Duration::from_millis(100), abonne.recv()).await;
    assert!(relu.is_err(), "les abonnés n'ont rien à relire : {relu:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_gives_back_the_previous_state() {
    let b = Banc::seule(ids([])).await;
    b.allumer(2).await;
    b.ecrire(2, "a-moi", "v").await;
    let n = b.n(2);
    assert!(!n.revenir_seule().await.unwrap());
    n.copie_neuve(2, false).await.unwrap();
    assert_eq!(b.lit(2, "a-moi"), None);
    // Refaire la copie ne touche pas à l'état mis de côté.
    n.copie_neuve(2, false).await.unwrap();
    drop(n);
    b.eteindre(2).await;
    b.allumer(2).await;
    assert_eq!(b.vue(2).forme, Forme::Cluster { temoin: false });
    assert!(b.n(2).revenir_seule().await.unwrap());
    assert_eq!(b.lit(2, "a-moi").as_deref(), Some("v"));
    assert_eq!(b.n(2).write(blob("k", "v")).await.unwrap(), Applied::Blob);
}

/// Tant qu'une copie refaite n'a pas tout reçu, elle ne dit pas que ses
/// services ont disparu, même après un redémarrage.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_copy_does_not_say_what_runs() {
    let b = Banc::seule(ids([])).await;
    let inconnu = |b: &Banc, id| {
        let n = b.n(id);
        let etat = n.read();
        matches!(n.placement(&etat), Placement::Inconnu)
    };
    b.arriver(2).await;
    b.eteindre(2).await;
    b.allumer(2).await;
    assert!(b.n(2).partielle() && inconnu(&b, 2));
    b.n(1)
        .changer_forme(Forme::Cluster { temoin: false })
        .await
        .unwrap();
    let cle = ruche_lien::ClePublique::depuis([1; 32]);
    let r = Registre::nouveau("a".parse().unwrap(), cle, vec![]);
    b.n(1).write(r.ecriture()).await.unwrap();
    b.n(1).membres(&ids([1]), &ids([2])).await.unwrap();
    b.copie("avant", &[2]).await;
    assert!(inconnu(&b, 2), "le maître n'a pas dit où il en est");
    let derniere = b.vue(1).derniere;
    let annonce = b.n(2).placement_change();
    b.n(2).completer(derniere + 1).unwrap();
    assert!(inconnu(&b, 2) && !annonce.has_changed().unwrap());
    b.jusqu_a("tout reçu", |b| {
        b.n(2).completer(derniere).unwrap();
        !b.n(2).partielle()
    })
    .await;
    assert!(!inconnu(&b, 2) && annonce.has_changed().unwrap());
    drop(annonce);
    b.eteindre(2).await;
    b.allumer(2).await;
    assert!(!b.n(2).partielle(), "retenu");
}

/// Coupure entre les deux renommages, dans un sens puis dans l'autre.
#[tokio::test(flavor = "multi_thread")]
async fn power_cut_while_switching_folders() {
    let b = Banc::seule(ids([])).await;
    b.allumer(2).await;
    b.ecrire(2, "a-moi", "v").await;
    b.n(2).copie_neuve(2, true).await.unwrap();
    b.eteindre(2).await;
    let d = b.dossiers[&2].path();
    std::fs::rename(d.join("state"), d.join("state.neuf")).unwrap();
    b.allumer(2).await;
    assert_eq!(b.vue(2).forme, Forme::Cluster { temoin: true });
    b.eteindre(2).await;
    std::fs::rename(d.join("state"), d.join("state.vieux")).unwrap();
    b.allumer(2).await;
    assert_eq!(b.lit(2, "a-moi").as_deref(), Some("v"));
    assert!(!d.join("state.vieux").exists());
}

/// Le seul votant est rétabli d'une sauvegarde : son état l'emporte, la copie
/// plus récente se refait.
#[tokio::test(flavor = "multi_thread")]
async fn copy_ahead_of_a_restored_master_starts_over() {
    let b = Banc::seule(ids([])).await;
    let forme = Forme::Cluster { temoin: false };
    b.n(1).changer_forme(forme).await.unwrap();
    b.arriver(2).await;
    b.n(1).membres(&ids([1]), &ids([2])).await.unwrap();
    b.copie("avant", &[2]).await;
    b.eteindre(1).await;
    let etat = b.dossiers[&1].path().join("state/raft.redb");
    let sauvegarde = b.dossiers[&1].path().join("sauvegarde");
    std::fs::copy(&etat, &sauvegarde).unwrap();
    b.allumer(1).await;
    for i in 0..5 {
        b.ecrire(1, &format!("oublie{i}"), "v").await;
    }
    b.copie("oublie4", &[2]).await;
    b.eteindre(1).await;
    std::fs::copy(&sauvegarde, &etat).unwrap();
    // La copie ne revient qu'après : elle a déjà une entrée à cet endroit.
    b.reseau.couper(1, 2);
    b.allumer(1).await;
    b.ecrire(1, "neuf", "v").await;
    b.reseau.retablir();
    let mut perimee = b.n(2).perimee();
    let vu = tokio::time::timeout(LONGTEMPS, perimee.wait_for(|p| *p))
        .await
        .is_ok();
    assert!(vu, "copie contredite non vue");
    b.n(2).copie_neuve(2, false).await.unwrap();
    b.copie("neuf", &[2]).await;
    assert_eq!(b.lit(2, "oublie4"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn message_in_another_name_is_refused() {
    let b = Banc::trois(ids([3])).await;
    let vrai = Arc::new(Mutex::new(Vec::new()));
    #[derive(Debug)]
    struct Ecoute(Arc<Mutex<Vec<u8>>>);
    impl Pairs for Ecoute {
        fn appeler(
            &self,
            _: u64,
            corps: Vec<u8>,
            _: Duration,
        ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
            *self.0.lock().unwrap() = corps;
            Box::pin(async { Err("écouté".into()) })
        }
    }
    b.n(1).relier(Some(Arc::new(Ecoute(vrai.clone()))));
    b.jusqu_a("un message", |_| !vrai.lock().unwrap().is_empty())
        .await;
    let corps = vrai.lock().unwrap().clone();
    let n = b.n(2);
    assert!(
        n.recevoir(&machine(1, Role::Confiance), &corps)
            .await
            .is_ok()
    );
    let e = n.recevoir(&machine(3, Role::Temoin), &corps).await;
    assert_eq!(e.unwrap_err(), "message au nom d'une autre machine");
}

impl Banc {
    fn identite(&self, id: u64) -> Arc<Identite> {
        Arc::new(Identite::ouvrir(self.dossiers[&id].path()).unwrap())
    }

    /// Trois machines qui n'admettent que des ordres signés ; 3 est témoin.
    async fn signees() -> Self {
        let b = Self::trois(ids([3])).await;
        let cle = |id| b.identite(id).cle();
        let mut r = Registre::nouveau("m1".parse().unwrap(), cle(1), vec![]);
        r.ajouter("m2".parse().unwrap(), cle(2), Role::Confiance, vec![]);
        r.ajouter("m3".parse().unwrap(), cle(3), Role::Temoin, vec![]);
        for id in 1..=3 {
            b.n(id).signer_avec(b.identite(id));
        }
        b.n(1).write(r.fondation()).await.unwrap();
        b.ecrire(1, "signee", "v").await;
        b.copie("signee", &[2, 3]).await;
        b
    }

    /// Le témoin devient maître, 1 éteinte.
    async fn temoin_maitre() -> Self {
        let b = Self::signees().await;
        b.reseau.isoler(2);
        b.ecrire(1, "derniere", "v").await;
        b.eteindre(1).await;
        b.reseau.retablir();
        tokio::time::sleep(ELECTION * 2).await;
        b.n(3).se_presenter().await.unwrap();
        b.copie("derniere", &[2]).await;
        assert_eq!(b.vue(2).chef, Some(3));
        b
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_writes_all_pass_even_at_once() {
    let b = Banc::signees().await;
    let n = b.n(1);
    let ecrites = (0..30).map(|i| {
        let n = n.clone();
        tokio::spawn(async move { n.write(blob(&format!("k{i}"), "v")).await })
    });
    for e in ecrites.collect::<Vec<_>>() {
        assert_eq!(e.await.unwrap().unwrap(), Applied::Blob);
    }
    drop(n);
    b.eteindre(1).await;
    b.jusqu_a("2 maître", |b| b.vue(2).chef == Some(2)).await;
    b.n(2).signer_avec(b.identite(2));
    b.ecrire(2, "k", "v").await;
    assert!((0..30).all(|i| b.lit(2, &format!("k{i}")).is_some()));
}

#[tokio::test(flavor = "multi_thread")]
async fn witness_leader_gives_no_order() {
    let b = Banc::temoin_maitre().await;
    let e = b.n(3).write(blob("ordre", "x")).await;
    assert!(matches!(e, Err(StateError::Temoin)), "{e:?}");
    // Les autres machines écrivent quand même à travers lui.
    b.ecrire(2, "ordre", "x").await;
    let n = b.n(3);
    let change = tokio::time::timeout(
        ELECTION,
        async move { n.membres(&ids([3]), &ids([])).await },
    );
    assert!(change.await.is_err(), "personne ne doit l'accepter");
    assert_eq!(b.vue(2).votants, ids([1, 2, 3]));
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_from_witness_refused() {
    let b = Banc::temoin_maitre().await;
    b.n(3).forget_past().await.unwrap();
    b.n(2).copie_neuve(2, false).await.unwrap();
    tokio::time::sleep(ELECTION * 2).await;
    assert_eq!(b.lit(2, "avant"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_from_second_is_readable_there() {
    let b = Banc::signees().await;
    for i in 0..10 {
        let k = format!("k{i}");
        b.n(2).write(blob(&k, "v")).await.unwrap();
        assert!(b.lit(2, &k).is_some(), "lue aussitôt sur la même machine");
    }
    b.copie("k9", &[1, 3]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_write_is_refused_and_leaves_nothing() {
    let b = Banc::signees().await;
    b.reseau.isoler(1);
    b.jusqu_a("2 maître", |b| b.vue(2).chef == Some(2)).await;
    let debut = Instant::now();
    let e = b.n(1).write(blob("perdue", "v")).await;
    assert!(matches!(e, Err(StateError::SansMajorite)), "{e:?}");
    assert!(debut.elapsed() < Duration::from_secs(5));
    b.reseau.retablir();
    // Réseau à peine revenu et machine lente : le premier essai peut rester sans réponse.
    b.ecrire(1, "apres", "v").await;
    b.copie("apres", &[1, 2, 3]).await;
    assert_eq!(b.lit(2, "perdue"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_during_a_handover_succeeds_once() {
    let b = Banc::signees().await;
    let n = b.n(2);
    let ecritures = tokio::spawn(async move {
        for i in 0..40u32 {
            n.write(blob("compteur", i.to_string())).await.unwrap();
        }
    });
    b.n(1).ceder(2).await.unwrap();
    ecritures.await.unwrap();
    assert_eq!(b.vue(2).chef, Some(2));
    assert_eq!(b.lit(2, "compteur").as_deref(), Some("39"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cut_after_sending_says_unknown() {
    let b = Banc::signees().await;
    // Le maître reçoit l'ordre, mais ne peut plus répondre ni copier.
    #[derive(Debug)]
    struct Muet(Arc<StateNode>);
    impl Pairs for Muet {
        fn appeler(
            &self,
            _: u64,
            corps: Vec<u8>,
            _: Duration,
        ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
            Box::pin(async move {
                let _ = self.0.recevoir(&machine(2, Role::Confiance), &corps).await;
                Err("coupé".into())
            })
        }
    }
    b.n(2).relier(Some(Arc::new(Muet(b.n(1)))));
    let e = b.n(2).write(blob("k", "v")).await;
    assert!(matches!(e, Err(StateError::ResultatInconnu)), "{e:?}");
    assert_eq!(b.lit(1, "k").as_deref(), Some("v"));
}

/// Une copie qui ne sait pas lire la suite s'arrête là, sans rien en
/// appliquer, et rattrape tout une fois mise à jour.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_machine_cannot_read_stops_its_copy() {
    let b = Banc::trois(ids([])).await;
    *b.reseau.ancienne.lock().unwrap() = Some(3);
    b.ecrire(1, "neuf", &"x".repeat(2000)).await;
    b.ecrire(1, "apres", "a").await;
    b.copie("apres", &[2]).await;
    b.jusqu_a("3 le dit", |b| b.n(3).incompris()).await;
    assert!(b.n(3).read().blob("neuf").is_none() && b.n(3).read().blob("apres").is_none());
    assert_eq!(b.vue(1).chef, Some(1), "les autres continuent");
    *b.reseau.ancienne.lock().unwrap() = None;
    b.copie("apres", &[3]).await;
    assert!(!b.n(3).incompris());
}

/// Au même point du journal, toutes les copies ont la même empreinte, même
/// après un instantané ; un écart se voit.
#[tokio::test(flavor = "multi_thread")]
async fn fingerprints_are_taken_at_the_same_point() {
    let b = Banc::trois(ids([])).await;
    for (numero, v) in [(1, "x"), (2, "y")] {
        b.ecrire(1, "k", v).await;
        b.n(1).write(Command::Controle { numero }).await.unwrap();
    }
    b.ecrire(1, "fin", "a").await;
    b.copie("fin", &[2, 3]).await;
    let vues = |id| b.n(id).read().empreintes().collect::<Vec<_>>();
    assert_eq!(vues(1).len(), 2);
    assert_ne!(vues(1)[0].1, vues(1)[1].1);
    assert_eq!((vues(2), vues(3)), (vues(1), vues(1)));
}

/// Deux machines perdues pour de bon : la troisième repart de sa copie, avec
/// tout ce qu'elle a reçu, et reste seule votante après un redémarrage.
#[tokio::test(flavor = "multi_thread")]
async fn one_machine_starts_again_from_its_copy() {
    let b = Banc::signees().await;
    b.ecrire(1, "derniere", "v").await;
    b.copie("derniere", &[2]).await;
    b.eteindre(1).await;
    b.eteindre(3).await;
    let e = b.n(2).write(blob("perdue", "v")).await;
    assert!(e.is_err());
    let mut r = Registre::lire(&b.n(2).read()).unwrap();
    r.retirer(1);
    r.retirer(3);
    r.fondateur = 2;
    r.avancer();
    b.n(2).repartir(&r, vec![blob("avec", "v")]).await.unwrap();
    b.ecrire(2, "neuve", "v").await;
    b.eteindre(2).await;
    b.allumer(2).await;
    b.n(2).signer_avec(b.identite(2));
    b.ecrire(2, "encore", "v").await;
    for k in ["avant", "signee", "derniere", "avec", "neuve", "encore"] {
        assert_eq!(b.lit(2, k).as_deref().map(str::len), Some(1), "{k}");
    }
    let v = b.vue(2);
    assert_eq!((v.chef, v.votants), (Some(2), ids([2])));
    assert_eq!(Registre::lire(&b.n(2).read()), Some(r));
    // Une machine neuve peut le rejoindre.
    b.arriver(4).await;
    b.n(2).membres(&ids([2]), &ids([4])).await.unwrap();
    b.copie("encore", &[4]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_stop_stays_out_of_the_copied_state() {
    let b = Banc::trois(ids([])).await;
    let (ns, web) = ("a/x".parse().unwrap(), "web".parse().unwrap());
    let arret = |c| match c {
        Command::PutBlob { key, value } => (key, String::from_utf8(value).unwrap()),
        _ => unreachable!(),
    };
    let empreinte = b.n(2).read().empreinte();
    b.n(2)
        .arrets_ici(BTreeMap::from([arret(Command::stop(&ns, &web, "alice"))]));
    assert_eq!(b.n(2).read().stopped(&ns, &web), Some("alice"));
    assert_eq!(b.n(2).read().empreinte(), empreinte);
    b.n(1).write(Command::stop(&ns, &web, "bob")).await.unwrap();
    b.n(2)
        .arrets_ici(BTreeMap::from([arret(Command::start(&ns, &web))]));
    assert_eq!(b.n(2).read().stopped(&ns, &web), None);
    assert_eq!(b.n(1).read().stopped(&ns, &web), Some("bob"));
}
