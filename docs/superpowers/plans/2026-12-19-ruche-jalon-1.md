# Ruche jalon 1 : plan d'implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Objectif :** un binaire `ruche` qui fait tourner n8n + PostgreSQL + une application web derrière TLS sur une seule VM, avec la sécurité active par défaut, et un banc qui prouve que le surcoût de la plateforme est au moins 2 fois plus faible que celui de k3s.

**Architecture :** tranche verticale. On monte d'abord une chaîne complète minimale (TOML → état Raft à 1 membre → réconciliateur → conteneur durci → réseau → DNS → proxy TLS), puis on épaissit. Un seul processus tokio, un bus interne, aucun service externe.

**Pile :** Rust 1.97 stable, cible musl ; tokio, openraft 0.10, redb 5, runtime maison (rustix, nix), seccompiler, landlock, rtnetlink, hickory-proto 0.26, pingora 0.9 + pingora-rustls (fournisseur `ring`), instant-acme, rcgen, client registre maison (hyper + rustls), vsss-rs, chacha20poly1305, blake3, toml_edit, hyper, clap.

**Spec :** `docs/superpowers/specs/2026-12-19-ruche-design.md`. Toute valeur marquée [À VALIDER] dans la spec est prise telle quelle ici ; si le propriétaire la change, la tâche concernée suit.

## Contraintes globales

- Un seul binaire `ruche`, statique, cibles `x86_64-unknown-linux-musl` et `aarch64-unknown-linux-musl`.
- `cargo clippy --workspace --all-targets -- -D warnings` propre à chaque commit.
- `cargo deny check` propre à chaque commit ; licences autorisées : MIT, Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, CC0-1.0, Unicode-3.0. Pas de GPL, LGPL, AGPL, MPL.
- `#![forbid(unsafe_code)]` partout sauf `ruche-runtime` et `ruche-net` (`#![deny(unsafe_code)]`, `#[allow]` local + commentaire `// SAFETY:`).
- TOML : un fichier par objet, deux niveaux d'imbrication au maximum, champ `api = "ruche/v1"` obligatoire.
- Erreurs : code `Rxxxx`, fichier, ligne, colonne, cause, aide.
- Plage de ports : `30000–30299` ; API distante 30000, Raft 30001, est-ouest 30002, WireGuard 30003, portes `tls` sur port dédié 30010–30299 (toujours chiffrées). Seul 443 est ouvert par défaut ; 80 seulement si une entrée le demande (`http = "redirection"|"clair"`). Pas de NodePort : aucun port de l'hôte n'est relié directement à un conteneur.
- Réseau conteneurs : `10.88.0.0/16`, un `/24` par projet, sortie Internet interdite par défaut.
- Sondes obligatoires ; défauts : interval 10 s, timeout 2 s, failures 3, start_period 60 s.
- Aucune instance dans l'état `Unknown` n'est arrêtée ni remplacée.
- Un commit par tâche, message en anglais au présent (`add …`), tests lancés et sortie montrée avant de déclarer la tâche terminée.
- Les tests qui demandent root, des cgroups ou le réseau sont marqués `#[ignore]` et lancés par `cargo test -- --ignored` sous `RUCHE_IT=1` dans une VM de test (`scripts/it-vm.sh`).

## Points d'attention pour la revue

1. **Redémarrage de Ruche avec des conteneurs en marche** : les instances doivent être retrouvées (cgroup + pid) et passer `Unknown → Ready`, jamais être tuées puis relancées. Test dans la tâche 17.
2. **Fichier TOML avec BOM, CRLF ou caractères non ASCII dans une valeur** : la ligne et la colonne du diagnostic doivent rester justes. Test dans la tâche 2.
3. **Coupure de courant pendant une écriture redb** : au redémarrage, l'état revient à la dernière entrée validée, sans panique. Test dans la tâche 5.
4. **Ruche démarré verrouillé (clé maître absente)** : les services sans secret démarrent, ceux qui en ont attendent avec un statut clair. Test dans la tâche 17.
5. **Baisse de mémoire sous l'usage courant** : `apply` refusé avec un message, pas d'OOM. Test dans la tâche 13.

---

## Structure des fichiers

```
Cargo.toml                      workspace, profils (release : lto, codegen-units=1, panic=abort, strip)
deny.toml  clippy.toml  rust-toolchain.toml  .cargo/config.toml (cibles musl)
crates/
  ruche-core/      src/{lib,name,quantity,error}.rs
  ruche-config/    src/{lib,diag,parse,objects,validate,migrate}.rs
  ruche-state/     src/{lib,store,event,bus,raft,log_store,snapshot}.rs
  ruche-audit/     src/lib.rs
  ruche-secrets/   src/{lib,master,shamir,envelope}.rs
  ruche-authz/     src/{lib,namespace,policy}.rs
  ruche-image/     src/{lib,pull,store,allow,sign}.rs
  ruche-runtime/   src/{lib,helper,spec,harden,cgroup,volume}.rs
  ruche-net/       src/{lib,bridge,ipam,nft,ports}.rs
  ruche-dns/       src/lib.rs
  ruche-proxy/     src/{lib,porte,envol,policy,tls,acme}.rs
  ruche-reconcile/ src/{lib,probe,instance,rollout,fencing}.rs
  ruche-api/       src/{lib,server,auth}.rs
  ruche-cli/       src/{lib,render,commands}.rs
  ruche/           src/main.rs
bench/  {README.md, cloud-init.yaml, run.sh, k3s/, ruche/, services/, measure/ (crate Rust hors workspace principal)}
scripts/it-vm.sh
```

---

### Tâche 1 : squelette du workspace et outillage qualité

**Fichiers :** créer tout le squelette ci-dessus avec des `lib.rs` vides, `crates/ruche/src/main.rs`, `deny.toml`, `rust-toolchain.toml`, `.cargo/config.toml`, `.github/workflows/ci.yml`.

**Interfaces :**
- Produit : binaire `ruche` avec `ruche --version` → `ruche <version>`. Chaque crate déclaré dans `[workspace.dependencies]`.

- [ ] **Étape 1 : test qui échoue** — `crates/ruche/tests/cli_version.rs` : `cli_prints_version` lance le binaire (`assert_cmd`) avec `--version`, attend le code 0 et une sortie qui commence par `ruche `.
- [ ] **Étape 2 :** `cargo test -p ruche cli_prints_version` → échec (binaire absent).
- [ ] **Étape 3 :** `main.rs` avec clap (`#[command(version)]`), sous-commandes vides. `deny.toml` avec la liste de licences des contraintes globales et `[bans] deny = [{ name = "openssl-sys" }, { name = "libnftnl-sys" }, { name = "libseccomp-sys" }]`.
- [ ] **Étape 4 :** `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo deny check`, `cargo build --release --target x86_64-unknown-linux-musl` → tous verts ; `file target/.../ruche` indique « statically linked ».
- [ ] **Étape 5 :** CI GitHub : les quatre commandes ci-dessus sur x86_64, build seul sur aarch64 (cross).
- [ ] **Étape 6 :** commit `add cargo workspace skeleton and quality gates`.

### Tâche 2 : diagnostics et lecture TOML

**Fichiers :** `ruche-core/src/{error,name,quantity}.rs`, `ruche-config/src/{diag,parse}.rs`, tests `ruche-config/tests/parse.rs`.

**Interfaces :**
- Produit :
  - `ruche_core::Name` (validé `[a-z0-9-]{1,32}`), `NamespacePath` (1 ou 2 segments ; `plateforme` est le niveau 1, `equipe` le niveau 2, `equipe/projet` le niveau 3), `Cpu(u32 /*millicœurs*/)`, `Memory(u64 /*octets*/)` avec `FromStr` (`"500m"`, `"1"`, `"512Mi"`, `"1Gi"`).
  - `ruche_config::Diagnostic { code: &'static str, message: String, file: PathBuf, line: u32, column: u32, span_len: u32, help: Option<String> }` et `fn render(&self, source: &str) -> String`.
  - `fn parse_document(path: &Path, source: &str) -> Result<RawDocument, Vec<Diagnostic>>` : vérifie la syntaxe, la profondeur (≤ 2), la présence de `api` et `kind`.

- [ ] **Étape 1 : tests qui échouent**
  - `rejects_depth_three` : `[a.b.c]` → un diagnostic `R0102`, ligne 1, colonne 1.
  - `rejects_missing_api` → `R0101`, aide contenant `api = "ruche/v1"`.
  - `rejects_unknown_api_version` (`api = "ruche/v9"`) → `R0103`, aide listant `ruche/v1`.
  - `positions_survive_bom_and_crlf` : même fichier avec BOM et `\r\n` → même ligne et colonne que sans.
  - `positions_count_chars_not_bytes` : une valeur `"éé"` avant l'erreur sur la même ligne → colonne en caractères.
  - `render_matches_rustc_style` : instantané exact du rendu de l'exemple `memroy` de la spec §4.2 (sans couleur).
  - `quantity_parsing` : `"500m"` → 500, `"2"` → 2000, `"512Mi"` → 536870912, `"1.5Gi"` → erreur `R0110`.
- [ ] **Étape 2 :** `cargo test -p ruche-config -p ruche-core` → échecs.
- [ ] **Étape 3 :** implémenter avec `toml_edit::Document` (spans d'octets) et conversion octet → (ligne, colonne en caractères) ; BOM retiré en ajustant les décalages.
- [ ] **Étape 4 :** tests verts, clippy, deny.
- [ ] **Étape 5 :** commit `add toml parsing with compiler-style diagnostics`.

### Tâche 3 : objets et validation sémantique

**Fichiers :** `ruche-config/src/{objects,validate,migrate}.rs`, tests `ruche-config/tests/validate.rs`, fixtures `ruche-config/tests/fixtures/{n8n,postgres,web,porte-https,porte-tls,envol,namespace,secret,policy}.toml`.

**Interfaces :**
- Consomme : `parse_document`, `Diagnostic`, types de `ruche-core`.
- Produit :
  - `enum Object { Namespace(NamespaceSpec), Service(ServiceSpec), Porte(PorteSpec), Envol(EnvolSpec), Secret(SecretSpec), Policy(PolicySpec) }` avec `fn key(&self) -> ObjectKey { kind, namespace, name }`.
  - `ServiceSpec { name, namespace, image: ImageRef, resources: Resources, probe: Probe, env: BTreeMap<String, EnvValue>, volumes: BTreeMap<Name, VolumeSpec>, ports: Vec<u16>, export: bool }` ; `fn is_stateful(&self) -> bool` (au moins un volume).
  - `enum EnvValue { Plain(String), Secret(Name) }`, `enum Probe { Http{path,port}, Tcp{port}, Exec{cmd} }` + `ProbeTiming` (défauts des contraintes globales).
  - `fn load(path: &Path, source: &str) -> Result<Loaded { object: Object, warnings: Vec<Diagnostic> }, Vec<Diagnostic>>`.
  - `trait Migration { fn from(&self) -> &'static str; fn to(&self) -> &'static str; fn apply(&self, doc: &mut toml_edit::DocumentMut) -> Result<(), Diagnostic>; }` et `fn migrations() -> &'static [&'static dyn Migration]` (vide au J1).

- [ ] **Étape 1 : tests qui échouent**
  - `fixtures_load` : chaque fixture se charge sans diagnostic.
  - `service_without_probe_is_rejected` → `R0201`, aide citant `[probe]`.
  - `unknown_field_suggests_closest` : `memroy` → `R0104`, aide `vouliez-vous dire \`memory\` ?`.
  - `image_must_be_pinned` : `ref = "nginx:latest"` → `R0210`, aide `@sha256:`.
  - `secret_value_not_in_service` : `PASSWORD = "x"` dans `[env]` d'une clé contenant `PASSWORD`/`TOKEN`/`SECRET` → avertissement `W0201` proposant `{ secret = "…" }`.
  - `porte_tls_rejects_chemin` : `type = "tls"` avec `chemin` → `R0220`. `porte_tls_requires_hote` → `R0221`. `porte_http_default_refuse` : sans `http`, la valeur est `refuse`. `envol_requires_domains` : `[vers]` sans `domaines` → `R0230`. `stateful_detection` : postgres fixture → `is_stateful() == true`, web → `false`.
  - `collects_all_errors` : fichier avec 3 erreurs → 3 diagnostics, pas seulement le premier.
- [ ] **Étapes 2–4 :** échec, implémentation (`serde` + `deny_unknown_fields` remplacé par une passe manuelle pour garder les spans ; suggestions par distance de Levenshtein ≤ 2), tests verts, clippy, deny.
- [ ] **Étape 5 :** commit `add ruche/v1 objects and semantic validation`.

### Tâche 4 : magasin en mémoire et bus

**Fichiers :** `ruche-state/src/{store,event,bus}.rs`, tests `ruche-state/tests/store.rs`.

**Interfaces :**
- Consomme : `Object`, `ObjectKey`.
- Produit :
  - `enum Command { Put(Object), Delete(ObjectKey), BumpFence { volume: VolumeKey } , AuditHead([u8; 32]) }`.
  - `struct Store` : `fn apply(&mut self, cmd: Command) -> Applied` ; `fn get(&self, key: &ObjectKey) -> Option<Versioned<Object>>` ; `fn list(&self, kind, namespace: Option<&NamespacePath>) -> Vec<Versioned<Object>>` ; `fn revision(&self) -> u64` ; `fn fence(&self, v: &VolumeKey) -> u64`.
  - `enum Event { Changed { key: ObjectKey, revision: u64 }, Deleted { key, revision }, Resync }`.
  - `struct Bus` : `fn subscribe(&self, filter: NamespaceFilter) -> Subscription` ; `Subscription::recv().await -> Event` ; tampon 1024, au-delà l'abonné reçoit `Resync`.

- [ ] **Étape 1 : tests qui échouent** — `put_then_get_increments_revision`, `delete_emits_event`, `filter_hides_other_namespaces` (un abonné de `a/x` ne voit rien de `b/y`), `slow_subscriber_gets_resync` (1100 événements sans lecture → `Resync`), `fence_is_monotonic`.
- [ ] **Étapes 2–4 :** échec, implémentation (`BTreeMap`, `tokio::sync::broadcast`), verts.
- [ ] **Étape 5 :** commit `add in-memory state store and event bus`.

### Tâche 5 : Raft à un membre, journal et instantanés redb

**Fichiers :** `ruche-state/src/{raft,log_store,snapshot}.rs`, tests `ruche-state/tests/raft.rs`.

**Interfaces :**
- Consomme : `Store`, `Command`, `Bus`.
- Produit : `struct StateNode` ; `async fn StateNode::open(dir: &Path, node_id: u64) -> Result<Self>` (initialise un cluster à 1 membre s'il est vide) ; `async fn write(&self, cmd: Command) -> Result<Applied, StateError>` ; `fn read(&self) -> StoreReadGuard` ; `fn bus(&self) -> &Bus`. Encodage `postcard` avec octet de version en tête.

- [ ] **Étape 1 : tests qui échouent**
  - `single_member_commits` : 100 écritures → revision 100.
  - `restart_replays_log` : écrire, fermer, rouvrir → même état.
  - `snapshot_then_compact` : seuil d'instantané réglé à 50 (option), 120 écritures → un instantané existe, le journal ne contient plus les entrées couvertes, rouvrir donne le même état.
  - `abrupt_stop_recovers_committed_writes` : un processus enfant écrit 10 entrées puis `abort()` → réouverture, état = 10 écritures.
  - `corrupted_file_is_an_error_not_a_panic` : fichier redb tronqué → erreur qui nomme `raft.redb`, pas de panique.
  - `batched_fsync` : 500 écritures concurrentes → nombre de commits redb < 500 (compteur exposé en test).
- [ ] **Étapes 2–4 :** échec, implémentation (`openraft` avec `RaftLogStorage` + `RaftStateMachine` sur redb, réseau factice pour 1 membre), verts.
- [ ] **Étape 5 :** commit `add single-member openraft state backed by redb`.

### Tâche 6 : journal d'audit chaîné

**Fichiers :** `ruche-audit/src/lib.rs`, tests `ruche-audit/tests/chain.rs`.

**Interfaces :**
- Produit : `struct AuditLog` ; `fn open(path: &Path) -> Result<Self>` ; `fn append(&mut self, e: AuditEntry) -> Result<[u8; 32]>` ; `fn verify(path: &Path) -> Result<VerifyReport, AuditError>` ; `AuditEntry { at: SystemTime, actor: String, action: String, target: String, outcome: Outcome }`. Format : une ligne JSON par entrée avec `prev` et `hash` (BLAKE3 hex). Tous les 100 ajouts, le hachage de tête est renvoyé dans `AppendOutcome::Checkpoint(hash)` pour que l'appelant l'écrive dans l'état (`Command::AuditHead { seq, hash }`).

- [ ] **Étape 1 : tests qui échouent** — `verify_ok_on_untouched_log`, `verify_detects_edited_line` (renvoie le numéro de ligne), `verify_detects_deleted_line`, `verify_detects_truncation_against_checkpoint`, `entry_never_contains_secret_value` (une `AuditEntry` construite depuis un `Secret` ne contient que le nom).
- [ ] **Étapes 2–4, Étape 5 :** commit `add hash-chained audit log`.

### Tâche 7 : secrets (clé maître Shamir, chiffrement enveloppe)

**Fichiers :** `ruche-secrets/src/{master,shamir,envelope}.rs`, tests `ruche-secrets/tests/*.rs`.

**Interfaces :**
- Produit :
  - `fn init_master() -> (MasterKey, [Share; 3])` (2 sur 3) ; `fn unlock(shares: &[Share]) -> Result<MasterKey>` ; `MasterKey` : 32 octets, `Zeroize + ZeroizeOnDrop`, pas de `Debug` ni `Serialize`.
  - Sur disque seulement : `master.check` = MAC du mot connu, pour vérifier une reconstruction.
  - `struct Envelope` ; `fn new_namespace_key(&MasterKey) -> WrappedKey` ; `fn seal(&MasterKey, &WrappedKey, plaintext: &[u8], aad: &ObjectKey) -> Sealed` ; `fn open(...) -> Result<Zeroizing<Vec<u8>>>`. XChaCha20-Poly1305, AAD = clé de l'objet.
  - `Share` encodée en texte lisible (base32 avec somme de contrôle).

- [ ] **Étape 1 : tests qui échouent** — `two_of_three_unlock` (toutes les paires), `one_share_fails`, `wrong_share_detected_by_check` (part altérée → erreur claire, pas une clé fausse), `seal_open_roundtrip`, `aad_mismatch_fails` (déplacer un secret dans un autre namespace → échec), `master_key_never_on_disk` (après `init`, aucun fichier du dossier ne contient les 32 octets de la clé), `share_typo_detected` (un caractère changé → erreur de somme de contrôle).
- [ ] **Étapes 2–4, Étape 5 :** commit `add shamir master key and envelope encryption`.

### Tâche 8 : namespaces et autorisation

**Fichiers :** `ruche-authz/src/{namespace,policy}.rs`, tests `ruche-authz/tests/matrix.rs`.

**Interfaces :**
- Produit : `enum Level { Platform, ProjectAdmin, Project }` ; `struct Identity { name: String, roles: Vec<RoleBinding> }` ; `RoleBinding { role: Role, scope: NamespacePath }` ; `enum Role { PlatformAdmin, ProjectAdmin, Member }` ; `fn authorize(id: &Identity, verb: Verb, kind: Kind, ns: &NamespacePath) -> Decision` ; `fn can_reach(from: &NamespacePath, to_service: &ServiceSpec) -> bool` (même projet, ou service exporté par le parent direct) ; `fn effective_registries(chain: &[&NamespaceSpec]) -> Vec<String>` (intersection, jamais élargie).

- [ ] **Étape 1 : tests qui échouent** — un test par ligne de la matrice du §9.2 de la spec (`matrix_row_*`) ; `default_is_deny` (identité sans rôle → refus partout) ; `secret_values_never_readable` (même `PlatformAdmin` → refus sur `Verb::ReadSecretValue`) ; `sibling_projects_cannot_reach` ; `exported_parent_service_reachable` ; `child_cannot_widen_registries`.
- [ ] **Étapes 2–4, Étape 5 :** commit `add namespace levels and deny-by-default authorization`.

### Tâche 9 : API sur socket Unix

**Fichiers :** `ruche-api/src/{server,auth}.rs`, tests `ruche-api/tests/api.rs`.

**Interfaces :**
- Consomme : `StateNode`, `authorize`, `AuditLog`, `load`.
- Produit : `async fn serve(listener: UnixListener, ctx: ApiContext) -> Result<()>`. Routes : `POST /v1/apply` (corps = TOML brut + en-tête `X-Ruche-File` pour les diagnostics ; réponse 422 + JSON `[Diagnostic]`), `GET /v1/objects/{kind}?namespace=`, `GET /v1/objects/{kind}/{ns}/{name}`, `DELETE` idem, `GET /v1/status`, `GET /v1/watch` (lignes JSON). Identité : `SO_PEERCRED` → uid → `Identity` (table dans l'état ; uid 0 et groupe `ruche-admin` = `PlatformAdmin`, chaque usage audité). Les secrets sont renvoyés sans valeur.

- [ ] **Étape 1 : tests qui échouent** — `apply_valid_service_returns_revision`, `apply_invalid_returns_422_with_diagnostics`, `unauthorized_uid_gets_403_and_is_audited`, `get_secret_has_no_value`, `watch_streams_changes`, `unknown_api_version_path_is_404_with_hint`.
- [ ] **Étapes 2–4, Étape 5 :** commit `add versioned http api over unix socket`.

### Tâche 10 : CLI

**Fichiers :** `ruche-cli/src/{commands,render}.rs`, `crates/ruche/src/main.rs`, tests `crates/ruche/tests/cli.rs`.

**Interfaces :**
- Consomme : API de la tâche 9, `Diagnostic::render`.
- Produit : sous-commandes `check`, `init`, `server`, `unlock`, `apply -f`, `get`, `delete`, `status`, `logs`, `audit verify`, `node evict`, `join` (renvoie `R0900 pas encore disponible au jalon 1`). `apply -f dossier/` envoie tous les `*.toml`, affiche tous les diagnostics, code de sortie 1 s'il y en a.

- [ ] **Étape 1 : tests qui échouent** (contre un serveur de test lancé en processus) — `apply_dir_reports_all_files`, `diagnostic_output_matches_snapshot`, `join_says_not_yet`, `exit_code_nonzero_on_error`.
- [ ] **Étapes 2–4, Étape 5 :** commit `add ruche cli`.

### Tâche 11 : `ruche check` (prérequis noyau)

**Fichiers :** `ruche-runtime/src/lib.rs` (module `prereq`), tests `ruche-runtime/tests/prereq.rs`.

**Interfaces :**
- Produit : `fn check(host: &dyn HostProbe) -> Vec<Finding>` ; `trait HostProbe { fn kernel_release(&self) -> String; fn cgroup2_mounted(&self) -> bool; fn userns_allowed(&self) -> bool; fn landlock_abi(&self) -> Option<u8>; fn path_encrypted(&self, p: &Path) -> bool; fn fscrypt_supported(&self, p: &Path) -> bool; }` ; `RealHost` lit `/proc` et `/sys`. `Finding { code, severity: Error|Warning, message, help }`.

- [ ] **Étape 1 : tests qui échouent** (avec un `FakeHost`) — `old_kernel_refused` (5.4.0 → `R0001`, message de la spec §11), `kernel_5_15_ok`, `cgroup_v1_refused` (`R0002`), `userns_disabled_refused` (`R0003`, aide `sysctl kernel.unprivileged_userns_clone=1` ou `user.max_user_namespaces`), `unencrypted_disk_refused` (`R0004`), `no_landlock_warns` (`W0005`), `no_fscrypt_refused` (`R0006`).
- [ ] **Étapes 2–4 :** + test `#[ignore]` `real_host_runs` qui exécute `check(&RealHost)` sans panique.
- [ ] **Étape 5 :** commit `add kernel prerequisite checks`.

### Tâche 12 : images (tirage, registres autorisés, magasin)

**Fichiers :** `ruche-image/src/{pull,store,allow}.rs`, tests `ruche-image/tests/*.rs`.

**Interfaces :**
- Produit : `async fn ensure(image: &ImageRef, allowed: &[String], store: &ImageStore) -> Result<RootfsLayers>` ; `ImageStore::open(dir)` adressé par empreinte, couches décompressées une fois ; `RootfsLayers { lower_dirs: Vec<PathBuf>, config: ImageConfig }` ; `fn gc(&self, keep: &[Digest])`.

- [ ] **Étape 1 : tests qui échouent** — `registry_not_allowed_refused` ; `digest_mismatch_refused` (registre de test qui sert une couche altérée) ; `layers_deduplicated` (deux images partageant une couche → un seul dossier) ; `whiteouts_applied` (`.wh.` supprime le fichier) ; `path_traversal_in_layer_refused` (`../../etc/passwd` dans le tar → erreur). Registre de test : petit serveur hyper en mémoire dans `tests/support`.
- [ ] **Étapes 2–4, Étape 5 :** commit `add oci image pulling with allowlist and content store`.

### Tâche 13 : runtime durci (maison)

Décision du propriétaire (2026-12-19) : pas de libcontainer (dépendance `pathrs` sous MPL-2.0 OR LGPL-3.0).

**Fichiers :** `ruche-runtime/src/{spec,container,seccomp,landlock,cgroup,instance,rootfs,probe}.rs` ; tests `ruche-runtime/tests/{spec,status}.rs` et `ruche/tests/runtime.rs` (intégration, VM).

**Interfaces :**
- Consomme : `ImageConfig`, `RootfsLayers::lower_dirs`, `Cpu`, `Memory`.
- Produit :
  - `fn build_spec(cfg: &ContainerConfig, rootfs: &Path, uid_range: UidRange, netns: Option<&Path>) -> Result<ContainerSpec, RuntimeError>` : userns (`0 → uid_range.start`, 65 536), racine en lecture seule, `tmpfs` `/tmp` `/run` bornés, `no_new_privs`, capacités `CHOWN, DAC_OVERRIDE, FOWNER, SETUID, SETGID, NET_BIND_SERVICE, KILL`, masquage `/proc/kcore` etc. Utilisateur résolu dans `/etc/passwd` de l'image (`R0402`), commande vide refusée (`R0403`).
  - `Runtime::new(state_root, cgroup_root, helper)`, `prepare_cgroups()`, `async create(&ContainerSpec) -> Result<u32>` (relance `ruche __run`, erreurs d'`exec` remontées : `R0405`), `async stop(id, grace)`, `status(id) -> InstanceStatus { Running(pid) | Exited(Option<i32>) | Unknown }`, `set_resources(id, Cpu, Memory)` (`R0410` sous l'usage), `remove(id)`.
  - `rootfs::mount_rootfs(helper, dir, lower_dirs, uid_range, mountpoints) -> Result<PathBuf>` (couches idmappées + squelette), `unmount_rootfs(dir)`.
- **Étape 0 (essai) :** fait. libcontainer compile en musl sans libseccomp, mais impose pathrs : refusé.

- [x] **Étape 1 : tests** — unitaires : `rootfs_readonly`, `no_new_privs_set`, `caps_minimal`, `userns_mapped_to_range`, `process_from_image_and_service`, `unknown_user_refused`, `empty_command_refused`, `seccomp_filter_denies_dangerous_syscalls`, `status_unknown_when_cgroup_unreadable` ; VM (`#[ignore]`) : `probe_runs_and_exits_0`, `bad_command_reported_at_create`, `container_root_is_unprivileged_on_host`, `seccomp_blocks_keyctl`, `landlock_blocks_write_outside_allowed`, `rootfs_write_fails`, `hot_resize_memory`, `resize_below_usage_refused`, `stop_forwards_sigterm_and_records_exit`, `image_layers_idmapped_and_shared`.
- [x] **Étapes 2–4 :** `scripts/it-vm.sh up` puis `scripts/it-vm.sh test -p ruche --test runtime`.
- [x] **Étape 5 :** commit `add hardened container runtime`.

### Tâche 14 : réseau (ponts, IPAM, nf_tables, ports)

**Fichiers :** `ruche-net/src/{ipam,ports,netlink,nft,link}.rs`, tests `ruche-net/tests/{alloc,nft,link}.rs`.

**Interfaces (livrées) :**
- `Ipam` (sérialisable, gardé dans l'état) : `project(&ns) -> ProjectNet { bridge, subnet, prefix, gateway }` (un /24 de `10.88.0.0/16`, pont `rb-<hachage>`), `instance(&ns, id) -> Ipv4Addr`, `release_project`, `release_instance`.
- `PortRange { start: 30000, len: 300 }` : `allocate(&porte, quota) -> u16` dans `30010..=30299` (`R0502` quota, `R0501` épuisé), `release`, `assigned_ports()` ; `reserved_ports_sysctl(existant, &range) -> String`.
- `nft::rules(&FirewallSpec)`, `nft::apply(&FirewallSpec)` : table `inet ruche` remplacée en un lot atomique par notre encodeur netlink ; depuis les ponts seuls DNS (53) et les ports du proxy de sortie sont permis vers l'hôte ; pas de transit vers ou depuis les ponts ; plage fermée sauf ports attribués.
- `link::{create_netns, delete_netns, ensure_bridge, attach, delete_link, host_veth}` : `eth0` dans le netns, sans route par défaut.

- [x] **Étape 1 : tests** — `ipam_unique_subnets`, `ipam_instance_addresses`, `ipam_exhaustion_error`, `port_allocator_bounds`, `reserved_ports_never_allocated`, `reserved_ports_sysctl_value`, `range_closed_by_default`, `assigned_port_opened_before_range_drop`, `containers_reach_only_dns_and_proxy_on_host`, `nft_messages_golden` (octets de référence, validés par `applied_ruleset_matches_nft_listing` qui relit la table avec `nft`) ; VM : `same_project_can_connect`, `other_project_cannot_connect`, `container_cannot_reach_host_ssh`, `container_has_no_default_route_to_internet`, `cluster_range_closed_unless_assigned`.
- [x] **Étape 5 :** commit `add project bridges, ipam and nftables firewall`.

### Tâche 15 : volumes chiffrés et jeton d'isolement

**Fichiers :** `ruche-runtime/src/volume.rs`, `ruche-reconcile/src/fencing.rs`, tests `ruche-runtime/tests/fence.rs`, `ruche-reconcile/tests/fencing.rs`, `ruche/tests/runtime.rs` (VM).

**Interfaces (livrées) :**
- `volume::add_key(fs_path, &[u8; 64]) -> [u8; 16]` (identifiant fscrypt v2), `remove_key(fs_path, &id)`, `ensure_volume(root, ns, nom, &id, UidRange) -> PathBuf` (dossier fscrypt v2 AES-256-XTS/CTS, possédé par le root du conteneur), `write_fence(vol, epoch)`, `check_fence(vol, epoch) -> Result<(), Stale>` (fichier `<vol>.fence` hors du montage).
- `fencing::acquire(&StateNode, VolumeKey, previous_stopped) -> Result<u64, FenceError>` (`R0601` si l'instance précédente n'est pas confirmée arrêtée).
- Option `size` des volumes : **non appliquée au jalon 1** (quota projet ext4 repoussé) ; documentée comme indicative.

- [x] **Tests** — `acquire_requires_previous_stopped`, `epoch_increases`, `stale_epoch_refused` ; VM : `volume_unreadable_without_key`, `container_writes_its_encrypted_volume`.
- [x] **Commit** `add encrypted namespace volumes and fencing tokens`.

### Tâche 16 : DNS interne

**Fichiers :** `ruche-dns/src/lib.rs`, tests `ruche-dns/tests/dns.rs`.

**Interfaces (livrées) :**
- `zone_for(&ns, &Store, addrs: &dyn Fn(&ServiceSpec) -> Vec<Ipv4Addr>) -> Zone` : noms `<svc>.<projet>.<equipe>.ruche.internal.` des services atteignables (`can_reach`), domaines des `envol` du projet ; `Zone::search_domain()` pour `resolv.conf`.
- `DnsServer::bind(addr, watch::Receiver<Arc<Zone>>, upstream) -> DnsServer`, `local_addr()`, `run()` : UDP + TCP ; amont seulement pour les domaines d'`envol` (exact, ou `*.` pour les sous-domaines), sinon NXDOMAIN.

- [x] **Tests** — `zone_contains_own_services`, `zone_contains_exported_parent_service`, `zone_excludes_sibling_project`, `internal_names_answered`, `nxdomain_for_external_without_envol`, `external_resolved_when_listed_in_envol`, `zone_updates_on_event`.
- [x] **Commit** `add per-namespace internal dns`.

### Tâche 17 : réconciliateur, sondes et mises à jour

**Fichiers :** `ruche-reconcile/src/{plan,probe,reconciler}.rs`, tests `ruche-reconcile/tests/{plan,probe,reconciler}.rs`.

**Interfaces livrées :**
- `plan::plan(&Desired, &[Instance], backoff_left, failed_config) -> Vec<Action>` (fonction pure) ; `Action { Create{config}, Stop{id, grace}, Resize{id, cpu, memory}, Forget{id}, RolloutFailed{config}, Wait{reason} }` ; `InstanceState { Creating, Starting, Ready, Unhealthy, Stopping, Stopped, Unknown }` ; `restart_delay(n)` = 2^(n−1) s plafonné à 5 min.
- `probe::{tcp, http}` (GET HTTP/1.0, 2xx/3xx, chemin contrôlé contre l'injection d'en-têtes) ; la sonde exec passe par `Driver::probe`.
- `Reconciler<D: Driver, S: Secrets, F: Fencer>` : `adopt()`, `tick(&specs, now)`, `status()`, `endpoints()` (`watch` des instances prêtes par `namespace/nom`). Le temps est passé à `tick`, d'où des tests sans horloge réelle.
- Identifiants d'instance `{nom}-{hash ns 8}-{hash config 8}-{n}` (≤ 64 caractères) : l'adoption après redémarrage se fait sans base. L'empreinte de configuration exclut les ressources (changées à chaud) et inclut les valeurs résolues des secrets.
- Retour arrière : la dernière version saine (`last_good`) redevient la cible quand la nouvelle échoue, avec ou sans état.

- [x] **Étape 1 : tests qui échouent** (runtime factice, horloge simulée) : `creates_missing_instance`, `restart_backoff_1_2_4_capped_5min`, `unknown_is_never_stopped`, `restart_of_ruche_adopts_running_instances`, `stateless_rollout_overlaps`, `stateless_rollout_failed_keeps_old`, `stateful_replace_waits_for_stop_then_fences`, `stateful_rollback_on_probe_failure`, `locked_secrets_wait_not_fail`, `probe_tcp`/`probe_http_*`/`probe_exec_through_driver`, `hot_resize_emits_resize_not_restart`, plus `removed_service_is_stopped` et `instance_ids_fit_runtime_limits`.
- [x] **Étapes 2–5 :** implémentation, 27 tests verts, commit `add reconciliation loop with probes and rollouts`.

### Tâche 18 : proxy (portes, envols et socle)

**Fichiers :** `ruche-proxy/src/{cidr,error,validate,table,certs,io,ratelimit,https,tcp,egress,lib}.rs`, tests `ruche-proxy/tests/{validate,ingress,egress}.rs`, mesure `ruche-proxy/examples/idle.rs`.

**Interfaces livrées :**
- `validate::{validate_porte(&PorteSpec, &PorteContext), validate_envol(&EnvolSpec, Option<&[&EnvolSpec]>), effective_domains(&[&NamespaceSpec])}` ; codes `R0701` domaine non attribué, `R0702` cible absente, `R0703` contraire au socle, `R0704` quota de ports, `R0705` valeur invalide, `R0710` envol plus large que le parent (la plage `R05xx` est déjà prise par `ruche-net`).
- `RouteTable { tls_min, hsts, rate_limit_per_ip, https: Vec<HttpsRoute>, tls: Vec<TlsRoute>, egress: Vec<EgressNamespace> }`, immuable, diffusée par `watch` ; `https_route`, `needs_port_80`, `tls_route`, `egress_allowed`.
- `certs::{CertSource, StaticCerts, ACME_TLS_ALPN}` : certificat par SNI (joker accepté), certificat de défi quand le client propose `acme-tls/1`, autorités clientes par namespace.
- `run_ingress(IngressConfig, table, certs, shutdown)` : 443 en permanence, 80 ouvert/fermé selon la table, ports TLS dédiés ouverts/fermés selon la table ; `https::serve_https`/`serve_http` ; `tcp::TlsPorts`.
- `egress::{Egress, EGRESS_PORT = 3128, is_public}` : `CONNECT` selon les envols, destinations internes refusées, compteurs par (namespace, domaine).
- Étape 0 (essai) faite : voir spec §10.5 ; TLS terminé par Ruche, Pingora en moteur HTTP.

- [x] **Étape 1 : tests** : `porte_outside_assigned_domain_refused`, `porte_to_missing_service_refused`, `porte_ok_inherited_policy`, `clear_http_contradicts_hsts_policy`, `tls_porte_sources_and_quota`, `envol_cannot_widen_parent` ; `https_routes_by_host`, `tls_below_minimum_refused`, `security_headers_added`, `unknown_host_or_no_instance`, `rate_limit_returns_429`, `porte_change_without_restart`, `port_80_closed_without_explicit_porte_and_redirects_when_asked`, `tls_entree_relays_and_filters_sources`, `tls_entree_requires_client_cert_when_asked` ; `egress_allowed_domain_tunnels`, `egress_denied_domain_403`, `no_envol_means_no_egress`, `egress_refuses_internal_destinations`, `egress_only_connect`.
- [x] **Étapes 2–5 :** 20 tests verts ; RSS au repos 6,8 Mo (consigné dans le commit) ; commit `add reverse proxy with pingora, rustls, routes and baseline policy`.

### Tâche 19 : ACME et certificats chiffrés

**Fichiers :** `ruche-proxy/src/acme.rs`, tests `ruche-proxy/tests/acme.rs`, outil `scripts/get-pebble.sh`.

**Interfaces livrées :**
- `CertStore::new(Arc<dyn CertStorage>, Arc<dyn Vault>)`, implémente `CertSource` ; `load(host)`, `import(host, chaîne PEM, clé DER)`, `ensure_cert(host, &AcmeConfig, now) -> Outcome { Fresh, Issued }`, `renew_due(hosts, cfg, now)` (passe à lancer toutes les 12 h), `needs_renewal` (J-30, `RENEW_BEFORE`), `not_after(der)`.
- `trait Vault { seal(label, plain), open(label, sealed) }` et `trait CertStorage { load, store }` : branchés en T20 sur la clé du namespace plateforme et sur l'état. Seuls des octets scellés atteignent le stockage.
- `AcmeConfig { directory_url, contact, extra_roots }`, `LETS_ENCRYPT`, `LETS_ENCRYPT_STAGING` ; client HTTP propre (hyper + rustls `ring`) pour instant-acme, sans aws-lc.
- Codes `R0720` (autorité), `R0721` (validation refusée), `R0722` (stockage, coffre).
- Défi TLS-ALPN-01 : certificat de défi (`acmeIdentifier`) servi par le résolveur SNI quand le client propose `acme-tls/1` ; la connexion s'arrête après la poignée de main.

- [x] **Étape 1 : tests** : `not_after_reads_der`, `renews_when_30_days_left` (dont : l'ancien certificat reste servi si le renouvellement échoue), `cert_stored_encrypted`, et contre **Pebble** (MPL-2.0, outil de test jamais lié ; `RUCHE_PEBBLE=… cargo test -p ruche-proxy -- --ignored`) `issues_cert_via_tls_alpn01_and_reuses_account` : émission réelle via le proxy, chaîne vérifiée contre la racine Pebble, compte enregistré une seule fois pour deux domaines, relecture après redémarrage.
- [x] **Étapes 2–5 :** 4 tests verts (Pebble compris) ; commit `add acme certificate management`.

### Tâche 20 : assemblage du démon et tranche verticale de bout en bout

**Fichiers :** `crates/ruche/src/main.rs` (`server`, `init`, `unlock`), `packaging/ruche.service`, `tests/e2e/` (scripts lancés dans la VM).

**Interfaces :**
- Produit : `ruche server` démarre dans l'ordre : état → audit → secrets (verrouillé si pas de parts) → réseau → DNS → proxy → réconciliateur → API ; arrêt propre sur SIGTERM (instances laissées en marche) ; `PR_SET_CHILD_SUBREAPER`.

**Découpage à l'exécution :** T20a (fait) : `init`, `server`, `unlock`, clés de namespace, test hôte `init_unlock_apply_restart`. T20b (fait) : pilote de conteneurs et sous-systèmes du nœud, test VM `server_runs_service_end_to_end`. T20c : proxy et ACME branchés, unité systemd, `e2e_web_behind_tls`.

**Livré en T20b :**
- `crates/ruche/src/driver.rs` : `RuntimeDriver` (implémente `ruche_reconcile::Driver`) : registres effectifs → `ruche_image::ensure` → plage d'uid et adresse du projet → volumes (clé fscrypt dérivée de la clé du namespace, époque écrite) → racine overlay, netns, pont, veth → `resolv.conf`/`hosts`/`hostname` liés en lecture seule → `Runtime::create`. `net.json` dans le dossier d'instance pour la reprise. Échec de création : tout est démonté et l'adresse rendue.
- `crates/ruche/src/alloc.rs` : sous-réseaux, adresses et tranches d'uid du nœud (tranche 0 laissée aux `subuid` usuels), gardés dans l'état (blob `node/1/alloc`).
- `crates/ruche/src/node.rs` : pare-feu nftables de base et réservation 30000–30299 ; `Reconciler` (secrets via le trousseau, jetons d'isolement via `BumpFence`) ; boucle d'une seconde ; DNS de chaque projet sur sa passerelle, zone recalculée à chaque tour ; changements d'état des services journalisés.
- Options de `ruche server` : `--miroir registre=url` (répétable ; HTTP seulement vers la boucle locale) et `--cgroup` (caché, défaut `/sys/fs/cgroup/ruche`, hors du cgroup du service pour que les conteneurs survivent à un redémarrage).
- Dossier de données en 0711 (traversable par les uid des conteneurs, pas listable) ; `state/` 0700, `master.check` et `audit.log` 0600.
- Test VM : image tirée d'un registre local, secret injecté (absent de `get` et du journal d'audit), DNS par nom complet, volume chiffré inscriptible avec époque 1, pare-feu présent, redémarrage du démon sans toucher au conteneur (verrouillé puis déverrouillé), suppression qui nettoie instance et cgroup.
- Reste connu : sonde `exec` non branchée (les services utilisent HTTP ou TCP) ; propriétaire d'un volume neuf = root du conteneur (à aligner sur l'utilisateur de l'image pour n8n, T22).

**Livré en T20c :**
- `crates/ruche/src/routes.rs` : contrôles de l'`apply` dépendant de l'état (portes : domaines, cible, socle, quota ; envols : pas plus large que le parent ; namespace : quota de ports ≤ parent), branchés dans l'API par `ApiContext::validate` (422 avec diagnostics, refus audité) ; table de routage construite à chaque tour (instances prêtes → amonts, ports dédiés attribués et rendus, sources du socle par défaut, sorties par projet).
- `crates/ruche/src/edge.rs` : entrée (`run_ingress` sur `--https`, 80 seulement si une porte le demande), sortie sur `passerelle:3128` de chaque projet, `CertStore` scellé par la clé du namespace plateforme et stocké dans l'état (blobs `proxy/…`, écriture par une tâche, copie mémoire en attendant), boucle ACME après déverrouillage.
- Options : `--https`, `--http`, `--acme-annuaire` (Let's Encrypt par défaut), `--acme-contact`, `--acme-racine`.
- `packaging/ruche.service` : `KillMode=process`, conteneurs hors du cgroup de l'unité.
- Tests : `routes` (6 tests hôte), `state_validator_refusal_is_422_and_audited` (API), `e2e_tls.rs` (VM, systemd, Pebble avec validation TLS-ALPN-01 réelle). Le harnais Pebble est partagé (`ruche-proxy/tests/support/pebble.rs`), les outils des tests VM du démon aussi (`crates/ruche/tests/common`).

- [x] **Étape 1 : tests e2e qui échouent** (`RUCHE_IT=1`, VM) — `e2e_web_behind_tls` : `ruche init`, `unlock`, `apply` d'un namespace, d'une policy, d'un service web et d'une `porte` → `curl --resolve` HTTPS renvoie 200 (certificat Pebble). `e2e_restart_keeps_containers` : `systemctl restart ruche` → le pid du conteneur web est inchangé. `e2e_secret_injected` : variable d'environnement visible dans le conteneur, absente de `ruche get` et du journal d'audit.
- [x] **Étapes 2–4 :** verts dans la VM ; sortie collée dans le rapport.
- [x] **Étape 5 :** commit `wire ruche server end to end`.

### Tâche 21 : banc de mesure

**Fichiers :** `bench/README.md`, `bench/cloud-init.yaml`, `bench/run.sh`, `bench/k3s/{install.sh,manifests/*.yaml}`, `bench/ruche/{install.sh,objects/*.toml}`, `bench/services/images.lock` (empreintes communes), `bench/measure/` (crate Rust séparé).

**Interfaces :**
- Produit : `bench/run.sh <k3s|ruche> <platform|services|startup> --runs 5` → `bench/results/<date>/<plateforme>-<phase>.csv` ; `measure summarize results/<date>` → `summary.md` avec médianes, écarts, surcoût et verdict « critère atteint / non atteint ».
- `measure` : `fn sample(root: &Path, service_cgroups: &[PathBuf]) -> Sample { total_mem, services_mem, total_cpu_usec, services_cpu_usec }` ; `fn overhead(samples) -> Overhead`.

- [ ] **Étape 1 : tests qui échouent** (`bench/measure`) — `parses_cpu_stat`, `parses_memory_current`, `overhead_subtracts_services`, `verdict_requires_both_ram_and_cpu`, `median_of_runs`.
- [ ] **Étapes 2–4 :** tests verts ; un passage complet des deux plateformes sur une VM neuve ; `summary.md` versionné dans `bench/results/`.
- [ ] **Étape 5 :** commit `add reproducible k3s vs ruche benchmark`.

**Livré (2026-12-20) :** l'interface a changé pour garder chaque passage dans une VM jetable : `bench/qemu.sh <k3s|ruche> [--runs N --settle S --window S]` sur l'hôte crée la VM, y lance `bench/run.sh <plateforme> --run N --out DIR` (les trois phases d'affilée) et rapatrie `<plateforme>-{platform,services}-<n>.csv` et `<plateforme>-startup.csv` ; `measure sample` et `measure summarize DIR` comme prévu. Les vraies images ont demandé des correctifs dans Ruche : couches en double dédupliquées (ELOOP d'overlay), volume neuf au propriétaire et au mode du dossier de l'image, `HOME` lu dans `/etc/passwd`, sortie rouvrable par la charge utile (règle Landlock sur le journal), champ de service `tmpfs`, fins d'instance journalisées avec la fin de leur sortie, objets rangés en JSON dans le journal Raft (un champ ajouté cassait la relecture postcard). Écarts au protocole : voir `bench/README.md`.

### Tâche 22 : services du propriétaire et vérification du critère

**Fichiers :** `examples/maison/{namespaces,services,portes,envols,secrets}/*.toml`, `docs/guide-demarrage.md`.

- [ ] **Étape 1 :** objets TOML pour n8n, PostgreSQL (volume chiffré, service avec état), application web + entrées HTTPS, et une `envol` pour les API appelées par n8n. Test : `ruche apply -f examples/maison --dry-run` sans diagnostic (test CLI).
- [ ] **Étape 2 :** déploiement dans la VM, `n8n` se connecte à PostgreSQL (sonde verte), redémarrage de PostgreSQL → jeton incrémenté, n8n se reconnecte.
- [ ] **Étape 3 :** banc complet ; si le critère n'est pas atteint, rapport des postes de consommation (proxy, état, tokio) et propositions, **sans** déclarer le jalon terminé.
- [ ] **Étape 4 :** guide de démarrage (installation, `check`, `init`, parts Shamir, premier service) relu en le suivant pas à pas dans une VM neuve.
- [ ] **Étape 5 :** commit `add owner services and milestone 1 report`.

**Fait (2026-12-20) :** `examples/maison` (dossiers numérotés dans l'ordre d'application, test CLI `owner_examples_validate`), guide `docs/guide-demarrage.md` suivi dans une VM neuve, redémarrage de PostgreSQL vérifié (jeton 1 → 2, n8n de nouveau prêt), rapport `docs/rapport-jalon-1.md`. Critère atteint sur un passage sans KVM, 5 passages sur VM KVM encore à faire. Corrigé en route : un zombie par instance terminée (test VM `exited_init_is_reaped`).

### Tâche 23 (conditionnelle, proposition 4) : vérification des signatures d'images

**Fichiers :** `ruche-image/src/sign.rs`.

- [ ] Politique `signature = "required" | "warn"` par namespace (héritée, un enfant ne peut que durcir). Tests : `unsigned_refused_when_required`, `unsigned_warns_and_audits_when_warn`, `valid_cosign_signature_accepted` (clé de test), `child_cannot_relax_policy`. Mesurer l'impact sur la taille du binaire et la RAM, le noter dans le commit. Commit `add cosign image signature verification`.

### Tâche 24 (conditionnelle, proposition 1) : déverrouillage par TPM

**Fichiers :** `ruche-secrets/src/tpm.rs` (feature `tpm`).

- [ ] Scelle la clé maître dans le TPM (PCR 7) en plus des parts Shamir. Tests avec `swtpm` dans la VM : `unseal_on_same_boot_state`, `fallback_to_shamir_when_no_tpm`. Si la liaison statique de `tpm2-tss` avec musl échoue, s'arrêter et le signaler. Commit `add tpm-sealed master key`.

---

## Couverture de la spec

| Spec | Tâches |
|---|---|
| §3 workspace, binaire unique | 1, 20 |
| §4 TOML, erreurs, versions | 2, 3, 10 |
| §5 état Raft, bus, redb | 4, 5 |
| §6 cycle de vie, isolement, ressources à chaud | 13, 15, 17 |
| §7 runtime | 12, 13 |
| §8 sécurité (secrets, audit, isolation, disque, images, TPM) | 6, 7, 11, 13, 15, 23, 24 |
| §9 namespaces | 8, 14, 16 |
| §10 réseau, DNS, proxy, ACME, ports | 14, 16, 18, 19 |
| §11 commandes | 10, 11, 20 |
| §12 banc | 21, 22 |
| §14 contraintes | 1 (et chaque commit) |

`ruche node evict` et `ruche join` : commandes présentes (tâche 10), effet réel au jalon multi-nœud.
