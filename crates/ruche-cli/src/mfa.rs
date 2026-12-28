//! `ruche mfa` : second facteur.

use std::io::{BufRead, IsTerminal, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;

use nix::sys::termios::{LocalFlags, SetArg, Termios, tcgetattr, tcsetattr};
use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::debug::printable;
use crate::{MfaAction, fail};

/// Rétablit le terminal, même après une erreur.
pub(crate) struct Echo(Option<(OwnedFd, Termios)>);

impl Echo {
    pub(crate) fn off() -> Self {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Echo(None);
        }
        match stdin.as_fd().try_clone_to_owned() {
            Ok(fd) => Echo::sur(fd),
            Err(_) => Echo(None),
        }
    }

    fn sur(tty: OwnedFd) -> Self {
        let Ok(before) = tcgetattr(&tty) else {
            return Echo(None);
        };
        let mut t = before.clone();
        t.local_flags.remove(LocalFlags::ECHO);
        t.local_flags.insert(LocalFlags::ECHONL);
        let _ = tcsetattr(&tty, SetArg::TCSAFLUSH, &t);
        Echo(Some((tty, before)))
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        if let Some((tty, t)) = &self.0 {
            let _ = tcsetattr(tty, SetArg::TCSAFLUSH, t);
        }
    }
}

/// Lit une ligne sans l'afficher. Ctrl-C rétablit le terminal puis quitte.
pub async fn read_hidden(prompt: &str) -> String {
    // L'écho est coupé avant l'invite : ce qui est tapé aussitôt reste caché.
    let echo = Echo::off();
    eprint!("{prompt}");
    let read = tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        let _ = std::io::stdin().lock().read_line(&mut s);
        s
    });
    tokio::select! {
        r = read => r.unwrap_or_default().trim().to_owned(),
        _ = tokio::signal::ctrl_c() => {
            drop(echo);
            eprintln!();
            std::process::exit(130);
        }
    }
}

/// Lit un petit fichier qui contient un secret. Refusé si d'autres peuvent le lire.
pub fn lire_prive(chemin: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let f = std::fs::File::open(chemin).map_err(|e| e.to_string())?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    // Un tube (`<(…)`) n'a pas de droits qui comptent.
    if m.is_file() && m.mode() & 0o077 != 0 {
        return Err("d'autres peuvent lire ce secret : `chmod 600` d'abord".into());
    }
    let mut texte = String::new();
    f.take(4 << 10)
        .read_to_string(&mut texte)
        .map_err(|e| e.to_string())?;
    Ok(texte.trim().to_owned())
}

/// Pose une question en cours de commande. L'entrée standard peut porter des
/// données (`ruche load`) : si ce n'est pas un terminal, la question va au
/// terminal de la session ; `None` s'il n'y en a pas.
pub(crate) async fn saisir(prompt: &str) -> Option<String> {
    if std::io::stdin().is_terminal() {
        return Some(read_hidden(prompt).await);
    }
    let mut o = std::fs::OpenOptions::new();
    let tty = o.read(true).write(true).open("/dev/tty").ok()?;
    let echo = Echo::sur(tty.try_clone().ok()?.into());
    (&tty).write_all(prompt.as_bytes()).ok()?;
    let read = tokio::task::spawn_blocking(move || {
        let mut s = String::new();
        let n = std::io::BufReader::new(tty).read_line(&mut s);
        n.is_ok_and(|n| n > 0).then(|| s.trim().to_owned())
    });
    tokio::select! {
        r = read => r.ok().flatten(),
        _ = tokio::signal::ctrl_c() => {
            drop(echo);
            eprintln!();
            std::process::exit(130);
        }
    }
}

/// Affiche une erreur de l'API avec son code et son aide.
pub fn refused(v: &Value) -> ExitCode {
    let msg = printable(v["erreur"].as_str().unwrap_or("refusé"));
    match v["code"].as_str() {
        Some(c) => eprintln!("error[{c}]: {msg}"),
        None => eprintln!("erreur : {msg}"),
    }
    if let Some(h) = v["aide"].as_str() {
        eprintln!("   = aide : {}", printable(h));
    }
    ExitCode::FAILURE
}

/// Appel JSON : `Ok` si 200, sinon l'erreur est déjà affichée.
pub(crate) async fn call(
    api: &ApiClient,
    method: &str,
    path: &str,
    body: Value,
) -> Result<Value, (Value, ExitCode)> {
    let r = api
        .request(method, path, Some(body.to_string().into_bytes()), &[])
        .await;
    match r {
        Ok((status, b)) => {
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            if status == 200 {
                Ok(v)
            } else {
                let code = refused(&v);
                Err((v, code))
            }
        }
        Err(e) => Err((Value::Null, fail(e))),
    }
}

/// Refuse, avant de le demander, un code pour une machine jointe à travers une
/// autre : piratée, elle pourrait le rejouer.
pub(crate) fn pas_a_travers(api: &ApiClient) -> Result<(), ExitCode> {
    let Some(par) = api.relais() else {
        return Ok(());
    };
    let e =
        "cette machine ne reçoit aucun code du téléphone : c'est celle du milieu qui le vérifie";
    let aide = format!("`ruche --sur {par} mfa code`, puis relancez vos commandes ici");
    Err(refused(
        &json!({ "code": "R1804", "erreur": e, "aide": aide }),
    ))
}

pub(crate) async fn run(api: &ApiClient, action: &MfaAction) -> ExitCode {
    if matches!(action, MfaAction::Enroler | MfaAction::Code)
        && let Err(code) = pas_a_travers(api)
    {
        return code;
    }
    let r = match action {
        MfaAction::Inviter { personne } => {
            let path = format!("/v1/mfa/{personne}/invitation");
            call(api, "POST", &path, Value::Null).await.map(|v| {
                println!("{}", v["code"].as_str().unwrap_or("?"));
                eprintln!("Invitation de {personne}, à usage unique, valable 24 h.");
                eprintln!(
                    "Remettez-la de vive voix ; {personne} lance ensuite `ruche mfa enroler`."
                );
            })
        }
        MfaAction::Reinitialiser { personne } => {
            let path = format!("/v1/mfa/{personne}");
            call(api, "DELETE", &path, Value::Null)
                .await
                .map(|_| println!("✓ second facteur de {personne} oublié"))
        }
        MfaAction::Enroler => enrol(api).await,
        MfaAction::Code => {
            let code = read_hidden("Code affiché par l'application : ").await;
            call(api, "POST", "/v1/acces", json!({ "code": code }))
                .await
                .map(|_| println!("✓ code accepté : modifications permises pendant 8 heures"))
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err((_, code)) => code,
    }
}

async fn enrol(api: &ApiClient) -> Result<(), (Value, ExitCode)> {
    let invitation = read_hidden("Code d'invitation : ").await;
    inscrire(api, &invitation).await
}

pub(crate) async fn inscrire(api: &ApiClient, invitation: &str) -> Result<(), (Value, ExitCode)> {
    let body = json!({ "invitation": invitation });
    let v = call(api, "POST", "/v1/mfa/enrolement", body).await?;
    println!("Ajoutez ce compte à votre application d'authentification :");
    println!("  secret  : {}", v["secret"].as_str().unwrap_or("?"));
    println!("  adresse : {}", v["adresse"].as_str().unwrap_or("?"));
    println!("Ce secret ne sera plus affiché.");
    loop {
        let code = read_hidden("Code affiché par l'application : ").await;
        let body = json!({ "code": code });
        match call(api, "POST", "/v1/mfa/confirmation", body).await {
            Ok(_) => {
                println!("✓ second facteur enregistré");
                return Ok(());
            }
            // Un code faux se retape ; tout le reste arrête.
            Err((v, _))
                if v["code"].as_str() == Some("R1113") && std::io::stdin().is_terminal() => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn secret_file_others_can_read_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("cle");
        std::fs::write(&f, "id:secret\n").unwrap();
        let droits = |m| std::fs::set_permissions(&f, std::fs::Permissions::from_mode(m)).unwrap();
        droits(0o640);
        let e = super::lire_prive(&f).unwrap_err();
        assert!(e.contains("chmod 600") && !e.contains("secret\n"), "{e}");
        droits(0o600);
        assert_eq!(super::lire_prive(&f).unwrap(), "id:secret");
    }
}
