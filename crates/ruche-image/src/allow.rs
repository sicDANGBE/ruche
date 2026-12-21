//! Liste des registres autorisés.

/// Un registre est autorisé s'il figure dans la liste effective du
/// namespace (comparaison sans casse). Liste vide : rien n'est autorisé.
pub fn registry_allowed(registry: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|a| a.eq_ignore_ascii_case(registry))
}
