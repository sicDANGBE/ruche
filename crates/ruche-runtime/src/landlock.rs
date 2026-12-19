//! Landlock : la charge utile lit partout mais n'écrit que dans les chemins
//! autorisés (tmpfs, volumes). Défense en profondeur si un montage est
//! par erreur accessible en écriture. Sans Landlock dans le noyau, la règle
//! est ignorée (`ruche check` l'a signalé, W0005).

use landlock::{
    ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, path_beneath_rules,
};

/// Applique la règle au processus courant (avant `exec`).
pub(crate) fn restrict(writable: &[String]) -> Result<(), String> {
    let abi = ABI::V2;
    let existing: Vec<&String> = writable
        .iter()
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    let err = |e: &dyn std::fmt::Display| format!("landlock : {e}");
    Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .map_err(|e| err(&e))?
        .create()
        .map_err(|e| err(&e))?
        .add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi)))
        .map_err(|e| err(&e))?
        .add_rules(path_beneath_rules(existing, AccessFs::from_all(abi)))
        .map_err(|e| err(&e))?
        .restrict_self()
        .map_err(|e| err(&e))?;
    Ok(())
}
