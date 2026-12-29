//! Point d'entrée du binaire unique `ruche`.
#![forbid(unsafe_code)]

use std::process::ExitCode;

mod acces;
mod admission;
mod alloc;
mod capture;
mod cluster;
mod coffre;
mod daemon;
mod debug;
mod depot;
mod driver;
mod edge;
mod entree;
mod groupes;
mod images;
mod install;
mod journal;
mod keyring;
mod mesures;
mod node;
mod operate;
mod passages;
mod pauses;
mod people;
mod premier;
mod remise;
mod restes;
mod routes;
mod sante;
mod trail;

use ruche_cli::{Commande, DisqueAction, SauvegardeAction};
use ruche_runtime::prereq::{CheckOptions, RealHost, Severity, check, erasable_trace};

/// Services traçables sans copie protégée, si un démon répond.
fn erasable_traces(socket: &std::path::Path) -> Vec<String> {
    let ask = async {
        let api = ruche_api::ApiClient::new(socket);
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            api.request("GET", "/v1/status", None, &[]),
        );
        match r.await {
            Ok(Ok((200, b))) => serde_json::from_slice(&b).unwrap_or_default(),
            _ => serde_json::Value::Null,
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let v = rt.map(|rt| rt.block_on(ask)).unwrap_or_default();
    let all = v["traces_effacables"].as_array().into_iter().flatten();
    all.filter_map(|s| s.as_str().map(str::to_owned)).collect()
}

fn run_check(
    data: &std::path::Path,
    allow_unencrypted_disk: bool,
    socket: &std::path::Path,
) -> ExitCode {
    let probe_path = if data.exists() {
        data
    } else {
        std::path::Path::new("/")
    };
    let mut findings = check(
        &RealHost,
        probe_path,
        &CheckOptions {
            allow_unencrypted_disk,
        },
    );
    findings.extend(erasable_trace(&erasable_traces(socket)));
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
    // `__run`, `__exec` et `__coffre` doivent rester à un seul fil (ils appellent fork).
    let args: Vec<String> = std::env::args().collect();
    // Rien de ce que ce processus a reçu ne doit passer à un conteneur.
    if let Err(e) = ruche_runtime::descripteurs_prives() {
        eprintln!("erreur : descripteurs reçus : {e}");
        return ExitCode::FAILURE;
    }
    match args.get(1).map(String::as_str) {
        Some("__run") => return ruche_runtime::run_main(&args[2..]),
        Some("__exec") => return ruche_runtime::exec_main(&args[2..], false),
        Some("__flux") => return ruche_runtime::exec_main(&args[2..], true),
        Some("__coffre") => return coffre::processus::coffre_main(),
        Some("__mesure") => return coffre::mesure::mesure_main(&args[2..]),
        Some("__userns") => return ruche_runtime::rootfs::userns_main(),
        Some("__garde") => return ruche_runtime::garde_main(&args[2..]),
        Some("__sante") => return sante::machine::sonde_main(&args[2..]),
        Some("__depot") => return ruche_git::programme(),
        Some("__probe") => return ruche_runtime::probe::probe_main(&args[2..]),
        // Lancée par l'unité avant `server` : un binaire qui ne la connaît pas ne
        // sait pas non plus protéger la clé que systemd lui rendrait.
        Some("__reprise") => return ExitCode::SUCCESS,
        // Lancée par `ruche install` sur le programme de l'entrée en marche.
        Some("__empreinte") => {
            println!("{}", entree::EMPREINTE);
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    if let Some("__maj") = args.get(1).map(String::as_str) {
        return install::ordre::surveiller();
    }
    let reserve = ruche_reprise::Reserve::recevoir();
    if args.get(1).is_some_and(|a| a == "__entree") {
        return entree::programme(&args[2..], reserve);
    }
    let reserve = std::sync::Arc::new(reserve);
    ruche_cli::complete_from_env();
    let cli = ruche_cli::parse();
    if let Commande::Check {
        data,
        allow_unencrypted_disk,
    } = &cli.command
    {
        return run_check(data, *allow_unencrypted_disk, &cli.socket);
    }
    if let Commande::Doctor(a) = &cli.command {
        return sante::doctor(a, &cli.socket);
    }
    if let Commande::Test { action } = &cli.command {
        return sante::essayer(action, &cli.socket);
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
            Commande::Install(a) => install::install(a, &cli.socket).await,
            Commande::Update(a) => install::update::update(a, &cli.socket).await,
            Commande::Uninstall(a) => install::remove::uninstall(a),
            Commande::Init { data, .. } => {
                let ici = std::path::Path::new("/var/lib/ruche");
                daemon::init(data.as_deref().unwrap_or(ici)).await
            }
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
                admin,
            } => {
                daemon::server(daemon::ServerOptions {
                    data: data.clone(),
                    socket: cli.socket.clone(),
                    containers: !sans_conteneurs,
                    mirrors: miroirs.clone(),
                    cgroup: cgroup.clone(),
                    admin: *admin,
                    edge: edge::EdgeOptions {
                        https: *https,
                        http: *http,
                        acme_directory: acme_annuaire.clone(),
                        acme_contact: acme_contact.clone(),
                        acme_roots: acme_racine.clone(),
                        entree: std::env::var_os(entree::VARIABLE).map(Into::into),
                    },
                    reserve,
                })
                .await
            }
            Commande::Sauvegarde {
                action:
                    Some(SauvegardeAction::Cle {
                        depuis: Some(depot),
                        ..
                    }),
                ..
            } => return coffre::cle::hors_ligne(depot).await,
            Commande::Disque {
                action: Some(DisqueAction::Rendre { depot, vers, avant }),
                ..
            } => return coffre::rendre::commande(depot, vers, *avant),
            Commande::Disque {
                action: Some(DisqueAction::MettreDeCote { depots }),
                ..
            } => return coffre::rendre::mettre_de_cote(depots),
            Commande::Restaurer {
                copie,
                depuis,
                region,
                reseau_local,
                cle_s3,
                cluster_perdu,
                abandonner,
                data,
                ..
            } => {
                let o = coffre::serveur::commande::Options {
                    depuis: depuis.as_deref(),
                    region: region.as_deref(),
                    reseau_local: *reseau_local,
                    cle_s3: cle_s3.as_deref(),
                    copie: copie.as_deref(),
                    cluster_perdu: *cluster_perdu,
                    abandonner: *abandonner,
                    data,
                    socket: &cli.socket,
                };
                return coffre::serveur::commande::commande(o).await;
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
