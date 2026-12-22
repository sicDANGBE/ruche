//! `ruche debug` : session d'outils à côté d'une instance.

use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;

use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use ruche_api::{ApiClient, SessionStream};
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::fail;
use crate::mfa::refused;

/// Arguments de `ruche debug`.
#[derive(Debug, clap::Args)]
pub struct DebugArgs {
    /// Service.
    pub service: String,
    /// Namespace.
    #[arg(short = 'n', long)]
    pub namespace: String,
    /// Image d'outils épinglée, à la place de celle de la policy. Répétable :
    /// la première passe par-dessus les suivantes.
    #[arg(long = "outils", value_name = "IMAGE")]
    pub outils: Vec<String>,
    /// Durée de vie (30m par défaut, 4h au plus).
    #[arg(long)]
    pub ttl: Option<String>,
    /// Instance visée (la première en marche par défaut).
    #[arg(long)]
    pub instance: Option<String>,
    /// Variable de la session, `NOM=valeur`. Répétable.
    #[arg(long = "env", value_name = "NOM=VALEUR", value_parser = variable)]
    pub env: Vec<(String, String)>,
    /// Secret de débogage (`usage = "debug"`), monté dans `/run/secrets`. Répétable.
    #[arg(long = "secret", value_name = "NOM")]
    pub secrets: Vec<String>,
}

fn variable(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .ok_or_else(|| "forme attendue : NOM=valeur".into())
}

/// Terminal du poste en mode brut, rétabli à la destruction.
struct Raw(Termios);

impl Raw {
    fn enter() -> Option<Self> {
        let stdin = std::io::stdin();
        let before = tcgetattr(&stdin).ok()?;
        let mut t = before.clone();
        cfmakeraw(&mut t);
        tcsetattr(&stdin, SetArg::TCSANOW, &t).ok()?;
        Some(Raw(before))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = tcsetattr(std::io::stdin(), SetArg::TCSADRAIN, &self.0);
    }
}

fn size() -> Option<Trame> {
    let s = rustix::termios::tcgetwinsize(std::io::stdout()).ok()?;
    (s.ws_col > 0).then_some(Trame::Taille {
        cols: s.ws_col,
        rows: s.ws_row,
    })
}

/// Lit la saisie dans un fil à part : une lecture bloquée n'empêche pas de quitter.
fn typed() -> mpsc::Receiver<Trame> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin().lock();
        loop {
            let t = match stdin.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => Trame::Fin,
                Ok(n) => Trame::Donnees(buf[..n].to_vec()),
            };
            let end = t == Trame::Fin;
            if tx.blocking_send(t).is_err() || end {
                return;
            }
        }
    });
    rx
}

pub(crate) async fn run(api: &ApiClient, a: &DebugArgs) -> ExitCode {
    let env: Map<String, Value> = a.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    let mut body = json!({ "outils": a.outils, "env": env, "secrets": a.secrets });
    for (k, v) in [("ttl", &a.ttl), ("instance", &a.instance)] {
        if let Some(v) = v {
            body[k] = json!(v);
        }
    }
    let path = format!("/v1/debug/{}/{}/session", a.namespace, a.service);
    let io = match api.session(&path, &body).await {
        Ok(Ok(io)) => io,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        eprintln!(
            "Session ouverte à côté de `{}`. L'application est sous /cible, en lecture seule ; \
             tout le reste disparaît à la fin.",
            a.service
        );
    }
    let raw = interactive.then(Raw::enter).flatten();
    let end = attach(io, interactive).await;
    drop(raw);
    match end {
        Ok((raison, code)) => {
            eprintln!("session finie : {raison}");
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(e) => fail(e),
    }
}

/// Relaie le terminal jusqu'à la clôture.
async fn attach(io: SessionStream, interactive: bool) -> std::io::Result<(String, i32)> {
    let mut resized = signal(SignalKind::window_change())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let (mut rx, mut tx) = tokio::io::split(io);
    let mut keys = typed();
    let up = async move {
        if let Some(t) = size() {
            tx.write_all(&encode(&t)).await?;
        }
        loop {
            let t = tokio::select! {
                k = keys.recv() => k,
                _ = resized.recv() => match size() {
                    Some(t) => Some(t),
                    None => continue,
                },
            };
            match t {
                Some(t) => tx.write_all(&encode(&t)).await?,
                // Saisie finie : la session continue d'afficher.
                None => return std::future::pending::<std::io::Result<()>>().await,
            }
        }
    };
    let down = async {
        let mut d = Decodeur::default();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            while let Some(t) = d.suivante().map_err(std::io::Error::other)? {
                match t {
                    Trame::Donnees(o) => {
                        let mut out = std::io::stdout().lock();
                        out.write_all(&o)?;
                        out.flush()?;
                    }
                    Trame::Avis(a) => eprint!("ruche : {a}{}", eol(interactive)),
                    Trame::Cloture { raison, code } => return Ok((raison, code)),
                    _ => {}
                }
            }
            let n = rx.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::Error::other("la connexion avec Ruche est coupée"));
            }
            d.push(&buf[..n]);
        }
    };
    tokio::pin!(up, down);
    tokio::select! {
        r = &mut down => r,
        // Plus rien ne part, mais la clôture est peut-être déjà en route.
        _ = &mut up => down.await,
        _ = term.recv() => Err(std::io::Error::other("interrompue")),
        _ = hup.recv() => Err(std::io::Error::other("terminal fermé")),
    }
}

fn eol(raw: bool) -> &'static str {
    if raw { "\r\n" } else { "\n" }
}
