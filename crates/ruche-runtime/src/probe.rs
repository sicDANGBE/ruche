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
        ["read", path] => match std::fs::read(path) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => code(e),
        },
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
                "usage : ruche __probe exit N | uid | sleep S | write CHEMIN | read CHEMIN | keyctl | alloc MIO S"
            );
            ExitCode::from(2)
        }
    }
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
