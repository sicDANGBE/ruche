# Ruche jalon 2 : plan d'implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Objectif :** déboguer un service en production sans toucher à l'application ni voir ses secrets, tracer l'instance réelle seulement avec une clé de 15 minutes et une trace complète, puis n'admettre que des images durcies.

**Architecture :** deux parties livrées l'une après l'autre, chacune utilisable seule. Partie 1 (tâches 1 à 16) : `ruche debug`, personnes et droits, MFA, clé de traçage, audit, service de trace optionnel. Partie 2 (tâches 17 à 22) : contrôle du profil des images, niveaux d'admission, `ruche harden`. Tout passe par le démon ; le conteneur de débogage réutilise le runtime maison du jalon 1.

**Pile :** celle du jalon 1, **sans nouvelle dépendance externe**. TOTP, signature Ed25519 et signature S3 reposent sur `ring` 0.17 (déjà dans l'arbre par rustls), à déclarer dans `[workspace.dependencies]`. Nouveau crate interne : `ruche-debug`.

**Spec :** `docs/superpowers/specs/2026-12-20-ruche-images-design.md` (PR 2, à fusionner avant l'implémentation) : §9 et §10 pour la partie 1, §3, §4, §7.3 et §8 pour la partie 2.

## Contraintes globales

- Toutes les contraintes du plan du jalon 1 restent valables : un binaire statique musl x86_64 et aarch64, `clippy -D warnings`, `cargo deny`, licences permissives seulement, `#![forbid(unsafe_code)]` sauf `ruche-runtime` et `ruche-net`, TOML à deux niveaux, erreurs avec code, ligne et aide, un commit par tâche, sortie des tests montrée.
- Tests qui demandent root : `#[ignore]`, lancés par `scripts/it-vm.sh test` (« VM » dans les tâches).
- L'application déboguée n'est jamais redémarrée, ni modifiée, et ses limites de ressources ne sont pas partagées.
- Le débogage ne lit jamais l'environnement ni les secrets de l'application, hors traçage sur clé.
- Conteneur de débogage, défauts : `0,25` CPU, `128 Mio`, poids CPU minimal (`cpu.weight = 1`), durée `30 min` ; au plus 4 sessions à la fois par nœud et 4 h par session (ces deux plafonds sont proposés ici).
- Clé de traçage : valable `15 minutes`, une instance, une session, usage unique. Une seule session de traçage à la fois par instance.
- Une action de traçage s'écrit dans l'audit **avant** d'être faite. Si l'audit ne peut pas écrire, l'action est refusée ou la session coupée.
- Aucune valeur de secret dans l'audit, les journaux ou un fichier du disque.
- L'état du jalon 1 doit s'ouvrir tel quel : nouvelles variantes de `Kind`, `Object`, `Command` et `Applied` **à la fin** (postcard dépend de l'ordre) ; nouveaux champs d'objets avec `#[serde(default)]` ; `Snapshot` inchangé, les nouvelles données vont dans les blobs.
- Mettre à jour Ruche ne doit remplacer aucune instance en marche : un nouveau champ n'entre dans `config_hash` que s'il a une valeur non vide.
- Codes d'erreur : `R10xx` débogage et traçage, `R11xx` personnes, droits et MFA, `R12xx` audit et service de trace, `R08xx` profil d'image.
- Au repos (aucune session), RSS du démon ≤ 10 Mio (seuil proposé ; environ 8 Mio au jalon 1).

## Points d'attention pour la revue

1. **Mise à jour depuis le jalon 1 avec des services en marche** : l'état s'ouvre, aucune instance n'est remplacée, les namespaces existants gardent `compat`. Tests dans les tâches 2 et 19.
2. **Coupure pendant une session de traçage** (démon tué, réseau du poste perdu) : la session meurt aussitôt, l'application continue. Tests dans les tâches 7 et 13.
3. **Débogueur qui met l'application en pause plus de 30 s** (point d'arrêt `gdb`) : la sonde échoue et Ruche remplace l'instance. L'ouverture de session l'annonce ; la fermeture est tracée avec sa raison. Test dans la tâche 13.
4. **Variable en clair qui contient en fait un secret** (`DB_PASSWORD = "x"` dans `[env]`) : `ruche debug env` doit la masquer. Test dans la tâche 9.
5. **Clé ou certificat de test livré dans une image publique** (paquets Python ou Node) : P10 bloque, l'exception par chemin exact débloque et reste dans l'audit. Test dans la tâche 19.

## Écarts par rapport à la spec

Trouvés en écrivant le plan. Les cinq premiers sont plus stricts que la spec ou équivalents ; le sixième assouplit une règle.

| # | Spec | Plan | Raison |
|---|---|---|---|
| E1 | Débogage dans l'espace de processus de l'application, avec `hidepid` | Espace de processus séparé ; la liste vient de `ruche debug ps` | Avec `hidepid`, le débogage ne verrait rien de toute façon. Séparé, il n'y a plus de `/proc` de l'application à protéger. Remplace aussi `rps` : pas de socket du bac à sable vers le démon |
| E2 | Certificat de traçage | Clé signée Ed25519 par une autorité propre au namespace, même contenu | Même garantie, vérifiable par un autre nœud plus tard, sans analyseur X.509 |
| E3 | Capture des 96 premiers octets | Coupe exacte après l'en-tête TCP ou UDP, jamais de contenu | 96 octets laissent passer 30 à 40 octets de données, assez pour un mot de passe Redis. Capture complète non livrée : aucun droit « lire un secret » n'existe dans Ruche |
| E4 | Saisie relevée sur le terminal | Traçage en mode ligne : chaque ligne est écrite dans l'audit, puis transmise | Relever des touches ne donne pas la commande réelle (historique, complétion) |
| E5 | Signaux sur liste blanche | `SIGQUIT` seul, et seulement si le programme l'intercepte | `SIGUSR1` ouvre l'inspecteur de Node sur `127.0.0.1:9229`, d'où l'on lit tout l'environnement ; `SIGQUIT` non intercepté tue l'application |
| E6 | P4 (couches aplaties) obligatoire en `durci` | P4 signalé, non bloquant ; `harden` ajoute une couche de correction au-dessus | Aplatir chaque image supprime le partage des couches entre services, donc la densité visée au §5.2 |

Reportés : niveau `signé`, cosign et TPM (décision du 2026-12-22), `--minimal`, scan de failles P7, lancement d'essai de `harden` (§6), vidages mémoire chiffrés, traçage eBPF.

## Vérifié avant d'écrire (2026-12-22, noyau 6.18, prototype C)

- Depuis un user namespace voisin, `/proc/<pid>/environ` et `/proc/<pid>/root` : refusés. `/proc/<pid>/cmdline` : lisible, d'où E1.
- Session entrée dans le user namespace de la cible, uid 65534 : `strace -p 1` s'attache avec `CAP_SYS_PTRACE` ; il faut aussi `CAP_KILL`, sinon il ne se détache pas proprement.
- **Landlock bloque le traçage** : un traceur sous Landlock ne peut pas s'attacher. La session de traçage tourne donc sans Landlock (seccomp, capacités et racine isolée restent).
- `seccomp` avec notification : le démon reçoit chaque `execve` avant qu'il ait lieu ; si l'écouteur se ferme, tout `execve` échoue. `seccompiler` ne sait pas produire ce filtre : programme BPF à la main.
- Yama : les valeurs 0 à 2 doivent convenir (lecture du code du noyau, non essayé ici), 3 interdit tout traçage. À confirmer en VM (tâche 13).

## Défauts du jalon 1 corrigés ici

- **Secrets en clair sur le disque.** `Runtime::create` écrit l'environnement résolu dans `instances/<id>/spec.json`, en mode 0644, sous des dossiers traversables. Tout compte local de la VM peut le lire (le nom de l'instance se voit dans `/sys/fs/cgroup/ruche`). Tâche 1, à livrer en premier et séparément.
- **Audit silencieux en cas d'échec, et `ruche audit verify` sans point de contrôle** : une fin de journal effacée n'est pas vue. Tâche 3.
- **Seul root peut utiliser l'API** : le droit de déboguer n'aurait aucun sens. Tâche 4.

---

## Structure des fichiers

```
crates/
  ruche-debug/     src/{lib,cle,totp,mfa,trame,saisie,ps,capture}.rs   (nouveau, sans E/S réseau)
  ruche-config/    objects.rs, validate.rs  (+ Personne, Droit, champs de service, secret, namespace, policy)
  ruche-audit/     src/{lib,copie}.rs       (+ détails, réparation ; copie = envoi S3)
  ruche-authz/     src/lib.rs               (+ droits de débogage)
  ruche-secrets/   src/lib.rs               (+ autorité Ed25519 scellée)
  ruche-runtime/   src/{debug,garde,execwatch}.rs (nouveaux) ; container.rs, spec.rs, rootfs.rs, seccomp.rs
  ruche-image/     src/{faits,profil,sbom,harden}.rs (nouveaux)
  ruche-api/       src/{server,debug,audit,images}.rs (routes par domaine), client.rs
  ruche-cli/       src/{lib,debug,mfa,secret,image}.rs
  ruche/           src/{debug,trail,admission}.rs (nouveaux) ; driver.rs, daemon.rs, keyring.rs
```

---

# Partie 1 : débogage et traçage

### Tâche 1 : plus aucun secret sur le disque

**Fichiers :** `ruche-runtime/src/{spec,instance,container}.rs`, `ruche/src/driver.rs` ; tests `ruche-runtime/tests/spec.rs`, `ruche/tests/{runtime,node}.rs`.

**Interfaces :**
- Produit : `struct Confidentiel { env: Vec<String>, fichiers: Vec<FichierSecret> }`, `struct FichierSecret { chemin: String, contenu: Vec<u8> }` (`Zeroize` à la destruction, `Debug` masqué) ; `ContainerSpec.env` disparaît ; `Runtime::create(&self, spec: &ContainerSpec, secret: Confidentiel) -> Result<u32, RuntimeError>` ; `build_spec(...) -> Result<(ContainerSpec, Confidentiel), RuntimeError>` ; `Runtime::purger_specs(&self) -> usize`.

- [ ] **Étape 1 : tests qui échouent** — `spec_json_has_no_env` (JSON sérialisé sans clé `env`) ; `purge_removes_env_from_old_spec` (un `spec.json` du jalon 1 est réécrit sans `env`, mode 0600) ; VM : `secret_value_absent_from_data_dir` (service avec un secret connu : `grep -r` de la valeur dans tout le dossier de données ne trouve rien) ; VM : `spec_unreadable_by_other_user` (uid 1500 → refusé).
- [ ] **Étape 2 :** lancer ces tests → échecs.
- [ ] **Étape 3 :** passer `Confidentiel` à `ruche __run` par l'entrée standard (longueur sur 4 octets puis JSON) ; `spec.json` créé en 0600 dès l'ouverture ; `purger_specs` appelé au démarrage du démon, avant `adopt`.
- [ ] **Étape 4 :** tests verts, `scripts/gate.sh`.
- [ ] **Étape 5 :** documenter dans `docs/guide-demarrage.md` : après la mise à jour, changer les secrets si d'autres comptes existent sur la VM. Commit `keep resolved secrets off disk`. **Pull request à part, à fusionner sans attendre la suite.**

### Tâche 2 : secrets en fichiers et réglages de débogage d'un service

**Fichiers :** `ruche-config/src/{objects,validate}.rs`, `ruche-reconcile/src/reconciler.rs`, `ruche-runtime/src/{spec,container}.rs`, `ruche/src/{driver,routes}.rs` ; tests associés, `ruche-state/tests/raft.rs`.

**Interfaces :**
- Consomme : `Confidentiel` (tâche 1).
- Produit :
  - TOML du service : section `[secrets]`, `nom-du-secret = "/run/secrets/db"` ; racine `trace = "autorise" | "refuse"` (défaut `refuse`).
  - TOML du secret : `usage = "service" | "debug"` (défaut `service`), `remplace = "db-url"` (seulement avec `usage = "debug"`).
  - `ServiceSpec { …, secret_files: BTreeMap<Name, String>, trace: bool }` ; `SecretSpec { …, usage: Usage, replaces: Option<Name>, generated: Option<u16>, modified: Option<SystemTime> }` (les deux derniers remplis par le serveur à l'`apply`).
  - `Driver::create(&self, id, spec, env, files: &[(String, String)], epoch)` ; `config_hash(spec, env, files)`.

- [ ] **Étape 1 : tests qui échouent**
  - `secret_file_must_live_under_run_secrets` : `/etc/db` ou `/run/secrets/../x` → `R0204`.
  - `service_cannot_use_debug_secret` → `R0205` à l'`apply`.
  - `secret_in_env_suggests_file` → avertissement `W0202`, aide avec la section `[secrets]` à écrire.
  - `config_hash_unchanged_for_milestone1_specs` : valeur figée calculée sur `main` avant la modification.
  - `trace_change_replaces_instance` : passer à `autorise` change `config_hash`.
  - `opens_milestone1_state` : un `raft.redb` produit par `main` (rangé dans `tests/fixtures/`) s'ouvre et rend les mêmes objets.
  - `usage_change_needs_new_value` : changer `usage` sans `valeur` ni `generer` → `R0240`.
  - VM : `secret_file_mode_0400_owned_by_user` ; `core_dump_limit_is_zero` ; `secret_file_absent_from_host_view` (rien sous `rootfs/run/secrets` côté hôte).
- [ ] **Étapes 2–4 :** tmpfs `/run/secrets` (1 Mio, 0711, remonté en lecture seule) rempli par l'init du conteneur avant la baisse des droits ; `RLIMIT_CORE = 0`. Tests verts.
- [ ] **Étape 5 :** passer PostgreSQL de `examples/maison` à `POSTGRES_PASSWORD_FILE`. Commit `mount secrets as files and add trace opt-in`.

### Tâche 3 : audit détaillé, vérifiable et obligatoire

**Fichiers :** `ruche-audit/src/lib.rs`, `ruche/src/trail.rs`, `ruche-api/src/{server,audit}.rs`, `ruche-cli/src/lib.rs` ; tests `ruche-audit/tests/chain.rs`, `ruche-api/tests/api.rs`.

**Interfaces :**
- Produit :
  - `AuditEntry` gagne `details: Option<serde_json::Value>`, inclus dans le hachage **seulement s'il est présent**.
  - `trait Trail: Send + Sync { fn record(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>>; fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>>; }`. `record` : actions ordinaires, point de contrôle toutes les 100 entrées. `commit` : fichier synchronisé, puis `Command::AuditHead` validé dans Raft, puis retour. Remplace `Arc<Mutex<AuditLog>>` dans `ApiContext`.
  - Routes `GET /v1/audit/verify`, `GET /v1/audit?namespace=&service=&depuis=&action=` (admin de la portée seulement). CLI : `ruche audit verify` (par le démon, avec le point de contrôle ; `--file` garde la vérification hors ligne et dit que la fin n'est pas garantie), `ruche audit list`.

- [ ] **Étape 1 : tests qui échouent** — `old_lines_still_verify` (journal du jalon 1 en fixture) ; `details_are_hashed` ; `commit_puts_every_head_in_raft` ; `commit_fails_when_file_cannot_be_written` (journal ouvert sur `/dev/full`) ; `failed_append_leaves_no_partial_line` (retour à l'ancienne taille) ; `apply_fails_when_audit_fails` (`R1201`, 503, objet non écrit) ; `verify_via_api_detects_truncation` ; `audit_list_hides_other_namespaces`.
- [ ] **Étapes 2–4 :** pour `apply` et `delete`, écrire l'entrée avant l'action, puis une seconde entrée `erreur` si l'action échoue. Tests verts.
- [ ] **Étape 5 :** commit `make audit detailed, checkpointed and fail-closed`.

### Tâche 4 : personnes, droits et accès hors root

**Fichiers :** `ruche-config/src/{objects,validate}.rs`, `ruche-authz/src/lib.rs`, `ruche/src/daemon.rs`, `ruche-api/src/server.rs` ; tests `ruche-authz/tests/matrix.rs`, `ruche/tests/server.rs`.

**Interfaces :**
- Produit :
  - Objet `personne` (namespace `plateforme` seulement) : `name = "alice"`, `uid = 1001`.
  - Objet `droit` : `name`, `namespace`, `personne = "alice"`, `droits = ["membre", "admin", "debug", "debug-tracer"]`. Vaut pour le namespace et ses projets. Le serveur ajoute `accorde_par` et `accorde_le`.
  - `Identity { name, roles, person: Option<Name>, grants: Vec<Grant> }`, `Grant { right: Right, scope: NamespacePath, by: String, at: SystemTime }`, `enum Right { Debug, DebugTracer }`.
  - `fn may_debug(id: &Identity, right: Right, ns: &NamespacePath) -> Result<Option<&Grant>, String>` ; `fn may_grant(id: &Identity, d: &DroitSpec) -> Decision`.
  - Socket en 0660, groupe `ruche`, si ce groupe existe ; sinon 0600 comme aujourd'hui.

- [ ] **Étape 1 : tests qui échouent** — `unknown_uid_has_no_rights` ; `member_cannot_grant` ; `project_admin_grants_debug_in_own_scope_only` ; `only_platform_admin_grants_admin` ; `platform_admin_has_debug_but_not_tracer` (`debug-tracer` n'est jamais implicite, même pour root) ; `tracer_implies_debug` ; `grant_records_giver_and_date` (valeurs fournies dans le TOML refusées, `R0104`) ; `right_applies_to_child_projects` ; `duplicate_uid_refused` (`R1101`) ; `deleting_person_removes_access_at_next_request` ; `body_over_1_mib_refused` (413) ; `droit_change_is_committed_to_audit` (`Trail::commit`).
- [ ] **Étapes 2–4 :** le `Resolver` lit l'état à chaque requête, pas à la connexion.
- [ ] **Étape 5 :** guide : créer le groupe, un compte Unix par personne, connexion par SSH. Commit `add people, rights and non-root api access`.

### Tâche 5 : second facteur (TOTP)

**Fichiers :** `ruche-debug/src/{totp,mfa}.rs`, `ruche/src/keyring.rs`, `ruche-api/src/debug.rs`, `ruche-cli/src/mfa.rs`.

**Interfaces :**
- Produit :
  - `fn totp(secret: &[u8], unix: u64) -> u32` : RFC 6238, HMAC-SHA1, 30 s, 6 chiffres.
  - `struct MfaState { secret: Vec<u8> /* scellé */, last_step: u64, failures: u32, locked_until: Option<u64> }`, blob `mfa/<personne>`, scellé avec la clé du namespace plateforme.
  - `fn check(state: &mut MfaState, secret: &[u8], code: &str, unix: u64) -> Result<(), MfaError>` : fenêtre ±1 pas, code jamais accepté deux fois, 5 échecs → blocage 15 min.
  - CLI : `ruche mfa inviter <personne>` (admin plateforme, code à usage unique valable 24 h), `ruche mfa enroler` (demande ce code, affiche le secret en base32 et l'adresse `otpauth://totp/Ruche:<personne>?secret=…&issuer=Ruche&algorithm=SHA1&digits=6&period=30`, exige un premier code juste), `ruche mfa reinitialiser <personne>`.

- [ ] **Étape 1 : tests qui échouent** — `rfc6238_vectors` (secret `12345678901234567890` : t=59 → `287082`, 1111111109 → `081804`, 1234567890 → `005924`, 2000000000 → `279037`) ; `code_not_reusable` ; `previous_and_next_step_accepted_only` ; `five_failures_lock_15_minutes` ; `lock_survives_restart` ; `enrol_without_invitation_refused` (`R1110`) ; `invitation_single_use_and_expires` ; `locked_vault_refuses_mfa` ; `mfa_events_committed_without_secret_or_code`.
- [ ] **Étapes 2–4 :** l'état modifié est écrit dans Raft **avant** de répondre « accepté ». Comparaison en temps constant. Codes lus sans écho.
- [ ] **Étape 5 :** commit `add totp second factor with invitation`.

### Tâche 6 : clé de traçage

**Fichiers :** `ruche-debug/src/cle.rs`, `ruche-secrets/src/lib.rs`, `ruche/src/keyring.rs`.

**Interfaces :**
- Consomme : `may_debug`, `mfa::check`, `Trail::commit`.
- Produit :
  - `struct Claims { id: [u8; 16], person: Name, namespace: NamespacePath, service: Name, instance: String, not_before: u64, expires: u64, granted_by: String }`.
  - `fn sign(authority: &Authority, c: &Claims) -> String` (`RUCHET1.<base64url JSON>.<base64url signature>`) ; `fn verify(public: &[u8; 32], text: &str, instance: &str, now: u64) -> Result<Claims, KeyError>`.
  - Autorité Ed25519 par namespace, blob `trace-ca/<namespace>`, scellée par `seal_labeled(…, "trace-ca")`, créée au premier besoin.
  - `trace` de l'instance en marche : noté dans `net.json` à sa création (`NetInfo.trace`, faux si absent) et lu là, pas dans la configuration.
  - `struct KeyRegistry` : clés émises, consommées, révoquées ; en mémoire, vidé au redémarrage (une clé émise avant est alors refusée).

- [ ] **Étape 1 : tests qui échouent** — `valid_for_15_minutes` (899 s accepté, 900 s refusé) ; `bound_to_instance` ; `single_use` ; `tampered_claims_refused` ; `other_namespace_authority_refused` ; `no_key_when_vault_locked` (`R1020`) ; `no_key_without_trace_optin` (`R1021`, aide `trace = "autorise"`) ; `optin_checked_on_running_instance_not_only_on_config` ; `refusals_are_audited`.
- [ ] **Étapes 2–4, Étape 5 :** commit `issue 15-minute tracing keys after mfa`.

### Tâche 7 : conteneur de débogage isolé

**Fichiers :** `ruche-runtime/src/{debug,garde,container,rootfs,spec}.rs`, `ruche/src/main.rs` (`__garde`) ; tests `ruche/tests/debug_runtime.rs` (VM).

**Interfaces :**
- Consomme : `Runtime`, `Confidentiel`, `mount_rootfs`.
- Produit :
  - `struct DebugSpec { id: String, base: ContainerSpec, cible: Option<PathBuf>, volumes_cible: Vec<VolumeMount>, join: Option<Join>, ttl: Duration }`, `struct Join { pid: u32 }` (utilisé aux tâches 12 et 13).
  - `rootfs::mount_debug_rootfs(helper, dir, lower_dirs, range, size: u64) -> Result<PathBuf, RuntimeError>` : overlay **inscriptible**, couche haute en tmpfs bornée à la mémoire de la session.
  - `async fn DebugRuntime::open(&self, spec: DebugSpec, secret: Confidentiel) -> Result<Console, RuntimeError>` ; `Console { master: OwnedFd, exec_listener: Option<OwnedFd>, garde: Garde }` ; `async fn close(&self, id)`.
  - `ruche __garde <cgroup> <secondes>` : processus séparé qui écrit `cgroup.kill` à l'échéance **ou** dès que le tube du démon se ferme.
  - Dossier `debug/` et cgroup `/sys/fs/cgroup/ruche-debug`, hors de la vue du réconciliateur. Au démarrage du démon, tout ce qui y reste est tué et effacé.

- [ ] **Étape 1 : tests qui échouent (VM)**
  - `sees_app_socket_on_localhost` ; `app_pid_not_visible` (ni `/proc`, ni `kill`) ; `cible_is_readonly` ; `cible_hides_private_files` (fichier 0600 de l'application → refusé) ; `cible_has_no_run_secrets`.
  - `uid_range_differs_from_app` : plage attribuée par `Alloc` sous la clé `debug/<session>`, rendue à la fin.
  - `downloads_stay_in_tmpfs_and_vanish` ; `memory_hog_killed_app_untouched` (mêmes pid et `memory.events` pour l'application) ; `no_capabilities_and_ptrace_denied` ; `tty_works` (`stty size` répond, taille modifiable).
  - `killed_daemon_kills_session` (SIGKILL du démon → cgroup vide en moins de 2 s, application vivante) ; `ttl_enforced_by_guard` ; `leftovers_cleaned_at_start`.
- [ ] **Étapes 2–4 :** pseudo-terminal ouvert dans le `devpts` du conteneur, descripteur maître renvoyé au démon par `SCM_RIGHTS`. `/cible` = montage lié en lecture seule de `instances/<id>/rootfs`, volumes en lecture seule par-dessus, `nosuid,nodev,noexec`.
- [ ] **Étape 5 :** commit `add isolated debug container runtime`.

### Tâche 8 : `ruche debug <service>`

**Fichiers :** `ruche-debug/src/trame.rs`, `ruche-api/src/{debug,client}.rs`, `ruche/src/debug.rs`, `ruche-cli/src/debug.rs`, `ruche-config` (policy).

**Interfaces :**
- Produit :
  - `enum Trame { Donnees(Vec<u8>), Ligne(String), Interruption, Fin, Taille { cols: u16, rows: u16 }, Avis(String), Cloture { raison: String, code: i32 } }` ; `fn encode(&Trame) -> Vec<u8>` ; `struct Decodeur` (1 octet de type, 4 de longueur, charge ≤ 64 Kio).
  - `POST /v1/debug/<namespace>/<service>/session` avec `Upgrade: ruche-debug/1` → 101 ; corps `{ outils, ttl, instance, net, env, secrets }`.
  - `trait Debugger` dans `ruche-api` (même modèle que `Sealer`), réalisé par `ruche/src/debug.rs`.
  - CLI : `ruche debug <service> [-n ns] [--outils <nom|ref>]… [--ttl 30m] [--instance id] [--env K=V]… [--secret nom]…`.
  - Policy : section `[debug]`, `outils = "registre/image@sha256:…"`, `outils_trace = "…"`, `depots = ["dl-cdn.alpinelinux.org", …]`. Ces deux images sont permises partout ; `--outils` passe par les registres du namespace.

- [ ] **Étape 1 : tests qui échouent** — `frame_roundtrip` ; `oversized_frame_refused` ; `session_without_debug_right_is_403_and_audited` ; `app_secret_refused_only_debug_secret_accepted` (`R1005`) ; `ttl_above_4h_refused` ; `fifth_session_refused` (`R1006`) ; `no_tools_image_configured` (`R1002`, aide avec la section à écrire) ; `no_running_instance_suggests_copie` (`R1003`) ; `open_and_close_audited` (qui, instance, empreintes d'outils, **noms** des variables et secrets, durée, raison) ; VM : `shell_echo_end_to_end` ; `client_disconnect_closes_session`.
- [ ] **Étapes 2–4 :** serveur HTTP avec `.with_upgrades()` ; terminal du poste remis en état même après une erreur ; la valeur de `--env` n'entre jamais dans l'audit.
- [ ] **Étape 5 :** recette `outils/debug/Dockerfile` et `outils/debug-trace/Dockerfile`, non publiées (décision 4 de la spec). Commit `add ruche debug sessions`.

### Tâche 9 : `debug env`, `debug ps`, `debug signal`

**Fichiers :** `ruche-debug/src/{ps,saisie}.rs`, `ruche-api/src/debug.rs`, `ruche-cli/src/debug.rs`.

**Interfaces :**
- Produit : `ruche debug env <service>`, `ruche debug ps <service>`, `ruche debug signal <service> QUIT` ; `fn looks_secret(name: &str, value: &str) -> bool`, partagée avec l'avertissement `W0201` et la règle P10 ; `struct Proc { pid: u32, name: String, uid: u32, cpu_ms: u64, rss: u64 }`.

- [ ] **Étape 1 : tests qui échouent** — `env_shows_names_revision_and_date_not_value` ; `plain_value_that_looks_secret_is_masked` (`DB_PASSWORD`, `postgres://u:p@h/db`) ; `ps_has_no_arguments` ; `ps_lists_only_instance_cgroup` ; `signal_refused_when_not_caught` (masque `SigCgt` de `/proc/<pid>/status`, `R1008`) ; `only_quit_allowed` ; `signal_is_audited` ; VM : `quit_reaches_payload_not_init`.
- [ ] **Étapes 2–4, Étape 5 :** commit `add debug env, ps and signal`.

### Tâche 10 : réseau jumeau

**Fichiers :** `ruche/src/{debug,routes}.rs`, `ruche-proxy/src/table.rs`, `ruche-cli/src/debug.rs`.

**Interfaces :**
- Produit : `--net partage|jumeau` (défaut `partage`), `--sortie-paquets` (jumeau seulement, sinon `R1007`). Adresse prise dans l'`Ipam` du projet sous l'identifiant de session. Entrée `EgressNamespace` en `/32` placée **avant** le `/24` : envols du projet plus `depots` de la policy, ports 80 et 443.

- [ ] **Étape 1 : tests qui échouent** — `twin_rule_matched_before_project_rule` ; `package_egress_requires_twin` ; VM : `twin_has_own_ip_same_reachability` (joint la base du projet, pas un autre projet) ; `package_egress_open_for_twin_closed_for_app` ; `twin_released_after_session` (adresse, lien et règle).
- [ ] **Étapes 2–4 :** `HTTPS_PROXY` et `HTTP_PROXY` posées dans la session, vers la passerelle, port 3128.
- [ ] **Étape 5 :** commit `add twin network for debug sessions`.

### Tâche 11 : capture réseau sans contenu

**Fichiers :** `ruche-debug/src/capture.rs`, `ruche-net/src/capture.rs`, `ruche-api/src/debug.rs`, `ruche-cli/src/debug.rs`.

**Interfaces :**
- Produit : `fn headers_len(frame: &[u8]) -> usize` (Ethernet, IPv4 avec options, IPv6, puis TCP avec options, UDP, ICMP : 8 octets ; autre protocole : fin de l'en-tête IP ; ARP entier) ; `fn pcap_header() -> [u8; 24]` ; `fn pcap_record(ts: Duration, frame: &[u8]) -> Vec<u8>` ; `ruche debug <service> --capture [-o fichier.pcap] [--ttl 1m]`, sortie standard possible vers Wireshark.

- [ ] **Étape 1 : tests qui échouent** — `redis_auth_payload_never_captured` ; `ipv4_and_tcp_options_kept` ; `truncated_frame_does_not_panic` (toutes les longueurs de 0 à 120) ; `original_length_preserved_in_record` ; VM : `capture_readable_by_tcpdump` ; `capture_stops_with_client` ; `capture_audited`.
- [ ] **Étapes 2–4 :** `AF_PACKET` sur le lien hôte de l'instance (`link::host_veth`), dans un fil dédié ; trames perdues comptées et affichées.
- [ ] **Étape 5 :** commit `add header-only packet capture`.

### Tâche 12 : copie traçable

**Fichiers :** `ruche/src/{debug,driver}.rs`, `ruche-runtime/src/{debug,seccomp}.rs`, `ruche-cli/src/debug.rs`.

**Interfaces :**
- Consomme : `Join` (tâche 7), `SecretSpec.replaces` (tâche 2).
- Produit : `ruche debug <service> --copie` ; `seccomp::build_filter(profile: Profile)`, `enum Profile { Normal, Trace }` (`Trace` permet `ptrace`, `process_vm_readv`, `process_vm_writev`, rien d'autre). La session rejoint les espaces user et pid de la copie, uid 65534, `CAP_SYS_PTRACE` et `CAP_KILL` ambiantes, sans Landlock.

- [ ] **Étape 1 : tests qui échouent** — `missing_debug_secret_lists_all` (`R1010` : chaque secret sans remplaçant, avec l'objet à écrire) ; `copy_refused_when_memory_short` (`MemAvailable` < mémoire du service + 128 Mio, `R1011`) ; VM : `copy_never_receives_real_secret` ; `copy_not_in_dns_nor_proxy` ; `copy_starts_with_empty_volumes` ; `strace_attaches_to_copy` ; `gdb_attaches_to_copy` ; `landlocked_tracer_is_refused` (garde-fou du choix sans Landlock) ; `copy_and_volumes_removed_at_end` ; `works_when_service_is_down`.
- [ ] **Étapes 2–4 :** volumes de la copie sous `volumes/_copies/<session>`, chiffrés, effacés à la fin. Réseau jumeau.
- [ ] **Étape 5 :** commit `add traceable copy with debug secrets`.

### Tâche 13 : traçage de l'instance réelle

**Fichiers :** `ruche-runtime/src/execwatch.rs`, `ruche/src/debug.rs`, `ruche-debug/src/saisie.rs`, `ruche-cli/src/debug.rs`, `ruche-runtime/src/prereq.rs`.

**Interfaces :**
- Consomme : `KeyRegistry`, `Trail::commit`, `Join`, `Profile::Trace`, `Trame::Ligne`.
- Produit :
  - `fn exec_filter() -> Vec<libc::sock_filter>` : architecture étrangère → processus tué ; appels x32 → `EPERM` ; `execve` et `execveat` → notification ; le reste passe.
  - `struct ExecWatch` : `async fn next(&mut self) -> Option<ExecEvent { id: u64, pid: u32, path: String, args: Vec<String>, truncated: bool }>` (32 arguments, 4 Kio), `fn allow(&self, id)`, `fn deny(&self, id)`.
  - `ruche debug <service> --tracer` : code TOTP, clé (`POST /v1/debug/<ns>/<service>/cle`), puis session en mode ligne. Ctrl-C envoie `Trame::Interruption`.

- [ ] **Étape 1 : tests qui échouent**
  - Unitaires : `line_committed_before_forwarded` (faux `Trail` lent : rien n'arrive au terminal avant sa réponse) ; `audit_failure_closes_session` ; `second_session_same_instance_refused` (`R1022`) ; `open_entry_complete` (personne, méthode MFA, uid d'origine, donneur et date du droit, instance, empreintes de l'image et des outils, empreinte de la clé, secrets par nom et révision) ; `output_never_audited`.
  - VM : `strace_attaches_to_real_instance_and_detaches` ; `every_exec_audited_before_it_runs` ; `exec_fails_when_daemon_dies` ; `foreign_arch_exec_killed` ; `expiry_closes_after_15_minutes` (horloge injectée) ; `app_survives_session_end` ; `app_exit_closes_session_with_reason` ; `yama_2_works` ; `check_warns_yama_3` (`W0007`) ; `probe_failure_during_pause_is_reported`.
- [ ] **Étapes 2–4 :** ordre d'ouverture : droit → `trace` de l'instance en marche → MFA → `commit` de la demande → clé → `commit` de l'ouverture → conteneur. Une minute avant la fin : avis. À la fin : SIGINT, 5 s pour que l'outil se détache, puis arrêt. L'ouverture affiche que les secrets deviennent visibles et qu'une pause de plus de 30 s peut faire remplacer l'instance.
- [ ] **Étape 5 :** limites écrites dans le guide : les arguments lus peuvent être changés par un programme malveillant entre le relevé et l'exécution ; un mot de passe tapé dans une ligne finit dans l'audit. Commit `trace real instances with key and command audit`.

### Tâche 14 : révocation et secrets exposés

**Fichiers :** `ruche/src/debug.rs`, `ruche-api/src/{debug,server}.rs`, `ruche-cli/src/{debug,secret}.rs`.

**Interfaces :**
- Produit : `ruche debug revoke <service>` (admin du namespace) ; `ruche debug sessions` ; blob `expose/<namespace>/<secret>` = révision vue pendant un traçage ; `ruche secret set <nom>` (valeur sur l'entrée standard, déjà citée par l'aide de `W0210`) ; `ruche secret rotate <nom>` ; `ruche secret rotate --service <service>`.

- [ ] **Étape 1 : tests qui échouent** — `revoke_closes_live_session_and_pending_keys` ; `removing_right_closes_session` (abonné au bus d'état) ; `deleting_person_closes_session` ; `status_lists_exposed_secrets` ; `new_secret_revision_clears_exposure` ; `rotate_refuses_non_generated_secret` (`R1030`, aide `ruche secret set`) ; `rotate_service_lists_and_changes_nothing`.
- [ ] **Étapes 2–4 :** `rotate --service` **liste** les secrets exposés et la commande pour chacun, sans rien changer : renouveler seul le mot de passe d'une base déjà créée couperait l'application de sa base.
- [ ] **Étape 5 :** commit `add session revocation and exposed secret tracking`.

### Tâche 15 : service de trace hors VM (optionnel)

**Fichiers :** `ruche-audit/src/copie.rs`, `ruche-config` (namespace), `ruche/src/trail.rs`, `ruche-runtime/src/prereq.rs`.

**Interfaces :**
- Produit :
  - TOML du namespace, section `[trace]` : `url = "https://s3.exemple/seau/prefixe"`, `region`, `identifiant`, `secret = "s3-trace"`, `retention_jours = 365`. Absente : rien n'est envoyé. Héritée par les projets.
  - `fn sign_v4(req: &Request, key_id: &str, secret: &str, region: &str, at: SystemTime) -> String` ; `async fn put_locked(&self, seq: u64, line: &[u8]) -> Result<Lock, CopyError>`, `enum Lock { Conformite { jusqua: SystemTime }, Aucun }`. Un objet par entrée, `<prefixe>/<namespace>/<seq sur 20 chiffres>.json`, en-têtes `x-amz-object-lock-mode: COMPLIANCE`, `x-amz-object-lock-retain-until-date`, `x-amz-checksum-sha256`.

- [ ] **Étape 1 : tests qui échouent** (faux serveur S3 en mémoire) — `sigv4_matches_aws_example` (exemple `GET Object` publié par AWS) ; `tracing_works_without_destination_and_says_so` (l'ouverture affiche « trace effaçable localement ») ; `entry_sent_before_session_opens` ; `unreachable_destination_refuses_session` (`R1210`, délai 5 s) ; `lost_destination_closes_session` ; `bucket_without_lock_reported` ; `private_address_refused` (`is_public`) ; `only_tracing_entries_sent` ; `check_reports_erasable_trace` (`W0008`).
- [ ] **Étapes 2–4 :** sans section `[trace]`, aucun refus ni ralentissement, production comprise (décision du 2026-12-22). Avec elle, l'envoi devient une condition d'ouverture.
- [ ] **Étape 5 :** commit `add optional off-host trace copy`.

### Tâche 16 : recette de la partie 1

- [ ] **Étape 1 :** VM neuve avec `examples/maison`, un compte `alice` hors root. Test `ruche/tests/e2e_debug.rs` : droits, MFA, session normale, `env`, `ps`, capture, copie traçable, traçage sur clé, révocation, `audit verify`.
- [ ] **Étape 2 :** test `debug_never_reveals_secret` : un secret témoin est cherché dans tout ce que rend le parcours normal (terminal, `/cible`, `env`, `ps`, pcap, audit, dossier de données). Aucune occurrence.
- [ ] **Étape 3 :** mise à jour en place depuis le binaire du jalon 1 avec services en marche : mêmes pid avant et après.
- [ ] **Étape 4 :** RSS du démon au repos, avant et après 20 sessions ouvertes puis fermées, sous la contrainte globale.
- [ ] **Étape 5 :** `docs/guide-debogage.md`. Commit `verify debug milestone end to end`. **Pull request de la partie 1, revue avant la partie 2.**

---

# Partie 2 : admission des images

### Tâche 17 : faits relevés dans les couches

**Fichiers :** `ruche-image/src/{faits,extract,pull,store}.rs` ; tests `ruche-image/tests/faits.rs`.

L'extraction retire setuid et capacités de fichier : après coup, on ne peut plus savoir si l'image en contenait. On relève donc les faits pendant l'extraction.

**Interfaces :**
- Produit : `struct LayerFacts { setuid: Vec<String>, file_caps: Vec<String>, world_writable: Vec<String>, secrets: Vec<SecretHit>, fixed_time: bool }`, `SecretHit { path: String, motif: &'static str }` (jamais le contenu) ; rangé dans `layers/sha256/<hex>.faits.json` ; `async fn ensure_facts(&self, …)` retélécharge une couche du jalon 1 sans faits, sans l'extraire à nouveau ; `ImageConfig` gagne `labels` et `volumes`.
- Motifs P10 : noms `.env`, `id_rsa`, `id_ed25519`, `.git-credentials`, `.aws/credentials`, `.npmrc` avec `_authToken`, `.docker/config.json` avec `auths` ; contenus `-----BEGIN … PRIVATE KEY-----`, `AKIA[0-9A-Z]{16}`, `ghp_`, `github_pat_`, `glpat-`, `xox[bp]-`. Lecture limitée à 1 Mio par fichier.

- [ ] **Étape 1 : tests qui échouent** — `setuid_recorded_even_if_stripped` ; `world_writable_ignores_tmp_and_symlinks` ; `secret_deleted_in_upper_layer_still_found` ; `pattern_across_buffer_boundary_found` ; `hit_has_no_content` ; `facts_rebuilt_for_milestone1_layer` ; `labels_and_volumes_read`.
- [ ] **Étapes 2–4, Étape 5 :** commit `record layer facts during extraction`.

### Tâche 18 : profil Ruche et `ruche image check`

**Fichiers :** `ruche-image/src/profil.rs`, `ruche-api/src/images.rs`, `ruche-cli/src/image.rs`.

**Interfaces :**
- Produit : `enum Rule { P1, …, P11 }` ; `struct Verdict { rule: Rule, status: Status, details: Vec<String>, fix: Option<String> }`, `enum Status { Ok, Averti, Manque }` ; `fn check(layers: &RootfsLayers, facts: &[LayerFacts], sbom: bool) -> Vec<Verdict>` ; `POST /v1/images/check` ; `ruche image check <ref> [-n ns] [--json]`, code de sortie 1 s'il y a un manque.
- Codes : `R0801` (P1) à `R0811` (P11). Bloquantes en `durci` : P1, P2, P3, P5, P9, P10. Signalées seulement : P4 (E6), P7 (« non vérifié », avec la commande Trivy ou Grype), P8, P11.

- [ ] **Étape 1 : tests qui échouent** — un cas conforme et un cas fautif par règle (`rule_p1_*` … `rule_p11_*`) ; `named_user_root_is_root` (`USER toor` d'uid 0) ; `missing_user_is_root` ; `setuid_masked_by_upper_layer_is_ok` ; `volume_without_label_fails_p9` ; `secret_in_image_env_fails_p10` ; `known_node_jvm_debug_endpoints_warn` (§9.2.1 : port `9229` ou `5005` dans la commande).
- [ ] **Étapes 2–4, Étape 5 :** commit `add ruche image profile checks`.

### Tâche 19 : niveaux d'admission

**Fichiers :** `ruche-config` (namespace, service), `ruche/src/admission.rs`, `ruche-api/src/server.rs`.

**Interfaces :**
- Produit :
  - Namespace, section `[images]` : `niveau = "compat" | "durci"` (`"signe"` → `R0820`, « prévu avec la signature des images »). `NamespaceSpec.image_level: Option<Level>`.
  - Service, dans `[image]` : `exceptions = ["P10:/usr/lib/python3/test/clef.pem"]`, règle et chemin exacts, sans motif générique.
  - `fn effective_level(chain: &[&NamespaceSpec]) -> Level` : le plus strict de la chaîne.
  - `trait Admission { fn admit(&self, s: &ServiceSpec) -> BoxFuture<'_, Result<Vec<String>, Vec<Diagnostic>>>; }`, appelé par `apply`.

Le contrôle a lieu à l'`apply`, pas au démarrage d'une instance. Un refus s'affiche tout de suite, et une instance déjà admise peut toujours redémarrer : relever le niveau ne provoque pas de panne.

- [ ] **Étape 1 : tests qui échouent** — `new_namespace_defaults_to_durci` ; `milestone1_namespace_stays_compat` ; `reapplying_old_file_keeps_level_and_warns` (`W0820`) ; `child_cannot_relax` ; `child_inherits_when_unset` ; `durci_refuses_root_image_with_harden_command` ; `exact_exception_unblocks_and_is_audited` ; `exception_on_other_path_does_not_unblock` ; `unknown_exception_rule_refused` ; `compat_does_not_pull_at_apply` ; `raising_level_lists_noncompliant_services_and_keeps_them_running` ; `registry_down_refuses_apply_clearly`.
- [ ] **Étapes 2–4 :** `niveau = "compat"` dans `bench/ruche/objects/10-bench.toml` ; les étiquettes `io.ruche.tmpfs` s'ajoutent aux `tmpfs` du service.
- [ ] **Étape 5 :** commit `enforce image levels at apply`.

### Tâche 20 : SBOM

**Fichiers :** `ruche-image/src/sbom.rs`, `ruche-cli/src/image.rs`.

**Interfaces :**
- Produit : `fn generate(layers: &RootfsLayers) -> Sbom`, `Sbom::to_cyclonedx(&self) -> Vec<u8>` (CycloneDX 1.5 JSON, sortie identique pour une même image) ; blob rattaché à l'enregistrement de l'image ; `ruche image sbom <ref>`. Sources : `lib/apk/db/installed`, `var/lib/dpkg/status`, `var/lib/dpkg/status.d/*`, `package-lock.json`, `poetry.lock`, `composer.lock`, `pom.xml`. Base RPM : marquée « incomplet ».

- [ ] **Étape 1 : tests qui échouent** — un extrait réel par source (`apk_db_parsed`, `dpkg_status_parsed`, `distroless_status_d_parsed`, `package_lock_v3_parsed`, `poetry_lock_parsed`, `composer_lock_parsed`, `pom_dependencies_parsed`) ; `output_is_deterministic` ; `corrupt_database_reported_not_fatal` ; `rpm_marked_incomplete` ; `missing_sbom_generated_at_check` (P5 passe sans action de l'utilisateur).
- [ ] **Étapes 2–4, Étape 5 :** commit `generate cyclonedx sbom`.

### Tâche 21 : `ruche harden`

**Fichiers :** `ruche-image/src/harden.rs`, `ruche-api/src/images.rs`, `ruche-cli/src/image.rs`.

**Interfaces :**
- Produit :
  - `ruche harden <ref> -t <nom> -n <ns> [--user uid] [--tmpfs /chemin]…` → `local/<nom>@sha256:…`, à coller dans `[image] ref`.
  - `fn plan(layers, facts, options) -> Vec<Change>` ; `fn build(store, source, changes) -> Result<Digest, ImageError>` : **une** couche de correction au-dessus des couches d'origine, qui restent partagées ; horodatages fixes ; étiquettes `io.ruche.source`, `io.ruche.tmpfs`, `io.ruche.volumes`.
  - Registre réservé `local`, jamais tiré du réseau, permis au seul namespace qui a fait le `harden`.

Le registre intégré n'arrive qu'au jalon Images B : l'image durcie reste sur le nœud. Comme le résultat est reproductible, relancer la commande sur une autre machine redonne la même empreinte.

- [ ] **Étape 1 : tests qui échouent** — `hardened_image_passes_profile` (image avec root, setuid et dossier ouvert à tous) ; `same_input_same_digest` ; `base_layers_shared` ; `adds_user_65532_when_root` ; `keeps_existing_nonroot_user` ; `volumes_become_labels_and_owned_dirs` ; `secret_not_fixed_but_reported` (code 1, aucune image produite) ; `local_ref_from_other_namespace_refused` (`R0830`) ; `missing_local_image_says_rerun_harden` ; `gc_keeps_layers_used_by_hardened_image` ; VM : `hardened_nginx_serves_page`.
- [ ] **Étapes 2–4 :** après un changement d'utilisateur, afficher que l'image doit être essayée et que PostgreSQL ou nginx officiels ont une variante non root.
- [ ] **Étape 5 :** commit `add ruche harden`.

### Tâche 22 : recette de la partie 2 et rapport

- [ ] **Étape 1 :** `examples/maison` en `durci`, avec images non root ou durcies. Test `ruche/tests/e2e_admission.rs` : refus, `harden`, `apply` accepté, service prêt.
- [ ] **Étape 2 :** passage de contrôle du banc (`bench/`, Ruche seul) sur une VM KVM du poste du propriétaire, avec son accord : RAM et CPU au repos à moins de 5 % du jalon 1.
- [ ] **Étape 3 :** `docs/rapport-jalon-2.md` (résultats, sorties de tests, limites) et mise à jour du guide. Commit `add milestone 2 report`.

---

## Couverture de la spec

| Spec | Tâches |
|---|---|
| §3 profil P1 à P11 | 17, 18, 20 |
| §4 niveaux | 19 (`signe` reporté) |
| §7.3 `harden` | 21 (`--minimal` reporté) |
| §8 SBOM | 20 (signature et scan reportés) |
| §9.1 conteneur de débogage | 7, 8 |
| §9.2 aucun accès aux secrets, `debug env`, secrets de débogage | 1, 2, 7, 8, 9, 16 |
| §9.2.1 copie traçable, signaux | 9, 12 |
| §9.2.2 clé, MFA, droits, audit, révocation, service de trace | 3, 4, 5, 6, 13, 14, 15 |
| §9.3 outils | 8 |
| §9.4 réseau jumeau | 10 |
| §9.5 capture | 11 |
| §10.1 secrets en fichiers | 1, 2 |
| §10.2 utilisateur non root | 18, 21 |
