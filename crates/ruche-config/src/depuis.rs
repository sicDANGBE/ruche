//! `{ depuis = "app.conf" }` dans une `config` : le fichier est lu par la
//! ligne de commande, et son contenu prend la place de cette écriture.

use std::fmt::Write;
use std::path::{Component, Path, PathBuf};

use toml_edit::{Item, TableLike};

use crate::validate::CONFIG_MAX;
use crate::{Diagnostic, parse_document};

/// Remplace chaque `depuis` de `[fichiers]` par le contenu lu à côté de `path`.
/// Rend aussi les fichiers lus : dans un dossier d'objets, un réglage qui finit
/// par `.toml` n'est pas un objet.
///
/// Le texte rendu garde les mêmes lignes : les erreurs du serveur désignent
/// toujours celles du fichier d'origine.
pub fn inline_files(path: &Path, source: &str) -> Result<(String, Vec<PathBuf>), Vec<Diagnostic>> {
    inline_with(path, source, |from| du_disque(path, from))
}

/// Comme [`inline_files`], pour des fichiers qui ne sont pas sur le disque :
/// `lire` reçoit le chemin écrit dans `depuis`, relatif et sans `..`.
pub fn inline_with(
    path: &Path,
    source: &str,
    lire: impl Fn(&Path) -> Result<(PathBuf, String), String>,
) -> Result<(String, Vec<PathBuf>), Vec<Diagnostic>> {
    // Un fichier mal écrit est refusé plus loin, avec toutes ses erreurs.
    let Ok(raw) = parse_document(path, source) else {
        return Ok((source.to_owned(), vec![]));
    };
    let files = raw.doc().get("fichiers").and_then(Item::as_table_like);
    let Some(files) = files.filter(|_| raw.kind() == "config") else {
        return Ok((source.to_owned(), vec![]));
    };
    let mut out = raw.source().text().to_owned();
    let (mut found, mut used, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    for (name, item) in files.iter() {
        let Some(t) = item.as_table_like().filter(|t| t.contains_key("depuis")) else {
            continue;
        };
        let span = item.span().unwrap_or(0..0);
        let whole = item.as_inline_table().is_some();
        match depuis(t).and_then(&lire).and_then(|r| match whole {
            true => Ok(r),
            false => Err("écrivez-le sur une ligne, `{ depuis = \"…\" }`".into()),
        }) {
            Ok((file, text)) => {
                used.push(file);
                found.push((span, text));
            }
            Err(why) => errors.push(
                Diagnostic::error("R0262", format!("`{name}` ne peut pas être lu"))
                    .at(raw.source(), span)
                    .label(why)
                    .help("`depuis` désigne un fichier texte dans le dossier de ce fichier TOML, ou dans un sous-dossier"),
            ),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    // De la fin vers le début : les positions restantes ne bougent pas.
    found.sort_by_key(|(s, _)| std::cmp::Reverse(s.start));
    for (span, text) in found {
        out.replace_range(span, &quoted(&text));
    }
    Ok((out, used))
}

fn depuis(t: &dyn TableLike) -> Result<&Path, String> {
    if t.len() != 1 {
        return Err("`depuis` s'écrit seul".into());
    }
    let from = t.get("depuis").and_then(Item::as_str);
    let from = Path::new(from.ok_or("`depuis` doit être un texte")?);
    let inside = from
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !inside {
        return Err("chemin relatif attendu, sans `..`".into());
    }
    Ok(from)
}

fn du_disque(toml: &Path, from: &Path) -> Result<(PathBuf, String), String> {
    let dir = match toml.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let io = |e: std::io::Error| format!("{} : {e}", dir.join(from).display());
    let real = dir.join(from).canonicalize().map_err(io)?;
    // `apply` tourne souvent en root : un lien ne doit pas sortir du dossier.
    if !real.starts_with(dir.canonicalize().map_err(io)?) {
        return Err("ce lien sort du dossier".into());
    }
    let meta = real.metadata().map_err(io)?;
    if !meta.is_file() {
        return Err("ce n'est pas un fichier".into());
    }
    if meta.len() > CONFIG_MAX as u64 {
        return Err("plus de 256 Kio".into());
    }
    let bytes = std::fs::read(&real).map_err(io)?;
    let text = String::from_utf8(bytes).map_err(|_| "ce n'est pas du texte UTF-8")?;
    Ok((real, text))
}

/// Chaîne TOML sur une seule ligne.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
