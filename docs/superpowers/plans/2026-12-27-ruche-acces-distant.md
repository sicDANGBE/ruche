# Administrer Ruche à distance : plan de l'étape 1 (piloter)

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-acces-distant-design.md`, validée par romeo le 2026-12-27.

**Portée :** l'étape 1 seulement. Installer sans SSH et passer par le cluster (étape 2), mettre à
jour (étape 3) auront leur propre plan ; l'étape 2 attend l'étape 2 du cluster.

## Contraintes

- Celles des jalons précédents : `forbid(unsafe_code)`, `clippy -D warnings`, `cargo deny`, erreurs avec code et aide.
- **Sans clé déclarée, rien ne change** : aucun port ouvert, même consommation au repos.
- Codes d'erreur `R16xx`. Jamais de clé privée, de phrase de passe, de part ni de code dans un journal ou l'audit.
- Nouveaux champs d'objets facultatifs : l'état de dsm01 s'ouvre tel quel.

## Tâches

1. **Clés** (`ruche-core/src/cle.rs`, `ruche-lien`). `CleAdmin` : texte `ruche-cle1.` + clé + contrôle ;
   une carte de machine n'est jamais une clé de personne, ni l'inverse. `Carte` passe dans `ruche-lien`,
   pour que la CLI la lise. TLS `ruche-admin/1`, liste à part de celle des machines.
   Essais : clé inconnue, clé de machine, mauvais serveur, TLS 1.2, clé retirée.
2. **Personnes** (`ruche-config`, `people.rs`, `routes.rs`). `uid` facultatif, `cles` : au moins l'un
   des deux ; 8 clés au plus ; une clé désigne une seule personne.
3. **Accès à distance dans l'API** (`ruche-api/src/acces.rs`). Lire : la clé suffit. Modifier : code de
   moins de 8 h. Personnes, droits, second facteur, machines, `rekey` : code de moins de 5 minutes, au lieu
   d'un code neuf à chaque fois, car un dossier de cinq droits demanderait sinon cinq codes, un toutes les
   30 s. Verrouillé : `status` et `unlock` seulement. Clé et adresse dans chaque entrée d'audit.
4. **Port** (`ruche/src/acces.rs`). Écoute sur les adresses privées des cartes réseau, relues toutes les
   10 s, dès qu'une clé est déclarée ; origine privée et hors conteneurs exigée ; tri du protocole avant
   toute réponse ; clé retirée : connexions coupées, sessions comprises. `ruche server --admin`.
5. **PC** (`ruche-cli/src/{cle,cible}.rs`). `ruche cle creer|fermer`, `ruche cible add|retirer`, `--sur`,
   `--cle`. Clé chiffrée par une phrase de passe (Argon2id), ouverte 8 h dans `$XDG_RUNTIME_DIR`.
6. **Essais d'intrusion**, guide, règle `ufw` donnée par `ruche install`, relecture.
