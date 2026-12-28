# Ruche, stockage et sauvegarde : plan d'implémentation (étapes 1 à 4)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Objectif :** Ruche copie, vérifie et restaure lui-même les données de ses services, et sait remonter un serveur entier.

**Architecture :** un nouveau crate, `ruche-coffre`, écrit et lit des dépôts au format restic, sans rien savoir de Ruche. Un processus à part, `ruche __coffre`, l'emploie : lancé par le démon pour une seule opération, enfermé, puis arrêté. Le démon garde la clé, les ordres, l'audit et les instances.

**Pile :** celle des jalons 1 et 2, plus `aes`, `ctr`, `scrypt` et leurs dépendances (`hmac`, `pbkdf2`, `salsa20`, `opaque-debug`), toutes MIT ou Apache-2.0. `poly1305`, `zstd` et `ring` sont déjà dans l'arbre.

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-sauvegarde-design.md`, validée par romeo le 2026-12-27.

**Portée :** les quatre étapes de la spec, une PR par étape, chacune utilisable seule. L'étape 1 est la plus précise : elle sert au déménagement de dsm01. Avant les étapes 2 à 4, relire leurs tâches contre le code fusionné entre-temps.

## Contraintes globales

- Celles des jalons 1 et 2 : binaire statique musl x86_64 et aarch64, `clippy -D warnings`, `cargo deny`, licences permissives, `#![forbid(unsafe_code)]` hors `ruche-runtime` et `ruche-net`, erreurs avec code et aide, un commit par tâche, sortie des tests montrée.
- **Sans disque déclaré, rien ne change** : aucun processus, aucun port, aucune instance remplacée, état lu tel quel.
- Codes `R17xx`. Jamais de clé, de mot de passe de copie ni de donnée dans un journal, l'audit ou un argument de commande.
- Nouveaux champs : `#[serde(default, skip_serializing_if = "…")]` et leur ligne dans `NOUVEAUTES` (`ruche-config/src/niveau.rs`), au premier niveau libre lors de la fusion ; `compatibilite.toml` suit. `Kind::Disque` et `Object::Disque` **à la fin** des énumérations. `Snapshot` inchangé, le reste va dans les blobs `coffre/…`.
- Mémoire de `__coffre` : 256 Mio au plus, imposés par son cgroup. Au repos : zéro processus.
- Régler, lancer, essayer, restaurer : administrateur de la plateforme seulement, inscrits dans l'audit **avant** d'agir.
- Restauration : l'ancien volume est gardé 7 jours. Durées de garde : 7 jours, 4 semaines, 6 mois. Effacement réel : 30 jours.
- Tests root : `#[ignore]`, par `scripts/it-vm.sh` (« VM »). Tests à plusieurs machines : `scripts/it-cluster.py` (« 3M »).
- Tout dépôt écrit dans un test est relu par le vrai programme `restic` (`restic check --read-data`), installé par la CI ; son absence fait échouer le test au lieu de le sauter.

## Points d'attention pour la revue

1. **Disque USB débranché** : son dossier de montage existe encore, vide, sur le disque interne. Copier là remplirait dsm01 en faisant croire que tout va bien. Ruche refuse. Test en tâche 7.
2. **Une copie d'avant `ruche rekey`** doit se restaurer avec les parts d'aujourd'hui. Test en tâche 6.
3. **Le disque de destination se remplit** en pleine copie : la copie précédente reste lisible, la nouvelle est dite manquée. Test en tâche 4.
4. **Un conteneur pose un lien vers `/etc/shadow`** dans son volume : ni la copie ni la restauration ne sortent du volume. Test en tâches 4 et 5.
5. **L'ancien serveur se rallume** après la restauration sur le neuf : il n'écrit plus dans les copies, et le dit. Test en tâche 11.

## Vérifié avant d'écrire (2026-12-27)

- **La commande d'export de la conception était insuffisante.** Si l'image crée la base au démarrage (`POSTGRES_DB`), la recharge échoue : `database "peertube" already exists`. Avec `pg_dumpall --clean --if-exists` et un filtre élargi à `DROP ROLE`, elle passe, et le nouvel export est identique à l'octet (PostgreSQL 16, extensions `pg_trgm` et `unaccent`). Conception corrigée. Reste PostgreSQL 18 : tâche 1.
- `ruche_runtime::exec` mêle la sortie normale et la sortie d'erreur : un simple avertissement de `pg_dumpall` entrerait dans la copie. À séparer, tâche 7.
- L'unité systemd a `KillMode=process` : `__coffre` survivrait au démon. Il demande donc à mourir avec lui (`PR_SET_PDEATHSIG`).
- `restic check` accepte un fichier et un dossier de plus à la racine du dépôt : place pour `ruche.cle` et `corbeille/`.
- `ruche_secrets` sait déjà faire la clé de copie : `new_namespace_key` donne une clé sous la clé maître, `derive_key` en tire le mot de passe, `rewrap` suit un `rekey` sans changer ce mot de passe, `unlock_wrapped` l'ouvre avec 2 parts.

## Structure des fichiers

```
crates/
  ruche-coffre/    src/{lib,chiffre,paquet,index,decoupe,arbre,depot,ecrire,lire}.rs   (nouveau)
                   src/{menage,s3,distant}.rs                                          (étape 2)
  ruche-runtime/   volume.rs (échange), exec.rs (sorties séparées), coffre.rs (enfermement)
  ruche-config/    objects.rs, parse.rs, schema.rs, validate.rs, niveau.rs
  ruche-secrets/   lib.rs (ré-emballer sous une autre clé)
  ruche-api/       src/{sauvegarde,disque}.rs (nouveaux), server.rs, services.rs
  ruche-cli/       src/{sauvegarde,disque,restaurer}.rs (nouveaux), lib.rs, aide.rs, status.rs
  ruche/           src/coffre/{mod,processus,cle,service,machine,mesure,restaurer}.rs (nouveaux)
                   src/coffre/{horaire,recevoir}.rs (étape 2), src/coffre/essai.rs (étape 3)
docs/guide-sauvegarde.md                                                               (nouveau)
```

---

# Étape 1 : sauver et restaurer

### Tâche 1 : lever les trois inconnues

Essais jetables, aucun code de Ruche. Résultats dans la spec, §9.

Fait le 2026-12-27, tout passe :

- [x] **PostgreSQL 18**, image officielle, base créée par `POSTGRES_DB`, une fois avec `POSTGRES_USER=postgres`, une fois avec `POSTGRES_USER=peertube` : nouvel export identique à l'octet. La recharge se connecte à la base `postgres`, et le filtre porte le nom du super-utilisateur.
- [x] **Volume chiffré lu par un autre processus** : contenu clair avec la seule capacité `CAP_DAC_READ_SEARCH`, écriture refusée (noyau 6.18).
- [x] **Mémoire à 2 To** : 1,5 million de morceaux dans une table de hachage prennent 153 Mio au pire. Trop près des 256 Mio avec le reste : l'index sera un **tableau trié** (48 octets par morceau, 72 Mio), les morceaux neufs dans une petite table à part.

### Tâche 2 : les objets

**Fichiers :** `ruche-config/src/{objects,parse,schema,validate,niveau}.rs`, `compatibilite.toml`, `docs/reference-objets.md` (produit) ; `ruche-authz/src/lib.rs`, `ruche/src/routes.rs`, `ruche-dns/src/lib.rs`, `ruche-cli/src/plan.rs` (nouveau genre) ; tests `ruche-config/tests/validate.rs`.

**Produit :**
- `Kind::Disque`, `Object::Disque(DisqueSpec { name, namespace, usage: UsageDisque, lieu: Lieu, defaut: bool })`, `enum UsageDisque { Travail, Sauvegarde }`, `enum Lieu { Vm { machine: Name, dossier: String } }`.
- `ServiceSpec.genre: Option<Genre>` (TOML `type`), `enum Genre { Stateless, Stateful }` ; `ServiceSpec::genre(&self) -> Genre` applique la déduction.
- `VolumeSpec.ephemere: bool` : un volume éphémère n'est jamais copié. `usage = "travail"` et `disque = "…"` dans un volume sont **refusés** à cette étape, avec une phrase claire : les accepter sans les appliquer tromperait.
- `ServiceSpec.sauvegarde: Option<SauvegardeSpec { vers: Vec<Name>, export: Option<Vec<String>>, dossiers: Vec<String>, exclure: Vec<String>, arret: bool }>`.

- [ ] **Tests qui échouent** : `volume_makes_a_service_stateful` ; `stateless_with_a_kept_volume_is_refused` (R1701) ; `stateless_with_an_ephemeral_volume_is_fine` ; `export_with_dossiers_is_refused` et `export_with_arret_is_refused` (R1702) ; `dossier_must_start_with_a_volume_name` (`data/config` oui, `../x` et `autre/x` non) ; `unknown_disk_is_refused` ; `one_default_disk_per_machine` ; `disk_inside_ruche_data_is_refused` (`/var/lib/ruche/…`) ; `disk_belongs_to_plateforme` ; `old_files_parse_unchanged` et `old_level_refuses_the_new_fields`.
- [ ] Code. `ruche explain disque` et `ruche explain service.sauvegarde` marchent, référence régénérée.
- [ ] Tests verts, `scripts/gate.sh`. Commit `add disks, service types and the backup section`.

### Tâche 3 : le format, écrire et relire un dépôt

**Fichiers :** créer `ruche-coffre/{Cargo.toml,src/{lib,chiffre,paquet,index,depot}.rs}` ; test `ruche-coffre/tests/restic.rs`.

**Produit :**
- `trait Support: Send + Sync { fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()>; fn lire(&self, nom: &str, debut: u64, taille: Option<usize>) -> io::Result<Vec<u8>>; fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>>; fn effacer(&self, nom: &str) -> io::Result<()>; }` ; `Dossier::ouvrir(&Path) -> io::Result<Dossier>` (fichier temporaire, `fsync`, renommage, `fsync` du dossier).
- `struct Empreinte([u8; 32])` ; `enum Sorte { Donnees, Arbre }`.
- `Depot::creer(Arc<dyn Support>, mot_de_passe: &str) -> Result<Depot, CoffreError>`, `Depot::ouvrir(…)` (même forme), `Depot::id(&self) -> &str`.
- `Depot::deposer(&mut self, Sorte, &[u8]) -> Result<Empreinte, _>` (ne renvoie rien si déjà là), `Depot::cloturer(&mut self) -> Result<(), _>` (dernier paquet, puis index), `Depot::prendre(&self, &Empreinte) -> Result<Vec<u8>, _>`.

- [ ] **Tests qui échouent** : `restic_reads_what_we_write` (10 Mo, `restic check --read-data`, code 0) ; `we_read_what_restic_writes` ; `same_block_is_stored_once` ; `altered_byte_is_an_error_not_garbage` (un octet changé à 5 endroits : en-tête, milieu, index, clé, config) ; `wrong_password_is_refused` ; `nonces_never_repeat` (100 000 morceaux) ; `poly1305_aes_matches_known_vectors` (vecteurs publiés par D. J. Bernstein).
- [ ] Code. Dépôt restic v2 : AES-256-CTR, Poly1305-AES, clé par `scrypt` (N 2^15, r 8, p 1), paquets de 16 Mio, zstd niveau 3. Aléa du noyau seulement.
- [ ] `cargo deny check` vert avec les nouveaux crates. Commit `add a restic compatible repository`.
- [ ] **Relecture à part de `chiffre.rs`** par un relecteur neuf, avec la page « Design » de restic : son avis est joint à la PR.

### Tâche 4 : copier un volume

**Fichiers :** `ruche-coffre/src/{decoupe,arbre,ecrire}.rs` ; tests `ruche-coffre/tests/ecrire.rs`.

**Produit :**
- `Decoupe::new(polynome: u64)` (morceaux de 512 Kio à 8 Mio, 1 Mio en moyenne, polynôme tiré par dépôt).
- `Copie::commencer(&mut Depot, Origine { machine: String, service: String, date }) -> Copie`.
- `Copie::dossier(&mut self, racine: OwnedFd, nom: &str, choix: &Choix) -> Result<(), _>`, `Choix { dossiers: Vec<String>, exclure: Vec<String>, base_uid: u32 }` (`base_uid` est retiré de chaque uid et gid : ils sont rangés relatifs à la plage de l'instance) ; `Copie::flux(&mut self, nom: &str, impl Read) -> Result<Empreinte, _>` ; `Copie::finir(self) -> Result<Instantane, _>` ; `Copie::abandonner(self)`.
- `Instantane { id, service, date, octets: u64, nouveaux: u64, changes_pendant: Vec<String> }` ; `Depot::instantanes(&self)`.

- [ ] **Tests qui échouent** : `files_come_back_identical_through_restic` (accents, fichier vide, creux, 3 Go, lien, droits, propriétaire, attributs étendus) ; `second_copy_sends_only_changes` (1 octet changé dans 1 Go : moins de 10 Mio envoyés) ; `unchanged_files_are_not_read_again` (taille, date et inode) ; `excluded_folder_is_absent` ; `symlink_out_of_the_volume_is_stored_not_followed` ; `folder_swapped_for_a_link_while_reading` ; `file_growing_while_read_is_reported` ; `full_disk_keeps_the_previous_copy` (petit système de fichiers, `ENOSPC`) ; `cut_at_every_write_leaves_a_valid_repository` (un `Support` qui échoue à la n-ième écriture, pour tout n) ; `abandoned_copy_is_never_listed`.
- [ ] Code. Ouverture par `openat2` avec `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`. L'instantané s'écrit en dernier : sans lui, il n'y a pas de copie.
- [ ] Débit : au moins 80 Mo/s sur un cœur, 256 Mio au plus. Commit `copy volumes and streams into the repository`.

### Tâche 5 : relire et restaurer des fichiers

**Fichiers :** `ruche-coffre/src/lire.rs` ; tests `ruche-coffre/tests/lire.rs`.

**Produit :** `Depot::rendre(&self, id: &str, chemin: &str, vers: OwnedFd, uid: &dyn Fn(u32) -> u32, suivi: &mut dyn FnMut(u64, u64)) -> Result<Rendu, _>` ; `Depot::flux(&self, id: &str, nom: &str, vers: &mut dyn Write) -> Result<Empreinte, _>` ; `Depot::verifier(&self, id: &str) -> Result<(), _>`.

Les propriétaires sont rangés **relatifs** à la plage de l'instance (0 pour son root) : la plage change d'une machine à l'autre.

- [ ] **Tests qui échouent** : `round_trip_keeps_everything` ; `owners_follow_the_new_range` ; `hostile_names_stay_inside` (`..`, `/`, lien puis fichier dessous, dans un dépôt fabriqué) ; `existing_file_is_never_overwritten` ; `missing_block_names_the_file` ; `folders_come_back_in_the_given_order`.
- [ ] Code, tests verts. Commit `restore files from the repository`.

### Tâche 6 : la clé de copie

**Fichiers :** `ruche-secrets/src/lib.rs`, `ruche/src/coffre/cle.rs`, `ruche/src/keyring.rs`, `ruche-api/src/sauvegarde.rs`, `ruche-cli/src/sauvegarde.rs`.

**Produit :**
- Blob `coffre/cle/<machine>` : `WrappedKey`. Mot de passe : `derive_key(maître, clé, "coffre/restic")`, en base64.
- Fichier `ruche.cle` à la racine du dépôt : version, machine, `WrappedKey`.
- `cle::mot_de_passe(&Keyring, machine: &Name) -> Result<Zeroizing<String>, Locked>` ; `cle::depuis_parts(&[Share], &[u8]) -> Result<(MasterKey, Zeroizing<String>), SecretError>`.
- `ruche sauvegarde cle` : demande 2 parts **au clavier, sans écho**, affiche le mot de passe et la commande `restic` à taper.

- [ ] **Tests qui échouent** : `two_shares_open_the_copy_without_any_state` ; `one_share_does_not` ; `password_survives_a_rekey` ; `copy_from_before_rekey_opens_with_the_new_shares`  ; `restic_opens_with_the_printed_password` ; `password_is_in_no_log_nor_audit`.
- [ ] Code : `swap` ré-emballe aussi `coffre/cle/*`, dans la même écriture que les clés de projet.
- [ ] Guide : après un `rekey` dû à un **vol de parts**, l'ancien `ruche.cle` a pu être copié avant. Il faut alors un dépôt neuf. Commit `derive the backup key from the master key`.

### Tâche 7 : le processus à part et la copie d'un service

**Fichiers :** créer `ruche-runtime/src/coffre.rs`, `ruche/src/coffre/{mod,processus,service}.rs` ; `ruche/src/{main,driver,operate}.rs`, `ruche-runtime/src/exec.rs`.

**Produit :**
- `ruche __coffre`, piloté sur une paire de sockets par des trames postcard : `Ordre::{Copier, Rendre, Extraire, Verifier, Lister}` et `Nouvelle::{Avance { fait, total }, Fini(Instantane), Echec { code, texte }}`. Mot de passe et descripteurs passent par là, jamais par les arguments.
- `Coffre::copier(&self, &ObjectKey) -> Result<Instantane, String>` côté démon.
- `ruche::coffre::disque_present(dossier: &Path, attendu: Option<&str>) -> Result<String, String>` : identifiant du dépôt, ou `R1703`.
- `Runtime::exec_flux(&self, id, args, sortie: OwnedFd) -> Result<Program, RuntimeError>` : sortie normale vers `sortie`, sortie d'erreur gardée à part (8 Kio au plus).

- [ ] **Tests qui échouent** : `stderr_never_enters_the_copy` ; `failed_export_leaves_no_copy` (code 1 après 1 Mo) ; `export_killed_with_its_instance_leaves_no_copy` ; `coffre_sees_nothing_else` (VM : pas de réseau, pas de `/var/lib/ruche/state`, volume en lecture seule, ni les volumes voisins) ; `coffre_dies_with_the_daemon` ; `two_copies_of_one_disk_wait_in_line` ; `unreachable_disk_never_blocks_the_api` ; `stop_mode_restarts_even_if_the_copy_fails` ; `database_without_export_is_reported` (image postgres, mysql ou mariadb) ; `database_goes_before_files` ; `absent_disk_gets_its_new_key_file_later` (disque absent pendant `rekey` : la copie suivante commence par réécrire `ruche.cle`).
- [ ] **Tests du disque absent** : `empty_mount_point_is_refused` : après un premier dépôt créé, un dossier vide au même endroit donne `R1703 : ce n'est pas le disque « coffre »`, sans rien y écrire ; `other_repository_is_refused`. L'identifiant attendu est dans le blob `coffre/disque/<nom>`. Au tout premier emploi, un `dossier` sur le même système de fichiers que `/` demande `ruche disque accepter <nom>`.
- [ ] Code. Enfermement : espaces de montage, réseau et PID à lui, `CAP_DAC_READ_SEARCH` seule pour copier, `seccomp`, cgroup à 256 Mio, `nice` et E/S au plus bas. Pour restaurer, s'ajoutent `CHOWN`, `FOWNER`, `DAC_OVERRIDE`, sur le seul volume neuf.
- [ ] Mesure en VM : une page servie pendant une copie ne ralentit pas de plus de 10 %.
- [ ] Commit `run backups in a confined process`.

### Tâche 8 : l'état de Ruche et ses images

**Fichiers :** `ruche/src/coffre/machine.rs`, `ruche-state/src/store.rs`, `ruche-image/src/store.rs`.

**Produit :** `StateNode::exporter(&self) -> Vec<u8>` et `Snapshot::importer(&[u8]) -> Result<Snapshot, StateError>` (format numéroté, objets en JSON) ; `ruche_secrets::cle_de_copie(&MasterKey, &WrappedKey) -> Result<MasterKey, SecretError>`, à donner à `rewrap` pour mettre les clés de projet sous la clé de copie ; instantané `ruche/machine` : état, clés de projet ré-emballées sous la clé de copie, identité de la machine, attributions d'uid, dernières lignes de l'audit et images `local/…`.

- [ ] **Tests qui échouent** : `state_round_trip_is_identical` (même `empreinte`) ; `state_from_level_1_is_still_read` ; `project_keys_open_after_a_rekey` ; `hardened_image_comes_back` ; `state_is_taken_before_services` (un secret changé pendant la copie ne laisse pas une base avec un mot de passe inconnu : l'état est copié une seconde fois à la fin).
- [ ] Code, tests verts. Commit `back up the state and local images`.

### Tâche 9 : `ruche disque` et la latence

**Fichiers :** `ruche/src/coffre/mesure.rs`, `ruche-api/src/disque.rs`, `ruche-cli/src/{disque,status}.rs`.

**Produit :** `ruche __mesure <dossier>`, un petit processus par mesure ; `Mesure { ecriture: Duration, lecture: Duration, libre: Option<u64>, a: SystemTime }` ; `Suivi::resume(&self) -> Resume { mediane, pire, lecture, depuis, etat: EtatDisque }`, `enum EtatDisque { Bon, Lent, MemeMachine, Muet { depuis }, Autre(String) }` ; `GET /v1/disques`, `POST /v1/disques/<nom>/mesurer`.

- [ ] **Tests qui échouent** : `write_time_includes_fsync` (4 Kio, écriture puis `fdatasync`) ; `read_bypasses_the_cache` (`O_DIRECT`, sinon « ~ » devant la valeur) ; `median_and_worst_over_24_hours` ; `since_restart_is_said` (« depuis 2 h » tant que 24 h ne sont pas passées) ; `stuck_disk_is_abandoned_after_5_s_and_not_probed_twice` ; `slow_work_disk_is_flagged_above_10_ms` ; `internal_disk_is_listed_without_being_declared`.
- [ ] Code : mesure toutes les 5 minutes, colonnes de la spec §4. `ruche disque` tient dans 80 colonnes, `--json` disponible.
- [ ] Commit `measure and show disk latency`.

### Tâche 10 : `ruche sauvegarde` et `ruche restaurer <service>`

**Fichiers :** `ruche/src/coffre/restaurer.rs`, `ruche-runtime/src/volume.rs`, `ruche-api/src/sauvegarde.rs`, `ruche-cli/src/{sauvegarde,restaurer}.rs`.

**Produit :**
- `ruche sauvegarde` (tableau), `ruche sauvegarde lancer [service] [-n ns]` (tout si rien n'est nommé), `ruche sauvegarde lister <service>`.
- `ruche restaurer <service> -n <ns> [--copie <id>] [--depuis <disque>]`, `--annuler`.
- `volume::echanger(actuel: &Path, neuf: &Path, garde: &Path) -> Result<(), RuntimeError>` ; blob `coffre/reprise/<ns>/<service>` : phase en cours, pour finir ou défaire après une coupure.

Déroulé : préparer (volume neuf à côté) ; pour une base, instance à part sur ce volume, `[load]`, contrôle, arrêt ; **accord** ; arrêt du service, échange des volumes, époque augmentée, relance ; retour arrière automatique si la sonde échoue.

- [ ] **Tests qui échouent** (VM) : `postgres_comes_back_identical` (avec `POSTGRES_DB`, nouvel export comparé) ; `files_come_back_with_their_owners` ; `refusal_changes_nothing` ; `undo_brings_the_old_volume_back` ; `cut_at_each_phase_ends_on_one_whole_volume` (démon tué à chacune des phases, puis relancé) ; `failing_probe_rolls_back` ; `damaged_copy_falls_back_to_the_other_disk` ; `not_enough_space_is_said_before_starting` ; `old_volume_is_removed_after_7_days` ; `quota_applies_to_the_new_volume` ; `reader_role_is_refused`.
- [ ] Code. L'accord montre la date de la copie, sa taille et ce qui sera perdu : « tout ce qui a été écrit depuis 03:00 ».
- [ ] Commit `restore a service into a fresh volume`.

### Tâche 11 : restaurer un serveur

**Fichiers :** `ruche/src/coffre/machine.rs`, `ruche-cli/src/restaurer.rs`, `ruche-cli/src/install.rs`.

**Produit :** `ruche restaurer --machine --depuis <dossier> [--copie <id>]`. Demande 2 parts, montre ce que contient la copie, demande le nom de l'ancien serveur pour confirmer qu'il est éteint, puis : état, déverrouillage, images, bases, applications, gros fichiers.

- [ ] **Tests qui échouent** (VM) : `new_server_gets_everything_back` ; `refused_if_the_server_already_runs_a_service` (R1711) ; `refused_if_the_old_server_answers` (R1712, par le lien des machines quand il existe) ; `old_shares_keep_working_and_new_ones_do_not` (dit clairement : les parts données par `ruche install` sur le serveur neuf ne servent plus) ; `volume_epochs_go_up` ; `interrupted_restore_resumes` ; `one_failed_service_does_not_stop_the_others` ; `other_architecture_is_said_before_starting`.
- [ ] **Ancien serveur rallumé** : `old_server_stops_writing`. L'identité étant la même, un numéro les distingue : le blob `coffre/generation`, augmenté par chaque restauration de machine, et recopié dans `ruche.generation` sur chaque disque de sauvegarde avant d'y écrire. Un serveur qui y lit un numéro plus grand que le sien a été remplacé : il refuse d'écrire (R1713) et l'affiche en tête de `ruche status`.
- [ ] Dans un cluster qui a encore son état : seuls les volumes sont restaurés, l'état vient des autres machines (`cluster_state_wins`).
- [ ] Commit `rebuild a server from its backups`.

### Tâche 12 : recette de l'étape 1

- [ ] `scripts/it-sauvegarde.sh` : VM avec PostgreSQL 18, Redis, un service à fichiers et une image `local/…` ; copie sur un second disque ; **VM détruite** ; VM neuve ; `restaurer --machine` ; comparaison des bases, des fichiers et des secrets. Lancé en CI.
- [ ] `restic check --read-data` et `restic restore` sur ce même disque, avec le mot de passe de `ruche sauvegarde cle`.
- [ ] Banc du jalon 1 : aucune hausse au repos.
- [ ] `docs/guide-sauvegarde.md` : premier disque, PostgreSQL, PeerTube, Redis, déménager dsm01 avec un disque USB, tout perdu sauf le disque. `docs/guide-installation.md` et `CHANGELOG.md`.
- [ ] PR de l'étape 1.

**Chez romeo, après fusion :** sauvegarde de dsm01 sur le disque USB, puis restauration sur le nouveau serveur, **avant** d'effacer quoi que ce soit. Prendre un disque sain : le SSD USB tombé en panne ne convient pas.

---

# Étape 2 : ailleurs

### Tâche 13 : l'horaire

**Fichiers :** `ruche-config/src/objects.rs`, `ruche/src/coffre/horaire.rs`.

**Produit :** `Horaire { heure: Option<String>, jours: Vec<Jour>, fuseau: Option<String>, toutes_les: Option<Duration> }` et `Horaire::suivant(&self, apres: Timestamp) -> Timestamp`, dans `ruche-config`, **partagés avec l'objet `tache`** : le premier des deux fils qui arrive l'écrit.

- [ ] Tests : `spring_forward_runs_once` et `fall_back_runs_once` (Europe/Paris, 02:30) ; `missed_run_is_caught_up_once` (3 jours éteint : une copie) ; `never_two_at_once` ; `locked_ruche_waits_and_says_so` ; `machines_do_not_start_together` (décalage fixe, 10 minutes au plus) ; `clock_jump_backwards`.
- [ ] Code. Commit `schedule backups`.

### Tâche 14 : ménage et effacement différé

**Fichiers :** `ruche-coffre/src/menage.rs`, `ruche/src/coffre/service.rs`.

**Produit :** `Depot::a_garder(&self, regle: Regle, maintenant) -> Tri` ; `Depot::menage(&mut self, &Tri) -> Result<Bilan, _>`.

- [ ] Tests : `keeps_7_4_6` (un an de copies simulé) ; `last_good_copy_is_never_removed` ; `blocks_still_used_stay` ; `cut_at_every_step_loses_nothing` ; `restic_agrees_after_cleanup` ; `shrunk_by_half_stops_cleanup` (alerte, reprise par `ruche sauvegarde accepter <service>`).
- [ ] Code : ne réécrire un paquet que s'il est inutile à plus de 50 %. Commit `prune old backups`.

### Tâche 15 : le disque d'une autre machine

**Fichiers :** `ruche-coffre/src/distant.rs`, `ruche/src/coffre/recevoir.rs`, `ruche/src/cluster/mod.rs`.

**Produit :** genres d'appel **21 à 24** du lien (`DEPOSER`, `LIRE`, `LISTER`, `EFFACER` ; 1 à 16 et 20 sont au cluster), flux pour les paquets ; `Distant: Support`. Chez celui qui reçoit : `<dossier>/<machine>/`, `corbeille/<date>/`, vidée après 30 jours **à son horloge**.

- [ ] Tests (3M) : `hacked_source_cannot_erase` (efface tout, puis restauration depuis `--avant <date>`) ; `overwrite_is_refused` ; `machine_sees_only_its_own_folder` ; `receiver_learns_only_sizes_and_dates` ; `receiver_checks_each_name_against_its_hash` ; `cut_link_resumes_without_resending` ; `receiver_keeps_5_percent_free` ; `source_clock_does_not_matter` ; `sites_stay_fast_during_a_copy` (débit borné par `debit_max`, défaut : la moitié mesurée).
- [ ] Code. Commit `store backups on another machine`.

### Tâche 16 : NFS

**Fichiers :** `ruche-config/src/objects.rs` (`Lieu::Nfs { serveur, export }`), `ruche-runtime/src/coffre.rs`.

- [ ] Tests (VM avec serveur NFS) : `nfs_backup_round_trip` ; `silent_server_never_blocks_ruche` (serveur coupé en pleine copie) ; `mount_is_visible_only_to_coffre` ; `no_delayed_deletion_is_said` (dans `ruche disque`).
- [ ] Code : NFS 4.2, monté par `mount(2)` dans l'espace du seul `__coffre`, options `softerr,timeo=50,retrans=2`. Aucun paquet à installer. Commit `store backups on NFS`.

### Tâche 17 : S3

**Fichiers :** `ruche-coffre/src/s3.rs` ; sortir la signature de `ruche-audit/src/copie.rs` vers `ruche-net` ou un module commun, sans changer l'audit ; `Lieu::S3 { adresse, region, seau, prefixe, secret: Name }`.

- [ ] Tests (faux serveur en CI, puis MinIO) : `s3_backup_round_trip` ; `large_pack_and_slow_link` ; `retry_after_503` ; `private_address_needs_an_explicit_yes` (`reseau_local = true`, car un MinIO de maison a une adresse privée) ; `bucket_without_versioning_is_flagged` ; `key_is_never_logged` ; `cost_is_bounded` (nombre de requêtes d'une copie sans changement : 20 au plus).
- [ ] Code. `__coffre` n'a alors de réseau que vers cette adresse. Commit `store backups on S3`.

### Tâche 18 : dire ce qui ne va pas, et repartir avant la fin

- [ ] `ruche sauvegarde`, `ruche status` et l'écran de santé (PR 29) s'il est fusionné : `alert_after_two_missed_copies`, `same_machine_only_is_flagged`, `no_backup_is_flagged`, `disk_full_in_n_days`.
- [ ] `demarrer_apres = "data/config"` : `app_starts_before_the_videos` ; `file_written_by_the_app_wins` ; `restart_in_the_middle_resumes`. Refusé avec `export`.
- [ ] Recette : dsm01 simulé, PC éteint deux nuits puis rallumé, source piratée. Guide. PR de l'étape 2. Commit `report backup problems and start early`.

---

# Étape 3 : essais automatiques

### Tâche 19 : l'essai d'une base

**Fichiers :** `ruche/src/coffre/essai.rs`, sur les morceaux de la tâche 10 et le réseau jumeau du débogage (`RuntimeDriver::copy`).

**Produit :** `Essai { service, copie, a, duree, resultat: Resultat }`, `enum Resultat { Identique, Different { avant, apres }, Echec(String), Reporte(String) }`, gardés dans `coffre/essai/<ns>/<service>` (10 derniers).

- [ ] Tests (VM) : `good_copy_is_identical` ; `truncated_export_is_caught` ; `altered_block_is_caught` ; `wrong_image_is_caught` ; `trial_has_no_network` ; `trial_never_touches_the_real_volume` ; `not_enough_memory_postpones` (garder 10 % de la machine libre) ; `trial_leaves_nothing_behind`, même tué au milieu.
- [ ] Code : une fois par semaine, une base à la fois, hors des heures de copie. Commit `try restoring databases every week`.

### Tâche 20 : l'essai des fichiers et la relecture de nuit

- [ ] Tests : `sampled_files_match` (1 Gio ou 3 % au plus) ; `nightly_reread_covers_everything_in_30_days` ; `receiver_rereads_without_the_key` (chez celui qui reçoit, nom comparé à l'empreinte) ; `damaged_pack_is_repaired_from_the_other_copy`.
- [ ] Code. Commit `check files and stored blocks`.

### Tâche 21 : essai d'un projet et reprise estimée

- [ ] `ruche sauvegarde essayer <projet>` : `whole_project_starts_apart`, sonde de chaque service comprise ; `estimate_uses_measured_speed` (« inconnue » sans mesure, jamais un chiffre inventé) ; ✓ seulement après un essai réussi de moins de 8 jours.
- [ ] Recette, guide, PR de l'étape 3. Commit `try a whole project and estimate recovery`.

---

# Étape 4 : travailler ailleurs

### Tâche 22 : S3 pour une application

**Produit :** disque `s3` avec `usage = "travail"` ; `ServiceSpec.disques: Vec<Name>`. La sortie vers la seule adresse du disque s'ouvre, la clé arrive dans `/run/secrets/disques/<nom>/{id,cle}`.

- [ ] Tests : `only_that_storage_is_reachable` ; `other_service_gets_nothing` ; `removed_disk_closes_the_way_out` ; `s3_is_refused_as_a_volume` (R1704, avec l'explication).
- [ ] Essai réel : PeerTube, ses vidéos déplacées vers MinIO. Guide : ces vidéos **ne sont plus copiées par Ruche**, leur garde dépend du versionnage S3. Commit `give applications access to S3`.

### Tâche 23 : travailler sur NFS

**Produit :** `[volumes.x] disque = "nas"`, avec `chiffre = false` obligatoire sur le disque.

- [ ] Essai d'abord (VM) : propriétaires des fichiers d'une instance sur NFS, avec et sans `root_squash` ; si cela impose `no_root_squash`, le dire dans le guide et dans `ruche apply`.
- [ ] Tests : `nfs_volume_needs_chiffre_false` ; `cut_then_back_loses_no_confirmed_write` (monté `hard`) ; `stop_works_while_the_server_is_silent` ; `database_on_nfs_warns`.
- [ ] Code. Commit `allow file volumes on NFS`.

### Tâche 24 : la copie déjà prête

Demande l'étape 5 du cluster (trafic entre machines) ; sinon, attendre et livrer l'étape 4 sans elle.

**Produit :** `[sauvegarde] prete = "pc"` : le volume du dernier essai réussi est gardé sur cette machine ; `ruche restaurer <service> --sur pc` y démarre le service.

- [ ] Tests (3M) : `lost_machine_service_runs_elsewhere` (durée mesurée) ; `ready_copy_says_its_age` ; `never_two_owners` (l'ancienne machine revient : elle ne relance pas le service) ; `witness_never_gets_a_ready_copy` (un témoin n'a pas les clés).
- [ ] Recette, guide, PR de l'étape 4. Commit `keep a ready copy on another machine`.

---

## Ordre et sous-agents

| Suite | Tâches | En parallèle |
|---|---|---|
| 1 | 1, 2, 3 | oui, sans fichier commun |
| 2 | 4 puis 5 ; 6 ; 9 | 6 et 9 pendant 4 et 5 |
| 3 | 7, 8, 10, 11, 12 | non, elles s'enchaînent |
| 4 | 13 puis 14 ; 15 ; 16 et 17 | 15 à côté de 13 et 14 |
| 5 | 18 à 24 | 22 et 23 ensemble |

## À coordonner

- **Survivre à un plantage** (PR 33) : `__coffre` est un enfant du processus des ordres. S'il est coupé en deux avant la tâche 7, seule la place de `Coffre` change.
- **Cluster**, étape 3 : `ServiceSpec::genre()` sert au placement. Genres 21 à 24 du lien réservés ici.
- **Pods, sondes, tâches planifiées** : `[sauvegarde]` appartient au pod, `export` vise le conteneur principal ; `Horaire` est commun.

## Couverture de la spec

| Section | Tâches |
|---|---|
| §3 stateless et stateful | 2 |
| §4 types de disque, latence | 2, 9, 15 à 17, 22, 23 |
| §5 service de sauvegarde, format, sécurité | 3, 4, 6 à 8, 13 à 15 |
| §6 vérifier | 18 à 21 |
| §7 reprendre vite | 5, 10, 11, 18, 24 |
| §9 pas encore essayé | 1, 16, 17, 23 |
