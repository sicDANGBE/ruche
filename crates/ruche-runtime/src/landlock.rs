//! Landlock : la charge utile lit partout mais n'écrit que dans les chemins
//! autorisés (tmpfs, volumes). Défense en profondeur si un montage est
//! par erreur accessible en écriture. Sans Landlock dans le noyau, la règle
//! est ignorée (`ruche check` l'a signalé, W0005).

use std::os::fd::AsFd;

use landlock::{
    ABI, Access, AccessFs, PathBeneath, Ruleset, RulesetAttr, RulesetCreatedAttr,
    path_beneath_rules,
};

/// Applique la règle au processus courant (avant `exec`). `output` (le journal
/// de l'instance, hors de la racine) reste inscriptible : une image peut
/// rouvrir `/dev/stdout` par `/proc/self/fd/1` (nginx). Un tube n'en a pas besoin.
pub(crate) fn restrict(writable: &[String], output: Option<impl AsFd>) -> Result<(), String> {
    let abi = ABI::V2;
    let existing: Vec<&String> = writable
        .iter()
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    let err = |e: &dyn std::fmt::Display| format!("landlock : {e}");
    let output =
        output.map(|o| Ok::<_, landlock::RulesetError>(PathBeneath::new(o, AccessFs::WriteFile)));
    Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .map_err(|e| err(&e))?
        .create()
        .map_err(|e| err(&e))?
        .add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi)))
        .map_err(|e| err(&e))?
        .add_rules(path_beneath_rules(existing, AccessFs::from_all(abi)))
        .map_err(|e| err(&e))?
        .add_rules(output)
        .map_err(|e| err(&e))?
        .restrict_self()
        .map_err(|e| err(&e))?;
    Ok(())
}
