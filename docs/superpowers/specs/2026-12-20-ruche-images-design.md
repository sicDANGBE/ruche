# Ruche : construction et durcissement des images

- Date : 2026-12-20
- Statut : **validé par le propriétaire le 2026-12-22** (toutes les décisions du §12)
- Portée : jalons suivant le jalon 1. Rien ici ne modifie le jalon 1.
- Conventions de lecture : celles du document de conception principal (`2026-12-19-ruche-design.md`) : **[À VALIDER]**, **[RISQUE]**, **[LICENCE ?]**.

Questions posées par le propriétaire le 2026-12-20 :

1. Comment construit-on une image, et comment faire passer facilement du code dans une image ?
2. Comment proposer des images « socles » (alpine, nginx, traefik, node, python, java, php…) ?
3. Peut-on améliorer la sécurité des images Docker ? Faut-il un protocole complet propre à Ruche, avec double compatibilité, ou bien reconstruire automatiquement une image Ruche depuis un `Dockerfile` ?
4. Comment déboguer sans aucun impact sur l'application, avec des outils téléchargés dans un bac à sable, ou un conteneur de débogage rattaché qui a les mêmes propriétés réseau ? Et comment régler les secrets et le rootless, qui posent problème avec Docker ?

---

## 1. Réponse courte

- **Oui, on peut rendre les images nettement plus sûres**, mais presque tout le gain vient du **contenu** de l'image (ce qu'il y a dedans, qui l'a construite, sous quel utilisateur elle tourne) et de **l'exécution** (ce que Ruche fait déjà : user namespace, seccomp, Landlock, racine en lecture seule, setuid retiré à l'extraction). Le **format** OCI lui-même n'est pas la source des failles.
- **Proposition : ne pas inventer de nouveau format ni de nouveau protocole.** Une « image Ruche » est une image OCI ordinaire qui respecte un **profil Ruche** (règles vérifiables, §3) et qui porte des attestations (signature, SBOM, provenance) rangées à côté d'elle dans le registre, selon le standard OCI. La double compatibilité est alors gratuite : une image Ruche tourne sous Docker, et toute image Docker tourne sous Ruche.
- **Oui à la reconstruction automatique depuis un `Dockerfile`** : `ruche build` lit le `Dockerfile`, exécute ses étapes dans le bac à sable du runtime Ruche, puis applique le durcissement automatiquement sur l'image finale. Pour une image déjà construite ailleurs, `ruche harden` applique le même durcissement sans reconstruire.
- **Sans `Dockerfile`** : `ruche build ./mon-code` détecte le langage (node, python, java, php, go, site statique) et assemble l'image à partir d'un socle Ruche.
- **Java et PHP : oui**, comme toute image OCI. Détails au §6.
- **Débogage** : `ruche debug` rattache un conteneur éphémère qui partage le réseau et la vue des processus de l'instance, mais garde sa propre racine, son propre cgroup et son bac à sable pour tout ce qu'il télécharge. L'application n'est ni modifiée ni redémarrée (§9).
- **Secrets et rootless** : récapitulés au §10, avec une proposition nouvelle (secrets en fichiers plutôt qu'en variables).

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

Validé le 2026-12-21 : Pas de format maison ; une image Ruche = image OCI + profil Ruche + attestations.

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

Validé le 2026-12-21 : Liste des règles. P8 n'est pas exigée pour les images construites depuis un `Dockerfile` quelconque.

---

## 4. Niveaux d'admission par namespace

Politique `images.level` par namespace, héritée comme les autres réglages :

- `compat` : toute image OCI épinglée par empreinte, depuis un registre autorisé (comportement du jalon 1). Les protections d'exécution s'appliquent toujours.
- `durci` : l'image doit passer P1 à P5 et P9 à P10. Sinon refus avec la liste des règles manquées et la commande qui corrige (`ruche harden …`).
- `signé` : `durci` + P6. Défaut proposé pour les namespaces de production.

Validé le 2026-12-21 : Défaut : `durci` pour les nouveaux namespaces, `compat` pour le namespace du banc.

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

Validé le 2026-12-21 : Liste des socles et choix option 1 puis 2.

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

Validé le 2026-12-21 : Registre intégré dans le même jalon que `ruche build`.

---

## 8. Sécurité de la chaîne

- **Signature** : clé Ed25519 par namespace, gérée par le module secrets existant ; format de signature compatible cosign pour que les outils standards puissent vérifier. Dépendance `sigstore` lourde (cf. §8.2.4 de la conception principale) : on préfère écrire la vérification nous-mêmes si le sous-ensemble utile est petit. (à trancher dans le plan du jalon concerné)
- **SBOM** : format SPDX ou CycloneDX, généré en lisant les bases de paquets (apk, dpkg) et les fichiers de verrouillage des langages (`package-lock.json`, `poetry.lock`, `composer.lock`, `pom.xml`).
- **Scan de failles** (P7) : comparer la SBOM à une base publique (OSV). Hors du binaire au début : on documente l'usage d'un outil externe (Trivy, Apache-2.0 ; Grype, Apache-2.0) en CI. Intégration native plus tard.
- **Reconstruction automatique quand un socle est corrigé** : Ruche connaît le socle de chaque image qu'il a construite (provenance). Quand un socle reçoit un correctif, `ruche` signale les services concernés, et en CI on peut reconstruire automatiquement.

---

## 9. Débogage sans impact sur l'application

Demande du propriétaire (2026-12-20) : pouvoir ajouter des outils de débogage sans aucun impact sur l'application ; si on télécharge des outils, que ce soit dans un bac à sable ; ou bien rattacher un conteneur de débogage qui a les mêmes propriétés réseau.

Avec Docker, on a deux mauvaises options : mettre les outils dans l'image (elle grossit et l'attaquant en profite aussi), ou faire `docker exec` puis `apt install` dans le conteneur en marche (on modifie l'application en production). Ruche propose un troisième chemin : **un conteneur de débogage éphémère, rattaché à côté de l'instance, jamais dedans**.

### 9.1 Principe

```
ruche debug web            # ouvre un shell à côté de l'instance du service « web »
ruche debug web --outils ruche/debug-reseau --ttl 20m
```

Le conteneur de débogage :

- **partage** avec l'instance ciblée le namespace réseau (même IP, mêmes ports, mêmes règles de sortie, il voit le même trafic) et le namespace des processus (il voit les processus de l'application avec `ps`, `top`) ;
- **ne partage pas** son système de fichiers : il a sa propre racine, construite depuis une image d'outils (§9.3), avec une couche inscriptible en tmpfs qui disparaît à la fin ;
- voit la racine de l'application **en lecture seule** sous `/cible` (couches de l'image, plus les volumes en lecture seule), pour lire une configuration ou un journal sans pouvoir rien modifier (seuls les fichiers lisibles par tous sont lisibles, car le conteneur n'a pas les uid de l'application ; `/run/secrets` n'y figure jamais, §9.2) ;
- tourne dans **son propre cgroup**, avec ses propres plafonds CPU et mémoire (par défaut 0,25 CPU et 128 Mio, poids CPU minimal). S'il consomme trop, c'est lui qui est tué, jamais l'application : sa mémoire n'est pas comptée dans celle du service ;
- garde toutes les protections d'exécution (seccomp, Landlock, `no_new_privs`, aucune capacité) ;
- a une **durée de vie limitée** (30 min par défaut, `--ttl`), puis il est détruit avec tout ce qu'il contient ;
- est **journalisé dans l'audit** : qui, quelle instance, quelles images d'outils, quelles variables et secrets de débogage, début et fin.

L'application n'est ni redémarrée, ni modifiée, et son image ne change pas.

### 9.2 Garantie : le débogage ne voit jamais les secrets

**Décidé par le propriétaire le 2026-12-21.** Les secrets sont montés dans `/run/secrets`. Le processus de l'application tourne dans un environnement distinct de celui du débogage : même en débogage, on ne peut lire ni l'environnement ni les secrets du conteneur. Le conteneur de débogage peut en revanche apporter ses propres variables et ses propres secrets. Le débogage est moins complet, la sécurité nettement meilleure ; ce choix est assumé.

Il n'y a donc **pas de mode `tracer` ouvert à tous sur une instance en marche** ; la seule exception est le traçage sur clé, fermé par défaut (§9.2.2). Le mode normal a ces protections, toutes exigées ensemble :

| Fuite possible avec un espace de processus partagé | Parade |
|---|---|
| `/proc/<pid>/environ` (variables de l'application) | User namespace et plage d'uid distincts de ceux de l'application : le noyau refuse la lecture (contrôle d'accès de type ptrace) |
| `/proc/<pid>/root`, donc `/run/secrets` et toute la racine | Même contrôle noyau : refusé. `/run/secrets` n'est jamais monté dans `/cible` |
| `/proc/<pid>/mem`, `ptrace`, `strace`, `gdb`, `py-spy` | Refusés par le noyau (autre propriétaire), pas de `CAP_SYS_PTRACE`, `ptrace` et `process_vm_readv` refusés par le seccomp du débogage |
| `/proc/<pid>/cmdline` (lisible par tous, d'ordinaire) | `/proc` du débogage monté par le démon avec `hidepid=invisible` (noyau ≥ 5.8) ; la liste des processus est fournie par le démon (`rps`, §9.3) avec le nom du programme, l'utilisateur, CPU, mémoire, mais **sans les arguments**. En plus, la configuration refuse un secret placé dans `cmd` ou `args` (erreur dédiée) |
| Fichiers de l'application lisibles par tous | `/cible` en lecture seule ; P3 interdit les fichiers inscriptibles par tous ; une règle P11 avertit si un fichier lisible par tous ressemble à un secret |
| Vidages mémoire (core dumps) après un plantage | Désactivés par défaut pour les services (`RLIMIT_CORE = 0`) ; s'ils sont activés, ils sont chiffrés avec la clé du namespace et lisibles seulement avec le droit de lecture des secrets |
| Capture réseau (§9.5) | Par défaut, en-têtes seulement (96 premiers octets de chaque paquet) ; contenu complet seulement avec le droit de lecture des secrets |

**Voir quelles variables existent, sans leur valeur** : `ruche debug env web` affiche, depuis la configuration (pas depuis le processus), les noms des variables et des fichiers de secrets :

```
NODE_ENV        = production                  (valeur en clair de la configuration)
DATABASE_URL    = •••••• secret db-url, version 3, modifié le 2026-12-18
/run/secrets/db = •••••• secret db, version 7, modifié le 2026-12-20
```

Cela répond à la question la plus fréquente en débogage (« la bonne version du secret est-elle déployée ? ») sans rien révéler.

**Apporter son propre environnement** : `ruche debug web --env CLE=valeur --secret db-lecture` donne au conteneur de débogage ses propres variables et ses propres secrets. On peut prévoir dans le namespace des **secrets de débogage** (par exemple un compte de base de données en lecture seule), marqués `usage = "debug"`, que seul le débogage peut recevoir.

### 9.2.1 Analyse critique de cette garantie

Le propriétaire a demandé un avis critique. Les bienfaits sont réels, mais la garantie a des limites qu'il faut connaître.

Ce qu'on gagne :

- **Le droit de déboguer n'est plus le droit de lire les secrets.** C'est le gain principal, surtout pour la cible (petites équipes) : on peut donner `debug` à un développeur ou à un prestataire sans lui donner les mots de passe de production.
- Un poste de débogage compromis, ou un outil téléchargé piégé dans le bac à sable, ne peut pas voler les secrets.
- La règle est simple à expliquer et à auditer : aucun chemin du débogage vers les secrets, sans exception.

Ce qu'on perd :

- **Plus de `strace`, `gdb`, profileur ni `jstack` en direct** sur l'instance de production. Les fuites mémoire, interblocages et lenteurs fines deviennent plus difficiles à diagnostiquer. Compensations proposées :
  - **copie traçable** : `ruche debug web --copie` lance une copie de l'instance (même image, même configuration, sans trafic entrant) avec les **secrets de débogage** à la place des vrais ; là, `strace`, `gdb` et le profileur sont permis, car il n'y a rien à protéger. Limite : on ne reproduit pas toujours un problème qui dépend du trafic réel ;
  - **signaux sur liste blanche** envoyés par le démon : `SIGQUIT` à une JVM imprime l'état des threads dans le journal, sans ptrace ;
  - **observabilité intégrée à l'application** (métriques, traces, profileur continu exposé sur un port interne), à encourager dans les socles ;
  - **plus tard**, un traçage d'appels système fait par le démon (eBPF, crate `aya`, MIT OR Apache-2.0) qui ne remonte que les noms d'appels, les durées et les codes de retour, jamais les contenus. **[RISQUE]** coût de développement élevé ; à étudier séparément.

Ce que la garantie ne couvre pas, et qu'il faut écrire noir sur blanc :

- **Le réseau partagé.** Le débogage peut appeler les ports de l'application sur `localhost`. Si l'application expose elle-même ses variables (Spring Boot `/actuator/env`, `phpinfo()`, page d'administration), le débogage peut les lire par là. Ruche n'y peut rien au niveau du runtime ; la documentation et `ruche image check` signalent les cas connus.
- **Le trafic en clair.** Une application qui parle à sa base sans TLS fait passer des données, parfois des identifiants, en clair dans le réseau partagé. La capture est limitée aux en-têtes (tableau ci-dessus), mais le vrai remède est le chiffrement est-ouest (mTLS, prévu au jalon multi-nœud).
- **Les secrets en variables d'environnement** restent possibles pour les images qui ne savent pas lire de fichier. La garantie vis-à-vis du débogage tient quand même (environnement illisible), mais une variable fuit par d'autres chemins (processus enfants, journaux d'erreur). D'où la recommandation `/run/secrets` par défaut.
- **L'administrateur de la plateforme** (root sur la VM) peut tout lire. La garantie protège des personnes qui déboguent, pas de celles qui administrent la machine.
- **Traçage d'urgence de la production** : il arrivera qu'un problème ne se diagnostique qu'en traçant l'instance réelle. Réponse retenue : traçage avec une clé de 15 minutes délivrée après MFA (§9.2.2).

En résumé : l'option vaut le coût. La perte de `strace` en direct est la seule vraie gêne, et la copie traçable en compense l'essentiel, et le traçage sur clé (§9.2.2) couvre les cas restants.

### 9.2.2 Traçage de l'instance réelle sur clé

**Décidé par le propriétaire le 2026-12-21** : `strace` (et outils voisins) sur l'instance de production n'est possible qu'avec une clé de traçage. Une seule clé suffit (pas de double signature, jugée trop lourde). C'est l'API Ruche qui tient le registre des clés : la personne qui débogue s'authentifie en MFA auprès du coffre de Ruche, qui lui délivre une clé valable 15 minutes. Les droits se transfèrent donc en donnant un droit à une personne, sans faire circuler de clé.

Mise en œuvre proposée :

- **Autorisation au lancement** : le service déclare au déploiement s'il peut être tracé (`trace = "autorise"`, fermé par défaut). Changer ce réglage demande un redéploiement, visible dans l'audit.
- **Droit** : `debug-tracer` sur le namespace, donné à une personne (et retiré) par un admin du namespace. Transférer la capacité de tracer = donner ce droit à quelqu'un d'autre.
- **MFA** : `ruche debug web --tracer` demande un second facteur. Au premier jalon débogage, TOTP (application d'authentification, RFC 6238), secret TOTP rangé dans le coffre de Ruche ; plus tard, le MFA du fournisseur d'identité OIDC (Keycloak, prévu au jalon multi-nœud) ou une clé matérielle (WebAuthn).
- **Clé délivrée** : le coffre émet un **certificat de traçage** signé par une autorité de traçage propre au namespace, au nom de la personne, valable 15 minutes, et limité à **une instance**. Ce n'est pas une clé partagée qu'on fait tourner toutes les 15 minutes, mais une clé neuve par session, qui expire d'elle-même : même effet, et rien à faire tourner. Au jalon multi-nœud, le nœud qui fait tourner l'instance vérifie le certificat seul, sans redemander à l'API.
- **Session** : le conteneur de débogage entre dans le user namespace de l'application, avec `CAP_SYS_PTRACE` limitée à ce user namespace (sans effet sur l'hôte) et un seccomp qui autorise `ptrace`. Une seule session à la fois par instance ; elle s'arrête à l'expiration du certificat (prolongation = nouveau MFA).
- **Coffre verrouillé** (Ruche pas encore déverrouillé par Shamir) : aucun certificat de traçage ne peut être émis.
- **Révocation** : `ruche debug revoke web` ou le retrait du droit `debug-tracer` ferme immédiatement les sessions en cours. Comme les certificats durent 15 minutes, il n'y a pas de liste de révocation à tenir longtemps.
- **Journalisation impossible à effacer (décidé par le propriétaire le 2026-12-21)** : ce qui compte n'est pas l'alerte mais la trace de qui, quoi, comment et quand, sans possibilité de suppression. L'alerte devient facultative.
  - **Qui** : personne (identité Ruche), méthode MFA utilisée, poste d'origine (uid local ou adresse et certificat client), personne qui lui a donné le droit `debug-tracer` et quand.
  - **Quoi** : namespace, service, instance, empreinte de l'image de l'application, secrets du service à ce moment (noms et versions, jamais les valeurs).
  - **Comment** : empreintes des images d'outils, empreinte du certificat de traçage, **commandes lancées** dans la session (lignes saisies, relevées sur le terminal de la session qui passe par le démon, et programmes lancés, relevés par le démon via le cgroup de la session). Jamais leur sortie, qui contient forcément des secrets.
  - **Quand** : demande (y compris les refus et les échecs MFA), émission du certificat, ouverture, chaque commande, fermeture ou expiration, révocation.
  - **Écrit avant d'agir** : l'ouverture de session n'a lieu qu'**après** que l'entrée d'audit est validée dans l'état Raft. Chaque commande est journalisée avant d'être lancée. Si l'audit ne peut pas écrire, la session est refusée ou coupée (on préfère ne pas tracer plutôt que tracer sans trace).
  - **Chaînage** : chaque entrée contient le hachage de la précédente (journal d'audit déjà prévu, conception principale §8.2.6), et pour le traçage le hachage de tête est inscrit dans Raft **à chaque entrée**, pas toutes les 100.
  - **Copie hors de la machine (facultative, décidé par le propriétaire le 2026-12-22)** : Ruche fournit un **service de trace** qui envoie chaque entrée de traçage, avant l'ouverture de la session, vers une destination en écriture seule configurée par namespace : stockage objet avec verrouillage en mode conformité (S3 Object Lock et équivalents, qui interdisent la suppression même au propriétaire du compte pendant la durée de rétention), ou un autre nœud Ruche au jalon multi-nœud. Ce service reste **optionnel**, même en production, parce que Ruche vise les petites infrastructures. Sans destination configurée, le traçage reste possible, mais `ruche check` et chaque ouverture de session indiquent que la trace est « effaçable localement ».
- **Après une session**, Ruche marque les secrets du service comme « exposés » et propose leur rotation (`ruche secret rotate --service web`).

Avis critique :

- **Mieux que la version précédente de cette section** (clés publiques déclarées par service) : plus de clé à copier ou à perdre, transfert par simple changement de droit, durée de vie courte imposée.
- **« Sans possibilité de suppression » n'est vrai qu'avec une copie hors de la VM.** Sur une seule VM, root peut toujours effacer un fichier, y compris le journal Raft. Le chaînage rend l'effacement **détectable** (`ruche audit verify`), pas impossible. Seule la copie en écriture seule hors de la machine, écrite **avant** l'ouverture de la session, rend la trace réellement indélébile. Le propriétaire a choisi de la laisser facultative (petites infrastructures) : c'est assumé, et l'avertissement « effaçable localement » rend la situation visible.
- **Le point de confiance se déplace** vers le coffre et la gestion des droits : un admin de namespace peut se donner `debug-tracer`. C'est acceptable parce que ce don de droit est lui-même dans la trace indélébile, comme tout ce que la personne fait ensuite.
- **Relever les commandes et pas leur sortie** est un compromis : on sait ce qui a été fait, sans recopier dans le journal les secrets qu'on cherche à protéger.
- **Le MFA est la vraie barrière.** Sans lui, un poste de développeur volé suffirait. Le TOTP est simple à livrer ; il résiste moins à l'hameçonnage qu'une clé matérielle, d'où WebAuthn plus tard.
- **Limite inchangée** : le droit de déployer donne déjà, de fait, accès aux secrets (une image peut les imprimer). Le traçage sur clé protège contre les personnes qui déboguent, pas contre celles qui déploient.
- **[RISQUE]** Le module Yama du noyau (`kernel.yama.ptrace_scope`) vaut 1 sur Ubuntu et Debian : tracer un processus non enfant demande alors `CAP_SYS_PTRACE` dans le user namespace de la cible, ce que la session donne. Avec la valeur 2 ou 3, le traçage est impossible ; `ruche check` le signale.
- Dépendances à vérifier au moment du plan : TOTP (`totp-rs` 6.0.0, MIT, vérifié sur crates.io le 2026-12-21), certificats via `rcgen` (déjà utilisé).

### 9.3 Les outils et leur téléchargement

Les outils arrivent sous forme d'**images d'outils** OCI, tirées par le démon, vérifiées par empreinte et soumises aux mêmes règles de registre que les autres images. Rien n'est installé dans l'application.

- Images proposées : `ruche/debug` (shell, `rps` (liste des processus fournie par le démon), `top`, `curl`, `dig`, `nc`, `ss`), `ruche/debug-reseau`, et `ruche/debug-trace` (`strace`, `gdb`, `perf`, `jstack`, `py-spy`), utilisable **seulement sur une copie traçable** (§9.2.1). On peut empiler plusieurs images d'outils avec `--outils`.
- **Télécharger autre chose pendant la session** (`apk add`, `pip install`, un binaire) : les fichiers vont dans la couche tmpfs du conteneur de débogage, donc dans son bac à sable, et disparaissent à la fin. Ils ne touchent jamais la racine de l'application.
- **Le piège du réseau partagé** : si le conteneur de débogage partage le réseau de l'application, lui ouvrir l'accès à un dépôt de paquets l'ouvrirait aussi à l'application. Ruche ne le fait donc pas. Deux solutions :
  - les outils sont tirés par le démon (images d'outils), pas depuis le réseau de l'application ;
  - ou bien on utilise le mode réseau **jumeau** (§9.4), qui a sa propre sortie.

### 9.4 Réseau partagé ou réseau jumeau

- `--net partage` (défaut) : même namespace réseau que l'instance. Utile pour voir exactement ce que voit l'application (`ss`, connexions ouvertes, résolution DNS, accès aux services voisins avec ses droits).
- `--net jumeau` : un namespace réseau neuf, avec une autre adresse sur le même réseau du namespace Ruche, et **les mêmes règles** (mêmes `envol`, mêmes droits d'accès aux autres services). On peut y ajouter une sortie temporaire vers les dépôts de paquets, qui ne concerne que le jumeau. Utile pour tester « est-ce que mon service a le droit de joindre la base ? » sans toucher aux sockets de l'application.

### 9.5 Capture du trafic sans privilège

`tcpdump` dans le conteneur demanderait la capacité `CAP_NET_RAW`, refusée. À la place, `ruche debug web --capture` fait capturer le trafic par le démon, côté hôte, sur l'interface virtuelle de l'instance, et envoie un fichier pcap (lisible avec Wireshark) au poste de l'utilisateur. Aucun privilège n'est donné au conteneur, et l'application ne voit rien. Par défaut, seuls les en-têtes sont capturés (§9.2) ; le contenu chiffré (TLS) reste chiffré dans tous les cas.

### 9.6 Ce qui n'est pas possible

- Modifier l'application en marche depuis le débogage : volontairement impossible (`/cible` est en lecture seule). Pour corriger, on déploie une nouvelle version.
- Lire les secrets ou l'environnement de l'application : volontairement impossible (§9.2). Tracer l'instance réelle : seulement si le service l'autorise au déploiement, avec une clé de 15 minutes délivrée après MFA (§9.2.2).
- Déboguer une instance arrêtée : `ruche debug web --copie` (copie traçable, §9.2.1), avec les secrets de débogage, jamais les vrais.

Décidé le 2026-12-21 : principe, droits et limites par défaut validés par le propriétaire, puis garantie « aucun accès aux secrets » (§9.2). Traçage sur clé (§9.2.2) validé le 2026-12-22.

---

## 10. Secrets et rootless : ce que la proposition garantit

Le propriétaire cite les secrets et le rootless comme ses principales difficultés avec Docker. Récapitulatif, en distinguant ce que le jalon 1 fait déjà et ce que ce document ajoute.

### 10.1 Secrets

Déjà dans le jalon 1 (conception principale, §8.1) : secrets chiffrés au repos par namespace, jamais envoyés à un nœud qui ne fait pas tourner le service, déchiffrés seulement au démarrage du conteneur, valeurs jamais écrites dans l'audit.

Ajouté ici :

- **Jamais de secret dans une image** : la règle P10 détecte les clés, jetons et fichiers `.env` dans les couches et bloque l'admission en niveau `durci`.
- **Secrets de construction** : `RUN --mount=type=secret,id=npm` dans un `Dockerfile` (jeton de dépôt privé, par exemple) est pris en charge par `ruche build`. Le secret est monté en tmpfs le temps de l'étape et n'apparaît dans aucune couche ni dans l'historique de l'image.
- **Secrets en fichiers plutôt qu'en variables (décidé par le propriétaire le 2026-12-21)** : au jalon 1, un secret est passé en variable d'environnement. Une variable fuit facilement : elle est héritée par tous les processus enfants, lisible dans `/proc/<pid>/environ`, et souvent imprimée dans les journaux d'erreur. Proposition : permettre `fichier = "/run/secrets/db"` (tmpfs, lisible seulement par l'utilisateur du conteneur, mode 0400), et c'est le défaut pour les nouvelles configurations. La variable reste possible pour les images qui ne savent lire que l'environnement (beaucoup d'images officielles acceptent déjà `*_FILE`, par exemple `POSTGRES_PASSWORD_FILE`).
- **Débogage** : ne voit jamais les secrets ni l'environnement de l'application ; il affiche les noms des variables avec leurs valeurs masquées et peut apporter ses propres secrets de débogage (§9.2).

### 10.2 Rootless

Déjà dans le jalon 1 : chaque conteneur a son propre user namespace ; root dans le conteneur correspond à un uid sans droit sur l'hôte, avec une plage d'uid différente par namespace Ruche ; setuid retiré à l'extraction ; aucune capacité ; racine en lecture seule.

Ajouté ici :

- **Utilisateur non root aussi dans le conteneur** (règle P1) : deux barrières au lieu d'une. Même si l'application est compromise, l'attaquant n'est pas root dans le conteneur, et même s'il le devenait, il ne serait rien sur l'hôte.
- **Construction sans root et sans démon** : `ruche build` exécute les étapes `RUN` dans un user namespace. Il n'y a pas d'équivalent du socket Docker, qui donne aujourd'hui l'équivalent de root sur l'hôte à quiconque peut l'atteindre.
- **Débogage sans privilège** : le conteneur de débogage n'a aucune capacité, et la capture réseau est faite par le démon (§9.5).
- Reste hors périmètre (conception principale, §8.2.5) : le démon `ruche` lui-même tourne en root, car il crée les ponts réseau, les cgroups et les montages.

---

## 11. Découpage proposé

| Jalon | Contenu |
|---|---|
| Images A | `ruche image check` (profil §3), niveaux d'admission (§4), `ruche harden` sans `--minimal`, SBOM, signature Ed25519 |
| Images B | `ruche build` avec `Dockerfile` (§7.1), registre intégré (§7.5), `ruche deploy` |
| Images C | Socles option 1 (§5.2), `ruche build` sans `Dockerfile` (§7.2) |
| Débogage | `ruche debug` sans accès aux secrets, `ruche debug env`, secrets de débogage, copie traçable, traçage sur clé, images d'outils, réseau partagé et jumeau, capture côté hôte, secrets en fichiers. Indépendant des jalons images : peut passer en premier |
| Images D | Assembleur de socles maison (option 2), `--minimal`, scan intégré |

Chaque jalon a son propre plan détaillé, à valider avant tout code.

---

## 12. Décisions

Toutes validées par le propriétaire (2026-12-21 et 2026-12-22 ; recommandations retenues pour 1 à 8) :

1. Pas de format maison : OCI + profil Ruche + attestations (§2).
2. Règles du profil et niveaux d'admission, défaut `durci`, `compat` pour le banc (§3, §4).
3. Socles : reprendre des images durcies existantes d'abord, assembleur maison ensuite (§5.2).
4. Pas de catalogue publié pour l'instant : des recettes que chacun construit chez soi ; publication une fois la question des sources GPL réglée (§5.2).
5. Construction par défaut hors des nœuds (poste ou CI) ; sur un nœud seulement sur demande, plafonnée (§7.4).
6. Registre intégré livré avec `ruche build` (§7.5).
7. Ordre des jalons : débogage et Images A d'abord (§11).
8. Débogage éphémère : principe, droits et limites par défaut (§9).
9. Secrets en fichiers dans `/run/secrets` par défaut, et le débogage n'a jamais accès à l'environnement ni aux secrets de l'application ; il peut apporter les siens (§9.2, §10.1).
10. Traçage de la production (2026-12-21 et 2026-12-22) : une seule clé, délivrée par le coffre Ruche après MFA, valable 15 minutes, certificat par session limité à une instance, autorisation par service au déploiement, droit `debug-tracer`, TOTP d'abord puis OIDC/WebAuthn, rotation proposée des secrets ; journalisation impossible à effacer de qui, quoi, comment, quand ; alerte facultative ; service de trace hors VM optionnel, même en production (§9.2.2).

## Sources consultées (2026-12-20)

- Docker Hardened Images gratuites et open source : https://www.docker.com/blog/docker-hardened-images-for-every-developer/
- kaniko archivé par Google, repris par Chainguard : https://www.chainguard.dev/unchained/fork-yeah-were-bringing-kaniko-back
- apko / melange (assemblage d'images sans Dockerfile) : https://www.chainguard.dev/docs/open-source/build-tools/apko/getting-started-with-apko
- parse-dockerfile (crates.io, Apache-2.0 OR MIT, 0.1.9) : https://docs.rs/parse-dockerfile
