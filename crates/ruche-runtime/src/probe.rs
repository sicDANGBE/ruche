//! `ruche __probe <action>` : petite charge utile statique pour les tests
//! d'intégration du runtime (copiée dans une racine de test).
//! Le code de sortie est l'errno obtenu (0 = succès).

use std::process::ExitCode;

fn code(e: std::io::Error) -> ExitCode {
    ExitCode::from(e.raw_os_error().unwrap_or(255).clamp(0, 255) as u8)
}

/// Point d'entrée.
pub fn probe_main(args: &[String]) -> ExitCode {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    // Lancée par `shell`, qui bloque SIGINT pour lui-même.
    let mut int = nix::sys::signal::SigSet::empty();
    int.add(nix::sys::signal::Signal::SIGINT);
    let _ = int.thread_unblock();
    match a.as_slice() {
        ["exit", n] => ExitCode::from(n.parse::<u8>().unwrap_or(255)),
        ["uid"] => {
            println!("{}", rustix::process::getuid().as_raw());
            ExitCode::SUCCESS
        }
        ["sleep", s] => {
            std::thread::sleep(std::time::Duration::from_secs(s.parse().unwrap_or(1)));
            ExitCode::SUCCESS
        }
        ["write", path] => match std::fs::write(path, b"x") {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => code(e),
        },
        ["keyctl"] => keyctl(),
        ["http", port] => http(port),
        // Des boucles vides : autant de cœurs pris que la machine en laisse.
        ["http-occuper", port, fils] => {
            for _ in 0..fils.parse().unwrap_or(1) {
                std::thread::spawn(|| {
                    loop {
                        std::hint::spin_loop();
                    }
                });
            }
            http(port)
        }
        // Écrit sans arrêt, sans jamais demander de confirmation.
        ["http-ecrire", port, path, mib] => {
            let (path, mib) = (path.to_string(), mib.parse().unwrap_or(64));
            std::thread::spawn(move || {
                loop {
                    if let Err(e) = remplir(&path, mib) {
                        println!("écriture : {e}");
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
            });
            http(port)
        }
        // Une base de données : 4 Kio confirmés, encore et encore. Dit combien
        // de microsecondes chaque confirmation a pris.
        ["http-confirmer", port, path] => {
            let path = path.to_string();
            std::thread::spawn(move || {
                if let Err(e) = confirmer(&path) {
                    println!("confirmation : {e}");
                }
            });
            http(port)
        }
        ["http-quit", port] => {
            on_quit();
            http(port)
        }
        ["read", path] => match std::fs::read(path) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => code(e),
        },
        ["cat", path] => match std::fs::read(path) {
            Ok(b) => std::io::Write::write_all(&mut std::io::stdout(), &b)
                .map_or_else(code, |()| ExitCode::SUCCESS),
            Err(e) => code(e),
        },
        // Écrit seulement après la fin de l'entrée : un envoi coupé ne laisse rien.
        ["recevoir", path] => {
            let mut b = Vec::new();
            let r = std::io::Read::read_to_end(&mut std::io::stdin(), &mut b);
            match r.and_then(|_| std::fs::write(path, &b)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => code(e),
            }
        }
        ["octets", path] => match std::fs::metadata(path) {
            Ok(m) => {
                println!("{}", m.len());
                ExitCode::SUCCESS
            }
            Err(e) => code(e),
        },
        ["secret", path, value] => secret(path, value),
        ["core"] => {
            let l = rustix::process::getrlimit(rustix::process::Resource::Core);
            ExitCode::from(u8::from((l.current, l.maximum) != (Some(0), Some(0))))
        }
        ["alloc", mib, secs] => {
            let n: usize = mib.parse().unwrap_or(1) * 1024 * 1024;
            let mut v = vec![0u8; n];
            for i in (0..n).step_by(4096) {
                v[i] = 1;
            }
            std::thread::sleep(std::time::Duration::from_secs(secs.parse().unwrap_or(1)));
            std::hint::black_box(&v);
            ExitCode::SUCCESS
        }
        // Plus que la taille gardée d'un journal, puis un dernier mot.
        ["flood", mib] => {
            let n: usize = mib.parse().unwrap_or(1) << 20;
            let line = "x".repeat(1023);
            for _ in 0..n / 1024 {
                println!("{line}");
            }
            println!("dernier mot");
            std::thread::sleep(std::time::Duration::from_secs(3));
            println!("suite");
            ExitCode::SUCCESS
        }
        ["trainer", mode, secs] => trainer(mode, secs),
        ["goutter", secs] => goutter(secs.parse().unwrap_or(1)),
        ["shell"] => shell(),
        ["get", port, path] => get(port, path),
        ["fetch", host, port, path] => fetch(host, port, path),
        ["ip", vers] => match std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect((*vers, 53)).and_then(|()| s.local_addr()))
        {
            Ok(a) => {
                println!("ip {}", a.ip());
                ExitCode::SUCCESS
            }
            Err(e) => code(e),
        },
        ["tunnel", proxy, cible] => tunnel(proxy, cible),
        ["pids"] => {
            let pids: Vec<String> = std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
                .collect();
            println!("{}", pids.join(" "));
            ExitCode::SUCCESS
        }
        ["kill", pid] => {
            let pid = nix::unistd::Pid::from_raw(pid.parse().unwrap_or(-1));
            match nix::sys::signal::kill(pid, None) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => ExitCode::from(e as i32 as u8),
            }
        }
        ["env", name] => match std::env::var(name) {
            Ok(v) => {
                println!("{v}");
                ExitCode::SUCCESS
            }
            Err(_) => ExitCode::from(libc::ENOENT as u8),
        },
        ["caps"] => {
            let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let f = |k: &str| {
                s.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .unwrap_or("?")
                    .trim()
                    .to_string()
            };
            println!("{} {} {}", f("CapEff:"), f("CapBnd:"), f("NoNewPrivs:"));
            ExitCode::SUCCESS
        }
        ["ptrace", pid] => {
            let pid = nix::unistd::Pid::from_raw(pid.parse().unwrap_or(-1));
            // Sans arrêt : la cible ne reste pas figée si la sonde sort.
            match nix::sys::ptrace::seize(pid, nix::sys::ptrace::Options::empty()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => ExitCode::from(e as i32 as u8),
            }
        }
        ["landlock", rest @ ..] => {
            if let Err(e) = crate::landlock::restrict(&[], Some(std::io::stdout())) {
                eprintln!("{e}");
                return ExitCode::from(255);
            }
            let rest: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
            probe_main(&rest)
        }
        #[cfg(target_arch = "x86_64")]
        ["int80"] => {
            let mut r: i32 = 20; // getpid, numérotation i386
            // SAFETY: appel sans pointeur ; seul `eax` change.
            #[allow(unsafe_code)]
            unsafe {
                std::arch::asm!("int 0x80", inout("eax") r);
            }
            println!("{r}");
            ExitCode::SUCCESS
        }
        ["taille"] => match rustix::termios::tcgetwinsize(std::io::stdin()) {
            Ok(w) => {
                println!("{} {}", w.ws_row, w.ws_col);
                ExitCode::SUCCESS
            }
            Err(e) => code(e.into()),
        },
        ["coffre", depot, volume] => coffre(depot, volume, false),
        ["coffre", depot, volume, "rendre"] => coffre(depot, volume, true),
        ["exec", path, args @ ..] => {
            use std::os::unix::process::CommandExt;
            code(std::process::Command::new(path).args(args).exec())
        }
        _ => {
            eprintln!(
                "usage : ruche __probe exit N | uid | sleep S | write CHEMIN | read CHEMIN | cat CHEMIN | recevoir CHEMIN | octets CHEMIN | secret CHEMIN VALEUR | core | keyctl | alloc MIO S | http PORT | http-quit PORT | shell | get PORT CHEMIN | fetch HÔTE PORT CHEMIN | ip VERS | tunnel PROXY CIBLE | pids | kill PID | env NOM | caps | ptrace PID | landlock ACTION… | int80 | taille | trainer groupe|detache S | goutter S | coffre DÉPÔT VOLUME | exec CHEMIN [ARG…]"
            );
            ExitCode::from(2)
        }
    }
}

/// Écrit `debut` et sort aussitôt, en laissant [`goutter`] derrière elle.
/// `groupe` : dans son groupe, sur sa sortie, comme `cmd > >(gzip -c)`.
/// `detache` : dans sa propre session, sur sa sortie d'erreur seulement.
fn trainer(mode: &str, secs: &str) -> ExitCode {
    use std::os::unix::process::CommandExt;
    println!("debut");
    let mut c = std::process::Command::new("/proc/self/exe");
    c.args(["__probe", "goutter", secs]);
    if mode == "detache" {
        c.stdout(std::process::Stdio::null());
        // SAFETY: `setsid` est permis entre `fork` et `exec`.
        #[allow(unsafe_code)]
        unsafe {
            c.pre_exec(|| Ok(rustix::process::setsid().map(drop)?));
        }
    }
    match c.spawn() {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => code(e),
    }
}

/// Écrit sur ses deux sorties pendant `secs` secondes, puis `fin`.
fn goutter(secs: u64) -> ExitCode {
    let debut = std::time::Instant::now();
    while debut.elapsed().as_secs() < secs {
        println!("goutte");
        eprintln!("goutte");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!("fin");
    ExitCode::SUCCESS
}

/// S'enferme comme une copie, puis essaie d'en sortir. Une ligne par essai :
/// son nom, et l'errno obtenu.
fn coffre(depot: &str, volume: &str, rendre: bool) -> ExitCode {
    use crate::coffre::{DEPOT, VOLUMES, Vue, enfermer, preparer};
    use std::os::unix::process::CommandExt;
    let mener = || -> Result<(), String> {
        preparer(None)?;
        let depot = std::fs::File::open(depot).map_err(|e| e.to_string())?;
        enfermer(Vue {
            cache: None,
            distant: false,
            depot: Some(depot.into()),
            volumes: vec![("v".into(), volume.into())],
            rendre,
        })
    };
    if let Err(e) = mener() {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let dire = |quoi: &str, r: std::io::Result<()>| {
        let e = r.map_or_else(|e| e.raw_os_error().unwrap_or(-1), |()| 0);
        println!("{quoi} {e}");
    };
    let page = format!("{VOLUMES}/v/page");
    dire("lire", std::fs::read(&page).map(drop));
    dire("ecrire-volume", std::fs::write(&page, "x"));
    dire("ecrire-depot", std::fs::write(format!("{DEPOT}/a"), "x"));
    dire("ecrire-racine", std::fs::write("/a", "x"));
    dire("sortir", std::fs::read("/etc/passwd").map(drop));
    dire(
        "remonter",
        std::fs::read("/volumes/../../etc/passwd").map(drop),
    );
    dire("reseau", std::net::UdpSocket::bind("127.0.0.1:0").map(drop));
    dire("programme", Err(std::process::Command::new("/a").exec()));
    let volume = std::fs::File::open(format!("{VOLUMES}/v"));
    let ioctl = volume.and_then(|f| Ok(rustix::fs::ioctl_getflags(&f).map(drop)?));
    dire("ioctl", ioctl);
    let monter = rustix::mount::mount_bind(DEPOT, VOLUMES);
    dire("monter", monter.map_err(Into::into));
    dire("poignee", appeler(libc::SYS_open_by_handle_at));
    #[cfg(target_arch = "x86_64")]
    dire("x32", appeler(0x4000_0000 + libc::SYS_getpid));
    let ouvert = std::thread::Builder::new().spawn(|| ());
    dire("fil", ouvert.map(|t| t.join().unwrap_or_default()));
    let mut noms: Vec<String> = Vec::new();
    for d in ["/", VOLUMES] {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            noms.push(e.path().display().to_string());
        }
    }
    noms.sort();
    println!("vu {}", noms.join(" "));
    ExitCode::SUCCESS
}

/// L'appel système `n`, avec des arguments nuls : seul le refus du filtre rend
/// `EPERM`.
fn appeler(n: libc::c_long) -> std::io::Result<()> {
    // SAFETY: `getpid` ne lit aucun argument, et le noyau refuse le pointeur
    // nul de `open_by_handle_at`.
    #[allow(unsafe_code)]
    let r = unsafe { libc::syscall(n, 0, 0, 0) };
    match r {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// 0 si le fichier vaut `value`, en 0400 et à l'utilisateur courant.
fn secret(path: &str, value: &str) -> ExitCode {
    use std::os::unix::fs::MetadataExt;
    let (body, meta) = match (std::fs::read(path), std::fs::metadata(path)) {
        (Ok(b), Ok(m)) => (b, m),
        (Err(e), _) | (_, Err(e)) => return code(e),
    };
    let me = rustix::process::getuid().as_raw();
    let ok = body == value.as_bytes() && meta.mode() & 0o7777 == 0o400 && meta.uid() == me;
    ExitCode::from(if ok { 0 } else { 254 })
}

#[allow(unsafe_code)]
fn keyctl() -> ExitCode {
    // KEYCTL_GET_KEYRING_ID (0) sur le trousseau de session (-3), sans création.
    // SAFETY: appel système sans pointeur ; seuls des entiers sont passés.
    let r = unsafe { libc::syscall(libc::SYS_keyctl, 0, -3, 0) };
    if r < 0 {
        code(std::io::Error::last_os_error())
    } else {
        ExitCode::SUCCESS
    }
}

/// Mini-interpréteur : chaque ligne est une action de la sonde, lancée dans un
/// processus à part ; `quit` termine. Affiche `[fin CODE]` après chacune.
fn shell() -> ExitCode {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
    use std::os::unix::process::ExitStatusExt;
    // Ctrl-C vise la commande en cours (la sonde lancée se débloque).
    let mut set = SigSet::empty();
    set.add(Signal::SIGINT);
    let _ = sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None);
    for line in std::io::stdin().lines() {
        let Ok(line) = line else { break };
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        if let ["quit", n @ ..] = words.as_slice() {
            let n = n.first().and_then(|n| n.parse().ok()).unwrap_or(0);
            return ExitCode::from(n);
        }
        let r = std::process::Command::new("/proc/self/exe")
            .arg("__probe")
            .args(&words)
            .status();
        let n = match r {
            Ok(s) => s.code().or(s.signal().map(|s| 128 + s)).unwrap_or(255),
            Err(e) => e.raw_os_error().unwrap_or(255),
        };
        println!("[fin {n}]");
    }
    ExitCode::SUCCESS
}

/// Écrit « quit reçu » à chaque `SIGQUIT`, comme une JVM écrit ses fils.
#[allow(unsafe_code)]
fn on_quit() {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    extern "C" fn print(_: i32) {
        let _ = rustix::io::write(rustix::stdio::stdout(), b"quit re\xc3\xa7u\n");
    }
    let a = SigAction::new(
        SigHandler::Handler(print),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: le gestionnaire ne fait qu'un `write`, permis dans un signal.
    let _ = unsafe { sigaction(Signal::SIGQUIT, &a) };
}

/// Demande un tunnel au proxy de sortie ; affiche sa réponse.
fn tunnel(proxy: &str, target: &str) -> ExitCode {
    use std::io::{BufRead, BufReader, Write};
    let proxy = proxy.trim_start_matches("http://");
    let r = std::net::TcpStream::connect(proxy).and_then(|mut s| {
        write!(s, "CONNECT {target} HTTP/1.1\r\n\r\n")?;
        let mut l = String::new();
        BufReader::new(s).read_line(&mut l)?;
        Ok(l)
    });
    match r {
        Ok(l) => {
            println!("tunnel {}", l.trim());
            ExitCode::SUCCESS
        }
        Err(e) => code(e),
    }
}

/// Requête HTTP vers `127.0.0.1:port` ; affiche le corps.
fn get(port: &str, path: &str) -> ExitCode {
    fetch("127.0.0.1", port, path)
}

fn fetch(host: &str, port: &str, path: &str) -> ExitCode {
    use std::io::{Read, Write};
    let r = std::net::TcpStream::connect((host, port.parse().unwrap_or(0))).and_then(|mut s| {
        write!(s, "GET {path} HTTP/1.0\r\n\r\n")?;
        let mut b = String::new();
        s.read_to_string(&mut b)?;
        Ok(b)
    });
    match r {
        Ok(b) => {
            println!("{}", b.split_once("\r\n\r\n").map_or("", |x| x.1));
            ExitCode::SUCCESS
        }
        Err(e) => code(e),
    }
}

/// `attente` : secondes entre l'ouverture de la connexion et la demande.
fn demander(url: &str, attente: u64) -> std::io::Result<String> {
    use std::io::{Error, Read, Write};
    use std::net::ToSocketAddrs;
    let (hote, chemin) = url.split_once('/').unwrap_or((url, ""));
    let adresse = hote.to_socket_addrs()?.next();
    let adresse = adresse.ok_or_else(|| Error::other("aucune adresse"))?;
    let delai = std::time::Duration::from_secs(10);
    let mut s = std::net::TcpStream::connect_timeout(&adresse, delai)?;
    s.set_read_timeout(Some(delai))?;
    std::thread::sleep(std::time::Duration::from_secs(attente));
    write!(s, "GET /{chemin} HTTP/1.0\r\n\r\n")?;
    let mut t = String::new();
    s.read_to_string(&mut t)?;
    let (_, corps) = t
        .split_once("\r\n\r\n")
        .ok_or_else(|| Error::other("connexion coupée"))?;
    Ok(corps.to_owned())
}

fn remplir(path: &str, mib: usize) -> std::io::Result<()> {
    use std::io::Write;
    let bloc = vec![7u8; 1 << 20];
    // Sans le vider : ce qui n'est pas encore sur le disque y passera.
    let mut f = std::fs::OpenOptions::new();
    let mut f = f.create(true).truncate(false).write(true).open(path)?;
    (0..mib).try_for_each(|_| f.write_all(&bloc))
}

fn confirmer(path: &str) -> std::io::Result<()> {
    use std::io::{Seek, Write};
    let mut f = std::fs::File::create(path)?;
    loop {
        f.rewind()?;
        f.write_all(&[7u8; 4096])?;
        let debut = std::time::Instant::now();
        f.sync_all()?;
        println!("fsync {}", debut.elapsed().as_micros());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Petit serveur HTTP/1.0 : `/` → ok, `/env/NOM` → variable, `/resolve/NOM`
/// → adresse IPv4 résolue, `/read/CHEMIN` → contenu de `/CHEMIN`,
/// `/write/CHEMIN` → y écrit `x`, `/get/HOTE:PORT/CHEMIN` → ce que répond un
/// autre serveur de cette sorte, `/tenir/…` → de même, demandé 20 s après avoir
/// ouvert la connexion.
fn http(port: &str) -> ExitCode {
    let listener = match std::net::TcpListener::bind(("0.0.0.0", port.parse().unwrap_or(8080))) {
        Ok(l) => l,
        Err(e) => return code(e),
    };
    println!("écoute sur {port}");
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || repondre(stream));
    }
    ExitCode::SUCCESS
}

fn repondre(mut stream: std::net::TcpStream) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::ToSocketAddrs;
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    if path != "/" {
        println!("reçu {path}");
    }
    let (status, body) = if path == "/" {
        (200, "ok".to_string())
    } else if let Some(k) = path.strip_prefix("/env/") {
        match std::env::var(k) {
            Ok(v) => (200, v),
            Err(_) => (404, String::new()),
        }
    } else if let Some(n) = path.strip_prefix("/resolve/") {
        match (n, 0).to_socket_addrs() {
            Ok(mut a) => match a.find(|a| a.is_ipv4()) {
                Some(a) => (200, a.ip().to_string()),
                None => (502, String::new()),
            },
            Err(e) => (502, e.to_string()),
        }
    } else if let Some(u) = path.strip_prefix("/tenir/") {
        match demander(u, 20) {
            Ok(t) => (200, t),
            Err(e) => (502, e.to_string()),
        }
    } else if let Some(u) = path.strip_prefix("/get/") {
        match demander(u, 0) {
            Ok(t) => (200, t),
            Err(e) => (502, e.to_string()),
        }
    } else if let Some(p) = path.strip_prefix("/read/") {
        match std::fs::read_to_string(format!("/{p}")) {
            Ok(t) => (200, t),
            Err(e) => (404, e.to_string()),
        }
    } else if let Some(p) = path.strip_prefix("/write/") {
        match std::fs::write(format!("/{p}"), b"x") {
            Ok(()) => (200, String::new()),
            Err(e) => (500, e.to_string()),
        }
    } else {
        (404, String::new())
    };
    let _ = write!(
        stream,
        "HTTP/1.0 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}
