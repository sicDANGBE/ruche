//! Point d'entrée du binaire unique `ruche`.
#![forbid(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use ruche_cli::Cli;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("erreur : démarrage impossible : {e}");
            return ExitCode::FAILURE;
        }
    };
    rt.block_on(async {
        if let Some(code) = ruche_cli::run_client(&cli).await {
            return code;
        }
        eprintln!("error[R0900]: cette commande arrive dans une tâche suivante du jalon 1");
        ExitCode::FAILURE
    })
}
