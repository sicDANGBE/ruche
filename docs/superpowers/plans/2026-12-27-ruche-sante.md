# Ruche, santé : plan d'implémentation (étape 1, `ruche doctor`)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Objectif :** `ruche doctor` dit ce qui ne va pas sur une machine, la cause d'abord, et quoi faire, même si Ruche est arrêté, verrouillé ou figé.

**Architecture :** un module `sante` dans le binaire `ruche` (la commande et le démon y sont tous deux, et `install::host` a déjà les contrôles du pare-feu ; un crate à part n'apporterait rien). Des fonctions pures jugent des textes (`/proc`, `/sys`, journal du noyau, JSON de `smartctl`) lus par une `Machine` remplaçable en test. Tout ce qui touche un disque passe par un processus fils abandonné après 5 s.

**Pile :** celle du dépôt, sans nouvelle dépendance.

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-sante-design.md`. Validée par romeo le 2026-12-27, alertes comprises.

**Portée :** l'étape 1. Les étapes 2 à 5 auront leur plan au moment de les coder. L'état des machines du cluster vient avec l'étape 1, car la PR 24 est fusionnée ; interroger le `doctor` des autres reste à l'étape 4.

## Contraintes globales

- Lecture seule ; jamais plus de 10 s ; chaque commande ou lecture de disque bornée à 5 s.
- Un contrôle qui n'a pas pu tourner est affiché `?` avec sa raison, jamais tu.
- Sortie : 0 rien, 1 avertissement, 2 problème, 3 contrôle impossible.
- Codes `R16xx` (problème) et `W16xx` (avertissement) ; chacun a sa section dans `docs/guide-sante.md`.
- `#![forbid(unsafe_code)]`, `clippy -D warnings`, messages en français, tout texte venu d'ailleurs neutralisé avant affichage.
- `ruche-cli` est modifié au minimum : la PR 30 y travaille aussi.

## Points d'attention pour la revue

1. **Disque figé** (lecture qui ne rend jamais la main) : `doctor` finit quand même et le dit. Test tâche 1.
2. **Même `os error 5`, deux causes** : disque en panne, ou disque hôte plein sous un fichier à trous. Test tâche 2.
3. **Vieux compteur CRC** (câble déjà changé) : pas d'alarme. Test tâche 2.
4. **Compte ordinaire** : pas de « tout va bien » trompeur. Test tâche 5.
5. **Texte piégé** dans un message de service ou un modèle de disque : aucun caractère de contrôle affiché. Test tâche 5.

## Codes

| Code | Titre |
|---|---|
| R1601 | le disque renvoie des erreurs |
| W1602 | le câble du disque perd des données en route |
| R1603 / W1603 | disque hôte plein sous le fichier de Ruche / qui peut se remplir |
| R1604 | système de fichiers abîmé, ou repassé en lecture seule |
| R1605 / W1605 | espace de Ruche plein / presque plein |
| R1606 / W1606 | SMART annonce une panne / usure ou température |
| R1607 | le disque ne répond pas |
| W1608 | taille des volumes non imposée |
| R1610 | démon arrêté, planté ou figé |
| R1611 | Ruche verrouillé |
| W1612 | le binaire a changé depuis le démarrage |
| W1613 | redémarrages répétés du démon |
| R1614 | données non montées |
| R1615 | entrée des visiteurs arrêtée |
| R1620 / W1620 | service en panne / avertissement d'un service |
| W1621 | service tué par manque de mémoire |
| R1630 | règles de pare-feu de Ruche absentes |
| W1631 | Docker coupe les services d'un même projet |
| R1640 / W1640 | certificat expiré ou refusé / bientôt expiré |
| W1650 | mémoire presque pleine |
| W1651 | horloge non synchronisée |
| R1660 / W1660 | machine refusée / absente ou de version différente |

Les constats de `ruche install` gardent leur code (`W0014` pour ufw, `R0013` pour 10.88.0.0/16).

---

### Tâche 1 : types et accès à la machine

**Fichiers :** créer `crates/ruche/src/sante/{mod,machine}.rs` ; modifier `crates/ruche/src/main.rs` (`__sante`).

**Produit :**
- `enum Gravite { Avertissement, Probleme }`, `enum Theme { Disque, Demon, Services, Reseau, Certificats, Systeme, Machines }`.
- `struct Constat { code, gravite, theme, titre: String, details: Vec<String>, remede: Vec<String>, suites: Vec<String> }`.
- `struct Bilan { constats: Vec<Constat>, bien: Vec<(Theme, String)>, non_vus: Vec<(Theme, String)> }`.
- `struct Machine { racine: PathBuf, root: bool, .. }` avec `lire(&self, &str) -> Option<String>` et `lancer(&self, &str, &[&str]) -> Result<Sortie, String>` ; `struct Sortie { code: i32, texte: String }`.
- `fn borne(cmd: Command, delai: Duration) -> Result<Sortie, String>` : tue puis abandonne le fils, sans l'attendre.
- `ruche __sante dossier|fichier <chemin>` : place, lecture d'essai, dernières erreurs du journal de Ruche, en JSON.

- [x] Tests : `a_stuck_command_is_abandoned` (`sleep 30`, 300 ms : rend la main en moins de 2 s, dit « ne répond pas »), `big_output_does_not_block` (1 Mio), `exit_code_is_kept`.
- [x] Coder, tests verts, commit.

### Tâche 2 : le disque, jusqu'au matériel

**Fichiers :** créer `sante/disque.rs`.

**Produit :** `fn examiner(m: &Machine, data: &Path, noyau: &Noyau, b: &mut Bilan)` ; `struct Noyau(Vec<Ligne>)` rempli par `journalctl -k -o short-unix --since=-7days` ; `fn chaine(m, data) -> Result<Chaine, String>` (montage, fichier-disque, disques physiques par `slaves` et partitions).

- [x] Tests, avec un faux `/sys` et de vraies lignes du noyau : `usb_disk_with_io_errors_is_the_cause`, `loop_errors_with_full_host_blame_the_space`, `old_crc_count_is_not_an_alarm`, `recent_crc_errors_name_the_cable`, `lvm_and_crypt_reach_the_disk`, `smart_failure_and_wear`, `usb_without_smart_is_not_examined`, `read_only_remount`, `errors_of_another_disk_are_ignored`.
- [x] Coder, tests verts, commit.

### Tâche 3 : démon, services, certificats, machines

**Fichiers :** créer `sante/demon.rs` ; modifier `ruche/src/{edge,operate,node}.rs`, `ruche-api/src/{services,server}.rs`.

**Produit :** `GET /v1/sante` (administrateur de la plateforme) → `{ version, certificats: [{ hote, expire, erreur, prochain_essai }] }` ; `Operator::certificats(&self) -> Vec<Certificat>`, vide par défaut.

- [x] Tests : `locked_ruche_explains_waiting_services` (un seul constat, services en `suites`), `services_blocked_by_the_disk_hang_under_it`, `stopped_services_are_fine`, `refused_certificate_gives_reason_and_next_try`, `absent_machine_and_version_gap`, `frozen_daemon`, `replaced_binary` ; API : refus à un compte ordinaire.
- [x] Coder, tests verts, commit.

### Tâche 4 : réseau et système

**Fichiers :** créer `sante/{reseau,systeme}.rs` ; modifier `ruche-net/src/nft.rs` (`present()`), `install/host.rs` (`pare_feu`, `overlap` visibles).

- [x] Tests : `docker_with_br_netfilter_drops`, `docker_rule_already_there`, `docker_without_br_netfilter_is_fine`, `memory_and_clock`.
- [x] Coder, tests verts, commit.

### Tâche 5 : la commande

**Fichiers :** créer `sante/affichage.rs` ; modifier `ruche-cli/src/{lib,aide,status}.rs`, `main.rs`, `docs/`, `CHANGELOG.md`.

**Produit :** `ruche doctor [THÈME] [--json] [--detail] [--rapport FICHIER]`, ligne « N problèmes : `ruche doctor` » dans `ruche status`.

La ligne de `status` ne vient que de ce que `/v1/status` sait déjà (verrou, services en panne) : lancer `doctor` à chaque `status` serait lent. Les autres contrôles y entreront avec les contrôles réguliers de l'étape 2.

- [x] Tests : `cause_comes_first`, `control_characters_are_removed`, `ordinary_account_sees_what_was_not_examined`, `report_has_no_domain_nor_address`, `exit_codes`, `every_code_is_in_the_guide`.
- [x] Coder, guide, journal des versions, tests verts, commit.

### Tâche 6 : vraies pannes

- [x] Sur une machine jetable, en root : disque en erreur (`dmsetup error`), disque hôte plein sous un fichier à trous, démon figé (`kill -STOP`), table nft effacée. `doctor` nomme la bonne cause à chaque fois.
- [x] Série complète, CI verte, PR prête.
