//! `ruche logs`, `ruche status` et `ruche restart` sur de vraies instances.
//! Root, cgroup v2 et ext4 `encrypt` requis : lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test logs`.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

const NS: &str = "maison/site";

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Répète une commande jusqu'à ce que `ok` accepte ses deux sorties.
fn until(socket: &Path, data: &Path, args: &[&str], ok: impl Fn(&str, &str) -> bool) -> String {
    let start = Instant::now();
    loop {
        let o = ruche(socket, args);
        let (out, err) = (text(&o.stdout), text(&o.stderr));
        if ok(&out, &err) {
            return out;
        }
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "{args:?}\n{out}\n{err}\n{}",
            log_of(data)
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn service(name: &str, image: &str, more: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"{NS}\"\nports = [8080]\n\n[image]\nref = \"{image}\"\n\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\n[probe]\nhttp = \"/\"\nport = 8080\n{more}"
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn logs_status_and_restart_on_real_instances() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let reg = TestRegistry::start().await;
    let web = probe_image(&reg, "1000");
    // Écrit une ligne et s'arrête aussitôt : redémarre en boucle.
    let boucle = probe_image_cmd(&reg, "1000", "boucle", &["env", "MESSAGE"]);
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    let objs = fs.mnt.path().join("objs");
    let space = |name: &str, parent: &str, more: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{name}\"\nnamespace = \"{parent}\"\n{more}"
        )
    };
    let files = [
        (
            "a.toml",
            space(
                "maison",
                "plateforme",
                &format!("registres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"),
            ),
        ),
        ("b.toml", space("site", "maison", "")),
        ("c.toml", service("web", &web, "")),
    ];
    apply(&d.socket, &objs, &files);
    let (old, addr) = wait_ready(&data);
    until(&d.socket, &data, &["status", "-n", NS], |o, _| {
        o.contains(&format!("{old} (prête)"))
    });

    // Journal, puis suivi à travers une relance.
    let logs = ["logs", "web", "-n", NS];
    let out = ruche(&d.socket, &logs);
    assert_eq!(text(&out.stdout), "écoute sur 8080\n");
    let mut follow = Command::new(bin())
        .arg("--socket")
        .arg(&d.socket)
        .args(logs)
        .arg("-f")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(follow.stdout.take().unwrap()).lines();
    let mut next = || lines.next().unwrap().unwrap();
    assert_eq!(next(), "écoute sur 8080");
    get(addr, "/env/avant");
    assert_eq!(next(), "reçu /env/avant");
    let o = ruche(&d.socket, &["restart", "web", "-n", NS]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    // Sans volume : le service répond pendant toute la relance.
    assert_eq!(next(), "écoute sur 8080", "la nouvelle instance est suivie");
    let answers = |(_, a): &(String, _)| get(*a, "/").is_some_and(|r| r.0 == 200);
    assert!(instances(&data).iter().any(answers), "aucune ne répond");
    let start = Instant::now();
    let new = loop {
        match instances(&data).as_slice() {
            [(id, _)] if *id != old => break id.clone(),
            v => assert!(start.elapsed() < Duration::from_secs(90), "{v:?}"),
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    until(&d.socket, &data, &["status"], |o, _| {
        o.contains(&format!("{new} (prête)")) && !o.contains("↳")
    });
    // Le journal de l'ancienne reste lisible, réservé à root.
    let o = ruche(&d.socket, &["logs", "web", "-n", NS, "-p"]);
    assert_eq!(text(&o.stdout), "écoute sur 8080\nreçu /env/avant\n");
    assert!(text(&o.stderr).contains(&old), "{}", text(&o.stderr));

    // Service qui redémarre en boucle : son dernier mot est visible.
    let env = "[env]\nMESSAGE = \"base injoignable\"\n";
    apply(
        &d.socket,
        &objs,
        &[("d.toml", service("boucle", &boucle, env))],
    );
    until(&d.socket, &data, &["logs", "boucle", "-n", NS], |o, e| {
        o == "base injoignable\n" && e.contains("précédente")
    });
    until(&d.socket, &data, &["status", "-n", NS], |o, _| {
        o.contains("↳ redémarrage dans")
    });

    // Le journal de Ruche dit la même chose sans journalctl, et par niveau.
    let ours = |level: &str| {
        let o = ruche(&d.socket, &["logs", "-l", "5000", "--niveau", level]);
        assert!(o.status.success(), "{}", text(&o.stderr));
        text(&o.stdout)
    };
    let (warnings, info, detail) = (ours("avertissement"), ours("info"), ours("detail"));
    assert!(warnings.contains("terminée, code"), "{warnings}");
    assert!(warnings.contains("| base injoignable"), "{warnings}");
    assert!(!warnings.contains("prêt (API"), "{warnings}");
    assert!(info.contains("prêt (API"), "{info}");
    assert!(info.contains("relance demandée par"), "{info}");
    assert!(!info.contains("créée en"), "{info}");
    assert!(
        detail.contains(&format!("instance {new} créée en")),
        "{detail}"
    );

    // Un service supprimé n'en laisse pas, et son suivi se termine.
    for s in ["web", "boucle"] {
        let o = ruche(&d.socket, &["delete", "service", s, "-n", NS]);
        assert!(o.status.success(), "{}", text(&o.stderr));
    }
    assert!(follow.wait().unwrap().success());
    let kept = || std::fs::read_dir(data.join("journaux")).unwrap().count();
    let start = Instant::now();
    while kept() > 0 || !instances(&data).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(90), "{}", kept());
        std::thread::sleep(Duration::from_millis(300));
    }
    let socket = d.socket.clone();
    d.stop();
    let dir = data.to_str().unwrap();
    let o = ruche(&socket, &["logs", "-l", "1", "--data", dir]);
    let last = text(&o.stdout);
    assert!(
        last.contains("arrêt (les conteneurs"),
        "{last}{}",
        text(&o.stderr)
    );
}
