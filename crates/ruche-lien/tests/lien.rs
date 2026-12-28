use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ruche_lien::{
    Annuaire, Attente, ClePublique, Flux, Identite, Lien, LienError, MAX_CORPS, Machine, Presence,
    Role, Service, tls,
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

/// Une adresse qui ne répond rien, derrière une box par exemple, ne fait
/// attendre aucun visiteur, dans un sens ni dans l'autre.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_address_costs_nothing_to_streams() {
    let (mut a, mut b) = (machine().await, machine().await);
    // Accepte, puis se tait.
    let muette = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let muet = muette.local_addr().unwrap();
    let r = registre(&[(&a, None), (&b, Some(muet))]);
    r.0.lock().unwrap()[0].adresses = vec![muet.to_string(), a.addr.to_string()];
    let (la, lb) = (a.lien(&r), b.lien(&r));
    reliees(&la, &lb, 1, 2).await;
    for (l, id) in [(&la, 2), (&lb, 1), (&la, 2)] {
        let t = Instant::now();
        l.flux(id, b"-photo".to_vec()).await.unwrap();
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }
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
    assert!(p.refus.unwrap().contains("R1504"));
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

/// Câble lent : chaque lot d'octets arrive `retard` plus tard.
async fn cable_lent(vers: SocketAddr, retard: Duration) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((a, _)) = l.accept().await {
            let b = TcpStream::connect(vers).await.unwrap();
            let ((ar, aw), (br, bw)) = (a.into_split(), b.into_split());
            for (mut r, mut w) in [(ar, bw), (br, aw)] {
                tokio::spawn(async move {
                    let mut t = [0u8; 16384];
                    while let Ok(n @ 1..) = r.read(&mut t).await {
                        tokio::time::sleep(retard).await;
                        if w.write_all(&t[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    addr
}

/// Des appels croisés à distance ne laissent pas un refus périmé.
#[tokio::test(flavor = "multi_thread")]
async fn crossed_calls_leave_no_stale_refusal() {
    let essais = (0..12u64).map(|n| async move {
        let (mut a, mut b) = (machine().await, machine().await);
        let retard = Duration::from_millis(20);
        let (ca, cb) = (
            cable_lent(a.addr, retard).await,
            cable_lent(b.addr, retard).await,
        );
        let r = registre(&[(&a, Some(ca)), (&b, Some(cb))]);
        let la = a.lien(&r);
        tokio::time::sleep(Duration::from_millis(15 * n)).await;
        let lb = b.lien(&r);
        reliees(&la, &lb, 1, 2).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        for l in [&la, &lb] {
            for p in l.presences().borrow().values() {
                assert!(p.reliee && p.refus.is_none(), "essai {n} : {p:?}");
            }
        }
    });
    futures::future::join_all(essais).await;
}

/// Connexion de contrôle tenue à la main par la machine `b`.
async fn a_la_main(a: &Banc, b: &Banc) -> tokio_rustls::client::TlsStream<TcpStream> {
    let cfg = tls::client(&b.identite(), a.cle).unwrap();
    let tcp = TcpStream::connect(a.addr).await.unwrap();
    let mut s = TlsConnector::from(cfg)
        .connect(tls::nom(), tcp)
        .await
        .unwrap();
    s.write_all(&[0, 0, 0, 4, 0, 1, 1, b'x']).await.unwrap();
    s
}

fn trame(numero: u64, genre: u8, appel: u8, corps: &[u8]) -> Vec<u8> {
    let mut t = u32::try_from(corps.len()).unwrap().to_be_bytes().to_vec();
    t.extend(numero.to_be_bytes());
    t.extend([genre, appel]);
    t.extend(corps);
    t
}

/// Une machine piratée qui appelle sans fin, sans lire les réponses, ne
/// remplit pas la mémoire de l'autre.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_of_calls_stays_bounded() {
    let (mut a, b) = (machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let la = a.lien(&r);
    let mut s = a_la_main(&a, &b).await;
    attendre(&la, 2, |p| p.reliee).await;
    // Des appels lents (2 s chacun).
    let lot: Vec<u8> = (0..1000).flat_map(|n| trame(n, 0, 1, &[])).collect();
    let flot = tokio::spawn(async move { while s.write_all(&lot).await.is_ok() {} });
    let mut pire = 0;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        pire = pire.max(
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks(),
        );
    }
    flot.abort();
    assert!(pire < 400, "{pire} tâches");
}

/// Des demandes de rappel sans fin n'épuisent pas les descripteurs.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_of_stream_requests_stays_bounded() {
    let (mut a, b) = (machine().await, machine().await);
    // Accepte tout, ne répond à rien.
    let puits = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let r = registre(&[(&a, None), (&b, Some(puits.local_addr().unwrap()))]);
    let recues = Arc::new(AtomicUsize::new(0));
    let n = recues.clone();
    tokio::spawn(async move {
        let mut gardees = Vec::new();
        while let Ok((s, _)) = puits.accept().await {
            n.fetch_add(1, SeqCst);
            gardees.push(s);
        }
    });
    let la = a.lien(&r);
    let mut s = a_la_main(&a, &b).await;
    attendre(&la, 2, |p| p.reliee).await;
    let lot: Vec<u8> = (0..400).flat_map(|n| trame(n, 5, 0, &[7; 40])).collect();
    s.write_all(&lot).await.unwrap();
    s.flush().await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let n = recues.load(SeqCst);
    assert!((1..=34).contains(&n), "{n} connexions");
}

/// Un numéro repris par une autre clé ne garde pas l'ancienne reliée.
#[tokio::test(flavor = "multi_thread")]
async fn a_reused_number_cuts_the_old_key() {
    let (mut a, mut b, c) = (machine().await, machine().await, machine().await);
    let r = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let ancien = registre(&[(&a, Some(a.addr)), (&b, None)]);
    let (la, lb) = (a.lien(&r), b.lien(&ancien));
    reliees(&la, &lb, 1, 2).await;
    let mut f = lb.flux(1, vec![]).await.unwrap();
    f.read_exact(&mut [0u8; 2]).await.unwrap();
    r.0.lock().unwrap()[1].cle = c.cle;
    la.revoir();
    attendre(&lb, 1, |p| !p.reliee).await;
    let fini = tokio::time::timeout(DELAI, f.read(&mut [0u8; 1])).await;
    assert!(matches!(fini, Ok(Ok(0) | Err(_))), "flux : {fini:?}");
}
