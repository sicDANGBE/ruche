//! Ce qui doit tenir sans que personne n'intervienne : pare-feu effacé par un
//! autre programme, mise à jour d'un service, nettoyage des images.
//! Lancé dans la VM : `scripts/it-vm.sh test -p ruche --test tenue`.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;
use ruche_image::{ImageStore, Keep, Swept};
use ruche_runtime::rootfs::mounted_layers;

fn nft(args: &[&str]) -> std::process::Output {
    Command::new("nft").args(args).output().unwrap()
}

fn table() -> Option<String> {
    let o = nft(&["list", "table", "inet", "ruche"]);
    o.status
        .success()
        .then(|| String::from_utf8(o.stdout).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn firewall_updates_and_images_look_after_themselves() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let reg = TestRegistry::start().await;
    let registry = reg.registry();
    let image = probe_image(&reg, "1000");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let mirror = format!("{registry}=http://{registry}");
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    let web = |mode: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\nports = [8080]\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\n[env]\nMODE = \"{mode}\"\n"
        )
    };
    let maison = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
    );
    let objs = fs.mnt.path().join("objs");
    apply(
        &d.socket,
        &objs,
        &[("a.toml", maison), ("b.toml", web("un"))],
    );
    let (old, old_addr) = wait_ready(&data);
    // Elle répond peut-être avant que sa sonde l'ait constaté ; or une instance
    // jamais annoncée est remplacée sans attente.
    let start = Instant::now();
    while !log_of(&data).contains("1 instance prête") {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{}",
            log_of(&data)
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // `nftables.service` relancé, par exemple, efface toutes les tables.
    std::thread::sleep(Duration::from_secs(3));
    let good = table().expect("pare-feu posé");
    assert!(nft(&["flush", "ruleset"]).status.success());
    assert_eq!(table(), None);
    let start = Instant::now();
    while table().as_ref() != Some(&good) {
        assert!(start.elapsed() < Duration::from_secs(10), "jamais remis");
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("pare-feu remis en {:?}", start.elapsed());
    std::thread::sleep(Duration::from_secs(1));
    let log = log_of(&data);
    assert_eq!(log.matches("elles sont remises").count(), 1, "{log}");

    // Mise à jour : l'ancienne instance répond encore à qui a son adresse,
    // alors que le DNS n'annonce plus que la nouvelle.
    apply(&d.socket, &objs, &[("b.toml", web("deux"))]);
    let name = "/resolve/web.maison.ruche.internal";
    let start = Instant::now();
    let new_addr = loop {
        let r = get(old_addr, name).expect("l'ancienne répond pendant l'attente");
        if r.0 == 200 && r.1 != old_addr.to_string() {
            break r.1.parse().unwrap();
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{}",
            log_of(&data)
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(get(new_addr, "/env/MODE").unwrap().1, "deux");
    let retired = Instant::now();
    while get(old_addr, "/").is_some() {
        assert!(
            retired.elapsed() < Duration::from_secs(60),
            "jamais arrêtée"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("ancienne arrêtée {:?} après son retrait", retired.elapsed());
    assert!(retired.elapsed() >= Duration::from_secs(5), "DNS : 5 s");
    let start = Instant::now();
    while instances(&data).iter().any(|(id, _)| *id == old) {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(200));
    }

    // Nettoyage sans service ni délai : les couches montées sont la dernière
    // protection, et le conteneur doit continuer à lire ses fichiers.
    d.stop();
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    let here = data.join("instances");
    let layers = mounted_layers(&text);
    let layers = layers.into_iter().filter(|(_, at)| at.starts_with(&here));
    let keep = Keep {
        layers: layers.map(|(hex, _)| hex).collect(),
        ..Keep::default()
    };
    assert_eq!(keep.layers.len(), 1, "{text}");
    let store = ImageStore::open(data.join("images")).unwrap();
    assert_eq!(store.gc(&keep).unwrap(), Some(Swept::default()));
    let done = store.gc(&keep).unwrap().unwrap();
    assert_eq!((done.images, done.layers), (1, 0));
    assert_eq!(get(new_addr, "/env/MODE").unwrap().1, "deux");
}
