//! `ruche server` avec conteneurs : image tirée, réseau du projet, DNS,
//! secret injecté, volume chiffré, redémarrage sans toucher aux conteneurs.
//! Root, cgroup v2 et ext4 `encrypt` requis : lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test node`.

mod common;

use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

const SECRET: &str = "jeton-tres-secret-42";

/// La valeur résolue d'un secret n'est écrite nulle part dans le dossier de
/// données, conteneur en marche (racines montées et volumes compris).
fn secret_value_absent_from_data_dir(data: &Path) {
    let grep = |motif: &str| {
        Command::new("grep")
            .args(["-rlaF", "-D", "skip", "-e", motif])
            .arg(data)
            .output()
            .unwrap()
    };
    // Témoin : une valeur présente est bien trouvée.
    assert!(!grep("search site.maison").stdout.is_empty());
    let out = grep(SECRET);
    assert!(
        out.stdout.is_empty(),
        "secret en clair dans {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Un autre compte de la VM ne lit pas la spécification d'une instance.
fn spec_unreadable_by_other_user(data: &Path, id: &str) {
    let spec = data.join("instances").join(id).join("spec.json");
    assert!(spec.exists());
    let out = Command::new("cat")
        .arg(&spec)
        .uid(1500)
        .gid(1500)
        .output()
        .unwrap();
    assert!(!out.status.success(), "uid 1500 lit {}", spec.display());
}

/// Le pare-feu du démon ferme l'instance aux comptes ordinaires de la VM.
fn instance_unreachable_by_other_user(addr: Ipv4Addr) {
    let open = |uid: u32| {
        Command::new("timeout")
            .args(["3", "bash", "-c"])
            .arg(format!("exec 3<>/dev/tcp/{addr}/8080"))
            .uid(uid)
            .gid(uid)
            .status()
            .unwrap()
            .code()
    };
    assert_eq!(open(0), Some(0), "root joint {addr}");
    assert_eq!(open(1500), Some(124), "uid 1500 : attente sans réponse");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn server_runs_service_end_to_end() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    // Image : le binaire ruche (statique) en /probe, servi par un registre local.
    let reg = TestRegistry::start().await;
    let image_ref = probe_image(&reg, "1000");
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");

    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let files: [(&str, String); 4] = [
        (
            "a-maison.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
            ),
        ),
        (
            "b-site.toml",
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"site\"\nnamespace = \"maison\"\n"
                .to_string(),
        ),
        (
            "c-secret.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"maison/site\"\nvaleur = \"{SECRET}\"\n"
            ),
        ),
        (
            "d-web.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080]\n\n[image]\nref = \"{image_ref}\"\n\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\n[probe]\nhttp = \"/\"\nport = 8080\n\n[env]\nTOKEN = {{ secret = \"jeton\" }}\nMODE = \"test\"\n\n[volumes.data]\npath = \"/data\"\n"
            ),
        ),
    ];
    apply(&d.socket, &fs.mnt.path().join("objs"), &files);

    let (id, addr) = wait_ready(&data);
    assert!(id.starts_with("web-"), "{id}");
    assert_eq!(get(addr, "/env/TOKEN").unwrap(), (200, SECRET.to_string()));
    assert_eq!(get(addr, "/env/MODE").unwrap(), (200, "test".to_string()));
    // Seul chemin vers l'extérieur : le proxy, annoncé à l'application.
    let gateway = Ipv4Addr::from(u32::from(addr) & 0xffff_ff00 | 1);
    let proxy = format!("http://{gateway}:3128");
    assert_eq!(get(addr, "/env/HTTPS_PROXY").unwrap(), (200, proxy));
    let direct = get(addr, "/env/NO_PROXY").unwrap().1;
    assert!(direct.split(',').any(|n| n == "web"), "{direct}");
    // DNS du projet (le nom complet n'est pas dans /etc/hosts).
    // Le nom n'apparaît qu'une fois l'instance déclarée prête par la sonde.
    let start = Instant::now();
    loop {
        let r = get(addr, "/resolve/web.site.maison.ruche.internal").unwrap();
        if r == (200, addr.to_string()) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "résolution par le DNS de la passerelle : {r:?}\n{}",
            log_of(&data)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(
        std::fs::read_to_string(data.join("instances").join(&id).join("resolv.conf")).unwrap(),
        format!(
            "nameserver {}\nsearch site.maison.ruche.internal\noptions ndots:1\n",
            gateway
        )
    );
    // Volume chiffré, donné à l'utilisateur de l'image (uid 1000), époque posée.
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let vol = data.join("volumes/maison_site_web/data");
    assert!(vol.join("x").exists(), "{}", vol.display());
    assert_eq!(
        std::fs::read_to_string(data.join("volumes/maison_site_web/data.fence")).unwrap(),
        "1"
    );
    // Sans `envol`, les noms extérieurs ne se résolvent pas.
    assert_eq!(get(addr, "/resolve/exemple.org").unwrap().0, 502);
    // Secret absent du journal d'audit et de l'état lisible.
    let audit = std::fs::read(data.join("audit.log")).unwrap();
    assert!(!audit.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()));
    spec_unreadable_by_other_user(&data, &id);
    secret_value_absent_from_data_dir(&data);
    let out = ruche(&d.socket, &["get", "service", "web", "-n", "maison/site"]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains(SECRET));
    // Pare-feu en place.
    if let Ok(o) = Command::new("nft")
        .args(["list", "table", "inet", "ruche"])
        .output()
    {
        assert!(o.status.success(), "table nft absente");
    }
    instance_unreachable_by_other_user(addr);

    // Redémarrage du démon : le conteneur continue, il est repris tel quel.
    d.stop();
    assert_eq!(
        get(addr, "/").unwrap().0,
        200,
        "conteneur vivant sans démon"
    );
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        instances(&data),
        vec![(id.clone(), addr)],
        "verrouillé : repris, pas recréé"
    );
    unlock(&d.socket, &shares[1..]);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        instances(&data),
        vec![(id.clone(), addr)],
        "déverrouillé : toujours la même instance"
    );
    assert_eq!(get(addr, "/env/TOKEN").unwrap().1, SECRET);

    // Suppression : instance arrêtée et nettoyée.
    let out = ruche(
        &d.socket,
        &["delete", "service", "web", "-n", "maison/site"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let start = Instant::now();
    while !instances(&data).is_empty() || data.join("instances").join(&id).exists() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "instance non supprimée\n{}",
            log_of(&data)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(get(addr, "/").is_none(), "plus rien n'écoute");
    assert!(
        !Path::new(CGROUP).join(&id).exists(),
        "cgroup de l'instance retiré"
    );
    d.stop();
}
