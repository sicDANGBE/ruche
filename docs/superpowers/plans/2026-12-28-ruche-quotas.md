# Ruche, quotas par équipe : plan d'implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Objectif :** une équipe ne dépasse jamais l'enveloppe fixée par l'admin, et ses voisines gardent leur processeur, leur mémoire et leur disque.

**Architecture :** les totaux (mémoire, disque, projets, ports) se calculent par une fonction pure sur l'état d'avant et l'état d'après, et se font respecter par `Command::Lot`, qui n'écrit rien si l'état a bougé entre-temps. Le processeur et le débit passent par un cgroup par équipe. Rien n'est recompté ailleurs : une seule fonction sert à `apply`, aux ensembles, à `start`, à `revenir`, à `status` et à `ruche quota`.

**Pile :** celle du dépôt, sans nouvelle dépendance.

**Spec :** `docs/superpowers/specs/2026-12-28-ruche-quotas-design.md`, validée par romeo le 2026-12-28.

**Quatre étapes, une PR chacune, utilisables seules.** Aucun code avant l'accord de romeo sur ce plan.

## Ce qui doit être fusionné avant

| Étape | Attend | Pour |
|---|---|---|
| 1 | PR 54 (ensembles), puis les PR copies, pods et tâches | `Command::Lot`, `ServiceSpec::copies`, `pod_memory()`, `Store::programmes` |
| 1, colonne « utilisé » | PR 53 (`ruche monitor`) | `MesureService` : mémoire et disque mesurés |
| 2 | étape 1 | le calcul des totaux |
| 3 | étape 1 | le champ `[quota]` |
| 4 | étape 2 | la place promise aux volumes |

Les noms de fonctions ci-dessous ont été relevés sur la branche `taches` (0bad586) et sur `main` (bf15084). Les vérifier au moment de coder.

## Contraintes globales

- Aucun service ne redémarre quand on met Ruche à jour, ni quand on pose, change ou retire un quota.
- Une équipe sans `[quota]` ne change en rien : ni refus, ni cgroup, ni écriture par `Lot`.
- Seule une augmentation est refusée : un total déjà dépassé qui baisse ou reste égal passe.
- Les champs neufs portent `#[serde(default, skip_serializing_if = …)]` et leur ligne dans `NOUVEAUTES`. Niveau 2 si la 0.5.0 n'est pas publiée au moment de la fusion, sinon le suivant, avec son journal de référence.
- Messages en français, chacun avec quoi faire. `#![forbid(unsafe_code)]` où il est déjà. `scripts/gate.sh` vert avant chaque commit.
- Chaque PR complète `CHANGELOG.md` (« Non publié »), `schema.rs` (donc `ruche explain`) et `docs/reference-objets.md`.

## Points d'attention pour la revue

1. **Deux envois simultanés pour la dernière place**, sur une machine ou sur deux : un seul passe. Tâche 3.
2. **Équipe déjà au-dessus de son quota** : elle peut toujours corriger une image ou baisser une mémoire. Tâche 2.
3. **Volume retiré de la déclaration, ou service supprimé puis recréé** : ni oublié, ni compté deux fois. Tâche 6.
4. **Effacer un volume pendant que son service est redéclaré** : jamais les données d'un service déclaré. Tâche 7.
5. **Mises à jour simultanées dans une équipe pleine** : elles se suivent, et une version qui échoue ne bloque pas les autres. Tâche 5.

## Codes

| Code | Sens |
|---|---|
| R0834 | quota dépassé (la ressource est nommée) |
| R0835 | `size` obligatoire : l'équipe a un quota de disque |
| R0836 | quota de projet plus grand que celui de l'équipe, ou champ réservé à l'équipe |
| R0837 | volume encore déclaré par un service : non effacé |
| R0838 | image refusée : elle prendrait la place promise aux volumes |
| W0834 | quota plus petit que ce qui est déjà promis |
| W0835 | la somme des quotas dépasse la machine |

Vérifier au moment de coder qu'aucun n'a été pris.

## Fichiers

```
ruche-config/   objects.rs (Quota), validate.rs, schema.rs, niveau.rs
ruche-state/    quota.rs (neuf : compter, controler), restes.rs (neuf : volumes laissés)
ruche-api/      quota.rs (neuf : écriture sous quota, GET /v1/quota), volume.rs (neuf), server.rs, services.rs, ensemble.rs
ruche-reconcile/ plan.rs, reconciler.rs (une mise à jour à la fois)
ruche-runtime/  quota.rs (fichiers), volume.rs (effacer), groupe.rs (neuf : cgroup d'équipe), instance.rs, cgroup.rs
ruche-image/    pull.rs (place permise)
ruche/          routes.rs (ports par équipe), driver.rs, operate.rs, images.rs, sante/
ruche-cli/      quota.rs, volume.rs (neufs)
```

---

# Étape 1 : mémoire, projets, ports, `ruche quota`

### Tâche 1 : le champ `[quota]`

**Fichiers :** `ruche-config/src/{objects,validate,schema,niveau}.rs`, `docs/reference-objets.md`.

**Produit :**

```rust
pub struct Quota {
    pub cpu: Option<Cpu>,
    pub memory: Option<Memory>,
    pub disque: Option<Memory>,
    pub debit_disque: Option<Memory>, // octets par seconde
    pub projets: Option<u32>,         // 1 à 255
}
// dans NamespaceSpec : pub quota: Option<Quota>
```

- À l'étape 1, `cpu`, `disque` et `debit_disque` sont **refusés**, avec « pas encore disponible » : les accepter sans les appliquer tromperait. Les étapes 2 et 3 lèvent chacune leur refus.

- [ ] **Tests qui échouent** (`ruche-config/tests`) : `quota_is_read` (les valeurs de l'exemple de la spec) ; `empty_quota_section_is_refused` ; `projects_quota_belongs_to_a_team` (`projets` ou `debit_disque` dans un projet : R0836) ; `not_yet_available_fields_say_so` ; `a_namespace_without_quota_serializes_as_before` (octets identiques à ceux d'avant) ; `quota_needs_the_new_level`.
- [ ] Les lancer : `cargo test -p ruche-config quota`. Échec attendu : champ inconnu.
- [ ] Code. `ruche explain namespace.quota` vient de `schema.rs`.
- [ ] Tests verts, puis commit `feat(config): a quota section for namespaces`.

### Tâche 2 : compter et comparer

**Fichiers :** créer `ruche-state/src/quota.rs`.

**Produit :**

```rust
#[derive(Default)]
pub struct Compte { pub memoire: u64, pub disque: u64, pub projets: u32, pub ports: u32 }
/// Total de `ns` et de ce qu'il contient.
pub fn compter(s: &Store, ns: &NamespacePath) -> Compte;
pub struct Depassement { pub ns: NamespacePath, pub ressource: Ressource, pub accorde: u64, pub avant: u64, pub apres: u64 }
/// Quotas lus dans `apres`. Vide si rien ne dépasse, ou si rien n'augmente.
pub fn controler(avant: &Store, apres: &Store) -> Vec<Depassement>;
/// Quota de `ns` ou de son équipe : décide s'il faut écrire par `Lot`.
pub fn sous_quota(s: &Store, ns: &NamespacePath) -> bool;
```

Mémoire d'un programme : `pod_memory() × copies`, 0 s'il est arrêté ; une tâche compte même entre deux passages. `overpromised` (W0244) emploie désormais la même fonction.

- [ ] **Tests qui échouent** : `copies_side_containers_and_tasks_count` (256 Mio, 3 copies, un conteneur ajouté de 64 Mio : 960 Mio) ; `stopped_services_free_their_memory` ; `team_total_covers_its_projects` (deux projets sous leur quota, l'équipe au-dessus : refus au nom de l'équipe) ; `only_growth_is_refused` (équipe à 10 Gio pour 8 accordés : changer l'image passe, 10 vers 9 passe, 10 vers 11 est refusé) ; `raising_the_quota_in_the_same_batch_counts` ; `lowering_the_quota_is_accepted` ; `another_team_is_never_blamed` ; `sums_do_not_overflow` (`copies = 20`, `16384Ti`).
- [ ] Échec, code, tests verts : `cargo test -p ruche-state quota`.
- [ ] Commit `feat(state): count what a team promises`.

### Tâche 3 : refuser, sans course

**Fichiers :** créer `ruche-api/src/quota.rs` ; modifier `server.rs` (`apply`, `put`), `services.rs` (`stop_or_start`), `ensemble.rs` (`planifier`).

**Consomme :** `controler`, `sous_quota`, `Command::Lot`, `Applied::Perime`.

**Produit :**

```rust
/// Un diagnostic R0834 par dépassement.
pub(crate) fn refus(avant: &Store, apres: &Store) -> Vec<Diagnostic>;
/// Contrôle puis écrit par `Lot` ; recommence si l'état a bougé, `ESSAIS` fois.
pub(crate) async fn ecrire(ctx: &ApiContext, objets: Vec<Object>, retires: Vec<ObjectKey>, blobs: Vec<(String, Vec<u8>)>)
    -> Result<u64, Refus>;
pub(crate) enum Refus { Quota(Vec<Diagnostic>), Etat(StateError), Occupe }
```

Sous quota, `apply` écrit en un seul lot l'objet, son placement, son appartenance et son historique, au lieu d'écritures séparées. `start` passe aussi par `ecrire` (blob d'arrêt). Hors quota, le chemin actuel ne bouge pas. L'audit garde une seule entrée par demande, même après plusieurs essais. `revenir` passe déjà par `apply`.

Texte exact :

```
error[R0834]: mémoire de l'équipe `boutique` dépassée
  8 Gio accordés, 7 Gio déjà promis, 2 Gio demandés par `boutique/site/api`
  aide : baissez `memory`, arrêtez un service, ou demandez un quota plus grand
```

- [ ] **Tests qui échouent** (`ruche-api/tests/quota.rs`) : `two_sends_for_the_last_room` (20 envois simultanés de 1 Gio pour 8 accordés : 8 réussis, 12 fois R0834, une entrée d'audit par envoi) ; `start_checks_again` ; `stop_never_fails_for_a_quota` ; `going_back_checks_again` ; `a_folder_over_quota_changes_nothing` ; `dry_run_of_a_folder_shows_the_refusal` ; `too_many_projects` ; `a_team_admin_cannot_raise_its_own_quota` (403) ; `a_project_quota_above_its_team_is_refused` (R0836) ; `the_message_does_not_name_services_the_caller_cannot_read`.
- [ ] Dans `ruche/tests/cluster.rs` : `two_machines_send_for_the_last_room`, un envoi sur chacune, un seul passe.
- [ ] Échec, code, tests verts. Commit `feat(api): refuse what exceeds a team quota`.

### Tâche 4 : ports `tls` comptés par équipe

**Fichiers :** `ruche/src/routes.rs` (`check`, `table`), `ruche-net/src/ports.rs`, `ruche-proxy/src/validate.rs`.

`ports_tcp` d'un projet reste au plus égal à celui de l'équipe ; s'ajoute le total de l'équipe. `PortRange::allocate` reçoit la place restante calculée sur l'équipe. Une `porte` qui a déjà son port le garde, même si l'équipe dépasse.

- [ ] **Tests qui échouent** : `team_ports_are_shared_by_its_projects` (2 accordés, un dans chaque projet, le troisième refusé) ; `an_existing_porte_can_be_sent_again_over_quota` ; `ports_in_use_survive_the_upgrade` (3 ports ouverts pour 2 accordés : les 3 restent) ; `deleting_a_porte_frees_a_port_for_another_project`.
- [ ] Échec, code, tests verts. Commit `fix(net): count dedicated ports for the whole team`. À signaler sous **Changé** dans le journal des versions.

### Tâche 5 : une mise à jour à la fois quand l'équipe est pleine

**Fichiers :** `ruche-reconcile/src/{plan,reconciler}.rs`.

**Produit :** `Desired.surplus: bool`. Faux, `plan` ne crée rien au-delà de `copies` et rend `Action::Wait { reason: "attend une autre mise à jour de l'équipe" }`. Le réconciliateur le calcule par équipe, à chaque tour : vrai si la mémoire promise de l'équipe plus une instance de ce service tient dans le quota, ou si aucune autre instance en plus ne tourne dans l'équipe. L'ordre est celui de la révision, puis du nom.

- [ ] **Tests qui échouent** : `full_team_updates_one_service_at_a_time` ; `a_team_with_room_updates_in_parallel` ; `a_failing_version_lets_the_next_one_through` (retour arrière, puis le suivant part) ; `without_quota_nothing_waits` ; `a_missing_copy_is_never_delayed` (une copie tombée n'est pas un surplus) ; `a_waiting_update_keeps_the_old_one_serving`.
- [ ] Échec, code, tests verts : `cargo test -p ruche-reconcile`. Commit `feat(reconcile): updates of a full team take turns`.

### Tâche 6 : `ruche quota`, avertissements, guide

**Fichiers :** `ruche-api/src/quota.rs` (`GET /v1/quota`, `GET /v1/quota/<ns>`), `ruche-cli/src/quota.rs`, `ruche/src/sante/demon.rs`, `docs/guide-demarrage.md`, `CHANGELOG.md`.

```
$ ruche quota boutique
boutique            promis     accordé   utilisé
  mémoire           7 Gio      8 Gio     3,1 Gio    88 %
  projets           3          10
  ports             1          2
  boutique/site     5 Gio      6 Gio     2,4 Gio
  boutique/admin    2 Gio      -         700 Mio
```

L'utilisé vient des mesures de la PR 53 ; une machine muette donne `?`, jamais 0. W0834 et W0835 sont rendus par `apply` d'un namespace. `ruche status` et `doctor` préviennent à 90 % du promis, et `doctor` nomme les équipes sans quota si une autre en a un.

- [ ] **Tests qui échouent** : `a_member_sees_only_its_team` ; `silent_machine_shows_a_question_mark` ; `warns_from_90_percent` (89 non, 90 oui) ; `teams_without_quota_are_named_only_if_another_has_one` ; `quotas_above_the_machine_warn_the_admin` (W0835) ; un essai de rendu de la table, en 80 colonnes.
- [ ] Échec, code, tests verts. Complétion et `ruche help` à jour. Commit `feat(cli): show what a team was granted, promised and uses`.
- [ ] **Preuve d'étape** en VM : une équipe à 512 Mio, trois services de 200 Mio envoyés d'un coup puis un par un ; mise à jour de deux services à la fois dans l'équipe pleine, sous visites continues, zéro requête perdue. Puis `it-cluster.py`.

**PR 1.**

---

# Étape 2 : disque, nombre de fichiers, `ruche volume`

### Tâche 7 : se souvenir des volumes laissés

**Fichiers :** créer `ruche-state/src/restes.rs` ; modifier `ruche-api/src/{server,ensemble,quota}.rs`, `ruche/src/driver.rs`.

**Produit :**

```rust
/// Blob `reste/<ns>/<service>/<volume>`, lisible par une version plus ancienne, qui l'ignore.
pub struct Reste { pub taille: u64, pub machine: Option<u64>, pub depuis: SystemTime }
pub fn laisses(avant: &Store, apres: &Store) -> Vec<(VolumeKey, Reste)>;
pub fn restes(s: &Store, ns: Option<&NamespacePath>) -> Vec<(VolumeKey, Reste)>;
```

Un reste s'écrit quand un service part ou perd un volume, **avant** ou avec ce changement. Il ne compte pas si un service déclare de nouveau ce volume. `Compte.disque` = tailles déclarées + restes. Au démarrage, et après `unlock`, chaque machine de confiance compare ses dossiers à l'état et ajoute les restes d'avant cette version, avec leur place mesurée. Un témoin remet cette liste au maître avec son état.

- [ ] **Tests qui échouent** : `deleting_a_service_keeps_counting_its_volume` ; `renaming_a_volume_leaves_the_old_one` ; `declaring_it_again_does_not_count_twice` ; `create_and_delete_in_a_loop_hits_the_quota` ; `a_removed_set_leaves_its_volumes` ; `old_leftovers_are_found_at_startup` ; `debug_copies_and_backup_folders_are_not_leftovers` ; `an_unreadable_folder_changes_nothing`.
- [ ] Échec, code, tests verts. Commit `feat(state): remember volumes left behind`.

### Tâche 8 : quota de disque, `size` obligatoire

**Fichiers :** `ruche-config/src/validate.rs` (lever le refus), `ruche-state/src/quota.rs`, `ruche-api/src/quota.rs`.

- [ ] **Tests qui échouent** : `size_is_required_under_a_disk_quota` (R0835, avec la ligne à ajouter) ; `existing_volume_without_size_keeps_running` et `it_is_shown_as_not_counted` ; `side_containers_do_not_count_a_volume_twice` ; `growing_a_volume_over_quota_is_refused`, `shrinking_is_accepted` ; `stopped_services_still_count_their_disk` ; `quotas_above_the_disk_warn_the_admin`.
- [ ] Échec, code, tests verts. Commit `feat(quota): total disk of a team`.

### Tâche 9 : limiter le nombre de fichiers

**Fichiers :** `ruche-runtime/src/quota.rs`, `ruche/src/driver.rs`.

`prepare` pose aussi `ihardlimit = max(size / 16384, 1024)` avec `QIF_ILIMITS` (4), pour **tout** volume qui a une `size`. `Usage` gagne `files` et `file_limit`. Un volume qui en a déjà plus reste sans plafond de fichiers, et `status` le dit, comme pour la taille.

- [ ] **Tests qui échouent** (VM, `ruche/tests/volumes.rs`) : `empty_files_hit_a_limit` (volume de 64 Mio : au plus tard au 4 097e, la création échoue en `EDQUOT`, le voisin en crée toujours) ; `too_many_existing_files_stay_uncapped` ; `a_bigger_size_raises_the_file_limit` ; `ruche_status_says_files_are_nearly_out` (90 %).
- [ ] Échec, code, tests verts. Commit `fix(volumes): cap the number of files`. À signaler sous **Changé**.

### Tâche 10 : `ruche volume`

**Fichiers :** `ruche-runtime/src/volume.rs`, `ruche-api/src/volume.rs`, `ruche/src/cluster/exploiter.rs`, `ruche-cli/src/volume.rs`.

```
ruche volume [-n maison/site]                      # volumes, service, machine, taille, place, « laissé depuis »
ruche volume delete ancien/data -n maison/site     # redemande le nom ; --oui dans un script
```

**Produit :** `volume::effacer(root: &Path, owner: &str, name: &str) -> Result<(), RuntimeError>` : renomme en `.efface-<nom>-<hasard>`, puis supprime ; un effacement coupé reprend au démarrage. Le fichier d'époque reste.

Ordre : droit `membre` sur le namespace, refus si un service, même arrêté, le déclare (R0837) ; audit ; effacement sur la machine qui le porte, sous le verrou qui sert à créer les volumes ; contrôle répété **là-bas** ; retrait du blob en dernier. Machine absente : refus, rien ne change. `ruche delete service` dit désormais que ses données restent, et la commande pour les effacer.

- [ ] **Tests qui échouent** : `a_declared_volume_is_never_deleted` ; `declared_again_during_the_deletion` (déclaration insérée entre le contrôle et l'effacement : données intactes) ; `cut_deletion_finishes_at_startup` ; `a_link_inside_the_volume_is_not_followed` ; `works_on_another_machine`, `refused_if_it_is_away` ; `nothing_without_typing_the_name` ; `without_terminal_needs_oui` ; `a_reader_is_refused`.
- [ ] Échec, code, tests verts. Commit `feat: list and delete volumes left behind`.
- [ ] **Preuve d'étape** en VM : une équipe remplit ses volumes en octets puis en fichiers, une base PostgreSQL voisine écrit toujours.

**PR 2.**

---

# Étape 3 : processeur et débit par équipe

### Tâche 11 : le cgroup d'équipe

**Fichiers :** créer `ruche-runtime/src/groupe.rs` ; modifier `instance.rs`, `cgroup.rs`, `ruche/src/{driver,pod}.rs`.

**Produit :**

```rust
pub struct Limites { pub cpu: Option<Cpu>, pub debit: Option<u64> }
impl Runtime {
    pub fn regler_groupe(&self, equipe: &Name, l: &Limites) -> Result<(), RuntimeError>;
    pub fn retirer_groupes_vides(&self) -> Result<(), RuntimeError>;
}
// Runtime::create reçoit `groupe: Option<&Name>`.
```

Chemin : `<racine>/eq.<equipe>/<instance>` ; le point est interdit dans un identifiant d'instance, donc pas de collision. `Runtime::cgroup(id)` rend l'ancien chemin à plat s'il existe, sinon celui du groupe écrit dans le dossier de l'instance. `cpu.max` = le quota ; `cpu.weight` = millièmes / 10, borné entre 1 et 10 000 : un cœur pèse 100, comme un conteneur seul aujourd'hui. Un projet qui a un quota `cpu` a son propre groupe, dans celui de l'équipe.

Un quota neuf ne déplace aucune instance en marche ; changé ou retiré, il s'applique tout de suite au groupe. Retirer `[quota]` met le groupe à `max`.

- [ ] **Tests qui échouent** (VM, `ruche/tests/quota.rs`) : `running_instances_stay_where_they_are` (même pid après la mise à jour et après la pose du quota) ; `the_next_instance_enters_the_group` ; `changing_the_quota_applies_without_restart` ; `stop_logs_exec_debug_and_status_find_both_layouts` ; `side_containers_share_the_group` ; `restart_of_ruche_finds_grouped_instances` ; `uninstall_removes_the_groups` ; `empty_groups_are_removed`.
- [ ] Échec, code, tests verts, dont tous les essais VM existants. Commit `feat(runtime): one cgroup per team`.

### Tâche 12 : le débit du disque

**Fichiers :** `ruche-runtime/src/groupe.rs`, `ruche/src/sante/{disque,systeme}.rs`.

**Produit :** `peripherique(data: &Path) -> Result<(u32, u32), RuntimeError>` : numéro de `/dev/loop…`, du volume LVM ou du disque entier. `io.max` refuse une partition : remonter au disque par `/sys/dev/block/<M:m>/partition`. Recalculé à chaque démarrage, car il change. Écrit `rbps` et `wbps`.

Contrôleur `io` absent : le quota est gardé, `status` et `doctor` disent « débit non imposé ». Il n'est pas exigé à l'installation.

- [ ] **Tests qui échouent** : `partition_resolves_to_its_disk` (arbre `/sys` factice) ; `lvm_and_loop_are_used_as_is` ; `missing_io_controller_is_said_not_fatal`. En VM : `limit_holds_for_buffered_writes` (écritures sans `fsync` : à 10 % près du plafond), sur fichier, partition et LVM.
- [ ] Échec, code, tests verts. Commit `feat(runtime): cap the disk rate of a team`.
- [ ] **Preuve d'étape** en VM, avec de vrais services Ruche, trois passages : 8 services gourmands contre un seul de même quota, celui-ci garde au moins 40 % sur 4 cœurs ; un voisin plafonné à 20 Mio/s, 99e centile d'un `fsync` au plus à trois fois celui du disque libre. Mesure au repos : pas plus de mémoire ni de processeur que l'étape 2.

**PR 3.** Si LVM ou une partition échoue, `apply` l'écrit en avertissement et la limite passe dans la documentation : ne pas la taire.

---

# Étape 4 : images

### Tâche 13 : garder la place promise aux volumes

**Fichiers :** `ruche-image/src/pull.rs`, `ruche/src/{images,driver}.rs`, `ruche-state/src/quota.rs`.

**Produit :** `place_libre(libre: u64, promis: u64, occupe: u64) -> u64` = `libre − (promis − occupe)`, jamais négatif : `promis` additionne les `size` et les restes de **cette machine**. `ensure` reçoit cette limite. Il refuse d'abord sur la somme des couches du manifeste, puis après chaque couche extraite, car la taille dépliée n'est pas connue d'avance ; les couches déjà extraites de cet envoi sont alors retirées.

La règle vaut pour toute la machine dès qu'une équipe y a un quota de disque. Une image déjà là passe toujours.

- [ ] **Tests qui échouent** : `image_leaves_room_for_promised_volumes` (R0838) ; `compressed_small_unpacked_huge_is_stopped_and_cleaned` ; `cached_image_is_always_accepted` ; `shared_layers_are_not_removed` ; `without_disk_quota_nothing_changes` ; `a_running_service_keeps_running_when_its_update_is_refused` ; `cleanup_of_old_images_is_tried_first` (`gc` avant de refuser).
- [ ] Échec, code, tests verts. Commit `feat(images): never take room promised to volumes`.
- [ ] **Preuve d'étape** en VM : image trop grosse refusée, volumes du voisin remplis jusqu'à leur `size` sans erreur.

**PR 4.**

---

## Ce qui reste hors de ce plan

Débit réseau, part des connexions du proxy et taille de l'état par équipe ; copies de sauvegarde dans le quota ; nombre de copies ajusté selon la charge.
