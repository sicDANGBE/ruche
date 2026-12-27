//! `ruche mfa` : second facteur.

use std::io::{BufRead, IsTerminal};
use std::process::ExitCode;

use nix::sys::termios::{LocalFlags, SetArg, Termios, tcgetattr, tcsetattr};
use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::debug::printable;
use crate::{MfaAction, fail};

/// Rétablit le terminal, même après une erreur.
pub(crate) struct Echo(Option<Termios>);

impl Echo {
    pub(crate) fn off() -> Self {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Echo(None);
        }
        let Ok(before) = tcgetattr(&stdin) else {
            return Echo(None);
        };
        let mut t = before.clone();
        t.local_flags.remove(LocalFlags::ECHO);
        t.local_flags.insert(LocalFlags::ECHONL);
        let _ = tcsetattr(&stdin, SetArg::TCSAFLUSH, &t);
        Echo(Some(before))
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            let _ = tcsetattr(std::io::stdin(), SetArg::TCSAFLUSH, t);
        }
    }
}

/// Lit une ligne sans l'afficher. Ctrl-C rétablit le terminal puis quitte.
pub(crate) async fn read_hidden(prompt: &str) -> String {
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

pub(crate) async fn run(api: &ApiClient, action: &MfaAction) -> ExitCode {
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
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err((_, code)) => code,
    }
}

async fn enrol(api: &ApiClient) -> Result<(), (Value, ExitCode)> {
    let invitation = read_hidden("Code d'invitation : ").await;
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
