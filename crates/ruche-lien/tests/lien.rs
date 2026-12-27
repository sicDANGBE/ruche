use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ruche_lien::{
    Annuaire, Attente, ClePublique, Flux, Identite, Lien, LienError, MAX_CORPS, Machine, Presence,
    Role, Service, rejoindre, tls,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const DELAI: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct Registre(Mutex<Vec<Machine>>);

impl Annuaire for Registre {
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine> {
        self.toutes().into_iter().find(|m| m.cle == *cle)
    }
    fn toutes(&self) -> Vec<Machine> {
        self.0.lock().unwrap().clone()
    }
}

/// Genre 0 : renvoie le corps ; 1 : attend 2 s d'abord ; 2 : refuse ;
/// 3 : dit qui appelle. Un flux renvoie ce qu'il reçoit, après son ouverture.
#[derive(Debug, Default)]
struct Echo;

impl Service for Echo {
    fn appel(
        &self,
        de: Machine,
        genre: u8,
        corps: Vec<u8>,
    ) -> Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            match genre {
                0 => Ok(corps),
                1 => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Ok(corps)
                }
                2 => Err("non".into()),
                _ => Ok(de.nom.to_string().into_bytes()),
            }
        })
    }
    fn flux(&self, de: Machine, ouverture: Vec<u8>, mut f: Flux) -> Attente<'_, ()> {
        Box::pin(async move {
            let _ = f.write_all(de.nom.to_string().as_bytes()).await;
            let _ = f.write_all(&ouverture).await;
            let _ = f.flush().await;
            let mut b = [0u8; 1024];
            while let Ok(n @ 1..) = f.read(&mut b).await {
                if f.write_all(&b[..n]).await.is_err() || f.flush().await.is_err() {
                    return;
                }
            }
        })
    }
}

/// Relais TCP qu'on peut couper et rétablir, et qui compte les connexions.
struct Cable {
    addr: SocketAddr,
    ouvert: watch::Sender<bool>,
    passees: Arc<AtomicUsize>,
}

async fn cable(vers: SocketAddr) -> Cable {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let ouvert = watch::Sender::new(true);
    let passees = Arc::new(AtomicUsize::new(0));
    let (o, p) = (ouvert.clone(), passees.clone());
    tokio::spawn(async move {
        loop {
            let (mut a, _) = l.accept().await.unwrap();
            p.fetch_add(1, SeqCst);
            let mut o = o.subscribe();
            if !*o.borrow() {
                continue;
            }
            tokio::spawn(async move {
                let mut b = TcpStream::connect(vers).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                    _ = o.wait_for(|o| !o) => {}
                }
            });
        }
    });
    Cable {
        addr,
        ouvert,
        passees,
    }
}

/// Une machine : son écoute (le 443), et de quoi démarrer son lien.
struct Banc {
    dossier: tempfile::TempDir,
    cle: ClePublique,
    ecoute: Option<TcpListener>,
    addr: SocketAddr,
}

async fn machine() -> Banc {
    let dossier = tempfile::tempdir().unwrap();
    let cle = Identite::ouvrir(dossier.path()).unwrap().cle();
    let ecoute = TcpListener::bind("127.0.0.1:0").await.unwrap();
    Banc {
        dossier,
        cle,
        addr: ecoute.local_addr().unwrap(),
        ecoute: Some(ecoute),
    }
}

impl Banc {
    fn identite(&self) -> Identite {
        Identite::ouvrir(self.dossier.path()).unwrap()
    }

    fn lien(&mut self, r: &Arc<Registre>) -> Arc<Lien> {
        demarrer(self.identite(), self.ecoute.take().unwrap(), r)
    }
}

fn demarrer(id: Identite, l: TcpListener, r: &Arc<Registre>) -> Arc<Lien> {
    let acc = TlsAcceptor::from(tls::serveur(&id, r.clone()).unwrap());
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Ok((t, a)) = l.accept().await {
            let (acc, tx) = (acc.clone(), tx.clone());
            tokio::spawn(async move {
                if let Ok(s) = acc.accept(t).await {
                    let _ = tx.send((s, a)).await;
                }
            });
        }
    });
    Lien::demarrer(id, r.clone(), rx, Arc::new(Echo), "0.2.0")
}

/// Registre : numéros 1, 2, 3… dans l'ordre donné.
fn registre(ms: &[(&Banc, Option<SocketAddr>)]) -> Arc<Registre> {
    let liste = ms.iter().enumerate().map(|(i, (b, a))| Machine {
        id: i as u64 + 1,
        nom: format!("m{}", i + 1).parse().unwrap(),
        cle: b.cle,
        role: Role::Confiance,
        adresses: a.iter().map(ToString::to_string).collect(),
    });
    Arc::new(Registre(Mutex::new(liste.collect())))
}

async fn attendre(l: &Lien, id: u64, f: impl Fn(&Presence) -> bool) -> Presence {
    let mut p = l.presences();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        p.wait_for(|p| p.get(&id).is_some_and(&f)),
    )
    .await;
    match r {
        Ok(Ok(p)) => p[&id].clone(),
        _ => panic!("m{id} : {:?}", l.presences().borrow().get(&id)),
    }
}

async fn reliees(a: &Lien, b: &Lien, ida: u64, idb: u64) {
    attendre(a, idb, |p| p.reliee).await;
    attendre(b, ida, |p| p.reliee).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_cross_in_both_directions_on_one_connection() {
    let (mut a, mut b) = (machine().await, machine().await);
    let c = cable(a.addr).await;
    // Seule la machine 1 est joignable.
    let r = registre(&[(&a, Some(c.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    assert_eq!(la.appeler(2, 3, vec![], DELAI).await.unwrap(), b"m1");
    assert_eq!(lb.appeler(1, 3, vec![], DELAI).await.unwrap(), b"m2");
    let gros = vec![7u8; MAX_CORPS];
    assert_eq!(la.appeler(2, 0, gros.clone(), DELAI).await.unwrap(), gros);
    let e = la.appeler(2, 2, vec![], DELAI).await.unwrap_err();
    assert!(matches!(e, LienError::Refus(r) if r == "non"));
    assert_eq!(c.passees.load(SeqCst), 1, "une seule connexion");
    let p = attendre(&la, 2, |p| p.aller_retour.is_some()).await;
    assert_eq!(p.version, "0.2.0");
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_call_does_not_block_others() {
    let (mut a, mut b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    let l = la.clone();
    let lent = tokio::spawn(async move { l.appeler(2, 1, b"lent".to_vec(), DELAI).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = Instant::now();
    la.appeler(2, 0, b"vite".to_vec(), DELAI).await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(1));
    let court = la.appeler(2, 1, vec![], Duration::from_millis(200)).await;
    assert!(matches!(court, Err(LienError::SansReponse)));
    assert_eq!(lent.await.unwrap().unwrap(), b"lent");
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_opens_toward_a_peer_that_cannot_be_dialed() {
    let (mut a, mut b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    // Vers la 2, qui rappelle ; puis vers la 1, appelée directement.
    for (l, id, moi) in [(&la, 2, "m1"), (&lb, 1, "m2")] {
        let mut f = l.flux(id, b"-photo".to_vec()).await.unwrap();
        let mut tete = [0u8; 8];
        f.read_exact(&mut tete).await.unwrap();
        assert_eq!(tete, format!("{moi}-photo").as_bytes());
        f.write_all(b"octets").await.unwrap();
        f.flush().await.unwrap();
        let mut r = [0u8; 6];
        f.read_exact(&mut r).await.unwrap();
        assert_eq!(&r, b"octets");
    }
    assert!(matches!(la.flux(9, vec![]).await, Err(LienError::Absente)));
}

/// Les deux s'appellent en même temps : il ne reste qu'une connexion, stable.
#[tokio::test(flavor = "multi_thread")]
async fn crossed_calls_leave_one_connection() {
    for _ in 0..10 {
        let (mut a, mut b) = (machine().await, machine().await);
        let r = registre(&[(&a, Some(a.addr)), (&b, Some(b.addr))]);
        let (la, lb) = (a.lien(&r), b.lien(&r));
        reliees(&la, &lb, 1, 2).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        reliees(&la, &lb, 1, 2).await;
        assert_eq!(la.appeler(2, 3, vec![], DELAI).await.unwrap(), b"m1");
        assert_eq!(lb.appeler(1, 3, vec![], DELAI).await.unwrap(), b"m2");
        for l in [&la, &lb] {
            assert!(l.presences().borrow().values().all(|p| p.refus.is_none()));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn redials_after_cut() {
    let (mut a, mut b) = (machine().await, machine().await);
    let c = cable(a.addr).await;
    let r = registre(&[(&a, Some(c.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    let l = la.clone();
    let pris = tokio::spawn(async move { l.appeler(2, 1, vec![], DELAI).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = Instant::now();
    c.ouvert.send_replace(false);
    attendre(&la, 2, |p| !p.reliee).await;
    attendre(&lb, 1, |p| !p.reliee).await;
    let pris = pris.await.unwrap();
    assert!(matches!(pris, Err(LienError::SansReponse)), "{pris:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "coupure vue aussitôt");
    assert!(matches!(
        la.appeler(2, 0, vec![], DELAI).await,
        Err(LienError::Absente)
    ));
    c.ouvert.send_replace(true);
    reliees(&la, &lb, 1, 2).await;
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_machine_is_cut_at_once() {
    let (mut a, mut b) = (machine().await, machine().await);
    let c = cable(a.addr).await;
    let r = registre(&[(&a, Some(c.addr)), (&b, None)]);
    // La machine exclue garde son ancien registre et insiste.
    let ancien = registre(&[(&a, Some(c.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&ancien));
    reliees(&la, &lb, 1, 2).await;
    let mut f = lb.flux(1, vec![]).await.unwrap();
    f.read_exact(&mut [0u8; 2]).await.unwrap();
    r.0.lock().unwrap().retain(|m| m.id != 2);
    la.revoir();
    attendre(&lb, 1, |p| !p.reliee).await;
    let fini = tokio::time::timeout(DELAI, f.read(&mut [0u8; 1])).await;
    assert!(
        matches!(fini, Ok(Ok(0) | Err(_))),
        "flux coupé aussi : {fini:?}"
    );
    assert!(!la.presences().borrow().contains_key(&2));
    let avant = c.passees.load(SeqCst);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(c.passees.load(SeqCst) > avant, "elle a réessayé");
    assert!(!lb.presences().borrow()[&1].reliee);
}

/// Disque copié : la première reste, la seconde apprend pourquoi.
#[tokio::test(flavor = "multi_thread")]
async fn same_identity_twice_is_refused() {
    let (mut a, mut b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let copie = demarrer(b.identite(), l, &r);
    let p = attendre(&copie, 1, |p| p.refus.is_some()).await;
    assert!(p.refus.unwrap().contains("R1304"));
    assert_eq!(lb.appeler(1, 3, vec![], DELAI).await.unwrap(), b"m2");
    // La première partie, la copie est admise.
    drop(lb);
    attendre(&copie, 1, |p| p.reliee).await;
}

/// Redémarrage brutal : la nouvelle connexion remplace l'ancienne, muette.
#[tokio::test(flavor = "multi_thread")]
async fn silent_connection_is_replaced() {
    let (mut a, b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let la = a.lien(&r);
    // Une connexion de contrôle qui ne répond à rien.
    let cfg = tls::client(&b.identite(), a.cle).unwrap();
    let tcp = TcpStream::connect(a.addr).await.unwrap();
    let mut muet = TlsConnector::from(cfg)
        .connect(tls::nom(), tcp)
        .await
        .unwrap();
    // Ouverture::Controle { protocole: 1, version: "x" }
    let o = [0u8, 1, 1, b'x'];
    muet.write_all(&(o.len() as u32).to_be_bytes())
        .await
        .unwrap();
    muet.write_all(&o).await.unwrap();
    attendre(&la, 2, |p| p.reliee && p.version == "x").await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let neuf = demarrer(b.identite(), l, &r);
    attendre(&la, 2, |p| p.reliee && p.version == "0.2.0").await;
    attendre(&neuf, 1, |p| p.reliee).await;
    assert_eq!(neuf.appeler(1, 3, vec![], DELAI).await.unwrap(), b"m2");
    drop(muet);
}

#[tokio::test(flavor = "multi_thread")]
async fn frame_over_8_mib_is_refused() {
    let (mut a, mut b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    let e = la.appeler(2, 0, vec![0; MAX_CORPS + 1], DELAI).await;
    assert!(matches!(e, Err(LienError::TropGros(_))));
    la.appeler(2, 0, vec![1], DELAI).await.unwrap();
    // Une machine qui triche est coupée sans que rien ne soit alloué.
    drop(lb);
    attendre(&la, 2, |p| !p.reliee).await;
    let cfg = tls::client(&b.identite(), a.cle).unwrap();
    let tcp = TcpStream::connect(a.addr).await.unwrap();
    let mut s = TlsConnector::from(cfg)
        .connect(tls::nom(), tcp)
        .await
        .unwrap();
    s.write_all(&[0, 0, 0, 4, 0, 1, 1, b'x']).await.unwrap();
    attendre(&la, 2, |p| p.reliee).await;
    let mut t = [0u8; 14];
    t[..4].copy_from_slice(&u32::MAX.to_be_bytes());
    s.write_all(&t).await.unwrap();
    attendre(&la, 2, |p| !p.reliee).await;
}

/// Sans invitation, une machine inconnue n'atteint rien.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_machine_cannot_join() {
    let (mut a, b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr))]);
    let _la = a.lien(&r);
    let e = rejoindre(&b.identite(), a.cle, &[a.addr.to_string()], vec![1]).await;
    assert!(e.is_err());
}
