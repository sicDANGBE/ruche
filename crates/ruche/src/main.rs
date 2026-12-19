//! Point d'entrée du binaire unique `ruche`.
#![forbid(unsafe_code)]

use clap::Parser;

/// Ruche : orchestrateur de conteneurs léger et sûr.
#[derive(Debug, Parser)]
#[command(name = "ruche", version, about)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
}
