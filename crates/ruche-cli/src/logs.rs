//! `ruche logs` : ce qu'écrit un service.

use std::io::Write;
use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::Value;

use crate::mfa::refused;
use crate::rendu::{Screen, service_line};
use crate::{LogsArgs, fail};

/// Texte sûr pour un terminal : les couleurs passent, toute autre séquence de
/// contrôle est neutralisée. Ces lignes viennent de l'application.
pub(crate) fn safe(s: &str) -> String {
    clean(s, true)
}

/// Comme [`safe`] ; les couleurs ne passent que si `colors`.
pub(crate) fn clean(s: &str, colors: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut colored = false;
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some(seq) = rest.strip_prefix("\x1b[") {
            let end = seq.find(|c: char| !c.is_ascii_digit() && c != ';');
            if let Some(end) = end.filter(|e| seq[*e..].starts_with('m')) {
                let len = "\x1b[".len() + end + 1;
                if colors {
                    out.push_str(&rest[..len]);
                    colored = true;
                }
                rest = &rest[len..];
                continue;
            }
        }
        match c {
            // Fin de ligne Windows.
            '\r' if rest.len() == 1 => {}
            '\t' => out.push(c),
            c if c.is_control() => out.push('·'),
            c => out.push(c),
        }
        rest = &rest[c.len_utf8()..];
    }
    if colored {
        out.push_str("\x1b[0m");
    }
    out
}

pub(crate) async fn run(api: &ApiClient, a: &LogsArgs) -> ExitCode {
    // clap demande l'un avec l'autre.
    let (Some(service), Some(ns)) = (&a.service, &a.namespace) else {
        return crate::journal::run(api, a).await;
    };
    let lines = a.lignes.unwrap_or(100);
    let mut path = format!("/v1/logs/{ns}/{service}?lignes={lines}");
    for (on, name) in [(a.suivre, "suivre"), (a.precedente, "precedente")] {
        if on {
            path += &format!("&{name}=1");
        }
    }
    if let Some(i) = &a.instance {
        path += &format!("&instance={i}");
    }
    let mut events = match api.stream(&path).await {
        Ok(Ok(l)) => l,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    let mut stdout = std::io::stdout().lock();
    let screen = Screen::new(a.couleur);
    // Les titres vont sur la sortie d'erreur : un tube ne reçoit que le journal.
    let mut shown = String::new();
    let mut any = false;
    while let Ok(Some(l)) = events.next_line().await {
        let v: Value = serde_json::from_str(&l).unwrap_or(Value::Null);
        let id = v["instance"].as_str().unwrap_or("?");
        if v["fin"] == true {
            screen.title(&format!("── {id} retirée"));
            shown.clear();
            continue;
        }
        if shown != id {
            let old = match v["precedente"] == true {
                true => " (instance précédente, retirée)",
                false => "",
            };
            screen.title(&format!("── {id}{old}"));
            shown = id.to_owned();
        }
        any = true;
        let text = v["ligne"].as_str().unwrap_or("");
        let r = writeln!(stdout, "{}", service_line(screen, text));
        // Lecteur parti (`| head`).
        if r.and_then(|()| stdout.flush()).is_err() {
            return ExitCode::SUCCESS;
        }
    }
    if a.suivre {
        screen.title("── suivi terminé : service supprimé, droit retiré ou démon arrêté");
    } else if !any && lines > 0 {
        eprintln!("(journal vide : le service n'a rien écrit)");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::safe;

    #[test]
    fn colors_pass_but_the_terminal_is_safe() {
        assert_eq!(safe("a\tb\r"), "a\tb");
        assert_eq!(safe("\x1b[1;31merreur"), "\x1b[1;31merreur\x1b[0m");
        // Titre de fenêtre, effacement d'écran, retour au début de ligne, CSI sur 8 bits.
        assert_eq!(safe("\x1b]0;x\x07"), "·]0;x·");
        assert_eq!(safe("\x1b[2Jé"), "·[2Jé");
        assert_eq!(safe("faux\rvrai"), "faux·vrai");
        assert_eq!(safe("\u{9b}2J\x1b["), "·2J·[");
    }
}
