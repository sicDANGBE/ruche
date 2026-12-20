# Ruche : construction et durcissement des images

- Date : 2026-12-20
- Statut : **proposition, en attente de validation**
- Portée : jalons suivant le jalon 1. Rien ici ne modifie le jalon 1.
- Conventions de lecture : celles du document de conception principal (`2026-12-19-ruche-design.md`) : **[À VALIDER]**, **[RISQUE]**, **[LICENCE ?]**.

Questions posées par le propriétaire le 2026-12-20 :

1. Comment construit-on une image, et comment faire passer facilement du code dans une image ?
2. Comment proposer des images « socles » (alpine, nginx, traefik, node, python, java, php…) ?
3. Peut-on améliorer la sécurité des images Docker ? Faut-il un protocole complet propre à Ruche, avec double compatibilité, ou bien reconstruire automatiquement une image Ruche depuis un `Dockerfile` ?

---

## 1. Réponse courte

- **Oui, on peut rendre les images nettement plus sûres**, mais presque tout le gain vient du **contenu** de l'image (ce qu'il y a dedans, qui l'a construite, sous quel utilisateur elle tourne) et de **l'exécution** (ce que Ruche fait déjà : user namespace, seccomp, Landlock, racine en lecture seule, setuid retiré à l'extraction). Le **format** OCI lui-même n'est pas la source des failles.
- **Proposition : ne pas inventer de nouveau format ni de nouveau protocole.** Une « image Ruche » est une image OCI ordinaire qui respecte un **profil Ruche** (règles vérifiables, §3) et qui porte des attestations (signature, SBOM, provenance) rangées à côté d'elle dans le registre, selon le standard OCI. La double compatibilité est alors gratuite : une image Ruche tourne sous Docker, et toute image Docker tourne sous Ruche.
- **Oui à la reconstruction automatique depuis un `Dockerfile`** : `ruche build` lit le `Dockerfile`, exécute ses étapes dans le bac à sable du runtime Ruche, puis applique le durcissement automatiquement sur l'image finale. Pour une image déjà construite ailleurs, `ruche harden` applique le même durcissement sans reconstruire.
- **Sans `Dockerfile`** : `ruche build ./mon-code` détecte le langage (node, python, java, php, go, site statique) et assemble l'image à partir d'un socle Ruche.
- **Java et PHP : oui**, comme toute image OCI. Détails au §6.

---

## 2. Pourquoi ne pas créer un format d'image propre à Ruche

| Critère | Format maison | OCI + profil Ruche (proposé) |
|---|---|---|
| Sécurité gagnée | Faible : un format différent n'empêche pas d'y mettre un binaire vulnérable ou un shell | Identique : les règles du profil portent sur le contenu, là où sont les risques |
| Images existantes (n8n, postgres, eclipse-temurin, php…) | Doivent toutes être converties avant de tourner | Tournent telles quelles (niveau `compat`, §4) |
| Registres (Docker Hub, GHCR, ECR, Harbor…) | Inutilisables, sauf à « déguiser » le format | Utilisables tels quels |
| Outils des équipes (Docker, Podman, CI GitHub) | Inutilisables | Utilisables tels quels |
| Coût de développement | Très élevé (format, registre, outils, documentation) | Modéré (un constructeur et un vérificateur) |
| Cible produit (petites équipes) | Courbe d'apprentissage en plus | Rien à réapprendre |

Le standard OCI prévoit déjà de quoi accrocher des métadonnées à une image sans la modifier (« referrers » : signatures, SBOM, attestations). On s'en sert au lieu d'un protocole maison.

**[À VALIDER]** Pas de format maison ; une image Ruche = image OCI + profil Ruche + attestations.

---

## 3. Le profil Ruche (règles d'une image durcie)

Chaque règle est vérifiée par `ruche image check <réf>` et par le démon au moment du tirage. Le code d'erreur est indicatif (famille R08xx, libre à ce jour).

| # | Règle | Pourquoi | Corrigé automatiquement par `harden` ? |
|---|---|---|---|
| P1 | Utilisateur par défaut non root (`USER` ≠ 0) | Même dans un user namespace, root dans le conteneur garde des droits sur ses propres fichiers | Oui : utilisateur `65532` créé si absent, propriété des dossiers inscriptibles ajustée |
| P2 | Aucun fichier setuid/setgid, aucune capacité de fichier | Escalade de privilèges | Oui (déjà fait à l'extraction par Ruche, ici inscrit dans l'image) |
| P3 | Aucun fichier ou dossier inscriptible par tous hors `/tmp` | Persistance d'un attaquant | Oui |
| P4 | Couches aplaties, horodatages fixes (reproductible) | Même code → même empreinte ; audit simple | Oui |
| P5 | SBOM (liste des paquets et bibliothèques) attachée | Savoir quoi corriger quand une faille sort | Oui (généré) |
| P6 | Signature par une clé autorisée du namespace | Provenance | Oui, si la clé de signature est fournie |
| P7 | Aucune faille connue critique non corrigée au moment de la construction | Hygiène | Non : signalé seulement (voir §8, scan) |
| P8 | Pas de gestionnaire de paquets ni de shell dans l'image finale | Réduit ce qu'un attaquant peut faire après une intrusion | **Non par défaut** : risque de casser l'application. Seulement avec les socles Ruche (§5) ou en option explicite |
| P9 | Dossiers inscriptibles déclarés (étiquette `io.ruche.tmpfs`, `io.ruche.volumes`) | Ruche monte la racine en lecture seule ; sans déclaration, l'application plante | Partiel : déduit des `VOLUME` du Dockerfile, à compléter à la main |
| P10 | Pas de secret dans les couches (clés, `.env`, jetons) | Fuite | Non : détecté et bloquant (motifs connus) |

**[À VALIDER]** Liste des règles. P8 n'est pas exigée pour les images construites depuis un `Dockerfile` quelconque.

---

## 4. Niveaux d'admission par namespace

Politique `images.level` par namespace, héritée comme les autres réglages :

- `compat` : toute image OCI épinglée par empreinte, depuis un registre autorisé (comportement du jalon 1). Les protections d'exécution s'appliquent toujours.
- `durci` : l'image doit passer P1 à P5 et P9 à P10. Sinon refus avec la liste des règles manquées et la commande qui corrige (`ruche harden …`).
- `signé` : `durci` + P6. Défaut proposé pour les namespaces de production.

**[À VALIDER]** Défaut : `durci` pour les nouveaux namespaces, `compat` pour le namespace du banc.

---

## 5. Images socles

### 5.1 Ce qu'on propose

Un catalogue de socles maintenus par Ruche, en deux variantes chacune :

- **`-build`** : avec compilateur, gestionnaire de paquets et shell, pour les étapes de construction.
- **exécution** (sans suffixe) : le strict nécessaire pour faire tourner le programme, sans shell ni gestionnaire de paquets, utilisateur non root, conforme à tout le profil (y compris P8).

| Socle | Exécution | Build |
|---|---|---|
| `statique` | rien d'autre que certificats racine, fuseaux horaires, `/etc/passwd` | — |
| `libc` | `statique` + glibc ou musl | — |
| `node` (LTS en cours et précédente) | runtime node | node + npm/pnpm + outils de compilation |
| `python` (3.12, 3.13) | interpréteur | interpréteur + pip/uv + compilateur C |
| `java` (JRE 21, 25) | JRE | JDK + Maven/Gradle |
| `php` (8.3, 8.4) | php-fpm ou FrankenPHP | + composer |
| `nginx` | nginx non root, port 8080 | — |
| `go`, `rust` | → `statique` | chaîne de compilation |

Traefik n'est pas proposé comme socle : Ruche fait déjà le proxy d'entrée (`porte`). Une image Traefik officielle reste utilisable en `compat`.

### 5.2 D'où viennent les socles

Trois options, de la moins à la plus coûteuse :

1. **Reprendre des images durcies existantes**, épinglées et revérifiées, puis re-signées par Ruche après contrôle du profil. Sources possibles :
   - Docker Hardened Images, rendues gratuites et open source (Apache-2.0) en décembre 2025 ;
   - Google distroless ;
   - Chainguard (offre gratuite limitée à la dernière version de chaque image).
2. **Assembler nos socles nous-mêmes** depuis les paquets binaires d'une distribution (Alpine ou Wolfi), sans `Dockerfile` : un assembleur Rust lit l'index des paquets, vérifie leurs signatures, les décompresse dans une couche, écrit `/etc/passwd` et la SBOM. C'est l'approche d'apko (Chainguard, Apache-2.0, en Go) réécrite en Rust.
3. Compiler tous les paquets nous-mêmes : hors de portée.

**Proposition :** option 1 au premier jalon images, option 2 ensuite pour ne dépendre d'aucun éditeur.

Gain de densité : quand plusieurs services partagent un même socle, ses couches ne sont stockées et mises en cache qu'une fois sur la VM (magasin adressé par contenu du jalon 1). C'est un argument direct pour l'objectif « plus de services par petite VM ».

**[À VALIDER]** Liste des socles et choix option 1 puis 2.

**[LICENCE ?]** La règle « licences permissives uniquement » porte sur les dépendances du code de Ruche. Le **contenu** des images (bash, coreutils, glibc…) est souvent sous GPL/LGPL, comme dans toutes les images Docker. Ce n'est pas un problème pour Ruche tant qu'il ne fait que tirer des images. Mais si Ruche **publie** un catalogue de socles, il distribue ces binaires et doit fournir les sources correspondantes (obligation GPL). Les socles d'exécution sans shell réduisent fortement cette surface, sans l'annuler (glibc, par exemple). À trancher avant de publier un catalogue.

---

## 6. Java, PHP et cas particuliers

- **Java** : marche tel quel (`eclipse-temurin`, socle `java`). La JVM lit les limites mémoire du cgroup v2 pour dimensionner son tas ; Ruche donne à chaque conteneur son propre namespace cgroup, donc la JVM voit sa limite. **[RISQUE]** À vérifier par un test : que `/sys/fs/cgroup` est bien visible en lecture dans le conteneur et que `java -XX:+PrintFlagsFinal` reflète la limite du service. La JVM écrit dans `/tmp` (déjà en tmpfs).
- **PHP** : un service Ruche = un seul processus principal. Deux montages possibles :
  - **FrankenPHP** (serveur web + PHP en un seul binaire, licence MIT) : un seul service, le plus simple. Proposé par défaut pour le socle `php`.
  - **php-fpm + nginx** : deux services Ruche, nginx parle à php-fpm par le réseau interne. Conforme à l'image officielle `php:fpm`.
- **Images qui veulent écrire partout** (beaucoup d'images officielles) : déclarer `tmpfs` ou volumes, comme au jalon 1. `ruche harden` propose la liste à partir des `VOLUME` et d'un lancement d'essai qui note les écritures refusées.
- **Images qui démarrent en root puis changent d'utilisateur** (postgres, nginx officiel) : elles tournent en `compat` ; en `durci`, on utilise leur variante non root ou le socle Ruche.

---

## 7. Construire une image avec Ruche

### 7.1 `ruche build` avec un `Dockerfile`

```
ruche build . -t registre.exemple/app:1.4 --push
```

1. Lecture du `Dockerfile` (crate `parse-dockerfile`, Apache-2.0 OR MIT, version 0.1.9 vérifiée sur crates.io le 2026-12-20).
2. Chaque étape `RUN` s'exécute dans un conteneur Ruche : user namespace, seccomp, cgroup avec limites CPU/RAM, racine en overlay **inscriptible** (la seule différence avec l'exécution). Pas de démon, pas de root sur l'hôte.
3. Réseau pendant `RUN` : sortie autorisée vers les dépôts de paquets déclarés (npm, PyPI, Maven Central, Packagist, dépôts Alpine/Debian) via un `envol` de construction ; rien d'autre par défaut.
4. `COPY`/`ADD` locaux uniquement ; `ADD <url>` refusé (pas de téléchargement non vérifié).
5. Sur l'image finale : durcissement automatique (§3, colonne « corrigé »), SBOM, signature, puis envoi au registre.
6. Résultat affiché : empreinte `@sha256:…` à coller dans le service, et règles du profil non satisfaites.

Instructions prises en charge dans un premier temps : `FROM` (multi-étapes, `AS`), `RUN`, `COPY` (`--from`, `--chown`), `ADD` local, `ENV`, `ARG`, `WORKDIR`, `USER`, `EXPOSE`, `VOLUME`, `LABEL`, `ENTRYPOINT`, `CMD`, `HEALTHCHECK` (converti en sonde suggérée), `RUN --mount=type=cache`. Les autres (`ONBUILD`, `RUN --mount=type=ssh`…) donnent une erreur claire. Couverture visée : les `Dockerfile` courants des projets web.

Alternative si ce sous-ensemble ne suffit pas : construire avec Docker/BuildKit ou Buildah comme aujourd'hui, puis `ruche harden`.

### 7.2 `ruche build` sans `Dockerfile`

```
ruche build ./mon-code -t …
```

Détection par fichier repère : `package.json` → node, `pyproject.toml`/`requirements.txt` → python, `pom.xml`/`build.gradle` → java, `composer.json` → php, `go.mod` → go, `Cargo.toml` → rust, `index.html` seul → nginx statique. Ruche génère un `Dockerfile` multi-étapes (socle `-build` puis socle d'exécution) et le construit comme au §7.1. `ruche build --print` affiche ce `Dockerfile` généré pour que l'équipe puisse le reprendre et le modifier.

Réglages éventuels dans un petit fichier `ruche-build.toml` (commande de démarrage, version du langage, dossiers inscriptibles).

### 7.3 `ruche harden` sur une image existante

```
ruche harden docker.io/n8nio/n8n@sha256:… -t registre.exemple/n8n-durci
```

Applique les corrections automatiques du §3 sur une image déjà construite, sans rien réexécuter. Ne retire jamais le shell ni le gestionnaire de paquets (P8) sans `--minimal`, et dans ce cas lance l'image une fois pour vérifier qu'elle passe sa sonde.

### 7.4 Où tourne la construction

Une construction consomme beaucoup de CPU et de RAM, ce qui va contre l'objectif de densité sur petites VM. Proposition :

- par défaut sur le poste du développeur (Linux) ou en CI (GitHub Actions, GitLab CI) : `ruche` est un binaire statique unique, facile à installer en CI ;
- sur un nœud Ruche seulement si demandé, dans un cgroup dédié de faible priorité et plafonné.

**[RISQUE]** Sur macOS et Windows, `ruche build` a besoin d'une VM Linux (comme Docker Desktop). Proposé : documenter la CI comme chemin principal pour ces postes.

### 7.5 Registre intégré

Pour le parcours « je pousse mon code, ça se déploie » sans compte Docker Hub : un petit registre conforme à la spécification de distribution OCI, intégré au binaire, réservé aux namespaces Ruche, servi derrière la `porte` en TLS. Il réutilise le magasin de couches existant (pas de double stockage). Déjà prévu hors jalon 1 dans la conception principale ; ce document propose de le livrer avec `ruche build`.

Parcours visé :

```
ruche deploy ./mon-code --service web
# = build + push vers le registre intégré + mise à jour du service avec la nouvelle empreinte
```

**[À VALIDER]** Registre intégré dans le même jalon que `ruche build`.

---

## 8. Sécurité de la chaîne

- **Signature** : clé Ed25519 par namespace, gérée par le module secrets existant ; format de signature compatible cosign pour que les outils standards puissent vérifier. Dépendance `sigstore` lourde (cf. §8.2.4 de la conception principale) : on préfère écrire la vérification nous-mêmes si le sous-ensemble utile est petit. **[À VALIDER]**
- **SBOM** : format SPDX ou CycloneDX, généré en lisant les bases de paquets (apk, dpkg) et les fichiers de verrouillage des langages (`package-lock.json`, `poetry.lock`, `composer.lock`, `pom.xml`).
- **Scan de failles** (P7) : comparer la SBOM à une base publique (OSV). Hors du binaire au début : on documente l'usage d'un outil externe (Trivy, Apache-2.0 ; Grype, Apache-2.0) en CI. Intégration native plus tard.
- **Reconstruction automatique quand un socle est corrigé** : Ruche connaît le socle de chaque image qu'il a construite (provenance). Quand un socle reçoit un correctif, `ruche` signale les services concernés, et en CI on peut reconstruire automatiquement.

---

## 9. Découpage proposé

| Jalon | Contenu |
|---|---|
| Images A | `ruche image check` (profil §3), niveaux d'admission (§4), `ruche harden` sans `--minimal`, SBOM, signature Ed25519 |
| Images B | `ruche build` avec `Dockerfile` (§7.1), registre intégré (§7.5), `ruche deploy` |
| Images C | Socles option 1 (§5.2), `ruche build` sans `Dockerfile` (§7.2) |
| Images D | Assembleur de socles maison (option 2), `--minimal`, scan intégré |

Chaque jalon a son propre plan détaillé, à valider avant tout code.

---

## 10. Décisions demandées au propriétaire

1. Pas de format maison : OCI + profil Ruche + attestations (§2).
2. Règles du profil et niveaux d'admission, défaut `durci` (§3, §4).
3. Socles : reprendre des images durcies existantes d'abord, assembleur maison ensuite (§5.2).
4. Publication d'un catalogue de socles malgré les obligations GPL sur leur contenu, ou seulement des recettes que chacun construit chez soi (§5.2, **[LICENCE ?]**).
5. Construction par défaut hors des nœuds (poste ou CI) (§7.4).
6. Registre intégré livré avec `ruche build` (§7.5).
7. Ordre des jalons (§9).

## Sources consultées (2026-12-20)

- Docker Hardened Images gratuites et open source : https://www.docker.com/blog/docker-hardened-images-for-every-developer/
- kaniko archivé par Google, repris par Chainguard : https://www.chainguard.dev/unchained/fork-yeah-were-bringing-kaniko-back
- apko / melange (assemblage d'images sans Dockerfile) : https://www.chainguard.dev/docs/open-source/build-tools/apko/getting-started-with-apko
- parse-dockerfile (crates.io, Apache-2.0 OR MIT, 0.1.9) : https://docs.rs/parse-dockerfile
