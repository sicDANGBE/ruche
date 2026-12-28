//! Deux machines d'un cluster qui touchent aux clés en même temps. Le vrai
//! état, relié en mémoire ; la machine 1 est le maître.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use futures::future::BoxFuture;
use ruche_lien::{Identite, Machine, Role};
use ruche_state::{Forme, Options, Pairs, Registre};

use super::*;

/// Lien des deux machines, que le test coupe ou retient.
#[derive(Debug, Default)]
struct Reseau {
    noeuds: Mutex<Vec<Arc<StateNode>>>,
    machines: Mutex<Vec<Machine>>,
    /// Plus rien ne va de 1 vers 2 : la machine 2 n'apprend plus rien, mais
    /// ses ordres passent encore.
    sourde: AtomicBool,
    /// Les messages de 2 qui contiennent ce texte attendent.
    retenu: Mutex<Option<&'static str>>,
    en_attente: AtomicBool,
}

impl Reseau {
    fn retenir(&self, texte: Option<&'static str>) {
        self.en_attente.store(false, SeqCst);
        *self.retenu.lock().unwrap() = texte;
    }

    fn retient(&self, corps: &[u8]) -> bool {
        self.retenu
            .lock()
            .unwrap()
            .is_some_and(|t| corps.windows(t.len()).any(|w| w == t.as_bytes()))
    }
}

#[derive(Debug)]
struct Depuis(usize, Arc<Reseau>);

impl Pairs for Depuis {
    fn appeler(
        &self,
        id: u64,
        corps: Vec<u8>,
        _: Duration,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let Depuis(moi, r) = self;
            if *moi == 1 && r.sourde.load(SeqCst) {
                return Err("coupé".into());
            }
            while *moi == 2 && r.retient(&corps) {
                r.en_attente.store(true, SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let vers = r.noeuds.lock().unwrap()[id as usize - 1].clone();
            let de = r.machines.lock().unwrap()[moi - 1].clone();
            vers.recevoir(&de, &corps).await
        })
    }
}

struct Duo {
    reseau: Arc<Reseau>,
    un: Arc<Keyring>,
    deux: Arc<Keyring>,
    parts: Vec<String>,
    _dossiers: [tempfile::TempDir; 2],
}

async fn attendre(quoi: &str, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        assert!(
            debut.elapsed() < Duration::from_secs(20),
            "toujours pas : {quoi}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

impl Duo {
    async fn new() -> Duo {
        let dossiers = [0, 1].map(|_| tempfile::tempdir().unwrap());
        let reseau = Arc::new(Reseau::default());
        let mut identites = Vec::new();
        for (i, d) in dossiers.iter().enumerate() {
            let options = Options {
                election: Duration::from_secs(6),
                ..Options::default()
            };
            let n = StateNode::open(&d.path().join("state"), 1, options)
                .await
                .unwrap();
            let id = Identite::ouvrir(d.path()).unwrap();
            identites.push(id.cle());
            n.signer_avec(Arc::new(id));
            n.relier(Some(Arc::new(Depuis(i + 1, reseau.clone()))));
            reseau.noeuds.lock().unwrap().push(Arc::new(n));
        }
        let n = reseau.noeuds.lock().unwrap().clone();
        let (parts, _) = init_keys(&n[0]).await.unwrap();
        let mut r = Registre::nouveau("m1".parse().unwrap(), identites[0], vec![]);
        r.ajouter("m2".parse().unwrap(), identites[1], Role::Confiance, vec![]);
        *reseau.machines.lock().unwrap() = r.machines.clone();
        n[0].changer_forme(Forme::Cluster { temoin: false })
            .await
            .unwrap();
        attendre("1 maître", || n[0].vue().unwrap().chef == Some(1)).await;
        n[1].copie_neuve(2, false).await.unwrap();
        n[0].membres(&BTreeSet::from([1]), &BTreeSet::from([2]))
            .await
            .unwrap();
        n[0].write(r.fondation()).await.unwrap();
        attendre("copie", || Registre::lire(&n[1].read()).is_some()).await;

        let parts: Vec<String> = parts.iter().map(Share::to_text).collect();
        let ring = |i: usize| {
            let check = dossiers[i].path().join("master.check");
            let ring = Keyring::new(n[i].clone(), check, Reserve::aucune().into());
            ring.unlock(&parts[..2]).unwrap();
            ring
        };
        Duo {
            un: ring(0),
            deux: ring(1),
            reseau,
            parts,
            _dossiers: dossiers,
        }
    }

    fn sourde(&self, oui: bool) {
        self.reseau.sourde.store(oui, SeqCst);
    }

    /// La machine 2 voit la clé maître que ces parts donnent.
    async fn rattrapee(&self, parts: &[String]) {
        attendre("2 à jour", || self.deux.unlock(&parts[..2]).is_ok()).await;
    }
}

async fn changer(ring: &Keyring, parts: &[String]) -> Vec<String> {
    let neuves = ring.rekey_begin(&parts[..2]).unwrap();
    ring.rekey_confirm(&neuves[..2]).await.unwrap();
    neuves
}

/// Le mot de passe de 2 est `mot` vu des deux machines, et le reste après un
/// changement de clé de plus.
async fn tient(d: &Duo, machine: u64, mot: &ruche_api::MotDePasse, parts: &[String]) {
    for ring in [&d.un, &d.deux] {
        assert_eq!(&cle::tests::mot_de_passe(ring, machine).await.unwrap(), mot);
    }
    let parts = changer(&d.un, parts).await;
    d.rattrapee(&parts).await;
    for ring in [&d.un, &d.deux] {
        assert_eq!(&cle::tests::mot_de_passe(ring, machine).await.unwrap(), mot);
    }
}

/// 2 crée sa clé ; son ordre arrive après un changement complet fait par 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn key_made_across_a_rekey_is_made_again() {
    let d = Duo::new().await;
    d.reseau.retenir(Some("coffre/cle/2"));
    let deux = d.deux.clone();
    let creation = tokio::spawn(async move { cle::tests::mot_de_passe(&deux, 2).await });
    attendre("ordre retenu", || d.reseau.en_attente.load(SeqCst)).await;
    let parts = changer(&d.un, &d.parts).await;
    d.reseau.retenir(None);
    assert_eq!(
        creation.await.unwrap(),
        Err(Locked),
        "clé sous l'ancienne clé maître"
    );
    d.rattrapee(&parts).await;
    let mot = cle::tests::mot_de_passe(&d.deux, 2).await.unwrap();
    tient(&d, 2, &mot, &parts).await;
}

/// Pareil, mais personne ne redemande la clé : elle ne bloque pas le
/// changement suivant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_orphan_key_never_used_does_not_block_a_rekey() {
    let d = Duo::new().await;
    d.reseau.retenir(Some("nskey/perdu"));
    let deux = d.deux.clone();
    let creation = tokio::spawn(async move { deux.ensure_ns_key(&"perdu".parse().unwrap()).await });
    attendre("ordre retenu", || d.reseau.en_attente.load(SeqCst)).await;
    let parts = changer(&d.un, &d.parts).await;
    d.reseau.retenir(None);
    assert_eq!(creation.await.unwrap(), Err(Locked));
    let parts = changer(&d.un, &parts).await;
    d.rattrapee(&parts).await;
    d.un.ensure_ns_key(&"perdu".parse().unwrap()).await.unwrap();
    assert!(d.un.keys(&"perdu".parse().unwrap()).is_some());
}

/// 1 crée une clé et s'en sert pendant que l'écriture du changement fait par
/// 2, déjà préparée, est en route.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn key_made_while_a_rekey_is_on_its_way_is_kept() {
    let d = Duo::new().await;
    let neuves = d.deux.rekey_begin(&d.parts[..2]).unwrap();
    d.reseau.retenir(Some("nskey/plateforme"));
    let (deux, p) = (d.deux.clone(), neuves.clone());
    let change = tokio::spawn(async move { deux.rekey_confirm(&p[..2]).await });
    attendre("écriture retenue", || d.reseau.en_attente.load(SeqCst)).await;
    let mot = cle::tests::mot_de_passe(&d.un, 1).await.unwrap();
    d.reseau.retenir(None);
    change.await.unwrap().unwrap();
    d.un.unlock(&neuves[..2]).unwrap();
    tient(&d, 1, &mot, &neuves).await;
}

/// L'état de 2 est en retard : la clé existe, 2 ne le sait pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_machine_never_replaces_a_key() {
    let d = Duo::new().await;
    d.sourde(true);
    let mot = cle::tests::mot_de_passe(&d.un, 2).await.unwrap();
    let r = cle::tests::mot_de_passe(&d.deux, 2).await;
    assert_eq!(r, Err(Locked), "absente ici ne veut pas dire jamais créée");
    d.sourde(false);
    // Sans attendre que la copie se rattrape.
    assert_eq!(cle::tests::mot_de_passe(&d.deux, 2).await.unwrap(), mot);
    tient(&d, 2, &mot, &d.parts).await;
}

/// 2 change la clé maître sans connaître la clé que 1 vient de créer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_machine_does_not_forget_a_key_in_a_rekey() {
    let d = Duo::new().await;
    d.sourde(true);
    let mot = cle::tests::mot_de_passe(&d.un, 1).await.unwrap();
    let neuves = d.deux.rekey_begin(&d.parts[..2]).unwrap();
    let r = d.deux.rekey_confirm(&neuves[..2]).await;
    assert!(matches!(r, Err(RekeyError::Unchanged(_))), "{r:?}");
    d.sourde(false);
    let parts = changer(&d.deux, &d.parts).await;
    attendre("1 à jour", || d.un.unlock(&parts[..2]).is_ok()).await;
    tient(&d, 1, &mot, &parts).await;
}

/// Sans rien retenir : des clés créées par 2 pendant que 1 change la clé
/// maître en boucle. Tout mot de passe donné reste bon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_password_given_is_ever_lost() {
    let d = Duo::new().await;
    let fini = Arc::new(AtomicBool::new(false));
    let (deux, f) = (d.deux.clone(), fini.clone());
    let cree = tokio::spawn(async move {
        let mut donnes = Vec::new();
        for machine in 10.. {
            if f.load(SeqCst) {
                break;
            }
            match cle::tests::mot_de_passe(&deux, machine).await {
                Ok(mot) => donnes.push((machine, mot)),
                Err(Locked) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        donnes
    });
    let mut parts = d.parts.clone();
    for _ in 0..8 {
        parts = changer(&d.un, &parts).await;
        d.rattrapee(&parts).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    fini.store(true, SeqCst);
    let donnes = cree.await.unwrap();
    assert!(donnes.len() > 5, "{} clés", donnes.len());
    changer(&d.un, &parts).await;
    for (machine, mot) in donnes {
        assert_eq!(
            cle::tests::mot_de_passe(&d.un, machine).await.unwrap(),
            mot,
            "{machine}"
        );
    }
}
