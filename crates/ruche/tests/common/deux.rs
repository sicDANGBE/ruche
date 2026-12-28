//! Deux démons reliés, chacun dans son réseau, avec de vrais conteneurs.
#![allow(dead_code)]

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::image::TestRegistry;
use super::*;

pub fn service(image: &str, chemin: &str, plus: &str) -> String {
    let (ns, nom) = chemin.rsplit_once('/').unwrap();
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nports = [8080]\n{plus}\n\
         [image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\
         [probe]\nhttp = \"/\"\nport = 8080\ninterval = \"1s\"\n[env]\nMODE = \"{nom}\"\n"
    )
}

pub fn dit(o: std::process::Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_owned()
}

/// Adresse de l'instance de `nom`, une fois là.
pub fn adresse(data: &Path, nom: &str) -> Ipv4Addr {
    let debut = Instant::now();
    loop {
        let i = instances(data);
        if let Some((_, a)) = i.iter().find(|(id, _)| id.starts_with(&format!("{nom}-"))) {
            return *a;
        }
        assert!(
            debut.elapsed() < Duration::from_secs(180),
            "{nom} jamais là\n{}",
            log_of(data)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub fn chez_b(a: Ipv4Addr, chemin: &str) -> Option<(u16, String)> {
    let chemin = chemin.to_owned();
    ruche_net::link::in_netns(Path::new(VOISINE), move || Ok(get(a, &chemin))).unwrap()
}

/// `a` et `b`, reliés et déverrouillés. Les démons d'abord : ils s'arrêtent
/// avant qu'on démonte leurs données.
pub struct Duo {
    pub a: Daemon,
    pub b: Daemon,
    pub _purge: Purge,
    pub voisine: Voisine,
    pub fs: Ext4,
    pub reg: TestRegistry,
    pub image: String,
    pub registry: String,
    pub da: PathBuf,
    pub db: PathBuf,
    pub miroir: String,
}

impl Duo {
    pub async fn neuf() -> Duo {
        let reg = TestRegistry::start().await;
        let image = probe_image(&reg, "1000");
        let registry = reg.registry();
        let fs = ext4();
        Purge::now();
        let voisine = Voisine::neuve();
        let _purge = Purge;
        // Le registre du test, à la même adresse dans l'autre machine.
        let vers = registry.clone();
        let l = ruche_net::link::in_netns(Path::new(VOISINE), move || {
            Ok(std::net::TcpListener::bind(vers))
        });
        let l = l.unwrap().unwrap();
        l.set_nonblocking(true).unwrap();
        let l = tokio::net::TcpListener::from_std(l).unwrap();
        let vers = registry.clone();
        tokio::spawn(async move {
            loop {
                let (mut c, _) = l.accept().await.unwrap();
                let vers = vers.clone();
                tokio::spawn(async move {
                    let mut s = tokio::net::TcpStream::connect(vers).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
                });
            }
        });
        let [da, db] = ["a", "b"].map(|n| fs.mnt.path().join(n));
        let parts = init(&da);
        init(&db);
        let miroir = format!("{registry}=http://{registry}");
        let a = Daemon::start(&da, &["--miroir", &miroir]);
        let b = Daemon::start_as(&voisine.bin(), &db, &["--miroir", &miroir]);
        unlock(&a.socket, &parts);
        let carte = |d: &Daemon, ip: &str| {
            let ip = format!("{ip}:443");
            dit(ruche(&d.socket, &["node", "carte", "--adresse", &ip]))
        };
        let (ca, cb) = (carte(&a, "10.99.0.1"), carte(&b, "10.99.0.2"));
        dit(ruche(&a.socket, &["node", "add", "b", &cb]));
        dit(ruche(&b.socket, &["join", &ca]));
        let debut = Instant::now();
        while !String::from_utf8_lossy(&{
            let mut c = Command::new(bin());
            c.arg("--socket").arg(&b.socket).arg("unlock");
            c.stdin(std::process::Stdio::piped());
            c.stderr(std::process::Stdio::piped());
            let mut c = c.spawn().unwrap();
            let texte = format!("{}\n{}\n", parts[0], parts[1]);
            std::io::Write::write_all(&mut c.stdin.take().unwrap(), texte.as_bytes()).unwrap();
            let o = c.wait_with_output().unwrap();
            if o.status.success() {
                b"ok".to_vec()
            } else {
                o.stderr
            }
        })
        .eq("ok")
        {
            assert!(debut.elapsed() < Duration::from_secs(90), "{}", log_of(&db));
            std::thread::sleep(Duration::from_secs(1));
        }

        Duo {
            a,
            b,
            _purge,
            voisine,
            fs,
            reg,
            image,
            registry,
            da,
            db,
            miroir,
        }
    }
}
