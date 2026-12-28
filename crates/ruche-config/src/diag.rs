use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Gravité d'un diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Le fichier est refusé.
    Error,
    /// Le fichier est accepté, mais quelque chose mérite l'attention.
    Warning,
}

/// Texte source d'un fichier, prêt à convertir des positions en octets
/// en (ligne, colonne). Le BOM éventuel est retiré.
#[derive(Debug, Clone)]
pub struct SourceMap {
    path: PathBuf,
    text: String,
    line_starts: Vec<usize>,
}

impl SourceMap {
    /// Prépare `source` (BOM retiré) pour le fichier `path`.
    pub fn new(path: &Path, source: &str) -> Self {
        let text = source.strip_prefix('\u{feff}').unwrap_or(source).to_owned();
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        SourceMap {
            path: path.to_owned(),
            text,
            line_starts,
        }
    }

    /// Le texte sans BOM.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Le chemin du fichier.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Ligne et colonne (à partir de 1, colonne comptée en caractères).
    pub fn line_col(&self, offset: usize) -> (u32, u32) {
        let offset = floor_char_boundary(&self.text, offset.min(self.text.len()));
        let line = self.line_starts.partition_point(|&s| s <= offset) - 1;
        let col = self.text[self.line_starts[line]..offset].chars().count();
        (to_u32(line + 1), to_u32(col + 1))
    }

    /// Texte de la ligne `line` (à partir de 1), sans fin de ligne.
    pub fn line_text(&self, line: u32) -> &str {
        let i = (line as usize).saturating_sub(1);
        let Some(&start) = self.line_starts.get(i) else {
            return "";
        };
        let end = self
            .line_starts
            .get(i + 1)
            .copied()
            .unwrap_or(self.text.len());
        self.text[start..end].trim_end_matches(['\n', '\r'])
    }
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Un message d'erreur ou d'avertissement placé dans un fichier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Code stable, par exemple `R0104`.
    pub code: &'static str,
    /// Gravité.
    pub severity: Severity,
    /// Phrase principale.
    pub message: String,
    /// Fichier concerné.
    pub file: PathBuf,
    /// Ligne (à partir de 1), 0 si inconnue.
    pub line: u32,
    /// Colonne en caractères (à partir de 1), 0 si inconnue.
    pub column: u32,
    /// Longueur soulignée, en caractères.
    pub span_len: u32,
    /// Texte placé sous le soulignement.
    pub label: Option<String>,
    /// Correction proposée.
    pub help: Option<String>,
}

impl Diagnostic {
    fn new(severity: Severity, code: &'static str, message: impl Into<String>) -> Self {
        Diagnostic {
            code,
            severity,
            message: message.into(),
            file: PathBuf::new(),
            line: 0,
            column: 0,
            span_len: 0,
            label: None,
            help: None,
        }
    }

    /// Nouvelle erreur.
    pub fn error(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, code, message)
    }

    /// Nouvel avertissement.
    pub fn warning(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, code, message)
    }

    /// Place le diagnostic sur la plage d'octets `span` de `map`.
    pub fn at(mut self, map: &SourceMap, span: Range<usize>) -> Self {
        let (line, column) = map.line_col(span.start);
        let end = floor_char_boundary(map.text(), span.end.min(map.text().len()));
        let start = floor_char_boundary(map.text(), span.start.min(end));
        let len = map.text()[start..end]
            .chars()
            .take_while(|c| *c != '\n' && *c != '\r')
            .count();
        self.file = map.path().to_owned();
        self.line = line;
        self.column = column;
        self.span_len = to_u32(len.max(1));
        self
    }

    /// Place le diagnostic sur le fichier, sans position précise.
    pub fn in_file(mut self, map: &SourceMap) -> Self {
        self.file = map.path().to_owned();
        self
    }

    /// Ajoute le texte placé sous le soulignement.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Ajoute une correction proposée.
    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Rendu texte, dans le style du compilateur Rust (sans couleur).
    pub fn render(&self, map: &SourceMap) -> String {
        let mut out = String::new();
        let head = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let _ = writeln!(out, "{head}[{}]: {}", self.code, self.message);
        let width = self.line.max(1).to_string().len();
        let pad = " ".repeat(width);
        if self.line == 0 {
            let _ = writeln!(out, "{pad}--> {}", self.file.display());
        } else {
            let _ = writeln!(
                out,
                "{pad}--> {}:{}:{}",
                self.file.display(),
                self.line,
                self.column
            );
            let _ = writeln!(out, "{pad} |");
            // Un fichier pris par `depuis` tient sur une seule ligne, sans limite.
            let shown = self.column as usize + self.span_len as usize + 200;
            let text: String = map.line_text(self.line).chars().take(shown).collect();
            let _ = writeln!(out, "{} | {text}", self.line);
            let carets = "^".repeat(self.span_len.max(1) as usize);
            let indent = " ".repeat(self.column.saturating_sub(1) as usize);
            match &self.label {
                Some(l) => {
                    let _ = writeln!(out, "{pad} | {indent}{carets} {l}");
                }
                None => {
                    let _ = writeln!(out, "{pad} | {indent}{carets}");
                }
            }
        }
        if let Some(h) = &self.help {
            let _ = writeln!(out, "{pad} |");
            let _ = writeln!(out, "{pad} = aide : {h}");
        }
        out
    }
}
