//! `ruche explain` : les types d'objets et leurs champs, tirés du binaire.

use std::io::Write;
use std::process::ExitCode;

use ruche_config::SUPPORTED_APIS;
use ruche_config::schema::{
    self, Field, Found, NOTIONS, Need, NotFound, Notion, RESOURCES, Resource, Type,
};

use crate::fail;
use crate::rendu::{BOLD, COMMAND, Couleur, DIM, Screen, Style};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn run(subject: Option<&str>, all: bool, example: bool) -> ExitCode {
    let screen = Screen::new(Couleur::Auto).for_prose();
    let Some(asked) = subject else {
        return print(&list(screen));
    };
    let found = schema::find(asked).or_else(|e| {
        let path = schema::from_kube(asked).ok_or(e)?;
        eprintln!("Mot de Kubernetes : `{asked}` correspond à `{path}` dans Ruche.\n");
        schema::find(path)
    });
    match (found, example) {
        (Err(e), _) => unknown(&e),
        (Ok(Found::Resource(r)), true) => print(r.example),
        (Ok(Found::Field(r, chain)), true) => print(&snippet(r, &chain)),
        (Ok(Found::Notion(n)), true) => fail(format!(
            "`{}` ne s'écrit pas dans un fichier : Ruche le crée lui-même",
            n.name
        )),
        (Ok(Found::Resource(r)), false) => print(&resource(screen, r, all)),
        (Ok(Found::Field(r, chain)), false) => print(&one_field(screen, r, &chain, all)),
        (Ok(Found::Notion(n)), false) => print(&notion(screen, n)),
    }
}

fn print(text: &str) -> ExitCode {
    match std::io::stdout().write_all(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        // Sortie fermée (`| head`).
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

fn unknown(e: &NotFound) -> ExitCode {
    let word = crate::debug::printable(&e.word);
    let code = match e.within.as_str() {
        "" => fail(format!("type d'objet inconnu `{word}`")),
        w => fail(format!(
            "champ inconnu `{word}` dans `{}`",
            crate::debug::printable(w)
        )),
    };
    let help = match e.closest() {
        Some(c) => format!("vouliez-vous dire `{c}` ?"),
        None if e.known.is_empty() => "ce champ n'en contient pas d'autre".to_owned(),
        None => format!("connus : {}", e.known.join(", ")),
    };
    eprintln!("   = aide : {help}");
    code
}

/// Met en forme un texte de [`schema`] : `code`, **gras**, et liens dont
/// l'adresse est rendue à part.
fn markup(text: &str, base: Style) -> (Vec<(char, Style)>, Vec<&str>) {
    let (mut out, mut links) = (Vec::new(), Vec::new());
    let mut rest = text;
    let mut push = |s: &str, style: Style| out.extend(s.chars().map(|c| (c, style)));
    while let Some(c) = rest.chars().next() {
        let between = |open: &str, close: &str| {
            let inner = rest.strip_prefix(open)?;
            let end = inner.find(close)?;
            Some((&inner[..end], &inner[end + close.len()..]))
        };
        if let Some((code, after)) = between("`", "`") {
            push("`", base);
            push(code, COMMAND);
            push("`", base);
            rest = after;
        } else if let Some((bold, after)) = between("**", "**") {
            push(bold, BOLD);
            rest = after;
        } else if let Some((label, after)) = between("[", "](")
            && let Some((url, after)) = after.split_once(')')
        {
            push(label, base);
            links.push(url);
            rest = after;
        } else {
            push(c.encode_utf8(&mut [0; 4]), base);
            rest = &rest[c.len_utf8()..];
        }
    }
    (out, links)
}

/// Page en cours d'écriture.
struct Page {
    screen: Screen,
    text: String,
    /// Guides cités, donnés à la fin.
    links: Vec<&'static str>,
}

impl Page {
    fn new(screen: Screen) -> Page {
        Page {
            screen,
            text: String::new(),
            links: Vec::new(),
        }
    }

    fn line(&mut self, s: &str) {
        self.text.push_str(s);
        self.text.push('\n');
    }

    fn title(&mut self, s: &str) {
        let s = self.screen.paint(BOLD, s);
        self.line(&format!("\n{s}"));
    }

    /// Paragraphe, en retrait de `indent` colonnes.
    fn prose(&mut self, text: &'static str, indent: usize) {
        let (chars, links) = markup(text, "");
        for l in links {
            if !self.links.contains(&l) {
                self.links.push(l);
            }
        }
        let text = self.screen.wrapped(&chars, indent);
        self.line(&format!("{}{text}", " ".repeat(indent)));
    }

    /// `nom   texte`, le texte aligné sur `column`.
    fn entry(&mut self, name: &str, text: &str, column: usize) {
        let (chars, _) = markup(text, "");
        let name = self.screen.paint(BOLD, &format!("{name:<0$}", column - 4));
        let text = self.screen.wrapped(&chars, column);
        self.line(&format!("  {name}  {text}"));
    }

    fn fields(&mut self, fields: &[&'static Field], indent: usize, all: bool) {
        for f in fields {
            let name = match f.ty {
                Type::Table => format!("[{}]", f.name),
                _ => f.name.to_owned(),
            };
            let name = self.screen.paint(BOLD, &name);
            let (form, _) = markup(&form(f), DIM);
            let form: String = form.iter().map(|c| c.0).collect();
            let form = self.screen.paint(DIM, &form);
            self.line(&format!("{}{name}  {form}", " ".repeat(indent)));
            self.prose(f.help, indent + 4);
            self.values(f, indent + 4);
            if all {
                self.fields(&f.fields.iter().collect::<Vec<_>>(), indent + 4, all);
            }
        }
    }

    fn values(&mut self, f: &Field, indent: usize) {
        // Leur nom dit tout.
        if f.values.iter().all(|(_, meaning)| meaning.is_empty()) {
            let noms: Vec<&str> = f.values.iter().map(|(v, _)| *v).collect();
            if !noms.is_empty() {
                let (chars, _) = markup(&format!("Au choix : {}.", noms.join(", ")), "");
                let text = self.screen.wrapped(&chars, indent);
                self.line(&format!("{}{text}", " ".repeat(indent)));
            }
            return;
        }
        for (v, meaning) in f.values {
            let (chars, _) = markup(meaning, "");
            let text = self.screen.wrapped(&chars, indent + 2);
            let v = self.screen.paint(COMMAND, v);
            self.line(&format!("{}{v} : {text}", " ".repeat(indent)));
        }
    }

    fn notes(&mut self, notes: &[&'static str]) {
        for n in notes {
            self.line("");
            self.prose(n, 0);
        }
    }

    fn end(mut self) -> String {
        if !self.links.is_empty() {
            self.title("Guides");
            for l in std::mem::take(&mut self.links) {
                self.line(&format!(
                    "  https://github.com/sicDANGBE/ruche/blob/v{VERSION}/docs/{l}"
                ));
            }
        }
        self.text
    }
}

/// `durée, "10s" par défaut`
fn form(f: &Field) -> String {
    let need = match f.need {
        Need::Required => "obligatoire".to_owned(),
        Need::Default(d) => format!("{d} par défaut"),
        Need::Optional => "non obligatoire".to_owned(),
        Need::Depends(d) => d.to_owned(),
    };
    format!("{}, {need}", f.ty.label())
}

fn list(screen: Screen) -> String {
    const COLUMN: usize = 13;
    let mut p = Page::new(screen);
    let kube = |k: &[&str]| match k {
        [] => String::new(),
        k => format!(" ({})", k.join(", ")),
    };
    p.line(&screen.paint(
        BOLD,
        &format!(
            "Objets de Ruche {VERSION}, format {}",
            SUPPORTED_APIS.join(", ")
        ),
    ));
    p.line("Entre parenthèses, leur équivalent dans Kubernetes.");
    p.title("À écrire dans un fichier, puis `ruche apply -f`");
    for r in &RESOURCES {
        let text = format!("{}{}", r.summary, kube(r.kube));
        p.entry(r.kind.as_str(), &text, COLUMN);
    }
    p.title("Créés par Ruche");
    for n in &NOTIONS {
        p.entry(n.name, &format!("{}{}", n.summary, kube(n.kube)), COLUMN);
    }
    p.title("Suite");
    for (c, what) in [
        ("ruche explain service", "un type et ses champs"),
        ("ruche explain service.probe", "une section ou un champ"),
        ("ruche explain service --exemple", "un fichier de départ"),
        ("ruche get service", "les services qui existent"),
    ] {
        p.entry(c, what, 37);
    }
    p.end()
}

fn heading(p: &mut Page, name: &str, summary: &str) {
    let name = p.screen.paint(BOLD, name);
    p.line(&name);
    p.line(summary);
}

fn resource(screen: Screen, r: &'static Resource, all: bool) -> String {
    let mut p = Page::new(screen);
    heading(&mut p, r.kind.as_str(), r.summary);
    p.line("");
    p.entry("Vit dans", r.place, 16);
    if !r.kube.is_empty() {
        p.entry("Kubernetes", &r.kube.join(", "), 16);
    }
    p.entry("Lister", &format!("`ruche get {}`", r.kind), 16);
    p.entry(
        "Exemple",
        &format!("`ruche explain {} --exemple`", r.kind),
        16,
    );
    p.notes(r.notes);
    p.title("Champs");
    p.fields(&r.all_fields().collect::<Vec<_>>(), 2, all);
    if !all && let Some(s) = r.fields.iter().find(|f| f.ty == Type::Table) {
        p.line(&format!(
            "\nDétail d'une section : `ruche explain {}.{}`, ou `--tout` pour toutes.",
            r.kind, s.name
        ));
    }
    p.end()
}

fn one_field(screen: Screen, r: &'static Resource, chain: &[&'static Field], all: bool) -> String {
    let mut p = Page::new(screen);
    let Some(f) = chain.last() else {
        return String::new();
    };
    let names: Vec<&str> = chain.iter().map(|f| f.name).collect();
    let path = format!("{}.{}", r.kind, names.join("."));
    p.line(&screen.paint(BOLD, &path));
    p.prose(f.help, 0);
    p.line("");
    p.entry("Forme", &form(f), 13);
    if !f.ty.syntax().is_empty() {
        p.entry("Écriture", f.ty.syntax(), 13);
    }
    p.notes(f.notes);
    if !f.values.is_empty() {
        p.title("Valeurs");
        p.values(f, 2);
    }
    // Sous `[volumes]`, ce sont les champs d'un volume qui intéressent.
    let (title, fields) = match f.fields {
        [inner] if inner.ty == Type::Table => (
            format!("Champs de `[{}.{}]`", f.name, inner.name),
            inner.fields,
        ),
        fields => ("Champs".to_owned(), fields),
    };
    if !fields.is_empty() {
        p.title(&title);
        p.fields(&fields.iter().collect::<Vec<_>>(), 2, all);
    }
    p.title("Exemple");
    for l in snippet(r, chain).lines() {
        p.line(&format!("  {l}"));
    }
    p.end()
}

fn notion(screen: Screen, n: &'static Notion) -> String {
    let mut p = Page::new(screen);
    heading(&mut p, n.name, n.summary);
    p.line("");
    p.entry("Kubernetes", &n.kube.join(", "), 16);
    p.entry("Voir", &format!("`{}`", n.show), 16);
    p.notes(n.notes);
    p.end()
}

/// Lignes à mettre dans un fichier pour écrire ce champ.
fn snippet(r: &Resource, chain: &[&'static Field]) -> String {
    let Some((f, above)) = chain.split_last() else {
        return String::new();
    };
    if f.ty == Type::Table {
        return section(r, above, f);
    }
    // Le contenu d'une valeur s'écrit avec elle.
    if let Some((parent, above)) = above.split_last()
        && parent.ty != Type::Table
    {
        let inside = |f: &Field| format!("{} = {}", f.name, f.example);
        let value = match parent.ty {
            Type::EnvValue => format!("{{ {} }}", inside(f)),
            _ => parent.example.to_owned(),
        };
        return format!("{}{} = {value}\n", header(above), concrete(above, parent));
    }
    format!("{}{} = {}\n", header(above), concrete(above, f), f.example)
}

/// Nom à écrire à la place de `<nom>`.
fn concrete(above: &[&Field], f: &Field) -> &'static str {
    match (f.name, above.last().map(|f| f.name)) {
        ("<NOM>", Some("valeurs")) => "LANGUE",
        ("<NOM>", _) => "PORT",
        ("<nom>", Some("configs")) => "reglages",
        ("<nom>", Some("fichiers")) => "\"app.conf\"",
        ("<nom>", Some("secrets")) => "db-password",
        ("<nom>", Some("containers")) => "cache",
        ("<nom>", _) => "data",
        (n, _) => n,
    }
}

fn header(path: &[&Field]) -> String {
    let names: Vec<&str> = (0..path.len())
        .map(|i| concrete(&path[..i], path[i]))
        .collect();
    match names[..] {
        [] => String::new(),
        _ => format!("[{}]\n", names.join(".")),
    }
}

/// La section de l'exemple du type, sinon une avec tous ses champs.
fn section(r: &Resource, above: &[&'static Field], f: &'static Field) -> String {
    // `[volumes]` seule ne se rencontre pas.
    if let [inner] = f.fields
        && inner.ty == Type::Table
    {
        return section(r, &[above, &[f]].concat(), inner);
    }
    let path = [above, &[f]].concat();
    let head = header(&path);
    if let Some((_, after)) = r.example.split_once(&format!("\n{head}")) {
        let body = after.split("\n[").next().unwrap_or(after);
        return format!("{head}{}\n", body.trim_end());
    }
    let lines = f
        .fields
        .iter()
        // Celles d'un conteneur ajouté ont leur propre page.
        .filter(|g| g.ty != Type::Table)
        .map(|g| format!("{} = {}\n", concrete(&path, g), g.example));
    format!("{head}{}", lines.collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chaque chemin, sections et champs imbriqués compris.
    fn chains(r: &'static Resource) -> Vec<Vec<&'static Field>> {
        fn add(at: &[&'static Field], f: &'static Field, out: &mut Vec<Vec<&'static Field>>) {
            let path = [at, &[f]].concat();
            f.fields.iter().for_each(|g| add(&path, g, out));
            out.push(path);
        }
        let mut out = Vec::new();
        r.all_fields().for_each(|f| add(&[], f, &mut out));
        out
    }

    #[test]
    fn every_snippet_is_toml_and_names_its_field() {
        let mut empty = 0;
        for r in &RESOURCES {
            for chain in chains(r) {
                let s = snippet(r, &chain);
                let doc = ruche_config::parse_document(
                    std::path::Path::new("t.toml"),
                    &match s.starts_with("api =") {
                        true => format!("{s}kind = \"service\"\n"),
                        false if s.starts_with("kind =") => format!("{s}api = \"ruche/v1\"\n"),
                        false => format!("api = \"ruche/v1\"\nkind = \"{}\"\n{s}", r.kind),
                    },
                );
                assert!(doc.is_ok(), "{s}\n{doc:?}");
                let f = chain.last().unwrap();
                empty += usize::from(!f.is_free() && !s.contains(f.name));
            }
        }
        assert_eq!(empty, 0);
    }

    #[test]
    fn pages_show_every_field_without_markup() {
        let screen = Screen::new(Couleur::Jamais);
        for r in &RESOURCES {
            let page = resource(screen, r, true);
            for chain in chains(r) {
                let f = chain.last().unwrap();
                assert!(page.contains(f.name), "{} dans\n{page}", f.name);
                let alone = one_field(screen, r, &chain, false);
                for t in [&page, &alone] {
                    assert!(!t.contains("**") && !t.contains("]("), "{t}");
                }
            }
        }
    }

    #[test]
    fn notes_name_real_help_pages() {
        for n in &NOTIONS {
            for part in n.notes.join(" ").split("`ruche explain ").skip(1) {
                let path = part.split('`').next().unwrap();
                assert!(schema::find(path).is_ok(), "{path}");
            }
        }
    }

    #[test]
    fn guides_exist() {
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
        let screen = Screen::new(Couleur::Jamais);
        let mut seen = 0;
        for r in &RESOURCES {
            for l in resource(screen, r, true).lines() {
                if let Some((_, l)) = l.split_once("/docs/") {
                    let file = l.split('#').next().unwrap();
                    assert!(docs.join(file).is_file(), "{l}");
                    seen += 1;
                }
            }
        }
        assert!(seen > 0);
    }
}
