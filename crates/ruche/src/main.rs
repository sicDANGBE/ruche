//! Point d'entrée du binaire unique `ruche`.
#![forbid(unsafe_code)]

use std::process::ExitCode;

mod alloc;
mod capture;
mod daemon;
mod debug;
mod driver;
mod edge;
mod keyring;
mod node;
mod people;
mod routes;

use clap::Parser;
use ruche_cli::{Cli, Commande};
use ruche_runtime::prereq::{CheckOptions, RealHost, Severity, check};

fn run_check(data: &std::path::Path, allow_unencrypted_disk: bool) -> ExitCode {
    let probe_path = if data.exists() {
        data
    } else {
        std::path::Path::new("/")
    };
    let findings = check(
        &RealHost,
        probe_path,
        &CheckOptions {
            allow_unencrypted_disk,
        },
    );
    for f in &findings {
        eprint!("{}", f.render());
    }
    if findings.iter().any(|f| f.severity == Severity::Error) {
        eprintln!("✗ cet hôte ne convient pas encore à Ruche");
        ExitCode::FAILURE
    } else {
        println!("✓ cet hôte convient à Ruche");
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    // Sous-commandes internes, avant clap et avant tout runtime asynchrone :
    // `__run` doit rester un processus à un seul fil (il appelle fork).
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("__run") => return ruche_runtime::run_main(&args[2..]),
        Some("__userns") => return ruche_runtime::rootfs::userns_main(),
        Some("__garde") => return ruche_runtime::garde_main(&args[2..]),
        Some("__probe") => return ruche_runtime::probe::probe_main(&args[2..]),
        _ => {}
    }
    let cli = Cli::parse();
    if let Commande::Check {
        data,
        allow_unencrypted_disk,
    } = &cli.command
    {
        return run_check(data, *allow_unencrypted_disk);
    }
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
        let r = match &cli.command {
            Commande::Init { data } => daemon::init(data).await,
            Commande::Server {
                data,
                sans_conteneurs,
                miroirs,
                cgroup,
                https,
                http,
                acme_annuaire,
                acme_contact,
                acme_racine,
            } => {
                daemon::server(daemon::ServerOptions {
                    data: data.clone(),
                    socket: cli.socket.clone(),
                    containers: !sans_conteneurs,
                    mirrors: miroirs.clone(),
                    cgroup: cgroup.clone(),
                    edge: edge::EdgeOptions {
                        https: *https,
                        http: *http,
                        acme_directory: acme_annuaire.clone(),
                        acme_contact: acme_contact.clone(),
                        acme_roots: acme_racine.clone(),
                    },
                })
                .await
            }
            _ => Err("commande inattendue".into()),
        };
        match r {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("erreur : {e}");
                ExitCode::FAILURE
            }
        }
    })
}
