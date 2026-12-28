//! Deux démons, chacun dans son réseau, avec de vrais conteneurs : un service
//! en appelle un autre par son nom, où qu'il tourne.
//! Lancé dans la VM par `scripts/it-vm.sh test -p ruche --test passages_vm`.

mod common;

use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

fn service(image: &str, chemin: &str, plus: &str) -> String {
    let (ns, nom) = chemin.rsplit_once('/').unwrap();
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nports = [8080]\n{plus}\n\
         [image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\
         [probe]\nhttp = \"/\"\nport = 8080\ninterval = \"1s\"\n[env]\nMODE = \"{nom}\"\n"
    )
}

fn dit(o: std::process::Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_owned()
}

/// Adresse de l'instance de `nom`, une fois là.
fn adresse(data: &Path, nom: &str) -> Ipv4Addr {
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

fn chez_b(a: Ipv4Addr, chemin: &str) -> Option<(u16, String)> {
    let chemin = chemin.to_owned();
    ruche_net::link::in_netns(Path::new(VOISINE), move || Ok(get(a, &chemin))).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_service_is_called_by_its_name_wherever_it_runs() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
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

    let ns = |nom: &str, dans: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"{dans}\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
        )
    };
    let objs = fs.mnt.path().join("objs");
    let base = |plus| service(&image, "maison/web/base", plus);
    apply(
        &a.socket,
        &objs,
        &[
            ("a.toml", ns("maison", "plateforme")),
            ("b.toml", ns("web", "maison")),
            ("c.toml", ns("autre", "maison")),
            ("d.toml", base("")),
            ("e.toml", service(&image, "maison/web/site", "node = \"b\"")),
            ("f.toml", service(&image, "maison/cache", "export = true")),
            ("g.toml", service(&image, "maison/autre/intrus", "")),
            // Son nom ressemble à ceux que Ruche donne à ses propres écoutes.
            ("h.toml", service(&image, "maison/web/passages", "")),
        ],
    );
    let [sa, cache, intrus, reste] =
        ["base", "cache", "intrus", "passages"].map(|n| adresse(&da, n));
    let sb = adresse(&db, "site");
    let attendre = |quoi: &str, f: &dyn Fn() -> Option<(u16, String)>, veut: &str| {
        let debut = Instant::now();
        while f() != Some((200, veut.to_owned())) {
            assert!(
                debut.elapsed() < Duration::from_secs(120),
                "{quoi} : {:?}\n--- a\n{}\n--- b\n{}",
                f(),
                log_of(&da),
                log_of(&db)
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let vers = |nom: &str| format!("/get/{nom}/env/MODE");
    attendre("site vers base", &|| chez_b(sb, &vers("base:8080")), "base");
    attendre("base vers site", &|| get(sa, &vers("site:8080")), "site");
    let equipe = vers("cache.maison.ruche.internal:8080");
    attendre("base vers l'équipe", &|| get(sa, &equipe), "cache");
    attendre("site vers l'équipe", &|| chez_b(sb, &equipe), "cache");

    // Un autre projet : ni le nom, ni l'adresse. Un compte de la machine non plus.
    let passage = get(sa, "/resolve/site").unwrap().1;
    assert_ne!(passage, sb.to_string());
    let site = "site.web.maison.ruche.internal";
    assert_eq!(get(intrus, &format!("/resolve/{site}")).unwrap().0, 502);
    assert_ne!(
        get(intrus, &vers(&format!("{passage}:8080"))).map(|r| r.0),
        Some(200)
    );
    let ouvert = Command::new("timeout")
        .args(["3", "bash", "-c"])
        .arg(format!("exec 3<>/dev/tcp/{passage}/8080"))
        .uid(1500)
        .gid(1500)
        .status()
        .unwrap();
    assert!(!ouvert.success(), "compte ordinaire de la machine");
    // Rien d'autre n'y répond.
    assert_ne!(get(sa, &vers("site:22")).unwrap().0, 200);
    assert_ne!(
        get(cache, &vers(&format!("{passage}:8080"))).map(|r| r.0),
        Some(200)
    );

    // `base` déménage sur `b` : ni `site`, sur `b`, ni `passages`, resté sur
    // `a`, ne voient de coupure. Une connexion gardée ouverte n'est pas figée.
    let debut = Instant::now();
    apply(&a.socket, &objs, &[("d.toml", base("node = \"b\""))]);
    let (mut rates, mut total) = (vec![], 0);
    let mut arrive = None;
    let mut tenues = vec![];
    while arrive.is_none_or(|t: Instant| t.elapsed() < Duration::from_secs(25)) {
        let r = chez_b(sb, &vers("base:8080"));
        total += 1;
        if r != Some((200, "base".into())) {
            rates.push((debut.elapsed(), r));
        }
        let r = get(reste, &vers("base:8080"));
        total += 1;
        if r != Some((200, "base".into())) {
            rates.push((debut.elapsed(), r));
        }
        if arrive.is_none() && debut.elapsed().as_secs() / 4 >= tenues.len() as u64 {
            tenues.push(std::thread::spawn(move || {
                ruche_net::link::in_netns(Path::new(VOISINE), move || {
                    let mut s = std::net::TcpStream::connect((sb, 8080)).unwrap();
                    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
                    let mut t = String::new();
                    std::io::Write::write_all(
                        &mut s,
                        b"GET /tenir/base:8080/env/MODE HTTP/1.0\r\n\r\n",
                    )
                    .unwrap();
                    std::io::Read::read_to_string(&mut s, &mut t).unwrap();
                    Ok(t)
                })
                .unwrap()
            }));
        }
        if arrive.is_none() && !instances(&da).iter().any(|(id, _)| id.starts_with("base-")) {
            arrive = Some(Instant::now());
        }
        assert!(
            debut.elapsed() < Duration::from_secs(240),
            "{}",
            log_of(&da)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("déménagement : {total} demandes, {} ratées", rates.len());
    assert!(
        rates.is_empty(),
        "{rates:?}\n{}\n{}",
        log_of(&da),
        log_of(&db)
    );
    let tenues: Vec<String> = tenues.into_iter().map(|t| t.join().unwrap()).collect();
    println!("connexions gardées 20 s : {tenues:?}");
    // EAGAIN : rien reçu en 10 s, pas même la coupure.
    assert!(tenues.iter().all(|t| !t.contains("os error 11")));

    // Le passage de `site` vers `base` est rendu : plus que l'équipe.
    let ici = chez_b(sb, "/resolve/base").unwrap().1;
    assert_eq!(ici, adresse(&db, "base").to_string());

    // Un démon qui redémarre rouvre les mêmes adresses.
    let avant = chez_b(sb, "/resolve/cache.maison.ruche.internal").unwrap();
    b.stop();
    let b = Daemon::start_as(&voisine.bin(), &db, &["--miroir", &miroir]);
    attendre("après redémarrage", &|| chez_b(sb, &equipe), "cache");
    assert_eq!(
        chez_b(sb, "/resolve/cache.maison.ruche.internal").unwrap(),
        avant
    );
    // Et sans toucher aux services, quel que soit leur nom.
    a.stop();
    let a = Daemon::start(&da, &["--miroir", &miroir]);
    attendre(
        "passages après redémarrage",
        &|| get(reste, &vers("site:8080")),
        "site",
    );
    assert_eq!(adresse(&da, "passages"), reste);
    a.stop();
    b.stop();
}
