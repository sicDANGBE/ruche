//! De bout en bout, sous systemd : service web derrière une `porte` HTTPS,
//! certificat obtenu par ACME (TLS-ALPN-01, validé par Pebble sur le port
//! 443 de Ruche), redémarrage de l'unité sans toucher au conteneur.
//! Lancé dans la VM : `RUCHE_PEBBLE=/root/tools/pebble scripts/it-vm.sh test -p ruche --test e2e_tls`.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::proxy::{Client, pebble};
use common::*;

const UNIT: &str = "/run/systemd/system/ruche.service";
const DROPIN: &str = "/run/systemd/system/ruche.service.d";

/// Retire l'unité de test, même en cas d'échec.
struct Unit;

impl Drop for Unit {
    fn drop(&mut self) {
        let _ = Command::new("systemctl").args(["stop", "ruche"]).status();
        let _ = std::fs::remove_file(UNIT);
        let _ = std::fs::remove_dir_all(DROPIN);
        let _ = Command::new("systemctl").arg("daemon-reload").status();
    }
}

fn systemctl(args: &[&str]) {
    let out = Command::new("systemctl").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "systemctl {args:?} : {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn wait_api(socket: &Path, data: &Path) {
    let start = Instant::now();
    while !socket.exists() || !ruche(socket, &["status"]).status.success() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "le démon n'a pas démarré : {}",
            log_of(data)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn container_pid(data: &Path) -> (String, u32) {
    let (id, _) = instances(data).into_iter().next().expect("une instance");
    let pid = std::fs::read_to_string(data.join("instances").join(&id).join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (id, pid)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, systemd, Pebble : lancé dans la VM (RUCHE_IT=1, RUCHE_PEBBLE)"]
async fn web_behind_tls_under_systemd() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let p = pebble::pebble(443)
        .await
        .expect("RUCHE_PEBBLE doit désigner le binaire pebble");
    let reg = TestRegistry::start().await;
    let image_ref = probe_image(&reg, "0");
    let registry = reg.registry();

    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let socket = data.join("api.sock");
    let roots = fs.mnt.path().join("acme-racine.pem");
    std::fs::write(&roots, p.pki.root_pem()).unwrap();
    let shares = init(&data);

    // L'unité livrée, avec seulement la ligne de commande adaptée au test.
    let _unit = Unit;
    std::fs::write(UNIT, include_str!("../../../packaging/ruche.service")).unwrap();
    std::fs::create_dir_all(DROPIN).unwrap();
    std::fs::write(
        format!("{DROPIN}/test.conf"),
        format!(
            "[Service]\nExecStartPre=\nExecStartPre={bin} __reprise\nExecStart=\nExecStart={bin} --socket {sock} server --cgroup {CGROUP} --miroir {registry}=http://{registry} --acme-annuaire {dir} --acme-racine {roots} --data {data}\nStandardError=append:{log}\n",
            bin = bin().display(),
            sock = socket.display(),
            dir = p.dir_url,
            roots = roots.display(),
            data = data.display(),
            log = data.with_extension("log").display(),
        ),
    )
    .unwrap();
    systemctl(&["daemon-reload"]);
    systemctl(&["start", "ruche"]);
    wait_api(&socket, &data);
    unlock(&socket, &shares);

    let files: [(&str, String); 4] = [
        (
            "a-maison.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\ndomaines = [\"maison.test\"]\nports_tcp = 1\n[images]\nniveau = \"compat\"\n"
            ),
        ),
        (
            "b-site.toml",
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"site\"\nnamespace = \"maison\"\nports_tcp = 1\n"
                .to_string(),
        ),
        (
            "c-web.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080]\n\n[image]\nref = \"{image_ref}\"\n\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\n[probe]\nhttp = \"/\"\nport = 8080\n"
            ),
        ),
        (
            "d-porte.toml",
            "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"public\"\nnamespace = \"maison/site\"\n\n[ecoute]\ntype = \"https\"\nhote = \"web.maison.test\"\nchemin = \"/\"\n\n[vers]\nservice = \"web\"\nport = 8080\n"
                .to_string(),
        ),
    ];
    let objs = fs.mnt.path().join("objs");
    let run = |args: &[&str]| {
        let o = ruche(&socket, args);
        assert!(o.status.success(), "{args:?} : {o:?}");
        String::from_utf8(o.stdout).unwrap()
    };
    // Service arrêté : aucun premier certificat n'est demandé pour lui.
    apply(&socket, &objs, &files[..3]);
    run(&["stop", "web", "-n", "maison/site"]);
    apply(&socket, &objs, &files[3..]);
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert!(!log_of(&data).contains("certificat"), "{}", log_of(&data));
    run(&["start", "web", "-n", "maison/site"]);
    // Une porte hors des domaines du namespace est refusée à l'apply.
    let bad = fs.mnt.path().join("objs/e-bad.toml");
    std::fs::write(
        &bad,
        files[3]
            .1
            .replace("public", "autre")
            .replace("web.maison.test", "web.ailleurs.net"),
    )
    .unwrap();
    let out = ruche(&socket, &["apply", "-f", bad.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("R0701"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Le client ne fait confiance qu'à l'autorité de Pebble.
    let root_pem = Client::new(&p.pki)
        .get(p.mgmt, "localhost", "/roots/0")
        .await
        .unwrap()
        .body;
    let mut roots = rustls::RootCertStore::empty();
    {
        use rustls::pki_types::pem::PemObject;
        roots
            .add(rustls::pki_types::CertificateDer::from_pem_slice(root_pem.as_bytes()).unwrap())
            .unwrap();
    }
    let client = Client {
        roots,
        tls12_only: false,
        client_cert: None,
    };
    let https: SocketAddr = "127.0.0.1:443".parse().unwrap();
    let start = Instant::now();
    let r = loop {
        match client.get(https, "web.maison.test", "/").await {
            Ok(r) if r.status == 200 => break r,
            other => {
                assert!(
                    start.elapsed() < Duration::from_secs(180),
                    "HTTPS jamais servi : {:?}\n{}",
                    other.map(|r| r.status),
                    log_of(&data)
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    assert_eq!(r.body, "ok");
    assert!(
        r.header("strict-transport-security").is_some(),
        "HSTS par défaut"
    );
    assert!(
        std::net::TcpStream::connect_timeout(
            &"127.0.0.1:80".parse().unwrap(),
            Duration::from_secs(1)
        )
        .is_err(),
        "port 80 fermé sans autorisation explicite"
    );

    // `systemctl restart` : le conteneur garde son pid ; le certificat est
    // relu dans l'état chiffré après déverrouillage, sans nouvelle demande.
    let (id, pid) = container_pid(&data);
    systemctl(&["restart", "ruche"]);
    wait_api(&socket, &data);
    assert!(
        Path::new(&format!("/proc/{pid}")).exists(),
        "conteneur vivant"
    );
    unlock(&socket, &shares);
    let start = Instant::now();
    while !client
        .get(https, "web.maison.test", "/")
        .await
        .is_ok_and(|r| r.status == 200)
    {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "HTTPS non rétabli après redémarrage\n{}",
            log_of(&data)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(container_pid(&data), (id, pid), "même instance, même pid");
    assert_eq!(
        log_of(&data)
            .matches("certificat obtenu pour web.maison.test")
            .count(),
        1,
        "{}",
        log_of(&data)
    );

    // Porte `tls` : son port, et lui seul, s'ouvre dans le pare-feu, puis se
    // referme avec elle. Fermé, il ne répond pas ; sans pare-feu, il refuserait.
    let silent = |port: u16| {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
    };
    assert!(silent(30010), "fermé tant qu'aucune porte ne l'a");
    let direct = "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"direct\"\nnamespace = \"maison/site\"\n[ecoute]\ntype = \"tls\"\nhote = \"web.maison.test\"\nsources = [\"127.0.0.0/8\"]\n[vers]\nservice = \"web\"\nport = 8080\n";
    apply(&socket, &objs, &[("f-direct.toml", direct.to_string())]);
    let start = Instant::now();
    let addr = SocketAddr::from(([127, 0, 0, 1], 30010));
    loop {
        let get = client.get(addr, "web.maison.test", "/");
        match tokio::time::timeout(Duration::from_secs(2), get).await {
            Ok(Ok(r)) if r.status == 200 => break,
            other => assert!(
                start.elapsed() < Duration::from_secs(20),
                "porte `tls` injoignable : {:?}\n{}",
                other.map(|r| r.map(|r| r.status)),
                log_of(&data)
            ),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(silent(30011), "les autres ports restent fermés");
    run(&["delete", "porte", "direct", "-n", "maison/site"]);
    let start = Instant::now();
    while !silent(30010) {
        assert!(start.elapsed() < Duration::from_secs(20), "resté ouvert");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Arrêté : plus de conteneur, et une réponse claire en HTTPS, encore
    // après un redémarrage de Ruche et une nouvelle déclaration.
    let status = async |wanted: u16| {
        let start = Instant::now();
        loop {
            let r = client.get(https, "web.maison.test", "/").await;
            if r.as_ref().is_ok_and(|r| r.status == wanted) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "{wanted} attendu : {:?}\n{}",
                r.map(|r| r.status),
                log_of(&data)
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    run(&["stop", "web", "-n", "maison/site"]);
    status(503).await;
    let start = Instant::now();
    while !instances(&data).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    systemctl(&["restart", "ruche"]);
    wait_api(&socket, &data);
    unlock(&socket, &shares);
    status(503).await;
    let web = objs.join("c-web.toml");
    let o = ruche(&socket, &["apply", "-f", web.to_str().unwrap()]);
    let said = String::from_utf8(o.stderr).unwrap();
    assert!(said.contains("W0243"), "{said}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(instances(&data).is_empty(), "{}", log_of(&data));
    assert!(run(&["status"]).contains("arrêté par"));
    run(&["start", "web", "-n", "maison/site"]);
    status(200).await;
    assert_ne!(container_pid(&data).1, pid, "instance neuve");
}
