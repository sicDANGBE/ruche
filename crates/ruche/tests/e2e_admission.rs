//! Admission des images de bout en bout : une image root est refusée dans un
//! namespace `durci`, `ruche harden` la corrige, et le service tourne.
//! Lancé dans la VM par `scripts/it-vm.sh test -p ruche --test e2e_admission`.

mod common;

use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

use common::image::{E, TestRegistry, layer};
use common::*;
use serde_json::json;

const WAIT: Duration = Duration::from_secs(60);

/// Comme une image officielle : root, un programme setuid, un volume ouvert à
/// tous, et le port 80.
fn official_image(reg: &TestRegistry) -> String {
    let probe = std::fs::read(bin()).unwrap();
    let l = reg.put_layer(layer(&[
        E::Exec("probe", &probe),
        E::Mode("bin/su", 0o4755, b"x"),
        E::File("etc/passwd", b"root:x:0:0:root:/root:/probe\n"),
        E::DirMode("data", 0o1777),
        E::DirMode("cache", 0o755),
    ]));
    let config = reg.raw_config(json!({
        "Cmd": ["/probe", "__probe", "http", "80"],
        "Volumes": { "/data": {} },
    }));
    let m = reg.put_manifest(config, &[l]);
    format!("{}/test/web@{m}", reg.registry())
}

fn service(image: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [80]\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 80\n[volumes.data]\npath = \"/data\"\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn hardened_image_serves_page() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let reg = TestRegistry::start().await;
    let image = official_image(&reg);
    let registry = reg.registry();
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(
        &data,
        &["--miroir", &format!("{registry}=http://{registry}")],
    );
    unlock(&d.socket, &shares);

    let objs = fs.mnt.path().join("objs");
    let maison = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n"
    );
    let site =
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"site\"\nnamespace = \"maison\"\n";
    apply(
        &d.socket,
        &objs,
        &[("a.toml", maison), ("b.toml", site.into())],
    );

    // Refusée, avec la commande qui corrige.
    let file = objs.join("web.toml");
    std::fs::write(&file, service(&image)).unwrap();
    let o = ruche(&d.socket, &["apply", "-f", file.to_str().unwrap()]);
    let t = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{t}");
    let fix = format!("ruche harden {image} -t web -n maison/site");
    assert!(t.contains(&fix), "{t}");
    assert!(instances(&data).is_empty(), "rien n'a démarré");

    let words: Vec<&str> = fix
        .split(' ')
        .skip(1)
        .chain(["--tmpfs", "/cache"])
        .collect();
    let o = ruche(&d.socket, &words);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let local = String::from_utf8(o.stdout).unwrap().trim().to_owned();
    assert!(local.starts_with("local/web@sha256:"), "{local}");

    // Le registre disparaît : l'image locale n'en a plus besoin.
    drop(reg);
    apply(&d.socket, &objs, &[("web.toml", service(&local))]);
    let start = Instant::now();
    let (id, addr) = loop {
        if let Some(i) = instances(&data).into_iter().next() {
            break i;
        }
        assert!(start.elapsed() < WAIT, "{}", log_of(&data));
        std::thread::sleep(Duration::from_millis(500));
    };
    let get80 = |path: &str| {
        let r = std::process::Command::new("curl")
            .args(["-s", "-m", "20", "-o", "/dev/null", "-w", "%{http_code}"])
            .arg(format!("http://{addr}{path}"))
            .output()
            .unwrap();
        String::from_utf8(r.stdout).unwrap()
    };
    while get80("/") != "200" {
        assert!(start.elapsed() < WAIT, "{}", log_of(&data));
        std::thread::sleep(Duration::from_millis(500));
    }
    // Le volume et le dossier en mémoire déclarés par `harden` s'écrivent.
    assert_eq!(get80("/write/data/x"), "200");
    assert_eq!(get80("/write/cache/x"), "200");
    assert_ne!(get80("/write/etc/x"), "200");
    // L'instance ne tourne pas en root, même dans son propre espace.
    let spec = std::fs::read_to_string(data.join("instances").join(&id).join("spec.json")).unwrap();
    let spec: serde_json::Value = serde_json::from_str(&spec).unwrap();
    assert_eq!(spec["uid"], 65532, "{spec}");
    let made = data.join("volumes/maison_site_web/data/x");
    let owner = std::fs::metadata(&made).unwrap().uid();
    // Chaque projet a sa plage de 65 536 identifiants, à partir de 100 000.
    assert_eq!((owner - 100_000) % 65_536, 65_532, "{}", made.display());

    d.stop();
}
