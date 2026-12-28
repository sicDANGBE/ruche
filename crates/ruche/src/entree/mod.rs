//! `ruche-entree` : le programme qui sert les visiteurs. Il n'est pas root, n'a
//! jamais la clé maître, et continue quand `ruche` s'arrête.

pub mod canal;
pub mod moteur;
pub mod vue;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ruche_reprise::Reserve;
use rustix::process::{DumpableBehavior, Resource, getrlimit, set_dumpable_behavior, setrlimit};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

use canal::Envois;
use moteur::Retours;
use vue::Vue;

/// Compte de l'entrée.
pub const COMPTE: &str = "ruche-entree";
/// Réglage de `ruche` qui met l'entrée à part : chemin du socket.
pub const VARIABLE: &str = "RUCHE_ENTREE";
/// Ce dont cette entrée est faite : code, bibliothèques et unité. Voir `build.rs`.
pub const EMPREINTE: &str = env!("RUCHE_EMPREINTE_ENTREE");
/// Début du nom des vues dans la réserve.
const VUE: &str = "vue-";

/// Microsecondes depuis 1970 : grandit d'un démarrage à l'autre.
pub fn moment() -> u64 {
    let d = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    d.map_or(0, |d| d.as_micros() as u64)
}

/// Le socket de l'entrée, ouvert à elle seule.
pub fn ouvrir_socket(chemin: &Path, uid: u32) -> Result<UnixListener, String> {
    let ouvrir = || {
        if let Some(d) = chemin.parent() {
            std::fs::create_dir_all(d)?;
        }
        if chemin.exists() {
            std::fs::remove_file(chemin)?;
        }
        let l = UnixListener::bind(chemin)?;
        std::fs::set_permissions(chemin, std::fs::Permissions::from_mode(0o600))?;
        std::os::unix::fs::chown(chemin, Some(uid), None)?;
        Ok(l)
    };
    ouvrir().map_err(|e: std::io::Error| format!("{} : {e}", chemin.display()))
}

/// Visiteurs en attente entre `ruche` et l'entrée, dans chaque sens. Au-delà,
/// refusés.
pub const FILE: usize = 1024;
/// Attente avant de confier de nouveau une vue que systemd n'a pas prise.
const REPRISE: Duration = Duration::from_secs(5);

/// Dernière vue gardée par systemd, et les noms à oublier ensuite.
fn retrouver(reserve: &Reserve) -> (Option<Vue>, Vec<String>) {
    let mut gardees = reserve.confies(VUE);
    gardees.sort_by_key(|(nom, _)| nom[VUE.len()..].parse::<u64>().unwrap_or(0));
    let vue = gardees.iter().rev().find_map(|(_, o)| Vue::lire(o).ok());
    (vue, gardees.into_iter().map(|(nom, _)| nom).collect())
}

/// Confie chaque vue à systemd, puis lui fait oublier les précédentes.
async fn garder(
    reserve: Arc<Reserve>,
    mut vues: watch::Receiver<Option<Arc<Vue>>>,
    mut anciennes: Vec<String>,
) {
    if !reserve.possible() {
        return;
    }
    let mut echecs = 0;
    loop {
        // Après un échec, la même vue est confiée de nouveau : sans changement,
        // systemd garderait sinon une vue périmée.
        let suite = vues.changed();
        let suite = match echecs {
            0 => Ok(suite.await),
            _ => tokio::time::timeout(REPRISE, suite).await,
        };
        if matches!(suite, Ok(Err(_))) {
            return;
        }
        let Some(v) = vues.borrow_and_update().clone() else {
            continue;
        };
        let nom = format!("{VUE}{}", moment());
        let (r, n, vieilles) = (reserve.clone(), nom.clone(), anciennes.clone());
        let confier = move || {
            r.confier(&n, &v.octets())?;
            vieilles.iter().try_for_each(|a| r.retirer(a))
        };
        match tokio::task::spawn_blocking(confier).await {
            Ok(Ok(())) => {
                anciennes = vec![nom];
                echecs = 0;
            }
            Ok(Err(e)) => {
                anciennes.push(nom);
                echecs += 1;
                // Un seul échec : systemd était occupé.
                if echecs == 3 {
                    ruche_journal::warn!(
                        "réglages non gardés par systemd : si l'entrée plante pendant que `ruche` \
                         est arrêté, les sites attendront son retour ({e})"
                    );
                }
            }
            Err(_) => {}
        }
    }
}

/// L'installation veut-elle encore d'une entrée à part ? Une version plus
/// ancienne, ou le playbook, réécrit ce fichier sans elle et reprend le 443.
fn voulue(reglages: Option<&Path>) -> bool {
    reglages.is_none_or(|p| match std::fs::read_to_string(p) {
        Ok(t) => t.contains(VARIABLE),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    })
}

/// `ruche __entree <socket> [réglages]`
pub fn programme(args: &[String], reserve: Reserve) -> ExitCode {
    let Some(socket) = args.first().map(PathBuf::from) else {
        eprintln!("erreur : cette commande est réservée au service `ruche-entree`");
        return ExitCode::FAILURE;
    };
    let reglages = args.get(1).map(PathBuf::from);
    // Un vidage mémoire écrirait les clés des certificats sur le disque.
    if let Err(e) = set_dumpable_behavior(DumpableBehavior::NotDumpable) {
        ruche_journal::warn!("vidages mémoire non interdits : {e}");
    }
    let mut fichiers = getrlimit(Resource::Nofile);
    fichiers.current = fichiers.maximum;
    if let Err(e) = setrlimit(Resource::Nofile, fichiers) {
        ruche_journal::warn!("limite de fichiers ouverts inchangée : {e}");
    }
    let rt = tokio::runtime::Builder::new_current_thread();
    let rt = { rt }.enable_all().build();
    match rt {
        Ok(rt) => rt.block_on(tourner(
            &socket,
            Arc::new(reserve),
            move || voulue(reglages.as_deref()),
            arret(),
        )),
        Err(e) => {
            eprintln!("erreur : démarrage impossible : {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

async fn arret() {
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Sert jusqu'à `arret`, ou jusqu'à ce que `encore` devienne faux.
async fn tourner(
    socket: &Path,
    reserve: Arc<Reserve>,
    encore: impl Fn() -> bool,
    arret: impl Future<Output = ()>,
) {
    let (journal, paroles) = mpsc::channel(200);
    ruche_journal::relayer(move |niveau, texte| {
        let _ = journal.try_send((niveau, texte.to_owned()));
    });
    let (ancienne, noms) = retrouver(&reserve);
    let vues = watch::Sender::new(ancienne.map(Arc::new));
    let (machines, arrivees) = mpsc::channel(64);
    let (passages, a_passer) = mpsc::channel(FILE);
    let (relayer, relayees) = mpsc::channel(FILE);
    let retours = Retours {
        servie: watch::Sender::new(0),
        machines,
        passages,
    };
    let envois = Envois {
        servie: retours.servie.subscribe(),
        machines: arrivees,
        passages: a_passer,
        journal: paroles,
    };
    let garde = tokio::spawn(garder(reserve.clone(), vues.subscribe(), noms));
    let (fin, shutdown) = watch::channel(false);
    let servir = moteur::servir(vues.subscribe(), relayees, retours, reserve, shutdown);
    let moteur = tokio::spawn(servir);
    tokio::select! {
        () = canal::suivre(socket, &vues, &relayer, envois, encore) => {
            ruche_journal::info!("`ruche` sert lui-même les visiteurs : l'entrée s'arrête");
        }
        () = arret => {}
    }
    fin.send_replace(true);
    let _ = moteur.await;
    garde.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use moteur::{Passage, Relayee};
    use std::net::SocketAddr;
    use std::time::Duration;

    use ruche_config::HttpMode;
    use ruche_proxy::certs::Certificat;
    use ruche_proxy::table::HttpsRoute;
    use ruche_proxy::{Arrivee, RouteTable, Tete};
    use ruche_reprise::essai::Systemd;
    use rustls::pki_types::{CertificateDer, ServerName};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixStream};
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;

    fn moi() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    /// Un service, son entrée, et `ruche` qui va et vient.
    struct Banc {
        dossier: tempfile::TempDir,
        systemd: Systemd,
        vue: Vue,
        cert: Certificat,
    }

    impl Banc {
        async fn new() -> Self {
            let libre = || {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                l.local_addr().unwrap()
            };
            let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstreams = vec![service.local_addr().unwrap()];
            tokio::spawn(async move {
                while let Ok((mut s, _)) = service.accept().await {
                    tokio::spawn(async move {
                        let _ = s.read(&mut [0; 4096]).await;
                        let r =
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = s.write_all(r).await;
                    });
                }
            });
            let cert = vue::tests::certificat("a.test");
            let vue = Vue {
                numero: moment(),
                https: libre(),
                http: libre(),
                table: RouteTable {
                    https: vec![HttpsRoute {
                        namespace: "a/x".into(),
                        host: "a.test".into(),
                        path: "/".into(),
                        http: HttpMode::Refuse,
                        upstreams,
                        machines: vec![],
                    }],
                    ..RouteTable::default()
                },
                projets: vec![],
                certs: [("a.test".to_owned(), cert.clone())].into(),
                certs_complets: true,
                defis: Default::default(),
                machines: vec![],
                port_machines: None,
                exposition: Default::default(),
            };
            Banc {
                dossier: tempfile::tempdir().unwrap(),
                systemd: Systemd::new(),
                vue,
                cert,
            }
        }

        fn socket(&self) -> PathBuf {
            self.dossier.path().join("entree.sock")
        }

        /// `ruche` démarre avec cette vue.
        fn ruche(&self, vue: Vue) -> Ruche {
            let l = ouvrir_socket(&self.socket(), moi()).unwrap();
            let (tx, machines) = mpsc::channel(4);
            let (passages, a_passer) = mpsc::channel(4);
            let (relayer, relayees) = mpsc::channel(4);
            let servie = watch::Sender::new(0);
            let retours = Retours {
                servie: servie.clone(),
                machines: tx,
                passages,
            };
            let vues = watch::Sender::new(Some(Arc::new(vue)));
            let reliee = watch::Sender::new(false);
            let r = reliee.subscribe();
            let recues = vues.subscribe();
            let t = tokio::spawn(canal::tenir(l, moi(), recues, relayees, retours, reliee));
            Ruche {
                vues,
                servie: servie.subscribe(),
                machines,
                a_passer,
                relayer,
                reliee: r,
                tache: t,
            }
        }

        fn entree(&self) -> (Arc<Notify>, JoinHandle<()>) {
            let (fin, socket) = (Arc::new(Notify::new()), self.socket());
            let (reserve, f) = (Arc::new(self.systemd.reserve()), fin.clone());
            let t = async move { tourner(&socket, reserve, || true, f.notified()).await };
            (fin, tokio::spawn(t))
        }

        async fn annoncer(
            &self,
            alpn: &[u8],
        ) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
            let c = CertificateDer::from(self.cert.chaine[0].clone());
            let mut cfg = ruche_proxy::certs::client_tls(&[c]).unwrap();
            cfg.alpn_protocols = vec![alpn.to_vec()];
            let tcp = TcpStream::connect(self.vue.https).await?;
            let nom = ServerName::try_from("a.test").unwrap();
            tokio_rustls::TlsConnector::from(Arc::new(cfg))
                .connect(nom, tcp)
                .await
        }

        async fn visiter(&self) -> std::io::Result<String> {
            let visite = tokio::time::timeout(DELAI, self.demander()).await;
            visite.expect("personne ne répond")
        }

        async fn demander(&self) -> std::io::Result<String> {
            let mut s = self.annoncer(b"http/1.1").await?;
            s.write_all(b"GET / HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n")
                .await?;
            let mut r = Vec::new();
            let _ = s.read_to_end(&mut r).await;
            Ok(String::from_utf8_lossy(&r).into_owned())
        }

        async fn sert(&self) {
            let r = self.visiter().await.unwrap();
            assert!(r.starts_with("HTTP/1.1 200") && r.ends_with("ok"), "{r}");
        }
    }

    struct Ruche {
        vues: watch::Sender<Option<Arc<Vue>>>,
        servie: watch::Receiver<u64>,
        machines: mpsc::Receiver<Arrivee>,
        a_passer: mpsc::Receiver<Passage>,
        relayer: mpsc::Sender<Relayee>,
        reliee: watch::Receiver<bool>,
        tache: JoinHandle<()>,
    }

    const DELAI: Duration = Duration::from_secs(5);

    impl Ruche {
        async fn servie(&mut self, n: u64) {
            let vue = self.servie.wait_for(|v| *v == n);
            tokio::time::timeout(DELAI, vue).await.unwrap().unwrap();
        }

        async fn tuer(self) {
            self.tache.abort();
            let _ = self.tache.await;
        }
    }

    #[tokio::test]
    async fn sites_hold_without_ruche() {
        let b = Banc::new().await;
        let (fin, entree) = b.entree();
        let mut ruche = b.ruche(b.vue.clone());
        ruche.servie(b.vue.numero).await;
        b.sert().await;
        assert!(*ruche.reliee.borrow());

        ruche.tuer().await;
        b.sert().await;

        // L'entrée redémarre alors que `ruche` n'est pas là.
        let gardee = || b.systemd.noms().iter().any(|n| n.starts_with(VUE));
        let attendre = async {
            while !gardee() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(DELAI, attendre).await.unwrap();
        fin.notify_one();
        entree.await.unwrap();
        let (_fin, _entree) = b.entree();
        b.sert().await;

        // Il revient verrouillé : il n'ouvre pas les certificats.
        let verrouillee = Vue {
            numero: b.vue.numero + 1,
            certs: Default::default(),
            certs_complets: false,
            ..b.vue.clone()
        };
        let mut ruche = b.ruche(verrouillee.clone());
        ruche.servie(verrouillee.numero).await;
        b.sert().await;

        // Déverrouillé, il a retiré ce site.
        let retiree = Vue {
            numero: b.vue.numero + 2,
            certs_complets: true,
            ..verrouillee
        };
        ruche.vues.send_replace(Some(Arc::new(retiree)));
        ruche.servie(b.vue.numero + 2).await;
        b.visiter().await.unwrap_err();
    }

    #[tokio::test]
    async fn other_machines_reach_ruche_undeciphered() {
        let b = Banc::new().await;
        let (_fin, _entree) = b.entree();
        let vue = Vue {
            machines: vec![b"machine/1".to_vec()],
            ..b.vue.clone()
        };
        let mut ruche = b.ruche(vue);
        ruche.servie(b.vue.numero).await;
        let (passee, _) = tokio::join!(ruche.machines.recv(), async {
            // `ruche` ne répond pas ici : seule compte l'annonce.
            let appel = b.annoncer(b"machine/1");
            let _ = tokio::time::timeout(Duration::from_millis(300), appel).await;
        });
        let (tcp, lu, adresse) = passee.unwrap();
        assert_eq!(lu[0], 0x16, "annonce TLS entière");
        assert_eq!(tcp.peer_addr().unwrap(), adresse);
        assert_eq!(tcp.local_addr().unwrap(), b.vue.https);
        b.sert().await;
    }

    /// Un visiteur change deux fois de machine sans être déchiffré en route :
    /// l'entrée le donne à `ruche`, et `ruche` rend à l'entrée celui d'une autre.
    #[tokio::test]
    async fn visitors_cross_machines_undeciphered() {
        let b = Banc::new().await;
        let (_fin, _entree) = b.entree();
        // La même entrée joue les deux machines : la route change entre temps.
        let mut vue = b.vue.clone();
        vue.table.https[0].machines = vec![7, 8];
        let mut ruche = b.ruche(vue);
        ruche.servie(b.vue.numero).await;
        let passer = async {
            // La première machine ne répond pas : la suivante est essayée.
            drop(ruche.a_passer.recv().await.unwrap());
            let p = ruche.a_passer.recv().await.unwrap();
            assert!([7, 8].contains(&p.machine) && p.tete.port == 443);
            let ici = Vue {
                numero: b.vue.numero + 1,
                ..b.vue.clone()
            };
            ruche.vues.send_replace(Some(Arc::new(ici)));
            let vue = ruche.servie.wait_for(|v| *v == b.vue.numero + 1);
            vue.await.unwrap();
            let mut fil = std::os::unix::net::UnixStream::from(p.fil);
            std::io::Write::write_all(&mut fil, &[moteur::OUVERT]).unwrap();
            let relayee = Relayee {
                tete: p.tete,
                sure: true,
                fil,
            };
            ruche.relayer.send(relayee).await.unwrap();
        };
        let (r, ()) = tokio::join!(b.visiter(), passer);
        let r = r.unwrap();
        assert!(r.starts_with("HTTP/1.1 200") && r.ends_with("ok"), "{r}");
    }

    /// Cachée, l'entrée ne sert pas Internet, mais bien les autres machines.
    #[tokio::test]
    async fn a_hidden_entry_still_serves_other_machines() {
        let b = Banc::new().await;
        let (_fin, _entree) = b.entree();
        let mut vue = b.vue.clone();
        vue.exposition.exposee = false;
        let mut ruche = b.ruche(vue);
        ruche.servie(b.vue.numero).await;
        // Depuis cette machine même : réseau privé, donc servi.
        b.sert().await;
        for (sure, port) in [(true, 443), (false, 443)] {
            let (ici, la) = UnixStream::pair().unwrap();
            let tete = Tete {
                visiteur: "203.0.113.5:999".parse().unwrap(),
                port,
            };
            let fil = la.into_std().unwrap();
            let relayee = Relayee { tete, sure, fil };
            ruche.relayer.send(relayee).await.unwrap();
            let c = CertificateDer::from(b.cert.chaine[0].clone());
            let cfg = Arc::new(ruche_proxy::certs::client_tls(&[c]).unwrap());
            let nom = ServerName::try_from("a.test").unwrap();
            let appel = tokio_rustls::TlsConnector::from(cfg).connect(nom, ici);
            let mut s = tokio::time::timeout(DELAI, appel).await.unwrap().unwrap();
            let q = b"GET / HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n";
            s.write_all(q).await.unwrap();
            let mut r = Vec::new();
            let _ = s.read_to_end(&mut r).await;
            assert!(r.starts_with(b"HTTP/1.1 200"), "{r:?}");
        }
    }

    /// Une entrée piratée ne bloque pas `ruche`, et un autre compte n'est pas écouté.
    #[tokio::test]
    async fn odd_callers_are_cut() {
        let b = Banc::new().await;
        let mut ruche = b.ruche(b.vue.clone());
        let sans_socket = postcard_machine();
        let longue = u32::MAX.to_le_bytes().to_vec();
        for envoi in [longue, sans_socket] {
            let mut s = UnixStream::connect(b.socket()).await.unwrap();
            s.write_all(&envoi).await.unwrap();
            let mut reste = Vec::new();
            let fin = s.read_to_end(&mut reste);
            let _ = tokio::time::timeout(DELAI, fin).await.expect("coupée");
        }
        let (_fin, _entree) = b.entree();
        ruche.servie(b.vue.numero).await;
        ruche.tuer().await;

        let l = ouvrir_socket(&b.socket(), moi()).unwrap();
        let retours = Retours {
            servie: watch::Sender::new(0),
            machines: mpsc::channel(1).0,
            passages: mpsc::channel(1).0,
        };
        let vues = watch::channel(Some(Arc::new(b.vue.clone()))).1;
        let oui = watch::Sender::new(false);
        tokio::spawn(canal::tenir(
            l,
            moi() + 1,
            vues,
            mpsc::channel(1).1,
            retours,
            oui.clone(),
        ));
        let mut s = UnixStream::connect(b.socket()).await.unwrap();
        let mut recu = Vec::new();
        let _ = s.read_to_end(&mut recu).await;
        assert!(recu.is_empty() && !*oui.borrow());
    }

    /// `Dit::Machine` sans socket jointe.
    fn postcard_machine() -> Vec<u8> {
        let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let m = postcard::to_stdvec(&(1u8, Vec::<u8>::new(), a)).unwrap();
        [&(m.len() as u32).to_le_bytes()[..], &m].concat()
    }

    #[tokio::test]
    async fn a_view_of_another_version_changes_nothing() {
        let b = Banc::new().await;
        let (_fin, _entree) = b.entree();
        let mut ruche = b.ruche(b.vue.clone());
        ruche.servie(b.vue.numero).await;
        ruche.tuer().await;
        let l = ouvrir_socket(&b.socket(), moi()).unwrap();
        let (mut s, _) = l.accept().await.unwrap();
        let inconnue = [&(vue::FORMAT + 1).to_le_bytes()[..], b"???"].concat();
        let suivante = Vue {
            numero: b.vue.numero + 1,
            ..b.vue.clone()
        };
        for v in [&inconnue[..], &suivante.octets()] {
            s.write_all(&(v.len() as u32).to_le_bytes()).await.unwrap();
            s.write_all(v).await.unwrap();
            b.sert().await;
        }
        // La connexion a tenu : la suivante est servie, et l'entrée le dit.
        let dit = tokio::time::timeout(DELAI, s.read(&mut [0; 512])).await;
        assert!(dit.unwrap().unwrap() > 0);
    }

    /// Retour à une version qui sert elle-même : l'entrée rend le 443.
    #[tokio::test]
    async fn an_unwanted_entry_leaves() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("reglages.conf");
        assert!(voulue(None) && !voulue(Some(&p)));
        std::fs::write(&p, format!("Environment={VARIABLE}=/x\n")).unwrap();
        assert!(voulue(Some(&p)));
        std::fs::write(&p, "ExecStart=\n").unwrap();
        let sock = d.path().join("s");
        let encore = || voulue(Some(&p));
        let r = Arc::new(Reserve::aucune());
        let t = tourner(&sock, r, encore, std::future::pending());
        tokio::time::timeout(DELAI, t).await.unwrap();
    }
}
