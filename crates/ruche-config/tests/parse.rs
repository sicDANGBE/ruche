use std::path::Path;

use ruche_config::{Diagnostic, Severity, parse_document};

fn errs(src: &str) -> Vec<Diagnostic> {
    parse_document(Path::new("t.toml"), src).unwrap_err()
}

#[test]
fn accepts_minimal_document() {
    let doc = parse_document(
        Path::new("t.toml"),
        "api = \"ruche/v1\"\nkind = \"service\"\n",
    )
    .unwrap();
    assert_eq!(doc.api(), "ruche/v1");
    assert_eq!(doc.kind(), "service");
}

#[test]
fn rejects_depth_three() {
    let d = errs("[a.b.c]\nx = 1\napi = \"ruche/v1\"\n");
    let d = d.iter().find(|d| d.code == "R0102").expect("R0102 attendu");
    assert_eq!((d.line, d.column), (1, 1));
}

#[test]
fn containers_have_one_more_level() {
    let head = "api = \"ruche/v1\"\nkind = \"service\"\n";
    let parse = |t: &str| parse_document(Path::new("t.toml"), &format!("{head}{t}"));
    parse("[containers.a.env]\nx = { secret = \"b\" }\n").unwrap();
    parse("[containers.a.env]\nx = { a = { b = 1 } }\n").unwrap_err();
    parse("[autre.containers.a]\nx = 1\n").unwrap_err();
}

#[test]
fn rejects_inline_table_too_deep() {
    let d = errs("api = \"ruche/v1\"\nkind = \"service\"\n[env]\nX = { a = { b = 1 } }\n");
    assert!(d.iter().any(|d| d.code == "R0102" && d.line == 4));
}

#[test]
fn rejects_missing_api() {
    let d = errs("kind = \"service\"\n");
    assert_eq!(d[0].code, "R0101");
    assert!(d[0].help.as_deref().unwrap().contains("api = \"ruche/v1\""));
}

#[test]
fn rejects_unknown_api_version() {
    let d = errs("api = \"ruche/v9\"\nkind = \"service\"\n");
    assert_eq!(d[0].code, "R0103");
    assert_eq!((d[0].line, d[0].column), (1, 7));
    assert!(d[0].help.as_deref().unwrap().contains("ruche/v1"));
}

#[test]
fn reports_syntax_error_position() {
    let d = errs("api = \"ruche/v1\"\nkind = \n");
    assert_eq!(d[0].code, "R0100");
    assert_eq!(d[0].line, 2);
}

#[test]
fn positions_survive_bom_and_crlf() {
    let plain = errs("kind = \"service\"\napi = \"ruche/v9\"\n");
    let bom = errs("\u{feff}kind = \"service\"\r\napi = \"ruche/v9\"\r\n");
    assert_eq!(
        (plain[0].line, plain[0].column),
        (bom[0].line, bom[0].column)
    );
    assert_eq!((bom[0].line, bom[0].column), (2, 7));
}

#[test]
fn positions_count_chars_not_bytes() {
    let d = errs("kind = \"service\"\nx = { \"é\" = \"éé\" }; api = 1\n");
    // l'erreur de syntaxe (`;`) est à la colonne 19 en caractères (22 en octets)
    assert_eq!(d[0].code, "R0100");
    assert_eq!((d[0].line, d[0].column), (2, 19));
}

#[test]
fn render_matches_rustc_style() {
    let mut src = String::new();
    for i in 1..=10 {
        src.push_str(&format!("# ligne {i}\n"));
    }
    src.push_str("memroy = \"512Mi\"\n");
    let start = src.find("memroy").unwrap();
    let map = ruche_config::SourceMap::new(Path::new("services/n8n.toml"), &src);
    let d = Diagnostic::error("R0104", "champ inconnu `memroy` dans [resources]")
        .at(&map, start..start + 6)
        .label("champ inconnu")
        .help("vouliez-vous dire `memory` ?");
    assert_eq!(d.severity, Severity::Error);
    let expected = "\
error[R0104]: champ inconnu `memroy` dans [resources]
  --> services/n8n.toml:11:1
   |
11 | memroy = \"512Mi\"
   | ^^^^^^ champ inconnu
   |
   = aide : vouliez-vous dire `memory` ?
";
    assert_eq!(d.render(&map), expected);
}
