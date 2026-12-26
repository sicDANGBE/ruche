//! `ruche load` : envoie des données à la commande déclarée par un service.

use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use ruche_api::{ApiClient, SessionStream};
use ruche_debug::trame::{CHARGE_MAX, Decodeur, Trame, encode};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::fail;
use crate::logs::safe;
use crate::mfa::refused;

pub(crate) async fn run(api: &ApiClient, service: &str, ns: &str, file: Option<&Path>) -> ExitCode {
    let source: Box<dyn Read + Send> = match file {
        Some(p) => match std::fs::File::open(p) {
            Ok(f) => Box::new(f),
            Err(e) => return fail(format!("{} : {e}", p.display())),
        },
        None if std::io::stdin().is_terminal() => {
            return fail("rien à envoyer : donnez un fichier avec `-f`, ou `… | ruche load`");
        }
        None => Box::new(std::io::stdin()),
    };
    let path = format!("/v1/load/{ns}/{service}");
    let io = match api.session(&path, &Value::Null).await {
        Ok(Ok(io)) => io,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    match exchange(io, source).await {
        Ok((_, 0, sent)) => {
            eprintln!("✓ {} envoyés à {service}", size(sent));
            ExitCode::SUCCESS
        }
        Ok((raison, code, sent)) => {
            eprintln!(
                "erreur : la commande de {service} a échoué après {} : {}",
                size(sent),
                match raison.as_str() {
                    "terminé" => format!("code {code}"),
                    r => format!("{r}, code {code}"),
                }
            );
            partial();
            ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
        }
        Err(e) => {
            let code = fail(e);
            partial();
            code
        }
    }
}

fn partial() {
    eprintln!(
        "   = aide : une partie des données a pu être prise en compte ; \
         `psql --single-transaction` fait tout ou rien, sauf pour `CREATE DATABASE`"
    );
}

fn size(n: u64) -> String {
    match n {
        0..1024 => format!("{n} octets"),
        1024..1_048_576 => format!("{} Kio", n >> 10),
        _ => format!("{:.1} Mio", n as f64 / 1_048_576.0).replace('.', ","),
    }
}

/// Lit la source dans un fil à part. Une erreur de lecture n'est pas une fin.
fn blocks(mut source: Box<dyn Read + Send>) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel(4);
    std::thread::spawn(move || {
        loop {
            let mut b = vec![0u8; CHARGE_MAX];
            let r = match source.read(&mut b) {
                Ok(n) => {
                    b.truncate(n);
                    Ok(b)
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
            let last = !matches!(&r, Ok(b) if !b.is_empty());
            if tx.blocking_send(r).is_err() || last {
                return;
            }
        }
    });
    rx
}

/// Envoie tout, affiche ce que répond la commande ; raison, code et taille.
async fn exchange(
    io: SessionStream,
    source: Box<dyn Read + Send>,
) -> std::io::Result<(String, i32, u64)> {
    let (mut rx, mut tx) = tokio::io::split(io);
    let mut blocks = blocks(source);
    let mut sent = 0;
    let up = async {
        loop {
            let b = match blocks.recv().await {
                Some(Ok(b)) => b,
                Some(Err(e)) => return Err(e),
                None => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            };
            let t = match b.is_empty() {
                true => Trame::Fin,
                false => Trame::Donnees(b),
            };
            // La commande a pu sortir avant la fin : la réponse le dit.
            if tx.write_all(&encode(&t)).await.is_err() || t == Trame::Fin {
                return std::future::pending().await;
            }
            if let Trame::Donnees(b) = t {
                sent += b.len() as u64;
            }
        }
    };
    let down = async {
        let mut screen = Screen::new();
        let (mut d, mut buf) = (Decodeur::default(), vec![0u8; 16 * 1024]);
        loop {
            let t = d.suivante().map_err(std::io::Error::other)?;
            match t {
                Some(Trame::Donnees(b)) => screen.show(&b)?,
                Some(Trame::Avis(a)) if !a.is_empty() => eprintln!("ruche : {a}"),
                Some(Trame::Cloture { raison, code }) => {
                    screen.end()?;
                    return Ok((raison, code));
                }
                Some(_) => {}
                None => match rx.read(&mut buf).await? {
                    0 => return Err(std::io::Error::other("la connexion avec Ruche est coupée")),
                    n => d.push(&buf[..n]),
                },
            }
        }
    };
    let end: std::io::Result<(String, i32)> = tokio::select! {
        r = down => r,
        r = up => r,
    };
    end.map(|(raison, code)| (raison, code, sent))
}

/// Sortie de la commande : telle quelle dans un tube ou un fichier, ligne par
/// ligne et sans séquence de contrôle sur un terminal.
struct Screen {
    terminal: bool,
    line: Vec<u8>,
}

impl Screen {
    fn new() -> Self {
        Screen {
            terminal: std::io::stdout().is_terminal(),
            line: vec![],
        }
    }

    fn show(&mut self, b: &[u8]) -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        if !self.terminal {
            out.write_all(b)?;
            return out.flush();
        }
        for part in b.split_inclusive(|c| *c == b'\n') {
            self.line.extend_from_slice(part);
            if self.line.last() == Some(&b'\n') || self.line.len() > CHARGE_MAX {
                let l = std::mem::take(&mut self.line);
                writeln!(
                    out,
                    "{}",
                    safe(String::from_utf8_lossy(&l).trim_end_matches('\n'))
                )?;
            }
        }
        Ok(())
    }

    fn end(&mut self) -> std::io::Result<()> {
        if !self.line.is_empty() {
            self.show(b"\n")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::size;

    #[test]
    fn sizes_are_readable() {
        assert_eq!(size(12), "12 octets");
        assert_eq!(size(2048), "2 Kio");
        assert_eq!(size(17_091_789), "16,3 Mio");
    }
}
