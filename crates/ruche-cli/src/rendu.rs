//! Mise en forme des journaux pour un œil humain.
//!
//! Dans un tube ou un fichier, rien de tout cela : une ligne par message,
//! sans couleur, pour `grep` et les scripts.

use std::io::IsTerminal;

use clap::ValueEnum;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use ruche_journal::{Entry, Level};

/// Lit une date d'ici, avec ou sans heure, en secondes Unix.
pub(crate) fn lire_date(s: &str) -> Result<u64, String> {
    let lue = s.parse::<jiff::civil::DateTime>().ok();
    let lue = lue.and_then(|d| d.to_zoned(TimeZone::system()).ok());
    lue.and_then(|z| u64::try_from(z.timestamp().as_second()).ok())
        .ok_or_else(|| "écrivez 2026-12-20, ou \"2026-12-20 14:30\"".into())
}

/// Quand mettre un journal en forme et en couleur.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Couleur {
    /// Sur un terminal seulement.
    Auto,
    /// Même dans un tube, par exemple vers `less -R`.
    Toujours,
    /// Jamais de couleur ; un terminal garde la mise en page.
    Jamais,
}

/// Attributs ANSI d'un caractère, vides pour du texte ordinaire.
pub(crate) type Style = &'static str;

pub(crate) const BOLD: Style = "1";
pub(crate) const DIM: Style = "2";
/// Ce qu'on peut taper.
pub(crate) const COMMAND: Style = "4;36";

fn style(l: Level) -> Style {
    match l {
        Level::Error => "1;31",
        Level::Warning => "1;33",
        Level::Info => "32",
        Level::Detail => DIM,
    }
}

/// Tous de la même largeur ; les majuscules suffisent à repérer un problème
/// sans couleur.
fn label(l: Level) -> &'static str {
    match l {
        Level::Error => "ERREUR",
        Level::Warning => "AVERT.",
        Level::Info => "info  ",
        Level::Detail => "détail",
    }
}

/// Colonne des messages : heure, niveau, et deux espaces après chacun.
const COLUMN: usize = 8 + 2 + 6 + 2;
/// Avec moins de place, couper les lignes les rendrait plus difficiles à lire.
const NARROW: usize = 30;

/// Comment écrire sur la sortie standard.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Screen {
    /// Mise en page pour un humain.
    pub(crate) pretty: bool,
    pub(crate) color: bool,
    /// Colonnes du terminal, si c'en est un.
    width: Option<usize>,
}

impl Screen {
    pub(crate) fn new(c: Couleur) -> Screen {
        let out = std::io::stdout();
        let terminal = out.is_terminal();
        let refused = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let width = rustix::termios::tcgetwinsize(&out).ok();
        Screen {
            pretty: terminal || c == Couleur::Toujours,
            color: match c {
                Couleur::Auto => terminal && !refused,
                Couleur::Toujours => true,
                Couleur::Jamais => false,
            },
            width: width.map(|w| w.ws_col.into()).filter(|w| *w > 0),
        }
    }

    pub(crate) fn paint(self, style: Style, text: &str) -> String {
        match self.color && !style.is_empty() {
            true => format!("\x1b[{style}m{text}\x1b[0m"),
            false => text.to_owned(),
        }
    }

    /// Titre, sur la sortie d'erreur : un tube ne reçoit que le journal.
    pub(crate) fn title(self, text: &str) {
        let color = self.color && std::io::stderr().is_terminal();
        eprintln!("{}", Screen { color, ..self }.paint(BOLD, text));
    }

    fn spans(self, text: &[(char, Style)]) -> String {
        text.chunk_by(|a, b| a.1 == b.1)
            .map(|s| self.paint(s[0].1, &s.iter().map(|c| c.0).collect::<String>()))
            .collect()
    }

    /// Texte coupé entre deux mots, dont la suite reste sous la première ligne.
    pub(crate) fn wrapped(self, text: &[(char, Style)], column: usize) -> String {
        let room = match self.width {
            Some(w) if w >= column + NARROW => w - column,
            _ => usize::MAX,
        };
        let mut lines = Vec::new();
        let mut rest = text;
        while rest.len() > room {
            // Un mot plus long que la ligne n'est pas coupé : il se copie.
            let cut = rest[..=room]
                .iter()
                .rposition(|c| c.0 == ' ')
                .filter(|i| *i > 0)
                .or_else(|| rest.iter().position(|c| c.0 == ' ').filter(|i| *i > 0));
            let Some(cut) = cut else { break };
            lines.push(self.spans(&rest[..cut]));
            rest = &rest[cut + 1..];
        }
        lines.push(self.spans(rest));
        lines.join(&format!("\n{}", " ".repeat(column)))
    }

    /// Lignes plus courtes, pour un texte suivi.
    pub(crate) fn for_prose(self) -> Screen {
        let width = self.width.map(|w| w.min(100));
        Screen { width, ..self }
    }
}

/// Retire les couleurs et neutralise les autres caractères de contrôle.
pub(crate) fn plain(s: &str) -> String {
    crate::logs::clean(s, false)
}

fn local(ms: u64) -> Zoned {
    let at = Timestamp::from_millisecond(ms.try_into().unwrap_or(i64::MAX));
    at.unwrap_or_default().to_zoned(TimeZone::system())
}

/// Date et heure de cette machine.
pub(crate) fn date(ms: u64) -> String {
    local(ms).strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// Date en secondes, à la minute, dite d'après aujourd'hui : `demain 03:00`.
pub(crate) fn proche(s: i64, t0: i64) -> String {
    let au = |s: i64| local(u64::try_from(s).unwrap_or(0).saturating_mul(1000));
    let (d, t0) = (au(s), au(t0));
    let jours = (d.date() - t0.date()).get_days();
    let jour = match jours {
        -1 => "hier".to_owned(),
        0 => "aujourd'hui".to_owned(),
        1 => "demain".to_owned(),
        _ => d.strftime("%Y-%m-%d").to_string(),
    };
    format!("{jour} {}", d.strftime("%H:%M"))
}

/// Jour et minute, d'une heure en secondes.
pub fn jour(secs: u64) -> String {
    let t = local(secs.saturating_mul(1000));
    t.strftime("%Y-%m-%d à %H:%M").to_string()
}

/// Le même moment, vu de `now` : `03:00`, `hier 03:00`, ou la date.
pub(crate) fn moment(secs: u64, now: &Zoned) -> String {
    let t = local(secs.saturating_mul(1000));
    let heure = t.strftime("%H:%M").to_string();
    match now.date().yesterday() {
        _ if t.date() == now.date() => heure,
        Ok(h) if t.date() == h => format!("hier {heure}"),
        _ => format!("le {}", jour(secs)),
    }
}

/// Décalage de l'heure affichée, par exemple `UTC+01:00`.
pub(crate) fn zone() -> String {
    Zoned::now().strftime("UTC%:z").to_string()
}

fn time(ms: u64) -> String {
    local(ms).strftime("%H:%M:%S").to_string()
}

fn day(ms: u64) -> String {
    const DAYS: [&str; 7] = [
        "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi", "dimanche",
    ];
    const MONTHS: [&str; 12] = [
        "janvier",
        "février",
        "mars",
        "avril",
        "mai",
        "juin",
        "juillet",
        "août",
        "septembre",
        "octobre",
        "novembre",
        "décembre",
    ];
    let d = local(ms);
    let name = DAYS[d.weekday().to_monday_zero_offset() as usize];
    let first = if d.day() == 1 { "er" } else { "" };
    let month = MONTHS[d.month() as usize - 1];
    format!("{name} {}{first} {month} {}", d.day(), d.year())
}

/// Met en avant le sujet, le code d'erreur et les commandes à taper.
fn message(level: Level, text: &str) -> Vec<(char, Style)> {
    let base = if level == Level::Detail { DIM } else { "" };
    let mut out: Vec<(char, Style)> = text.chars().map(|c| (c, base)).collect();
    // `from` et `to` sont des positions dans le texte, en octets.
    let mut set = |from: usize, to: usize, s: Style| {
        let start = text[..from].chars().count();
        let len = text[from..to].chars().count();
        out[start..start + len].iter_mut().for_each(|c| c.1 = s);
    };
    if level != Level::Detail
        && let Some(end) = text.find(" : ")
        && !text[..end].contains('`')
    {
        set(0, end, BOLD);
    }
    if let Some(from) = text.rfind(" (")
        && text.ends_with(')')
        && !text[from..].contains('`')
    {
        set(from + 1, text.len(), DIM);
    }
    if let Some(from) = text.find("error[")
        && let Some(len) = text[from..].find(']')
    {
        set(from, from + len + 1, style(level));
    }
    let ticks: Vec<usize> = text.match_indices('`').map(|(i, _)| i).collect();
    for pair in ticks.chunks_exact(2) {
        set(pair[0] + 1, pair[1], COMMAND);
    }
    out
}

/// Message et dernières lignes d'une instance arrêtée, qui le suivent.
#[derive(Debug)]
struct Block<'a> {
    head: &'a Entry,
    tail: Vec<&'a str>,
}

/// Début d'une ligne citée par le démon sous un message.
const QUOTE: &str = "  | ";

/// Ce qui rend deux messages identiques : tout, sauf le numéro d'une instance
/// et l'attente avant un nouvel essai. Un code de sortie ou de réponse compte.
fn shape(text: &str) -> String {
    let words = text.split(' ').collect::<Vec<_>>();
    let mut out = Vec::with_capacity(words.len());
    for (i, w) in words.iter().enumerate() {
        let wait = i > 0 && words[i - 1] == "dans" && w.bytes().all(|b| b.is_ascii_digit());
        out.push(if wait { String::new() } else { unnumbered(w) });
    }
    out.join(" ")
}

/// Retire `N` de chaque `<nom>-<8 hex>-<8 hex>-<N>`.
fn unnumbered(word: &str) -> String {
    let hex = |s: &str| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let parts: Vec<&str> = word.split('-').collect();
    let mut out = Vec::with_capacity(parts.len());
    for (i, p) in parts.iter().enumerate() {
        let number = i >= 3 && hex(parts[i - 1]) && hex(parts[i - 2]);
        out.push(match number {
            true => p.trim_start_matches(|c: char| c.is_ascii_digit()),
            false => p,
        });
    }
    out.join("-")
}

type Key = (Level, String, Vec<String>);

impl Block<'_> {
    fn key(&self) -> Key {
        let tail = self.tail.iter().map(|t| shape(t)).collect();
        (self.head.level, shape(&self.head.text), tail)
    }
}

/// Affiche le journal de Ruche au fil de sa lecture.
#[derive(Debug)]
pub(crate) struct Journal {
    screen: Screen,
    day: String,
    /// Dernier message montré, et combien de fois il s'est suivi.
    last: Option<(Key, usize)>,
}

impl Journal {
    pub(crate) fn new(screen: Screen) -> Journal {
        Journal {
            screen,
            day: String::new(),
            last: None,
        }
    }

    /// Texte de ces messages, qui suivent ceux de l'appel précédent.
    pub(crate) fn render(&mut self, entries: &[Entry]) -> String {
        if !self.screen.pretty {
            return entries.iter().map(raw).collect();
        }
        let mut out = String::new();
        let mut blocks: Vec<Block> = Vec::new();
        for e in entries {
            match (e.text.strip_prefix(QUOTE), blocks.last_mut()) {
                (Some(l), Some(b)) => b.tail.push(l),
                // Son message a été montré à l'appel précédent.
                (Some(l), None) if self.last.is_some() => out.push_str(&self.quote(l)),
                _ => blocks.push(Block {
                    head: e,
                    tail: vec![],
                }),
            }
        }
        for same in blocks.chunk_by(|a, b| a.key() == b.key()) {
            self.group(same, &mut out);
        }
        out
    }

    fn quote(&self, l: &str) -> String {
        let l = self.screen.paint(DIM, &format!("│ {}", plain(l)));
        format!("{}{l}\n", " ".repeat(COLUMN))
    }

    /// Messages identiques à la suite : le dernier en entier, car il porte
    /// l'attente à jour, et depuis quand il se répète.
    fn group(&mut self, same: &[Block], out: &mut String) {
        let (first, b) = (&same[0], &same[same.len() - 1]);
        let s = self.screen;
        let today = day(b.head.at_ms);
        if self.day != today {
            let gap = if self.day.is_empty() { "" } else { "\n" };
            out.push_str(&format!("{gap}{}\n", s.paint(BOLD, &format!("── {today}"))));
            self.day = today;
        }
        let at = s.paint(DIM, &time(b.head.at_ms));
        let key = b.key();
        if let Some((k, n)) = &mut self.last
            && *k == key
        {
            *n += same.len();
            let again = s.paint(DIM, &format!("↻ même message, {n} fois de suite"));
            out.push_str(&format!("{at}  {:6}  {again}\n", ""));
            return;
        }
        let level = b.head.level;
        for (i, l) in b.head.text.lines().enumerate() {
            match i {
                0 => out.push_str(&format!("{at}  {}  ", s.paint(style(level), label(level)))),
                _ => out.push_str(&" ".repeat(COLUMN)),
            }
            out.push_str(&s.wrapped(&message(level, &plain(l)), COLUMN));
            out.push('\n');
        }
        for l in &b.tail {
            out.push_str(&self.quote(l));
        }
        if same.len() > 1 {
            let from = match day(first.head.at_ms) == self.day {
                true => time(first.head.at_ms),
                false => date(first.head.at_ms),
            };
            let text = format!("↻ {} fois de suite depuis {from}", same.len());
            let text = s.paint(DIM, &text);
            out.push_str(&format!("{}{text}\n", " ".repeat(COLUMN)));
        }
        self.last = Some((key, same.len()));
    }
}

/// Un message par ligne, daté et sans mise en forme.
fn raw(e: &Entry) -> String {
    let head = format!("{}  {:<13}", date(e.at_ms), e.level.as_str());
    let mut out = String::new();
    // La suite d'un message sur plusieurs lignes ne passe pas pour un autre.
    for (i, l) in e.text.lines().enumerate() {
        let head = match i {
            0 => head.clone(),
            _ => " ".repeat(head.len()),
        };
        out.push_str(&format!("{head}  {l}\n"));
    }
    out
}

/// Niveau annoncé par une ligne d'application, et sa place.
fn announced(line: &str) -> Option<(usize, usize, Level)> {
    let mut start = None;
    let ends = line.char_indices().chain([(line.len(), ' ')]);
    for (i, c) in ends.take(160) {
        if c.is_ascii_alphabetic() {
            start.get_or_insert(i);
            continue;
        }
        let Some(from) = start.take() else { continue };
        let word = &line[from..i];
        let level = match word.to_ascii_uppercase().as_str() {
            "ERROR" | "ERR" | "FATAL" | "PANIC" | "CRITICAL" | "ERREUR" => Level::Error,
            "WARN" | "WARNING" => Level::Warning,
            "INFO" | "NOTICE" | "LOG" => Level::Info,
            "DEBUG" | "TRACE" => Level::Detail,
            _ => continue,
        };
        // En minuscules, ce peut être un mot de la phrase.
        let field = line[..from].trim_end_matches(['"', ' ', ':', '=']);
        let sure = word.bytes().all(|b| b.is_ascii_uppercase())
            || matches!(c, ':' | ']')
            || ["level", "lvl", "severity"]
                .iter()
                .any(|f| field.ends_with(f));
        if sure {
            return Some((from, i, level));
        }
    }
    None
}

/// Longueur de la date qui ouvre une ligne d'application.
fn dated(line: &str) -> usize {
    let len = line
        .find(|c: char| !c.is_ascii_digit() && !"-:.,/+TZ[] ".contains(c))
        .unwrap_or(line.len());
    let head = line[..len].trim_end_matches(['[', ' ', 'T']);
    let digits = head.bytes().filter(u8::is_ascii_digit).count();
    match digits >= 6 && head.contains(':') {
        true => head.len(),
        false => 0,
    }
}

/// Ligne d'une application : son texte ne change pas, seuls la date et le
/// niveau qu'elle annonce sont mis en couleur. Ses propres couleurs priment.
pub(crate) fn service_line(s: Screen, line: &str) -> String {
    if !s.pretty {
        return line.to_owned();
    }
    if !s.color {
        return plain(line);
    }
    if line.contains("\x1b[") {
        return crate::logs::clean(line, true);
    }
    let line = plain(line);
    let found = announced(&line);
    if let Some((_, _, Level::Detail)) = found {
        return s.paint(DIM, &line);
    }
    let date = dated(&line);
    let mut out = String::new();
    if date > 0 {
        out.push_str(&s.paint(DIM, &line[..date]));
    }
    match found {
        Some((from, to, level)) if from >= date => {
            out.push_str(&line[date..from]);
            out.push_str(&s.paint(style(level), &line[from..to]));
            out.push_str(&line[to..]);
        }
        _ => out.push_str(&line[date..]),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_read_with_or_without_the_hour() {
        let jour = lire_date("2026-12-20").unwrap();
        assert_eq!(lire_date("2026-12-20 14:30").unwrap(), jour + 52_200);
        for faux in ["hier", "20/12/2026", "1900-01-01", ""] {
            assert!(
                lire_date(faux).unwrap_err().contains("2026-12-20"),
                "{faux}"
            );
        }
    }

    const PLAIN: Screen = Screen {
        pretty: true,
        color: false,
        width: None,
    };
    const COLOR: Screen = Screen {
        color: true,
        ..PLAIN
    };

    fn at(s: u64, level: Level, text: &str) -> Entry {
        Entry {
            // Midi UTC : le même jour dans presque tous les fuseaux.
            at_ms: (43_200 + s) * 1000,
            level,
            text: text.into(),
        }
    }

    fn show(s: Screen, e: &[Entry]) -> String {
        Journal::new(s).render(e)
    }

    #[test]
    fn a_pipe_gets_one_plain_line_per_message() {
        let pipe = Screen {
            pretty: false,
            ..PLAIN
        };
        let e = at(0, Level::Error, "un\x1b[2J\ndeux");
        let d = date(e.at_ms);
        assert_eq!(
            show(pipe, &[e.clone(), e]),
            format!(
                "{d}  erreur         un\x1b[2J\n{:36}deux\n{d}  erreur         un\x1b[2J\n{:36}deux\n",
                "", ""
            )
        );
        assert_eq!(service_line(pipe, "\x1b[2Jx"), "\x1b[2Jx");
    }

    #[test]
    fn repeats_are_grouped_but_differences_are_kept() {
        let failed = |n: u64| {
            let t = format!("a/x : création de db-b7d71d19-b4cb50dc-{n} en échec");
            at(n, Level::Error, &t)
        };
        let out = show(PLAIN, &[failed(0), failed(1), failed(2)]);
        assert!(!out.contains("dc-0") && out.contains("dc-2"), "{out}");
        let from = time(failed(0).at_ms);
        assert!(
            out.contains(&format!("↻ 3 fois de suite depuis {from}")),
            "{out}"
        );
        let wait = |n| at(n, Level::Error, &format!("x (nouvel essai dans {n} s)"));
        assert!(show(PLAIN, &[wait(60), wait(120)]).contains("↻ 2 fois"));

        let code = |n| at(n, Level::Warning, &format!("instance terminée, code {n}"));
        assert!(!show(PLAIN, &[code(1), code(137)]).contains('↻'));
        let mut quoted = vec![code(1), at(1, Level::Warning, "  | panne")];
        quoted.extend(quoted.clone());
        let out = show(PLAIN, &quoted);
        assert_eq!(out.matches("│ panne").count(), 1, "{out}");
        quoted[3].text = "  | autre".into();
        assert!(!show(PLAIN, &quoted).contains('↻'));
    }

    #[test]
    fn following_continues_the_previous_messages() {
        let mut j = Journal::new(PLAIN);
        let e = at(0, Level::Warning, "sonde de web en échec");
        assert!(j.render(std::slice::from_ref(&e)).contains("── "));
        let again = j.render(std::slice::from_ref(&e));
        assert!(again.contains("↻ même message, 2 fois"), "{again}");
        assert_eq!(again.lines().count(), 1, "{again}");
        let quote = j.render(&[at(1, Level::Warning, "  | fin")]);
        assert_eq!(quote, format!("{:18}│ fin\n", ""));
    }

    #[test]
    fn long_messages_wrap_under_themselves() {
        let s = Screen {
            width: Some(60),
            ..COLOR
        };
        let long = "/un/chemin/bien/plus/long/que/la/largeur/qui/reste/sur/la/ligne";
        let text = format!("a/b/web : lancez `ruche unlock` pour lire les secrets {long} fin");
        let out = plain(&show(s, &[at(0, Level::Error, &text)]).replace('\n', "\t"));
        let lines: Vec<&str> = out.trim_end().split('\t').skip(1).collect();
        assert!(lines.len() > 2, "{out}");
        for l in &lines[1..] {
            assert!(l.starts_with(&" ".repeat(COLUMN)), "{l}");
        }
        for l in lines.iter().filter(|l| !l.contains(long)) {
            assert!(l.chars().count() <= 60, "{l}");
        }
        let joined: Vec<&str> = lines.iter().map(|l| l[COLUMN..].trim_end()).collect();
        assert_eq!(joined.join(" "), text);
    }

    #[test]
    fn what_matters_stands_out() {
        let text = "a/web : error[R0405]: secret absent (lancez `ruche unlock`)";
        let out = show(COLOR, &[at(0, Level::Error, text)]);
        for want in [
            "\x1b[1;31mERREUR\x1b[0m",
            "\x1b[1ma/web\x1b[0m",
            "\x1b[1;31merror[R0405]\x1b[0m",
            "\x1b[4;36mruche unlock\x1b[0m",
        ] {
            assert!(out.contains(want), "{out:?}");
        }
        // Un message ne peut ni effacer l'écran ni choisir ses couleurs.
        let out = show(COLOR, &[at(0, Level::Info, "é\x1b[2J\x1b[31mx")]);
        assert!(out.contains("é·[2Jx"), "{out:?}");
        let e = [at(0, Level::Error, text), at(1, Level::Detail, "x")];
        assert!(!show(PLAIN, &e).contains('\x1b'));
    }

    #[test]
    fn a_near_date_is_told_from_today() {
        let t0 = 1_800_000_000 / 86_400 * 86_400 + 43_200;
        let (j, h) = (86_400, |s: &str| s.split(' ').next().unwrap().to_owned());
        let dits = [-1, 0, 1].map(|n| h(&proche(t0 + n * j, t0)));
        assert_eq!(dits, ["hier", "aujourd'hui", "demain"]);
        assert_eq!(h(&proche(t0 + 2 * j, t0)).len(), 10);
    }

    #[test]
    fn days_are_in_french() {
        let ms = |y, m, d| {
            let t = jiff::civil::date(y, m, d).at(12, 0, 0, 0);
            let t = t.to_zoned(TimeZone::system()).unwrap();
            t.timestamp().as_millisecond() as u64
        };
        assert_eq!(day(ms(2026, 12, 27)), "dimanche 27 décembre 2026");
        assert_eq!(day(ms(2027, 2, 1)), "lundi 1er février 2027");
    }

    #[test]
    fn services_keep_their_text() {
        let line = |l: &str| service_line(COLOR, l);
        assert_eq!(
            line("2026-12-27 10:16:46.123 UTC [1] ERROR:  base absente"),
            "\x1b[2m2026-12-27 10:16:46.123\x1b[0m UTC [1] \x1b[1;31mERROR\x1b[0m:  base absente"
        );
        assert_eq!(
            line("{\"level\":\"warn\",\"m\":\"é\"}"),
            "{\"level\":\"\x1b[1;33mwarn\x1b[0m\",\"m\":\"é\"}"
        );
        assert_eq!(line("[x] info: prêt"), "[x] \x1b[32minfo\x1b[0m: prêt");
        assert_eq!(line("DEBUG x"), "\x1b[2mDEBUG x\x1b[0m");
        for same in ["", "no error found", "10.0.0.1 - GET /", "\x1b[31mà\x1b[0m"] {
            assert_eq!(plain(&line(same)), plain(same));
        }
        assert_eq!(line("no error found"), "no error found");
        for l in ["2026-12-27T10:16:46Z é", "12:00:00", "[ERROR]", "é ERROR"] {
            assert_eq!(plain(&line(l)), l);
        }
    }
}
