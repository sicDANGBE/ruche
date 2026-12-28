//! Empreinte de tout ce dont l'entrée des visiteurs est faite.
//!
//! `ruche install` ne relance l'entrée que si cette empreinte a changé. Elle est
//! calculée, jamais écrite à la main : un numéro oublié laisserait tourner une
//! entrée trouée après une mise à jour de sécurité.

use std::path::{Path, PathBuf};

/// Crates dont l'entrée exécute du code.
const CRATES: [&str; 6] = [
    "ruche-config",
    "ruche-core",
    "ruche-dns",
    "ruche-journal",
    "ruche-proxy",
    "ruche-reprise",
];
/// Crates dont dépend `ruche-dns` pour composer une zone, ce que `ruche` seul fait.
const COTE_RUCHE: [&str; 2] = ["ruche-authz", "ruche-state"];

fn lire(p: &Path) -> String {
    println!("cargo::rerun-if-changed={}", p.display());
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{} : {e}", p.display()))
}

/// Fichiers Rust de `d`, sous-dossiers compris.
fn sources(d: &Path, out: &mut Vec<PathBuf>) {
    println!("cargo::rerun-if-changed={}", d.display());
    for e in std::fs::read_dir(d).unwrap_or_else(|e| panic!("{} : {e}", d.display())) {
        let p = e.expect("dossier lisible").path();
        match p.is_dir() {
            true => sources(&p, out),
            false => out.push(p),
        }
    }
}

/// Crates de Ruche nommées dans `texte`, écrites `ruche-x` ou `ruche_x`.
fn nommees<'a>(texte: &'a str, prefixe: &str) -> Vec<&'a str> {
    let lettre = |c: char| c.is_ascii_lowercase();
    texte
        .match_indices(prefixe)
        .map(|(i, _)| {
            let reste = &texte[i + prefixe.len()..];
            &reste[..reste.find(|c| !lettre(c)).unwrap_or(reste.len())]
        })
        .collect()
}

fn main() {
    let ici = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo"));
    let racine = ici.join("../..");
    let connue = |nom: &str, dans: &str| {
        let nom = format!("ruche-{nom}");
        assert!(
            CRATES.contains(&nom.as_str()) || COTE_RUCHE.contains(&nom.as_str()),
            "{dans} utilise {nom} : ajoutez-la à CRATES dans crates/ruche/build.rs"
        );
    };

    let mut fichiers = vec![racine.join("packaging/ruche-entree.service")];
    let mut propres = Vec::new();
    sources(&ici.join("src/entree"), &mut propres);
    for f in &propres {
        for ligne in lire(f)
            .lines()
            .filter(|l| l.trim().starts_with("use ruche_"))
        {
            for c in nommees(ligne, "ruche_") {
                connue(c, "l'entrée");
            }
        }
    }
    fichiers.append(&mut propres);
    for c in CRATES {
        let d = racine.join("crates").join(c);
        let manifeste = lire(&d.join("Cargo.toml"));
        let dependances = manifeste.split("[dev-dependencies]").next();
        let dependances = dependances
            .unwrap_or("")
            .lines()
            .skip_while(|l| *l != "[dependencies]");
        for l in dependances.filter(|l| l.starts_with("ruche-")) {
            nommees(l, "ruche-").into_iter().for_each(|n| connue(n, c));
        }
        fichiers.push(d.join("Cargo.toml"));
        sources(&d.join("src"), &mut fichiers);
    }
    fichiers.sort();

    let mut h = blake3::Hasher::new();
    let mut ajouter = |nom: &str, texte: &str| {
        for t in [nom, texte] {
            h.update(&(t.len() as u64).to_le_bytes());
            h.update(t.as_bytes());
        }
    };
    for f in &fichiers {
        let nom = f.strip_prefix(&racine).or(f.strip_prefix(&ici));
        ajouter(&nom.expect("dans le dépôt").to_string_lossy(), &lire(f));
    }
    // Les bibliothèques des autres, sans les crates de Ruche, dont le numéro
    // change à chaque version.
    let verrou = lire(&racine.join("Cargo.lock"));
    let externes = verrou
        .split("[[package]]")
        .filter(|p| p.contains("\nsource = "));
    ajouter("Cargo.lock", &externes.collect::<String>());
    let manifeste = lire(&racine.join("Cargo.toml"));
    let options = manifeste.split_once("[workspace.dependencies]");
    let options = options.expect("dépendances du dépôt").1;
    ajouter("Cargo.toml", options);
    let rustc = std::process::Command::new(std::env::var("RUSTC").expect("cargo"))
        .arg("--version")
        .output()
        .expect("rustc répond");
    ajouter("rustc", &String::from_utf8_lossy(&rustc.stdout));
    println!(
        "cargo::rustc-env=RUCHE_EMPREINTE_ENTREE={}",
        h.finalize().to_hex()
    );
}
