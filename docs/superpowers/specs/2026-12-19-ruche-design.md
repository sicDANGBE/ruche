# Ruche : document de conception

- Date : 2026-12-19
- Statut : **brouillon, en attente de validation**
- Portée détaillée : jalon 1 (une VM, un site). Les jalons suivants sont décrits au niveau des interfaces seulement.

## Convention de lecture

- Tout ce qui figure dans la section « Décisions prises » du cahier des charges est écrit sans marque.
- Tout le reste porte la marque **[À VALIDER]**, avec la proposition retenue par défaut. Si rien n'est dit, c'est cette proposition qui sera implémentée.
- **[RISQUE]** signale un point technique vérifié qui peut faire dérailler une tâche.
- **[LICENCE ?]** signale un cas de licence douteux.

---

## 1. Ce qu'est Ruche

Ruche est un orchestrateur de conteneurs et de cycle de vie, écrit entièrement en Rust, livré comme **un seul binaire statique `ruche`** (musl). Trois objectifs, dans cet ordre de priorité quand ils entrent en conflit :

1. Sécurité maximale sur du matériel ordinaire (pas de SEV-SNP, TDX ni HSM requis).
2. Très faible consommation au repos.
3. Prise en main simple pour des équipes qui ne connaissent pas le cloud.

**Pour qui (précisé par le propriétaire le 2026-12-19).** Les structures trop petites pour faire tourner leur propre Kubernetes, mais qui ne veulent pas non plus quitter le cloud : elles louent quelques petites VM et veulent y héberger une solution logicielle complète. Ruche doit leur apporter les avantages de Kubernetes par rapport à des VM gérées à la main (déclaratif, autoréparation, mises à jour sans coupure, isolation), et permettre de faire tenir **beaucoup plus de services sur de petites VM** qu'une installation directe sur VM ou qu'un Kubernetes. La densité par Go de RAM est donc un objectif produit, pas seulement le critère du banc.

**[À VALIDER]** Ordre de priorité ci-dessus. Exemple de conflit : seccomp strict coûte un peu de CPU au démarrage des conteneurs ; la sécurité gagne.

### 1.1 Critère de réussite du jalon 1

Les services auto-hébergés du propriétaire tournent sur un seul site, sur une seule VM, avec Ruche, en consommant **au moins 2 fois moins de RAM et de CPU au repos** qu'un k3s à un seul nœud faisant tourner exactement les mêmes services.

**Définition de la mesure (décidée le 2026-12-19 par le propriétaire).** Les services eux-mêmes (n8n, PostgreSQL, l'application web) consomment la même chose sous les deux plateformes. Si l'on compare la consommation *totale* de la VM, le facteur 2 est quasiment inatteignable dès que les services pèsent plus que k3s. Exemple chiffré : k3s ≈ 550 Mo + services ≈ 450 Mo = 1 000 Mo ; Ruche devrait tenir 500 Mo au total, donc 50 Mo pour la plateforme, ce qui est à peine plus que n8n à vide.

Décision : le critère porte sur le **surcoût de la plateforme**, défini comme
`surcoût = consommation totale de la VM − consommation des cgroups des conteneurs de services`,
mesuré au repos avec les services en marche. On exige `surcoût_ruche ≤ surcoût_k3s / 2` pour la RAM et pour le CPU. Le banc publie aussi les totaux bruts et la plateforme seule (sans service), pour que rien ne soit caché.

**[À VALIDER] Services cibles :** n8n + PostgreSQL (volume persistant) + une application web derrière TLS. L'application web par défaut du banc est une page statique servie par un conteneur léger (par exemple `nginx` non privilégié), à remplacer par la vraie application du propriétaire.

**[À VALIDER] Côté k3s :** installation par défaut (Traefik, CoreDNS, local-path, metrics-server inclus), car Ruche fournit les fonctions équivalentes (proxy, DNS, volumes). Une seconde colonne « k3s allégé » (`--disable traefik,metrics-server`) est publiée pour honnêteté.

---

## 2. Approche : tranche verticale, puis épaississement

Un seul binaire `ruche` qui fait tout, en version minimale mais de bout en bout, sur une seule VM. Les protections de sécurité sont actives par défaut dès le départ. Chaque brique est ensuite enrichie. On ne construit pas une couche parfaite avant les autres.

---

## 3. Architecture générale

```
                     ruche (un seul processus, un seul binaire)
 ┌──────────────────────────────────────────────────────────────────────┐
 │  api (HTTP/JSON, socket Unix + mTLS)  ←── cli (`ruche apply`, …)     │
 │        │ écrit                                                       │
 │        ▼                                                             │
 │  state : openraft (1 membre au J1) ── journal + instantanés (redb)   │
 │        │ applique → magasin en mémoire (sert toutes les lectures)    │
 │        ▼                                                             │
 │  bus interne (canaux tokio) ── notifie les abonnés                   │
 │     ├─► réconciliateur / ordonnanceur ─► runtime (maison)            │
 │     ├─► proxy (Pingora + rustls) : entrée publique, ACME, est-ouest  │
 │     ├─► dns (hickory) : un domaine par namespace                     │
 │     ├─► net : ponts, veth, pare-feu nf_tables                        │
 │     └─► audit : journal chaîné par hachage                           │
 │  secrets : clé maître déverrouillée en mémoire, chiffrement enveloppe│
 └──────────────────────────────────────────────────────────────────────┘
```

### 3.1 Workspace Cargo

Un workspace, des crates séparés par responsabilité, compilés en un seul binaire `ruche`.

| Crate | Responsabilité |
|---|---|
| `ruche-core` | Types partagés : noms, identifiants, quantités (CPU, mémoire), erreurs communes. Aucune E/S. |
| `ruche-config` | Lecture des fichiers TOML, diagnostics style compilateur, validation, migration de versions d'API. |
| `ruche-state` | Machine d'état openraft, magasin en mémoire, journal et instantanés redb, bus d'événements. |
| `ruche-secrets` | Clé maître, déverrouillage, chiffrement enveloppe par namespace, magasin de secrets. |
| `ruche-audit` | Journal d'audit chaîné par hachage. |
| `ruche-authz` | Namespaces à trois niveaux, identités, décisions d'autorisation (refus par défaut). |
| `ruche-image` | Tirage d'images OCI, registres autorisés, vérification des signatures, magasin de couches. |
| `ruche-runtime` | Création et arrêt des conteneurs (runtime maison), cgroups v2, durcissement, volumes. |
| `ruche-net` | Ponts, veth, attribution d'adresses, pare-feu nf_tables, plage de ports. |
| `ruche-dns` | Serveur DNS interne hickory. |
| `ruche-proxy` | Reverse proxy Pingora : portes (entrées), envols (sorties), règles socles, ACME. |
| `ruche-reconcile` | Boucles de réconciliation, sondes, mises à jour progressives, isolement des instances avec état. |
| `ruche-api` | Serveur d'API versionné. |
| `ruche-cli` | Commandes en ligne et rendu des erreurs. |
| `ruche` (bin) | Assemblage : `main`, sous-commandes, démarrage ordonné. |

**[À VALIDER]** Découpage ci-dessus (le cahier des charges cite `state, runtime, proxy, dns, secrets, api, cli…`).

### 3.2 Consommation : choix structurants

- Un seul processus et un seul runtime tokio. **[À VALIDER]** 2 threads de travail par défaut (`RUCHE_WORKERS` pour changer), Pingora configuré avec 1 thread par service d'écoute.
- Pas de broker, pas de base externe, pas de sidecar.
- Lectures servies depuis la mémoire ; disque touché seulement pour le journal Raft et les instantanés.
- Aucune interrogation périodique coûteuse : tout est piloté par événements. Les seules minuteries au repos sont les sondes de vie et le renouvellement des certificats. **[À VALIDER]** Période de sonde par défaut 10 s.
- **[À VALIDER]** Allocateur : l'allocateur de musl par défaut (le plus économe en RAM). Le banc mesure aussi `mimalloc` (MIT) ; on garde celui qui gagne sur le critère.

---

## 4. Configuration et API

### 4.1 Format

État déclaratif en TOML : **un fichier par objet**, **deux niveaux d'imbrication au maximum**. Un fichier plus profond est refusé avec un diagnostic.

Exemple de service (n8n) :

```toml
api = "ruche/v1"
kind = "service"
name = "n8n"
namespace = "maison/automatisation"

[image]
ref = "docker.io/n8nio/n8n@sha256:…"

[resources]
cpu = "500m"
memory = "512Mi"

[probe]
http = "/healthz"
port = 5678
interval = "10s"

[env]
DB_POSTGRESDB_HOST = "postgres"
DB_POSTGRESDB_PASSWORD = { secret = "pg-password" }

[volumes.data]
path = "/home/node/.n8n"
size = "1Gi"
```

**[À VALIDER]** Forme exacte des objets. Liste des types d'objet au jalon 1 : `namespace`, `service`, `porte`, `envol`, `secret`, `policy` (règles socles du proxy, admin plateforme uniquement). Un seul objet « service », pas d'empilement Pod / Deployment / ReplicaSet. Un service avec au moins un volume est un « service avec état » : une seule instance active, isolement par jeton (§6.3).

### 4.2 Erreurs

Les erreurs sont précises, avec ligne, colonne, cause et correction proposée, dans le style du compilateur Rust :

```
error[R0104]: champ inconnu `memroy` dans [resources]
  --> services/n8n.toml:11:1
   |
11 | memroy = "512Mi"
   | ^^^^^^ champ inconnu
   |
   = aide : vouliez-vous dire `memory` ?
```

Implémentation : `toml_edit` / `serde_spanned` pour les positions, distance d'édition pour les suggestions. **[À VALIDER]** Codes d'erreur stables `Rxxxx` documentés, messages en français, anglais plus tard.

### 4.3 Versions d'API et migration

Mises à jour d'API : migration riche par défaut. Les fichiers v1 sont convertis automatiquement en v2, les deux versions sont servies en parallèle pendant un délai de grâce, avec des avertissements avant le retrait.

- Chaque objet porte `api = "ruche/vN"`. L'état stocke toujours la version la plus récente ; les conversions sont des fonctions pures `vN → vN+1` testées une par une.
- **[À VALIDER]** Délai de grâce par défaut : deux versions mineures de Ruche ou 180 jours, le plus long des deux. `ruche migrate` réécrit les fichiers sur disque en conservant les commentaires (`toml_edit`).
- Au jalon 1, seule `v1` existe : on livre le champ `api`, le refus clair d'une version inconnue, et le point d'extension des convertisseurs. Pas de v2 factice.

### 4.4 Transport de l'API

**[À VALIDER]** HTTP/1.1 + JSON (hyper), chemins versionnés `/v1/…`, plutôt que gRPC : moins de dépendances et de mémoire, et lisible avec `curl`.

- Local : socket Unix `/run/ruche/api.sock`, mode `0660`, groupe `ruche`. L'appelant est identifié par `SO_PEERCRED` (uid) et associé à une identité Ruche.
- Distant : TLS mutuel avec certificats clients délivrés par l'autorité interne de Ruche (§8.2). Désactivé au jalon 1 sauf demande explicite.
- Abonnement aux changements : `GET /v1/watch?namespace=…` en flux de lignes JSON.

---

## 5. État

- Base d'état écrite par nous, sur le modèle d'etcd mais en évitant ses défauts connus : consensus **openraft** (0.10, MIT OR Apache-2.0).
- L'état vit **en mémoire** et sert toutes les lectures. Il notifie en continu les composants abonnés (ordonnanceur, proxy, DNS) via un bus interne, avec des canaux tokio, dans le même binaire. Aucun broker externe.
- Seuls le **journal Raft** et des **instantanés périodiques** sont écrits sur disque. Ils ne sont relus qu'au redémarrage.
- Le mode « une VM » est un cluster Raft à un seul membre, pas un mode à part : même code, et `ruche join` pour ajouter un nœud.

### 5.1 Défauts d'etcd évités

| Défaut d'etcd | Réponse de Ruche |
|---|---|
| Quota de base (2 à 8 Go) et défragmentation manuelle | Pas de base B-tree persistante de l'état : l'état est en mémoire, le disque ne contient que le journal et l'instantané le plus récent. Compaction automatique du journal après chaque instantané. |
| Historique MVCC qui grossit sans fin | Pas d'historique complet : seulement une révision par objet et un tampon circulaire d'événements pour les abonnés lents. Un abonné trop lent reçoit « resynchronise-toi » et relit l'état. |
| Requêtes « list » qui saturent la mémoire | Les lectures sont locales et ne passent pas par Raft. |
| Sensibilité extrême à la latence disque (fsync) | Écritures groupées : un `fsync` par lot. **[À VALIDER]** Lot ≤ 5 ms. |
| Secrets en clair dans etcd | Les secrets et clés privées sont chiffrés avant d'entrer dans le journal (§8). |

### 5.2 Stockage

**[À VALIDER]** redb (5.x, MIT OR Apache-2.0) pour le journal et les instantanés, plutôt qu'un fichier en ajout seul : transactions, somme de contrôle et reprise après coupure déjà résolues. Chemin : `/var/lib/ruche/state/`.

**[À VALIDER]** Instantané toutes les 10 000 entrées ou toutes les heures. Encodage : `postcard` (MIT OR Apache-2.0), versionné ; les objets eux-mêmes y sont rangés en JSON, pour qu'un champ ajouté avec une valeur par défaut se relise dans un journal écrit par une version antérieure (format 2, 2026-12-20).

### 5.3 Bus

`tokio::sync::broadcast` pour les événements (`ObjectChanged { kind, namespace, name, revision }`) et `tokio::sync::watch` pour les vues dérivées (table des routes, zone DNS). Un abonné ne reçoit que les namespaces qu'il a le droit de voir.

---

## 6. Cycle de vie

- Sondes de vie **obligatoires** : un service sans sonde est refusé à la validation.
- Autoréparation par **boucles de réconciliation** : état voulu (Raft) contre état réel (runtime), action minimale pour converger.
- On ne tue pas une instance tant que son état n'est pas clairement établi.
- Pour les services avec état, un mécanisme d'isolement (jeton que seule l'instance légitime détient) empêche d'avoir deux maîtres.
- Montée en ressources (CPU, RAM, GPU) à chaud, via les cgroups.

### 6.1 Sondes

**[À VALIDER]** Trois types : `http` (code 2xx/3xx), `tcp` (connexion ouverte), `exec` (code de sortie 0, exécuté dans le conteneur). Paramètres : `interval` (10 s), `timeout` (2 s), `failures` (3 échecs consécutifs avant « malade »), `start_period` (60 s de grâce au démarrage).

### 6.2 États d'une instance

`Création → Démarrage → Prête → Malade → Arrêt → Arrêtée`, plus `Inconnue`.

- `Inconnue` : Ruche ne peut pas établir l'état (redémarrage de Ruche, cgroup illisible…). Règle : **aucune action destructive sur une instance `Inconnue`**. Ruche essaie de rétablir l'état (cgroup, pid, sonde) ; il signale l'instance, sans la tuer ni la remplacer, jusqu'à ce que l'état soit établi.
- `Malade` sans état : redémarrage avec temporisation exponentielle (1 s, 2 s, 4 s… plafond 5 min). **[À VALIDER]** valeurs.

### 6.3 Isolement des services avec état

- Chaque volume a un **jeton d'isolement** : un compteur d'époque stocké dans l'état Raft.
- Pour démarrer une instance qui monte le volume, le réconciliateur incrémente l'époque via Raft, puis écrit l'époque dans un fichier verrou du volume avant le montage. L'instance précédente doit être **constatée arrêtée** (cgroup vide) avant l'incrément.
- Au jalon 1 (un seul nœud), la vérification « cgroup vide » suffit. En multi-nœuds, le nœud qui perd le contact avec le quorum arrête ses instances avec état quand son bail expire, et le volume refuse toute écriture d'une époque plus ancienne. **[À VALIDER]** Interface prête dès le jalon 1, mécanisme multi-nœud plus tard.

### 6.4 Mises à jour des applications

Ancienne et nouvelle version tournent ensemble jusqu'à ce que la nouvelle passe ses sondes de vie, puis l'ancienne est retirée après le délai.

- Services sans état : la nouvelle instance démarre, passe ses sondes, le proxy et le DNS basculent, l'ancienne est retirée après le délai de grâce. **[À VALIDER]** Délai 30 s.
- Services avec état : deux instances ne peuvent pas partager le volume. **[À VALIDER]** Stratégie « remplacer » : arrêt propre de l'ancienne (SIGTERM, 30 s, puis SIGKILL), constat d'arrêt, incrément du jeton, démarrage de la nouvelle. Si la nouvelle échoue ses sondes, retour automatique à l'ancienne image.

### 6.5 Ressources à chaud

Changement de `cpu` ou `memory` d'un service : écriture directe de `cpu.max` et `memory.max` dans le cgroup, sans redémarrage. Une baisse de mémoire sous l'usage courant est refusée avec un message (pas de mise à mort par l'OOM killer à cause d'un `apply`). GPU : interface `DeviceRequest` conçue, non implémentée (hors jalon 1).

---

## 7. Runtime

Runtime maison, avec cgroups v2. GPU via CDI (NVIDIA, AMD, Intel) : hors jalon 1, seule l'interface est conçue.

- **Décidé par le propriétaire le 2026-12-19 :** pas de youki/libcontainer. Sa version 0.8 impose `pathrs` (MPL-2.0 OR LGPL-3.0), un copyleft refusé. Ruche écrit son propre runtime : namespaces (user, mnt, pid, uts, ipc, cgroup, net), `pivot_root`, capacités, `no_new_privs`, seccomp (seccompiler) et Landlock, sans dépendance C.
- Lancement : le démon relance `ruche __run <instance> <cgroup>`, un processus à un seul fil (donc `fork` sûr), qui place l'instance dans son cgroup, pose la plage d'uid, prépare les montages puis se termine. Le pid 1 du conteneur est l'init de Ruche : il relaie les signaux, ramasse les zombies et écrit le code de sortie dans le dossier de l'instance. Aucun processus résident côté hôte par conteneur (pas de shim).
- Seccomp : liste de refus (EPERM) sur le trousseau du noyau, BPF, modules, montages, création de namespaces, traçage, horloge ; `clone3` répond ENOSYS pour que les drapeaux de `clone` soient filtrés.
- Racine : overlay en lecture seule des couches de l'image, chacune montée « idmappée » (`mount_setattr`) pour que l'uid 0 de l'image soit le début de la plage de l'instance sur l'hôte, sans copie ; une couche squelette par instance fournit les points de montage. Noyau ≥ 5.19 requis pour l'overlay sur couches idmappées (vérifié par `ruche check`).
- Images : formats OCI, client registre maison sur hyper + rustls (ring), sans OpenSSL. Couches décompressées une fois dans un magasin adressé par contenu (`/var/lib/ruche/images/`), système de fichiers racine en overlay **en lecture seule**, `tmpfs` pour `/tmp` et `/run`. Une image qui écrit ailleurs (cache de nginx, par exemple) déclare ses dossiers éphémères dans le service : `tmpfs = ["/var/cache/nginx"]` (64 Mio chacun, comptés dans sa mémoire ; chemin absolu sans `..`, sinon R0212). Un volume neuf reprend le propriétaire et le mode du dossier de l'image à ce chemin (comme Docker ; postgres attend 1777), sinon l'utilisateur de l'image. Le journal de sortie appartient à l'utilisateur du conteneur, pour qu'une image puisse rouvrir `/dev/stdout`. (Ajouté le 2026-12-20, banc T21.)

---

## 8. Sécurité

Objectif : le maximum possible sur une VM ordinaire, sans matériel spécial de type SEV-SNP ou TDX.

### 8.1 Décisions prises

- Un nœud compromis ne voit que ses propres charges : les secrets des autres namespaces ne sont jamais envoyés sur ce nœud.
- Le disque est chiffré, et un nœud peut être exclu du cluster en une commande.
- Secrets gérés en interne, chiffrés au repos.

Mise en œuvre au jalon 1 :
- **Disque chiffré** : chiffrement du disque de la VM (LUKS) à la charge de l'installation du système ; `ruche check` vérifie que `/var/lib/ruche` est sur un périphérique chiffré et **[À VALIDER]** refuse de démarrer sinon (contournable par `--allow-unencrypted-disk`, journalisé dans l'audit).
- **Exclusion d'un nœud** : `ruche node evict <nœud>` retire le membre Raft, révoque ses certificats et fait tourner les clés de namespace qu'il détenait. Au jalon 1 (un seul nœud) la commande existe mais n'a pas d'effet utile ; elle sera testée au jalon multi-nœud.
- **Secrets** : chiffrement enveloppe. Une clé de données par namespace (XChaCha20-Poly1305), elle-même chiffrée par la clé maître. Les secrets entrent dans le journal Raft déjà chiffrés. Le magasin en mémoire garde les secrets chiffrés ; ils ne sont déchiffrés qu'au moment de les injecter dans un conteneur, et les tampons sont effacés (`zeroize`).

### 8.2 Propositions à valider

1. **[À VALIDER] Racine de confiance des secrets.** TPM (physique ou virtuel) si disponible. Sinon, déverrouillage manuel au démarrage par secret partagé (Shamir, 2 personnes sur 3). Jamais la clé maître en clair sur le disque.
   - Jalon 1 proposé : Shamir 2 sur 3 (`vsss-rs`, Apache-2.0 OR MIT) livré en premier ; `ruche init` affiche trois parts une seule fois, `ruche unlock` en demande deux, `ruche rekey` remplace la clé et ses parts. TPM via `tss-esapi` (Apache-2.0) en tâche optionnelle, car il dépend de la bibliothèque C `tpm2-tss` (BSD-2-Clause, permissive mais difficile à lier statiquement avec musl).
   - Tant que Ruche est verrouillé, il démarre l'état, le proxy et les services sans secret, et met en attente ceux qui en ont besoin.
2. **[À VALIDER] Identités.** OIDC (Keycloak) pour les humains. Certificats courts renouvelés automatiquement pour les nœuds et les services (identité de type SPIFFE : `spiffe://<cluster>/ns/<namespace>/svc/<service>`). Un compte de secours scellé et journalisé.
   - Jalon 1 proposé : autorité interne (`rcgen`), certificats de nœud et de service de 24 h renouvelés à mi-vie ; humains identifiés localement par uid via le socket ; compte de secours = groupe `ruche-admin`, chaque usage audité. OIDC repoussé au jalon multi-nœud.
3. **[À VALIDER] Droits par niveau de namespace.** Tout est refusé par défaut. La matrice de droits et ce qui s'hérite restent à définir. Proposition minimale au §9.2.
4. **[À VALIDER] Images.** Uniquement des images signées, une liste de registres autorisés par namespace, un petit registre intégré pour les environnements fermés.
   - Jalon 1 proposé : liste de registres autorisés et **référence par empreinte (`@sha256:`) obligatoire** dès la première tâche image ; vérification de signature cosign (crate `sigstore`, Apache-2.0) dans une tâche à part, car elle ajoute beaucoup de dépendances et les images officielles de n8n et PostgreSQL ne sont pas toutes signées cosign. Option : politique `signature = "required" | "warn"` par namespace, `required` par défaut, `warn` pour le banc. Registre intégré : hors jalon 1.
5. **[À VALIDER] Isolation des conteneurs, non désactivable par un projet** : rootless + user namespaces, seccomp strict, Landlock, système de fichiers racine en lecture seule, `no_new_privs`.
   - Interprétation proposée de « rootless » : le démon `ruche` tourne en root (il doit créer ponts, cgroups et montages), mais **chaque conteneur tourne dans son propre user namespace**, root dans le conteneur = uid non privilégié sur l'hôte, une plage de 65 536 uid distincte par namespace Ruche. Faire tourner le démon lui-même sans root est hors jalon 1.
   - Toutes les capacités Linux retirées sauf une liste blanche minimale ; profil seccomp par défaut dérivé de celui de Docker, resserré ; Landlock limité au rootfs et aux volumes déclarés (si le noyau le supporte, sinon avertissement).
6. **[À VALIDER] Journal d'audit infalsifiable, chaîné par hachage.** Chaque entrée contient le hachage BLAKE3 de la précédente ; `ruche audit verify` détecte toute modification. Le hachage de tête est inscrit dans l'état Raft toutes les 100 entrées pour qu'une troncature soit détectée. Le journal contient : qui, quoi, quand, résultat ; jamais de valeur de secret.
7. **[À VALIDER] Stockage.** Volumes locaux chiffrés par namespace dans le jalon 1, réplication plus tard.
   - Proposition : **fscrypt** (chiffrement natif ext4/f2fs, appels noyau directs, pas de bibliothèque C), une clé par namespace dérivée de la clé du namespace. **[RISQUE]** exige ext4 ou f2fs avec l'option `encrypt`. `ruche check` le vérifie. Repli si absent : fichier image + dm-crypt ; la crate `devicemapper` est sous **MPL-2.0** **[LICENCE ?]** (copyleft faible, au niveau fichier) ; on préférerait écrire les quelques appels ioctl nous-mêmes.
8. **[À VALIDER] Architectures** : x86_64 et arm64 (cibles `x86_64-unknown-linux-musl` et `aarch64-unknown-linux-musl`).
9. **[À VALIDER] Mise à jour de Ruche lui-même** : binaire signé (Ed25519), nœud par nœud. Hors jalon 1 sauf la vérification de signature de `ruche upgrade` sur un nœud.

### 8.3 Code `unsafe`

`#![forbid(unsafe_code)]` dans tous les crates sauf `ruche-runtime` et `ruche-net`, où il est `#![deny(unsafe_code)]` avec `#[allow]` local et un commentaire `// SAFETY:` obligatoire (ioctl fscrypt, `prctl`, netlink brut).

---

## 9. Namespaces

Trois niveaux avec héritage : admin plateforme, admin projet, projet. Isolation stricte entre namespaces, tout est refusé par défaut. Exemple de référence : un RabbitMQ au niveau admin projet, consommé par les projets avec un vhost par projet.

### 9.1 Nommage

- Niveau 1 : `plateforme` (unique, créé par `ruche init`).
- Niveau 2 (admin projet) : `equipe` → nom complet `equipe`.
- Niveau 3 (projet) : `equipe/projet`.
- **[À VALIDER]** Noms : `[a-z0-9-]`, 1 à 32 caractères ; domaine DNS interne `<service>.<projet>.<equipe>.ruche.internal`.

### 9.2 Matrice minimale proposée **[À VALIDER]**

| Action | Admin plateforme | Admin projet (sur son niveau 2 et ses projets) | Membre de projet (sur son projet) |
|---|---|---|---|
| Créer un namespace de niveau 2 | oui | non | non |
| Créer un projet | oui | oui (sous son niveau 2) | non |
| `policy` (règles socles) | oui | non | non |
| `service`, `porte`, `envol`, `secret` | oui | oui | oui (`porte` et `envol` dans les limites héritées) |
| Lire les secrets (valeurs) | non (jamais via l'API) | non | non |
| Exporter un service vers les projets enfants | oui | oui | non |

- Ce qui s'hérite : les règles socles (TLS minimum, en-têtes, limites de débit, domaines attribués), la liste des registres autorisés (un enfant peut la restreindre, jamais l'élargir), les quotas.
- Trafic : un projet ne joint que ses propres services, plus les services **explicitement exportés** par son parent (`export = true` sur le service de niveau 2). Rien d'autre.
- RabbitMQ (exemple de référence) : service de niveau 2 exporté ; chaque projet consommateur déclare `[uses.rabbitmq]`, et Ruche fournit un secret par projet (identifiants du vhost). La création automatique des vhosts est hors jalon 1 ; au jalon 1, seul le chemin réseau et l'export sont livrés.

---

## 10. Réseau

### 10.1 Décisions prises

- Une plage de **300 ports** réservée au cluster par construction. Certains nœuds sont autorisés à sortir sur Internet, d'autres non.
- DNS interne avec hickory-dns, par namespace. Maillage WireGuard entre sites (hors jalon 1).
- Reverse proxy maison sur Pingora (Apache 2.0), entrée publique et proxy de nœud (mTLS est-ouest, suivi du trafic), sans sidecar par conteneur.
- Règles socles fixées par l'admin plateforme ; routes déclarées par les projets en TOML ; Ruche valide chaque route contre le socle et l'héritage, puis la pousse au proxy.
- **Décision du 2026-12-19 : pas de NodePort.** Tout trafic qui entre dans le cluster passe par un objet `porte`, tout trafic qui en sort par un objet `envol`, et les deux passent par le proxy. Aucun port de l'hôte n'est jamais relié directement à un conteneur.
- ACME géré par Ruche : certificats stockés chiffrés dans l'état et distribués au proxy.

### 10.2 Plage de ports **[À VALIDER]**

`30000–30299`, configurable à l'installation, jamais utilisée par autre chose :
- `30000` API distante (mTLS), `30001` Raft, `30002` proxy est-ouest, `30003` WireGuard (plus tard), `30004–30009` réservés ;
- `30010–30299` : ports d'écoute du proxy pour les portes `tls` sur port dédié (broker, base de données), toujours chiffrées. Ce n'est pas un NodePort : le port est tenu par le proxy, qui termine TLS et applique le socle (sources autorisées, limites, journal) avant de relayer.
- Le port 443 est pris par le proxy d'entrée en plus de la plage ; le 80 seulement si une entrée l'autorise.
- La plage est hors de la plage éphémère de Linux (32768–60999) et Ruche l'inscrit dans `net.ipv4.ip_local_reserved_ports` ; `ruche init` refuse si un processus y écoute déjà.
- Pare-feu : refus par défaut sur toute la plage ; un port n'est ouvert que s'il est attribué, et seulement aux sources autorisées (Raft : membres du cluster ; API : réseaux d'administration). Tout le trafic de la plage est en mTLS ; en multi-sites, seul 30003/UDP (WireGuard) est exposé, le reste passe dans le tunnel. Un projet n'expose un port que dans le quota accordé par l'admin plateforme ; chaque ouverture est auditée.
- Au jalon 1 (une VM) : seul 443 est ouvert par défaut (80 sur demande explicite d'une entrée), l'API passe par le socket Unix, la plage reste fermée tant qu'aucune porte `tls` n'existe.

### 10.3 Réseau des conteneurs au jalon 1 **[À VALIDER]**

- Un pont Linux par projet (`rb-<hachage>`), un sous-réseau `/24` par projet pris dans `10.88.0.0/16`, un veth par instance (`rtnetlink`, MIT).
- **Pas de routage entre ponts** et sortie Internet **interdite par défaut**. La sortie passe par le proxy, selon les objets `envol` (§10.6), ce qui donne à la fois le contrôle « ce nœud peut sortir ou pas » et le suivi du trafic. n8n reçoit `HTTPS_PROXY`.
- Pare-feu : règles nf_tables par pont (refus par défaut en entrée de l'hôte depuis les conteneurs, sauf DNS et proxy ; depuis l'hôte, seul le compte du démon ouvre une connexion vers un conteneur). **[RISQUE] [LICENCE ?]** Les crates Rust de nf_tables reposent sur `libnftnl` (C, **GPL-2.0**) ou sont elles-mêmes sous GPL (`rustables`, GPL-3.0). Proposition : écrire un petit encodeur netlink nf_tables dans `ruche-net` (une douzaine de messages) au-dessus de `netlink-packet-core` / `netlink-sys` (MIT).

### 10.4 DNS

Serveur minimal maison sur hickory-proto (0.26, MIT OR Apache-2.0) pour l'encodage des messages, sans hickory-server (moins de mémoire, une seule zone par projet), à l'écoute sur l'adresse de passerelle de chaque pont. Chaque projet ne résout que ses services et les services exportés de son parent ; le reste est transmis à un résolveur amont **seulement** pour les domaines listés dans une `envol` du namespace. Zone reconstruite à partir du bus à chaque changement.

### 10.5 Proxy

- Pingora 0.9 (Apache-2.0) comme moteur HTTP, **sans** son support TLS. **Essai fait le 2026-12-19** : la couche TLS de Pingora (`pingora-rustls`, marquée « experimental ») fixe les versions TLS 1.2 + 1.3 et ne permet qu'un seul protocole ALPN, ce qui empêche à la fois un socle « TLS 1.3 seulement » et le défi ACME TLS-ALPN-01 (`acme-tls/1` à côté de `http/1.1`). **Choix retenu** : Ruche termine TLS lui-même avec tokio-rustls (fournisseur `ring`), puis confie le flux déchiffré à Pingora par sa boucle d'acceptation personnalisée (`http_proxy` + `process_new`, cas prévu et documenté par Pingora). Conséquences : versions TLS, ALPN, choix du certificat par SNI et mTLS sont entièrement maîtrisés ; aucune dépendance à la partie « experimental » ; ni OpenSSL ni aws-lc-rs dans l'arbre.
- Fournisseur cryptographique `ring` (Apache-2.0 AND ISC) plutôt que `aws-lc-rs` (licence incluant OpenSSL) : compilation musl simple, pas de CMake.
- Les ports TLS dédiés (relais TCP) n'utilisent pas Pingora : TLS terminé par tokio-rustls, sources filtrées, relais `copy_bidirectional`.
- Socle (`policy`) : TLS 1.2 minimum (**[À VALIDER]** 1.3 seulement ?), HSTS, en-têtes de sécurité (`nosniff`, `SAMEORIGIN`, `Referrer-Policy`), limite de débit par IP (429), liste des domaines attribués à chaque namespace.
- Sortie : `CONNECT` seulement (port 3128 sur la passerelle de chaque pont) ; les adresses internes (privées, locales, lien local, CGNAT, métadonnées cloud) sont refusées même si un envol les nomme, pour que le proxy de sortie ne serve pas à entrer dans le réseau interne.
- Mémoire mesurée au repos (essai `examples/idle`, runtime monothread, 100 requêtes HTTPS servies) : **6,8 Mo de RSS**.
- Les règles d'entrée et de sortie sont décrites au §10.6.
- Est-ouest mTLS entre nœuds : hors jalon 1 (un seul nœud), port réservé.

### 10.6 Portes et envols (entrées et sorties)

Décision du 2026-12-19 : on reprend le principe ingress / egress de Kubernetes, en français, et sans NodePort. Les objets s'appellent `porte` (ce qui entre) et `envol` (ce qui sort), au choix du propriétaire.

**Règles d'exposition (décidées le 2026-12-19)** : on limite strictement ce qui peut entrer.

1. **443** : tout ce qui arrive par un nom DNS passe par 443, en TLS, trié par nom d'hôte (SNI) puis par chemin. C'est le seul port ouvert par défaut.
2. **80** : fermé par défaut. Il n'est ouvert que pour une entrée qui l'autorise explicitement (`http = "redirection"` ou `http = "clair"`). Conséquence : les certificats ACME sont obtenus par le défi **TLS-ALPN-01** sur 443, pas par HTTP-01 (§10.7).
3. **Ports spécifiques** (broker, base de données…) : possibles, mais **toujours en TLS**. Le proxy écoute sur un port attribué dans `30010–30299`, termine TLS avec un certificat du domaine du namespace, et relaie en clair à l'intérieur du réseau du projet. Option `certificat_client = "requis"` pour exiger un certificat client (mTLS). Aucun port n'est jamais exposé en clair, et aucun n'est relié directement à un conteneur.

**`porte`** (nom choisi par le propriétaire le 2026-12-19) : comment le trafic extérieur atteint un service. **[À VALIDER]** Forme proposée :

```toml
api = "ruche/v1"
kind = "porte"
name = "n8n-public"
namespace = "maison/automatisation"

[ecoute]
type = "https"            # "https" (défaut, port 443) ou "tls" (port dédié)
hote = "n8n.example.org"
chemin = "/"              # https seulement
http = "refuse"           # "refuse" (défaut), "redirection" vers https, ou "clair"

[vers]
service = "n8n"
port = 5678
```

Exemple de port dédié pour un PostgreSQL joignable de l'extérieur :

```toml
[ecoute]
type = "tls"
hote = "pg.example.org"   # nom du certificat présenté
sources = ["203.0.113.0/24"]
certificat_client = "requis"
```

- `https` : 443, tri par hôte et chemin, certificat ACME.
- `tls` : port attribué dans `30010–30299` (affiché par `ruche get`), TLS terminé par le proxy, relais TCP. `sources` facultatif ; sans lui, seules les sources du socle sont admises. Quota de ports par namespace fixé par l'admin plateforme.
- Refusée si l'hôte n'est pas dans les domaines attribués au namespace, si elle contredit le socle, si le service n'existe pas, ou si le quota de ports est atteint.

**`envol`** : ce qu'un namespace a le droit de joindre à l'extérieur. Rien ne sort sans objet `envol`.

```toml
api = "ruche/v1"
kind = "envol"
name = "api-externes"
namespace = "maison/automatisation"

[vers]
domaines = ["api.openai.com", "*.googleapis.com"]
ports = [443]
```

- Appliquée par le proxy de sortie (HTTP CONNECT, et relais TCP pour les ports non HTTP). Un enfant ne peut jamais élargir ce que son parent autorise ; l'admin plateforme peut interdire toute sortie à un nœud.
- Le DNS externe n'est résolu que pour les domaines listés dans une `envol`.
- Chaque connexion de sortie est comptée par namespace et par domaine (suivi du trafic).

### 10.7 ACME

`instant-acme` (Apache-2.0), défi **TLS-ALPN-01** servi par le proxy sur 443 (le port 80 restant fermé par défaut) ; certificat de défi produit par `rcgen` avec l'extension `acmeIdentifier`. **Vérifié le 2026-12-19 contre Pebble** : comme Ruche termine TLS lui-même (§10.5), le résolveur rustls choisit le certificat de défi quand le client propose l'ALPN `acme-tls/1`, et l'émission aboutit. Le repli HTTP-01 n'est pas nécessaire. Limite de Pebble : il ignore le nom commun (CN) de la demande de certificat, alors que Let's Encrypt le compte parmi les noms demandés ; la demande part donc avec un sujet vide (corrigé le 2026-12-27, test sans Pebble). Clé de compte et certificats scellés avec la clé du namespace plateforme dans l'état ; le stockage ne voit jamais de clé en clair. Renouvellement à 30 jours de l'expiration ; en cas d'échec, l'ancien certificat reste servi. **Vérifié de bout en bout le 2026-12-20** (VM, sous systemd) : une `porte` appliquée déclenche la demande, Pebble valide le défi sur le port 443 de Ruche, le service répond en HTTPS avec HSTS, le port 80 reste fermé ; après `systemctl restart` et `ruche unlock`, le certificat est relu dans l'état sans nouvelle demande et le conteneur garde son pid. Échec de demande : nouvel essai après 1 min, doublé jusqu'à 6 h. Conséquence à connaître : tant que Ruche est verrouillé (après un redémarrage, avant `ruche unlock`), les certificats ne sont pas déchiffrables et HTTPS ne répond pas (le TPM, tâche conditionnelle, lèverait cette limite). **[À VALIDER]** Let's Encrypt par défaut, environnement de test (staging) pour le banc.

---

## 11. Installation et commandes

```
ruche check                 # prérequis noyau, cgroups v2, userns, disque chiffré, fscrypt
ruche init                  # crée le cluster à 1 membre, la clé maître, affiche 3 parts
ruche server                # démarre le démon (unité systemd fournie)
ruche unlock                # fournit 2 parts sur 3
ruche apply -f <fichier|dossier>
ruche get|delete <type> [nom] [-n namespace]
ruche status                # état des services et des instances, raison d'une attente
ruche logs [-f] [-l N] [--niveau erreur|avertissement|info|detail] [--depuis 2h]   # journal de Ruche
ruche logs <service> -n <namespace> [-f] [-l N] [-p]   # -p : dernière instance retirée
ruche restart <service> -n <namespace>
ruche completion <bash|zsh|fish>
ruche help [commande]
ruche audit verify
ruche join <adresse>        # hors jalon 1 : interface présente, renvoie « pas encore disponible »
```

Prérequis noyau : cgroups v2 et namespaces utilisateur. Version minimale de noyau **5.19** (overlay sur couches idmappées, `cgroup.kill`, Landlock ≥ 5.13, cgroups v2 complet). Relevée de 5.15 à 5.19 le 2026-12-19 avec le runtime maison : Debian 12, Ubuntu 24.04 et Ubuntu 22.04 avec noyau HWE conviennent ; RHEL 9 (5.14) non. Un noyau trop ancien est refusé dès l'installation avec un message clair :

```
error[R0001]: noyau 5.4.0 trop ancien
  = Ruche a besoin d'un noyau 5.19 ou plus récent (cgroups v2, user namespaces, Landlock).
  = aide : Debian 12, Ubuntu 22.04 et RHEL 9 conviennent.
```

---

## 12. Banc de mesure (`bench/`)

Livre un banc reproductible : RAM et CPU au repos de la plateforme seule, puis avec les services, et temps de démarrage. Le même protocole s'applique à k3s et à Ruche.

**[À VALIDER]** Protocole :
- VM neuve identique pour chaque passage : Debian 13, 2 vCPU, 4 Go, disque chiffré, créée par un fichier cloud-init fourni. Le banc ne tourne jamais sur une machine partagée.
- Trois phases, chacune répétée 5 fois, médiane et écart publiés :
  1. **Plateforme seule** : démarrage, 5 min de stabilisation, 10 min de mesure.
  2. **Avec services** : n8n + PostgreSQL + application web déployés à partir des mêmes images (même empreinte), 5 min de stabilisation, 10 min de mesure.
  3. **Temps de démarrage** : de la commande de démarrage de la plateforme jusqu'à ce que les trois services répondent à leur sonde (et que la route TLS réponde).
- Mesures : RAM = `memory.current` des cgroups (racine et par service) + `MemAvailable` de `/proc/meminfo` ; CPU = delta de `cpu.stat usage_usec` sur la fenêtre, ramené en millicœurs. Échantillon toutes les 5 s.
- Sortie : un fichier CSV brut + un résumé Markdown comparatif avec le verdict du critère.
- Outillage : scripts POSIX `sh` + un petit outil de mesure Rust (`bench/measure`, hors du binaire `ruche`) qui lit les cgroups.

---

## 13. Hors jalon 1

Multi-sites, témoin, réplication du stockage, GPU (concevoir les interfaces sans les implémenter), interface web, tâches planifiées. Aussi repoussés par proposition : OIDC, registre intégré, mTLS est-ouest, WireGuard, création automatique des vhosts RabbitMQ, démon sans root.

**[À VALIDER]** Plusieurs nœuds sur un même site (sans WireGuard) : hors jalon 1 aussi.

Témoin léger (nombre pair de nœuds) : openraft permet des membres « apprenants » mais pas un votant sans données ; un témoin demanderait un membre votant qui garde le journal sans faire tourner de charge. Faisable, non bloquant, étudié au jalon multi-nœud.

---

## 14. Contraintes de travail

- Workspace Cargo avec des crates séparés par responsabilité, compilés en un seul binaire.
- `cargo clippy -- -D warnings`, `cargo deny` (licences et vulnérabilités), et aucun `unsafe` sans justification commentée.
- Licences des dépendances : uniquement des licences permissives. Pas d'AGPL.
- Ne jamais dire qu'une tâche est terminée sans avoir lancé les tests et montré leur sortie.

**[À VALIDER]** Licences autorisées dans `deny.toml` : MIT, Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, CC0-1.0, Unicode-3.0, MPL-2.0 **refusée** par défaut (voir §8.2.7).

### 14.1 Vérification des licences (faite le 2026-12-19 sur crates.io)

| Crate | Version | Licence | Avis |
|---|---|---|---|
| pingora, pingora-rustls, pingora-proxy | 0.9.1 | Apache-2.0 | OK |
| openraft | 0.10.2 | MIT OR Apache-2.0 | OK |
| libcontainer | 0.8.0 | Apache-2.0, mais impose pathrs (MPL-2.0 OR LGPL-3.0) | **Refusé par le propriétaire**, runtime maison |
| hickory-server / resolver | 0.26.4 | MIT OR Apache-2.0 | OK |
| redb | 5.0.1 | MIT OR Apache-2.0 | OK |
| rustls | 0.23.49 | Apache-2.0 OR ISC OR MIT | OK |
| ring | 0.17.14 | Apache-2.0 AND ISC | OK |
| instant-acme | 0.8.6 | Apache-2.0 | OK |
| rcgen | 0.14.12 | MIT OR Apache-2.0 | OK |
| oci-client | 0.20.0 | Apache-2.0 | OK |
| sigstore | 0.16.0 | Apache-2.0 | OK, arbre de dépendances lourd |
| vsss-rs | 6.0.1 | Apache-2.0 OR MIT | OK |
| tss-esapi | 7.7.0 | Apache-2.0 | OK, dépend de tpm2-tss (C, BSD-2) |
| seccompiler | 0.5.0 | Apache-2.0 OR BSD-3-Clause | OK |
| landlock | 0.4.8 | MIT OR Apache-2.0 | OK |
| rtnetlink | 0.24.0 | MIT | OK |
| boringtun (plus tard) | 0.7.1 | BSD-3-Clause | OK |
| defguard_wireguard_rs (plus tard) | 0.12.7 | Apache-2.0 | OK |
| **libseccomp** (bibliothèque C) | — | **LGPL-2.1** | **Douteux** en liaison statique : à éviter (seccompiler) |
| **nftnl** → libnftnl (C) | — | **GPL-2.0** | **Refusé** : encodeur netlink maison |
| **rustables** | 0.9.0 | **GPL-3.0** | **Refusé** |
| **wireguard-control** | 2.0.0 | **LGPL-2.1** | **Refusé** : utiliser defguard_wireguard_rs |
| **devicemapper** | — | **MPL-2.0** | **Douteux** : seulement si fscrypt est impossible |

---

## 15. Risques principaux

| Risque | Effet | Parade |
|---|---|---|
| Critère « 2× » mesuré sur le total de la VM | Objectif impossible malgré une plateforme légère | Résolu : critère sur le surcoût (§1.1) |
| Pingora + rustls « expérimental » | Fonction manquante (SNI, mTLS) | Essai dès la tâche proxy, signalement immédiat |
| `fork` dans un processus multithread | Blocages aléatoires | Aide de lancement `__run` relancée, à un seul fil (§7) |
| libseccomp LGPL | Licence | seccompiler, essai dès la tâche runtime |
| nf_tables sans bibliothèque GPL | Charge de travail | Encodeur minimal, tests sur netns |
| fscrypt indisponible sur le système de fichiers | Volumes non chiffrés | `ruche check` refuse ; repli dm-crypt à décider |
| Pingora consomme plus que prévu | Critère RAM | Mesure dès la tranche verticale ; réglage threads et pools |
| Images n8n / PostgreSQL non signées cosign | Banc bloqué | Politique `warn` par namespace pour le banc |
