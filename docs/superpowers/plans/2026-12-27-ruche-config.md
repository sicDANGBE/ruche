# Plan : l'objet `config`

Spec : `docs/superpowers/specs/2026-12-27-ruche-config-design.md`. Une seule PR.

| Tâche | Fichiers | Essai |
|---|---|---|
| Objet, champs du service, `depuis`, aide, niveau 2 | `ruche-config`, `ruche-state/src/niveau.rs`, `compatibilite.toml`, `ruche-authz` | `ruche-config/tests/config.rs`, `schema.rs`, journaux de référence |
| Contenu dans l'empreinte, remplacement, retour arrière, attente | `ruche-reconcile`, `ruche/src/keyring.rs` | `a_changed_config_replaces_and_rolls_back` |
| Fichiers posés sur l'image, copie de débogage | `ruche-runtime/src/rootfs.rs`, `ruche/src/driver.rs`, `debug.rs` | `runtime.rs` et `config.rs` de `crates/ruche/tests`, dans la VM |
| Suppression refusée, lecture de `depuis` par `apply` | `ruche-api`, `ruche-cli` | `a_config_in_use_is_not_deleted` |
| Guide et notes de version | `docs`, `CHANGELOG.md` | |
