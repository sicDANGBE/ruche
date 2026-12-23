//! `ruche logs` sans service : ce que fait Ruche lui-même.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use ruche_api::{ApiClient, ClientError};
use ruche_journal::{Entry, Level, Reader};

use crate::logs::safe;
use crate::mfa::refused;
use crate::{LogsArgs, fail, utc};

/// Rythme du suivi quand le journal est lu sur le disque.
const POLL: Duration = Duration::from_millis(500);

fn color(l: Level) -> &'static str {
    match l {
        Level::Error => "\x1b[31m",
        Level::Warning => "\x1b[33m",
        Level::Info => "",
        Level::Detail => "\x1b[2m",
    }
}

fn line(e: &Entry, terminal: bool) -> String {
    let (at, level) = (utc(e.at_ms), e.level.as_str());
    let mut out = String::new();
    // La suite d'un message sur plusieurs lignes ne passe pas pour un autre.
    for (i, l) in e.text.lines().enumerate() {
        let head = match i {
            0 if terminal => format!("{at}  {}{level:<13}\x1b[0m", color(e.level)),
            0 => format!("{at}  {level:<13}"),
            _ => " ".repeat(at.len() + 2 + 13),
        };
        let l = if terminal { safe(l) } else { l.to_owned() };
        out.push_str(&format!("{head}  {l}\n"));
    }
    out
}

/// Écrit les messages ; `false` si le lecteur est parti (`| head`).
fn show(entries: &[Entry]) -> bool {
    let mut stdout = std::io::stdout().lock();
    let terminal = stdout.is_terminal();
    let text: String = entries.iter().map(|e| line(e, terminal)).collect();
    stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .is_ok()
}

fn empty(a: &LogsArgs, any: bool) {
    if !any && a.lignes > 0 {
        eprintln!("(aucun message de ce niveau ou plus grave)");
    }
}

pub(crate) async fn run(api: &ApiClient, a: &LogsArgs) -> ExitCode {
    let level = a.niveau.unwrap_or(Level::Info);
    let mut path = format!("/v1/journal?lignes={}&niveau={}", a.lignes, level.as_str());
    if a.suivre {
        path += "&suivre=1";
    }
    let mut events = match api.stream(&path).await {
        Ok(Ok(l)) => l,
        Ok(Err((_, v))) => return refused(&v),
        // Démon arrêté : c'est là que son journal sert le plus.
        Err(e @ ClientError::Connect { .. }) => return on_disk(a, level, &e).await,
        Err(e) => return fail(e),
    };
    eprintln!("── journal de Ruche (heures UTC)");
    let mut any = false;
    while let Ok(Some(l)) = events.next_line().await {
        let Ok(e) = serde_json::from_str::<Entry>(&l) else {
            continue;
        };
        any = true;
        if !show(&[e]) {
            return ExitCode::SUCCESS;
        }
    }
    if a.suivre {
        eprintln!("── suivi terminé : démon arrêté ou droit retiré");
    } else {
        empty(a, any);
    }
    ExitCode::SUCCESS
}

async fn on_disk(a: &LogsArgs, level: Level, why: &ClientError) -> ExitCode {
    let dir: &Path = &a.data;
    // Sans journal ni droit de le lire, reste la raison de départ.
    let exists = std::fs::metadata(dir.join(ruche_journal::MAIN)).is_ok();
    let (last, mut reader) = match Reader::open(dir, level, a.lignes as usize) {
        Ok(r) if exists => r,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            fail(why);
            eprintln!("   = aide : root peut lire le journal de Ruche même démon arrêté");
            return ExitCode::FAILURE;
        }
        Ok(_) => {
            fail(why);
            eprintln!(
                "   = aide : aucun journal dans {} ; autre dossier : `--data`",
                dir.display()
            );
            return ExitCode::FAILURE;
        }
        Err(e) => return fail(format!("{} : {e}", dir.display())),
    };
    eprintln!(
        "── le démon ne répond pas : journal lu dans {} (heures UTC)",
        dir.display()
    );
    if !show(&last) {
        return ExitCode::SUCCESS;
    }
    if !a.suivre {
        empty(a, !last.is_empty());
        return ExitCode::SUCCESS;
    }
    loop {
        tokio::time::sleep(POLL).await;
        let new = reader.more();
        if !new.is_empty() && !show(&new) {
            return ExitCode::SUCCESS;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_dated_and_safe() {
        let e = Entry {
            at_ms: 0,
            level: Level::Error,
            text: "un\x1b[2J\ndeux".into(),
        };
        assert_eq!(
            line(&e, false),
            "1970-01-01 00:00:00  erreur         un\x1b[2J\n                                    deux\n"
        );
        assert!(line(&e, true).contains("un·[2J\n"));
    }
}
