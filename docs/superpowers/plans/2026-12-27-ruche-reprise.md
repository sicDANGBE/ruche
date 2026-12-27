# Ruche, survivre à un plantage : plan d'implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Objectif :** Ruche revient déverrouillé après un plantage ou une mise à jour, puis (étape 2) sans refuser de visiteur.

**Architecture :** un petit crate, `ruche-reprise`, parle à systemd et tient la page de mémoire secrète. Le trousseau y dépose la clé maître et la reprend au démarrage si elle ouvre l'état.

**Pile :** rustix, libc, zeroize, déjà dans l'arbre. Aucune dépendance externe nouvelle.

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-reprise-design.md`, validée le 2026-12-27. Une PR par étape.

## Contraintes globales

- `clippy -D warnings`, `cargo deny`, `unsafe` seulement dans `ruche-reprise` et `ruche-runtime`, chaque bloc justifié.
- Unité : `NotifyAccess=main`, `FileDescriptorStoreMax=512`, `RestartSec=500ms`, `StartLimitIntervalSec=0`, `ExecStartPre=ruche __reprise` ; jamais `FileDescriptorStorePreserve`.
- Pas de réserve possible (noyau, systemd, unité ancienne) : comme avant, sans erreur, et `status` le dit.
- Jamais de clé dans un journal, l'audit ou un message d'erreur.
- L'audit d'abord : si la ligne « reprise » ne s'écrit pas, Ruche reste verrouillé.

## Points d'attention pour la revue

1. **Plantage en plein `rekey`** : les deux clés sont en réserve, l'état dit laquelle sert (tâche 2).
2. **État restauré d'une sauvegarde** faite avant un `rekey` : la clé en réserve ne l'ouvre pas, elle est jetée (tâche 2).
3. **Ancien binaire remis à la main** : il refuse de démarrer (tâche 4).
4. **`--rester-verrouille`** : doit encore verrouiller, donc arrêt puis démarrage (tâche 4).
5. **Page reçue d'une version future ou tronquée** : ignorée, sans erreur fatale (tâche 1).

## Étape 1 : la clé (cette PR)

### Tâche 1 : `ruche-reprise`

**Fichiers :** `crates/ruche-reprise/{Cargo.toml,src/lib.rs,src/essai.rs}` ; `crates/ruche-runtime/src/lib.rs` (`descripteurs_prives`).

**Produit :**
- `Contenu { cle: Zeroizing<[u8; 32]>, propre: bool, plantages: u32, dernier: u64 }`
- `Coffre::lire(&self) -> Option<Contenu>`, `Coffre::ecrire(&self, &Contenu)`
- `Reserve::{aucune() , recevoir()}`, `possible(&self) -> bool`, `deposer(&self, nom: &str, &Contenu) -> io::Result<Coffre>`, `retirer(&self, nom: &str) -> io::Result<()>`, `coffres(&self) -> Vec<(String, Coffre)>`
- `essai::Systemd` (fonction `test-util`) : faux systemd ; `reserve()` rend une `Reserve` avec ce qui a été déposé.

- [x] Tests : dépôt puis reprise rend le même contenu ; `retirer` retire ce nom seul ; version inconnue et page trop courte donnent `None` ; `read` sur la page échoue.
- [x] Code, tests verts, commit.

### Tâche 2 : le trousseau

**Fichiers :** `crates/ruche/src/keyring.rs`, `crates/ruche-secrets/src/lib.rs`.

**Produit :** `Keyring::new(state, check, Reserve)`, `trouver(&self) -> Trouve { Rien, Refusee, Cle(Reprise) }`, `reprendre(&self, Reprise)`, `cloturer(&self)`.

- [x] Tests : `kill` puis reprise sans parts, secrets lisibles, plantages comptés ; arrêt propre non compté ; coupure avant et après l'écriture d'un `rekey` ; clé d'un autre état refusée ; sans réserve, comme avant.
- [x] Code, tests verts, commit.

### Tâche 3 : démon, audit, `status`

**Fichiers :** `crates/ruche/src/{main,daemon}.rs`, `crates/ruche-api/src/server.rs`, `crates/ruche-cli/src/status.rs`.

**Produit :** `Sealer::reprise(&self) -> Option<EtatReprise { reserve: bool, plantages: u32, dernier: u64 }>`, champ `reprise` de `/v1/status` ; audit `reprise` par `ruche`.

- [x] Vidages interdits (`PR_SET_DUMPABLE`) avant toute lecture de clé. Vérifié par la tâche 5.
- [x] Code, tests verts, commit.

### Tâche 4 : unité et mise à jour

**Fichiers :** `packaging/ruche.service`, `crates/ruche/src/install/mod.rs`, `crates/ruche/tests/e2e_tls.rs`, guides, `CHANGELOG.md`.

- [x] `__reprise` ne fait rien et rend 0. `ruche install` ne demande pas de parts si `reprise.reserve` est vrai ; `--rester-verrouille` arrête puis démarre.
- [x] Commit.

### Tâche 5 : preuves sur une vraie machine

**Fichiers :** `scripts/it-install.py`, lancé par `release.yml`.

- [x] `kill -9` et douze plantages de suite : déverrouillé, même conteneur, audit et `status` à jour ; mise à jour sans parts ; `stop` puis `start` : verrouillé ; vidage activé : aucun fichier ; aucun descripteur étranger dans un conteneur lancé après une reprise ; binaire sans `__reprise` : ne démarre pas.

## Étape 2 : les ports

- [x] `ruche-reprise` : `Reserve::{tcp,udp,fermer_tcp,fermer_udp,fermer_le_reste}`. Un port repris est vérifié par son adresse ; une adresse qui recouvre l'ancienne la remplace. Essais : visiteur arrivé entre deux Ruche, port que plus personne ne veut, sans systemd.
- [x] Entrée, ports dédiés, DNS et sortie des projets ouverts par la réserve ; rendus quand la porte ou le projet disparaît (sinon systemd les garde ouverts dans le vide).
- [x] `Reconciler::retrouver` : au premier passage, publie ce qui tourne déjà sans rien lancer ni tirer d'image. L'entrée n'accueille qu'ensuite, ou après 10 s.
- [x] Arrêt : l'entrée n'accepte plus, laisse 0,3 s aux visiteurs qui viennent d'arriver et 1 s aux réponses. Les 2 s fixes venaient de tâches jamais arrêtées (API, certificats), qui retenaient l'état.
- [x] `scripts/it-install.py` : visites continues pendant une relance (aucune ratée) puis un plantage (au plus celles en cours).
