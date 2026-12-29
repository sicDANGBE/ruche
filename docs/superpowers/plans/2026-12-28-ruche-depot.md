# Plan : suivre un dépôt Git, étape 1

Conception : [2026-12-28-ruche-depot-design.md](../specs/2026-12-28-ruche-depot-design.md).
TDD, un commit par tâche.

1. **Clé SSH** (`ruche-core/src/cle_ssh.rs`) : `CleSsh` (`FromStr`, `Display`,
   `empreinte() -> "SHA256:…"`), `ssh-ed25519` et `sk-ssh-ed25519@openssh.com`.
   Essais : commentaire ignoré, RSA refusée avec un remède.
2. **Objet `depot`** (`ruche-config`) : `Kind::Depot`, `DepotSpec`, schéma,
   validation R1900, niveau 2. Essais : `https` seul, pas d'identifiants dans
   l'adresse, `dossier` sans `..`, `plateforme` seulement, namespaces non vides.
   `inline_files` accepte un autre lecteur que le disque.
3. **Droits** (`ruche-authz`, `ruche-api/src/acces.rs`) : administrateur de la
   plateforme seul ; code récent à distance.
4. **État** (`ruche-state/src/depot.rs`) : blobs `depot/<nom>/{applique,suivi,accepte}`,
   effacés avec l'objet.
5. **Lecture** (`ruche-git`) : HTTPS pour `gix`, lecture, descendance, signature,
   programme `__depot`. Essais sur un vrai serveur `git http-backend` en HTTPS.
6. **Suivi** (`ruche-api/src/depot.rs`) : `LecteurGit`, `Suiveur::tour`, routes
   `GET /v1/depots` et `POST /v1/depots/<nom>/accepter`. Essais avec un faux lecteur :
   non signé, vieux commit, injoignable, redémarrage, fichier faux, hors namespace.
7. **Démon et commande** : lancement du lecteur, boucle, `ruche depot`.
8. **Guide, référence, notes de version** ; essai du vrai binaire de bout en bout.

## À surveiller

- Branche ou dossier absent, dépôt vide : raison claire, rien ne change.
- Jeton refusé, ou adresse déplacée : dit quoi corriger.
- Même commit, `dossier` changé dans l'objet : réappliqué.
- Lien symbolique dans le dépôt : jamais suivi.
- Le maître change entre la lecture et l'écriture : un seul envoi.
