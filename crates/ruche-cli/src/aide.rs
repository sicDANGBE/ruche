//! Aide et erreurs de la ligne de commande, en français.
//!
//! clap n'est pas traduisible : on lui donne nos modèles d'aide, et ses
//! erreurs sont réécrites à partir de leur contexte.

use std::process::ExitCode;

use clap::builder::StyledStr;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, Command, CommandFactory, FromArgMatches};

use crate::{Cli, fail};

/// Commandes par thème, dans l'ordre de l'aide.
const GROUPS: [(&str, &[&str]); 7] = [
    (
        "Déployer",
        &[
            "apply",
            "get",
            "delete",
            "historique",
            "revenir",
            "stop",
            "start",
            "restart",
            "load",
            "secret",
            "depot",
        ],
    ),
    (
        "Observer et dépanner",
        &[
            "status", "monitor", "quota", "tache", "volume", "doctor", "alerte", "test", "logs",
            "debug",
        ],
    ),
    (
        "Installer et démarrer",
        &[
            "install",
            "update",
            "check",
            "init",
            "server",
            "unlock",
            "uninstall",
        ],
    ),
    (
        "Sécurité",
        &["image", "harden", "audit", "mfa", "admin", "rekey"],
    ),
    ("Sauvegarder", &["sauvegarde", "restaurer", "disque"]),
    ("Plusieurs machines", &["cible", "cle", "node", "join"]),
    ("Aide", &["explain", "help", "completion"]),
];

const COMMON: &str = "Options communes";

/// La ligne de commande, avec son aide traduite.
pub(crate) fn command() -> Command {
    let c = localise(Cli::command());
    let about = |c: &Command, n: &str| {
        let s = c.find_subcommand(n).and_then(Command::get_about);
        s.map(StyledStr::to_string).unwrap_or_default()
    };
    let mut list = String::new();
    for (title, names) in GROUPS {
        list.push_str(&format!("\n{title} :\n"));
        for n in names {
            list.push_str(&format!("  {n:<11} {}\n", about(&c, n)));
        }
    }
    c.help_template(format!(
        "{{about}}\n\nUsage : {{usage}}\n{list}\nOptions :\n{{options}}\n\n\
         `ruche help <COMMANDE>` détaille une commande, avec des exemples."
    ))
}

fn localise(c: Command) -> Command {
    let version = c.get_version().is_some();
    let mut c = c
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .disable_version_flag(true)
        .subcommand_help_heading("Commandes")
        .subcommand_value_name("COMMANDE")
        .help_template("{about-with-newline}\nUsage : {usage}\n\n{all-args}{after-help}")
        .mut_args(argument)
        .mut_subcommands(localise)
        .arg(
            Arg::new("aide")
                .short('h')
                .long("help")
                .action(ArgAction::Help)
                .help_heading(COMMON)
                .help("Affiche cette aide"),
        );
    if version {
        c = c.arg(
            Arg::new("version")
                .short('V')
                .long("version")
                .action(ArgAction::Version)
                .help_heading(COMMON)
                .help("Affiche la version"),
        );
    }
    c
}

/// Met dans le texte d'aide ce que clap ajouterait en anglais.
fn argument(a: Arg) -> Arg {
    let global = a.is_global_set();
    let mut a = if a.get_action().takes_values() {
        annotated(a)
    } else {
        a
    };
    if global {
        a = a.help_heading(COMMON);
    }
    a
}

fn annotated(a: Arg) -> Arg {
    let join = |v: Vec<String>| v.join(", ");
    let mut notes = Vec::new();
    if !a.is_hide_possible_values_set() {
        let v = a.get_possible_values();
        if !v.is_empty() {
            let v = v.iter().map(|p| p.get_name().to_owned());
            notes.push(format!("valeurs : {}", join(v.collect())));
        }
    }
    if !a.get_default_values().is_empty() {
        let v = a.get_default_values().iter();
        let v = v.map(|d| d.to_string_lossy().into_owned());
        notes.push(format!("défaut : {}", join(v.collect())));
    }
    if let Some(e) = a.get_env() {
        notes.push(format!("variable : {}", e.to_string_lossy()));
    }
    let notes: String = notes.iter().map(|n| format!(" [{n}]")).collect();
    let add = |s: Option<&StyledStr>| s.map(|s| format!("{s}{notes}"));
    let (short, long) = (add(a.get_help()), add(a.get_long_help()));
    let mut a = a
        .hide_possible_values(true)
        .hide_default_value(true)
        .hide_env(true);
    if let Some(s) = short {
        a = a.help(s);
    }
    if let Some(s) = long {
        a = a.long_help(s);
    }
    a
}

/// Lit la ligne de commande ; affiche l'aide ou l'erreur et quitte sinon.
pub fn parse() -> Cli {
    let r = command()
        .try_get_matches()
        .and_then(|m| Cli::from_arg_matches(&m));
    match r {
        Ok(c) if c.sur.is_some() && c.command.locale() => {
            eprintln!(
                "error[R1824]: cette commande ne s'emploie que sur la machine même\n   = aide : retirez `--sur`, ou connectez-vous à la machine"
            );
            std::process::exit(2);
        }
        Ok(c) => c,
        Err(e) => match explain(&e) {
            Some(text) => {
                eprint!("{text}");
                std::process::exit(2);
            }
            None => e.exit(),
        },
    }
}

/// `ruche help [COMMANDE…]`
pub(crate) fn print(path: &[String]) -> ExitCode {
    let mut c = command();
    c.build();
    let mut at = &mut c;
    for p in path {
        at = match at.find_subcommand_mut(p) {
            Some(s) => s,
            None => {
                return fail(format!(
                    "commande inconnue `{}` ; `ruche help` les liste",
                    path.join(" ")
                ));
            }
        };
    }
    match at.print_long_help() {
        Ok(()) => ExitCode::SUCCESS,
        // Sortie fermée (`| head`).
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

/// Erreur en français ; `None` pour ce que clap affiche déjà bien (aide,
/// version) ou un cas non prévu.
fn explain(e: &clap::Error) -> Option<String> {
    let all = |k: ContextKind| -> Vec<String> {
        match e.get(k) {
            Some(ContextValue::String(s)) => vec![s.clone()],
            Some(ContextValue::Strings(v)) => v.clone(),
            Some(ContextValue::StyledStr(s)) => vec![s.to_string()],
            Some(ContextValue::StyledStrs(v)) => v.iter().map(StyledStr::to_string).collect(),
            _ => vec![],
        }
    };
    let one = |k| all(k).into_iter().next().unwrap_or_default();
    let quoted = |v: Vec<String>, sep: &str| {
        let v: Vec<String> = v.iter().map(|s| format!("`{s}`")).collect();
        v.join(sep)
    };
    let arg = one(ContextKind::InvalidArg);
    let value = one(ContextKind::InvalidValue);
    let msg = match e.kind() {
        ErrorKind::InvalidSubcommand => {
            format!(
                "commande inconnue `{}`",
                one(ContextKind::InvalidSubcommand)
            )
        }
        ErrorKind::UnknownArgument => format!("argument inconnu `{arg}`"),
        ErrorKind::MissingRequiredArgument => {
            format!("il manque {}", quoted(all(ContextKind::InvalidArg), ", "))
        }
        ErrorKind::MissingSubcommand => "il manque une commande".to_owned(),
        ErrorKind::InvalidValue if value.is_empty() => format!("`{arg}` attend une valeur"),
        ErrorKind::InvalidValue => format!("valeur `{value}` invalide pour `{arg}`"),
        ErrorKind::ValueValidation => {
            let why = std::error::Error::source(e).map(|s| format!(" : {s}"));
            format!(
                "valeur `{value}` invalide pour `{arg}`{}",
                why.unwrap_or_default()
            )
        }
        ErrorKind::ArgumentConflict => match quoted(all(ContextKind::PriorArg), ", ") {
            p if p.is_empty() => format!("`{arg}` ne s'emploie pas avec le reste"),
            p if p == format!("`{arg}`") => format!("`{arg}` est donné deux fois"),
            p => format!("`{arg}` ne s'emploie pas avec {p}"),
        },
        ErrorKind::TooManyValues => format!("valeur `{value}` en trop pour `{arg}`"),
        _ => return None,
    };
    let near = [
        ContextKind::SuggestedSubcommand,
        ContextKind::SuggestedArg,
        ContextKind::SuggestedValue,
    ];
    let near: Vec<String> = near.into_iter().flat_map(all).collect();
    let valid = all(ContextKind::ValidValue);
    let mut out = format!("erreur : {msg}\n");
    if !near.is_empty() {
        out += &format!("   = aide : vouliez-vous dire {} ?\n", quoted(near, " ou "));
    } else if !valid.is_empty() {
        out += &format!("   = aide : valeurs possibles : {}\n", valid.join(", "));
    }
    let usage = one(ContextKind::Usage);
    if let Some(u) = usage.strip_prefix("Usage: ") {
        out += &format!("\nUsage : {u}\n");
    }
    out += "\nAide : `ruche help`, ou `--help` après une commande.\n";
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(args: &[&str]) -> String {
        let e = command().try_get_matches_from(args).unwrap_err();
        explain(&e).unwrap_or_else(|| panic!("non traduite : {e}"))
    }

    fn walk(c: &mut Command, path: &str, f: &mut impl FnMut(&str, &mut Command)) {
        f(path, c);
        for s in c.get_subcommands_mut() {
            let p = format!("{path} {}", s.get_name());
            walk(s, &p, f);
        }
    }

    #[test]
    fn definition_is_sound() {
        command().debug_assert();
    }

    #[test]
    fn every_command_is_listed_once() {
        let listed: Vec<&str> = GROUPS.iter().flat_map(|(_, n)| n.iter().copied()).collect();
        let mut all: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_owned())
            .collect();
        let mut sorted = listed.clone();
        sorted.sort_unstable();
        all.sort_unstable();
        assert_eq!(sorted, all);
    }

    #[test]
    fn no_english_left_in_any_help() {
        let mut c = command();
        c.build();
        walk(&mut c, "ruche", &mut |path, c| {
            for h in [
                c.render_help().to_string(),
                c.render_long_help().to_string(),
            ] {
                for w in [
                    "Print ",
                    "Commands:",
                    "[default",
                    "[env",
                    "[possible",
                    "[alias",
                    "Usage:",
                ] {
                    assert!(!h.contains(w), "{path} : `{w}` dans\n{h}");
                }
                assert!(h.contains("Affiche cette aide"), "{path}");
            }
        });
    }

    #[test]
    fn what_opens_or_replaces_the_whole_server_stays_on_the_machine() {
        let locale = |args: &[&str]| {
            let m = command().try_get_matches_from(args).unwrap();
            Cli::from_arg_matches(&m).unwrap().command.locale()
        };
        for args in [
            &["ruche", "restaurer", "--machine"][..],
            &["ruche", "sauvegarde", "cle"],
            &["ruche", "sauvegarde", "cle", "--machine", "pc"],
            &["ruche", "sauvegarde", "cle", "--depuis", "/mnt/usb"],
            &["ruche", "sauvegarde", "cle", "--renouveler"],
        ] {
            assert!(locale(args), "{args:?}");
        }
        for args in [
            &["ruche", "restaurer", "web", "-n", "a/x"][..],
            &["ruche", "sauvegarde"],
            &["ruche", "sauvegarde", "lancer"],
            &["ruche", "sauvegarde", "accepter", "web", "-n", "a/x"],
            &["ruche", "sauvegarde", "lister", "web", "-n", "a/x"],
            &["ruche", "sauvegarde", "essayer", "web", "-n", "a/x"],
            &["ruche", "sauvegarde", "essayer", "-n", "a/x"],
            &["ruche", "disque", "mesurer", "usb"],
        ] {
            assert!(!locale(args), "{args:?}");
        }
    }

    #[test]
    fn errors_are_in_french_and_say_what_to_do() {
        for (args, expected) in [
            (&["ruche", "stauts"][..], "`status`"),
            (
                &["ruche", "logs", "web"],
                "il manque `--namespace <NAMESPACE>`",
            ),
            (&["ruche", "get", "servce"], "vouliez-vous dire `service`"),
            (
                &["ruche", "get", "x"],
                "valeurs possibles : namespace, service",
            ),
            (
                &["ruche", "logs", "web", "--suivr"],
                "vouliez-vous dire `--suivre`",
            ),
            (&["ruche", "logs", "web", "-n"], "attend une valeur"),
            (
                &["ruche", "logs", "w", "-n", "a", "-l", "x"],
                "valeur `x` invalide",
            ),
            (
                &["ruche", "logs", "w", "-n", "a", "-f", "-p"],
                "ne s'emploie pas avec",
            ),
            (
                &["ruche", "logs", "w", "-n", "a", "-n", "b"],
                "donné deux fois",
            ),
            (&["ruche", "audit"], ""),
        ] {
            if expected.is_empty() {
                assert!(command().try_get_matches_from(args).is_err());
                continue;
            }
            let t = error(args);
            assert!(t.contains(expected), "{args:?} :\n{t}");
            assert!(t.starts_with("erreur : "), "{t}");
        }
    }
}
