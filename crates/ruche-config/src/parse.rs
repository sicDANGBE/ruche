use std::path::Path;

use toml_edit::{Document, Item, Table, Value};

use crate::diag::{Diagnostic, SourceMap};

/// Versions d'API connues de ce binaire.
pub const SUPPORTED_APIS: &[&str] = &["ruche/v1"];

/// Niveaux de tables imbriquées permis (`[a]` = 1, `[a.b]` = 2), sauf sous
/// [`DEEPER`].
pub const MAX_DEPTH: usize = 2;

/// Un fichier par conteneur permettrait d'envoyer une moitié de pod :
/// `[containers.cache.env]` reste donc dans celui du service. Deux niveaux de plus : cette table, et
/// `NOM = { secret = "…" }`.
const DEEPER: &str = "containers";

/// Un fichier TOML syntaxiquement valide, de profondeur permise, avec `api`
/// et `kind` présents.
#[derive(Debug)]
pub struct RawDocument {
    map: SourceMap,
    doc: Document<String>,
    api: String,
    kind: String,
}

impl RawDocument {
    /// Valeur du champ `api`.
    pub fn api(&self) -> &str {
        &self.api
    }

    /// Valeur du champ `kind`.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// Le document TOML, avec les positions.
    pub fn doc(&self) -> &Document<String> {
        &self.doc
    }

    /// Le texte source.
    pub fn source(&self) -> &SourceMap {
        &self.map
    }
}

/// Lit un fichier d'objet : syntaxe, profondeur, `api` et `kind`.
/// Renvoie tous les diagnostics trouvés, pas seulement le premier.
pub fn parse_document(path: &Path, source: &str) -> Result<RawDocument, Vec<Diagnostic>> {
    let map = SourceMap::new(path, source);
    let doc = match Document::parse(map.text().to_owned()) {
        Ok(d) => d,
        Err(e) => {
            let span = e.span().unwrap_or(0..0);
            let detail = e.message().trim().to_owned();
            return Err(vec![
                Diagnostic::error("R0100", "syntaxe TOML invalide")
                    .at(&map, span)
                    .label(detail)
                    .help(
                        "vérifiez les guillemets, les `=` et les crochets autour de cette position",
                    ),
            ]);
        }
    };

    let mut diags = Vec::new();
    check_table(&map, doc.as_table(), 0, MAX_DEPTH, &mut diags);

    let api = required_str(
        &map,
        doc.as_table(),
        "api",
        "R0101",
        "api = \"ruche/v1\"",
        &mut diags,
    );
    if let Some((api, span)) = &api
        && !SUPPORTED_APIS.contains(&api.as_str())
    {
        diags.push(
            Diagnostic::error("R0103", format!("version d'API inconnue `{api}`"))
                .at(&map, span.clone())
                .label("version non prise en charge")
                .help(format!("versions connues : {}", SUPPORTED_APIS.join(", "))),
        );
    }
    let kind = required_str(
        &map,
        doc.as_table(),
        "kind",
        "R0105",
        "kind = \"service\"",
        &mut diags,
    );

    match (api, kind) {
        (Some((api, _)), Some((kind, _))) if diags.is_empty() => Ok(RawDocument {
            map,
            doc,
            api,
            kind,
        }),
        _ => Err(diags),
    }
}

fn required_str(
    map: &SourceMap,
    table: &Table,
    key: &str,
    code: &'static str,
    example: &str,
    diags: &mut Vec<Diagnostic>,
) -> Option<(String, std::ops::Range<usize>)> {
    match table.get(key) {
        None => {
            diags.push(
                Diagnostic::error(code, format!("champ `{key}` manquant"))
                    .at(map, 0..0)
                    .label("attendu en tête de fichier")
                    .help(format!("ajoutez `{example}` en première ligne")),
            );
            None
        }
        Some(item) => match item.as_str() {
            Some(s) => Some((s.to_owned(), item.span().unwrap_or(0..0))),
            None => {
                diags.push(
                    Diagnostic::error(code, format!("le champ `{key}` doit être une chaîne"))
                        .at(map, item.span().unwrap_or(0..0))
                        .help(format!("par exemple `{example}`")),
                );
                None
            }
        },
    }
}

fn too_deep(map: &SourceMap, span: std::ops::Range<usize>, name: &str) -> Diagnostic {
    Diagnostic::error("R0102", format!("imbrication trop profonde dans `{name}`"))
        .at(map, span)
        .label(format!("plus de {MAX_DEPTH} niveaux de tables"))
        .help("un fichier par objet, deux niveaux au plus : déplacez ce bloc dans un objet séparé ou aplatissez-le")
}

fn check_table(
    map: &SourceMap,
    table: &Table,
    depth: usize,
    max: usize,
    diags: &mut Vec<Diagnostic>,
) {
    for (key, item) in table.iter() {
        let max = max + 2 * usize::from(depth == 0 && key == DEEPER);
        let span = table
            .key(key)
            .and_then(|k| k.span())
            .or_else(|| item.span())
            .unwrap_or(0..0);
        check_item(map, key, item, span, (depth, max), diags);
    }
}

fn check_item(
    map: &SourceMap,
    name: &str,
    item: &Item,
    span: std::ops::Range<usize>,
    (depth, max): (usize, usize),
    diags: &mut Vec<Diagnostic>,
) {
    match item {
        Item::Table(t) => {
            if depth + 1 > max {
                let span = t.span().unwrap_or(span);
                diags.push(too_deep(map, span, name));
            } else {
                check_table(map, t, depth + 1, max, diags);
            }
        }
        Item::ArrayOfTables(a) => {
            for t in a.iter() {
                if depth + 1 > max {
                    diags.push(too_deep(map, t.span().unwrap_or(span.clone()), name));
                    break;
                }
                check_table(map, t, depth + 1, max, diags);
            }
        }
        Item::Value(v) => check_value(map, name, v, span, (depth, max), diags),
        Item::None => {}
    }
}

fn check_value(
    map: &SourceMap,
    name: &str,
    value: &Value,
    span: std::ops::Range<usize>,
    (depth, max): (usize, usize),
    diags: &mut Vec<Diagnostic>,
) {
    match value {
        Value::InlineTable(t) => {
            if depth + 1 > max {
                diags.push(too_deep(map, value.span().unwrap_or(span), name));
                return;
            }
            for (k, v) in t.iter() {
                let s = t.key(k).and_then(|k| k.span()).unwrap_or(span.clone());
                check_value(map, k, v, s, (depth + 1, max), diags);
            }
        }
        Value::Array(a) => {
            for v in a.iter() {
                check_value(
                    map,
                    name,
                    v,
                    v.span().unwrap_or(span.clone()),
                    (depth, max),
                    diags,
                );
            }
        }
        _ => {}
    }
}
