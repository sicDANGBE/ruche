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
        ["read", path] => match std::fs::read(path) {
            Ok(_) => ExitCode::SUCCESS,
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
        _ => {
            eprintln!(
                "usage : ruche __probe exit N | uid | sleep S | write CHEMIN | read CHEMIN | secret CHEMIN VALEUR | core | keyctl | alloc MIO S | http PORT"
            );
            ExitCode::from(2)
        }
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

/// Petit serveur HTTP/1.0 : `/` → ok, `/env/NOM` → variable, `/resolve/NOM`
/// → adresse IPv4 résolue, `/write/CHEMIN` → écrit `x` dans `/CHEMIN`.
fn http(port: &str) -> ExitCode {
    use std::io::{BufRead, BufReader, Write};
    use std::net::ToSocketAddrs;
    let listener = match std::net::TcpListener::bind(("0.0.0.0", port.parse().unwrap_or(8080))) {
        Ok(l) => l,
        Err(e) => return code(e),
    };
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            continue;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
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
    ExitCode::SUCCESS
}
