# Ruche : stockage, sauvegarde et reprise (conception)

- Date : 2026-12-27, réécrite le soir même
- Statut : **validé par romeo le 2026-12-27**, rien n'est codé. Plan :
  `docs/superpowers/plans/2026-12-27-ruche-sauvegarde.md`
- Demandé par romeo (2026-12-27, 22:09) : la sauvegarde est **portée par Ruche** ; services stateless et
  stateful ; un service de sauvegarde qui gère **seul** les copies, avec un disque de travail, un disque
  de sauvegarde et la liste des dossiers à garder pour une reprise rapide ; trois types de stockage (VM,
  NFS, S3), avec leur latence affichée

Les sorties sont des maquettes, leurs chiffres sont inventés. *(proposé)* marque un choix que romeo n'a
pas encore vu. Les essais faits sont au §9.

## 1. En bref

1. On déclare ses **disques** une fois : sur une machine, NFS ou S3. Ruche mesure leur latence.
2. Un service **stateless** n'a rien à garder. Un service **stateful** a un disque de travail, à côté de
   lui, et un ou plusieurs disques de sauvegarde.
3. **Le service de sauvegarde** copie, chiffre, vérifie et restaure. Lui seul touche aux disques de
   sauvegarde ; l'application ne les voit jamais.
4. Une copie n'est ✓ qu'après une **vraie restauration à part**.
5. Avec un disque de sauvegarde et 2 parts sur 3, un serveur neuf retrouve tout.

## 2. Ce qu'on écrit

Les disques, une fois :

```toml
kind = "disque"                     # nouveau type d'objet
name = "coffre"
namespace = "plateforme"
type = "vm"                         # "vm", "nfs" ou "s3"
machine = "dsm01"
dossier = "/mnt/disque2"
usage = "sauvegarde"                # ou "travail"
```

```toml
kind = "disque"
name = "pc"
namespace = "plateforme"
type = "vm"
machine = "pc"                      # une autre machine, par le lien du cluster
dossier = "/srv/coffre"
usage = "sauvegarde"
```

Un service stateful, ici PostgreSQL :

```toml
kind = "service"
name = "postgres"
type = "stateful"

[volumes.data]
path = "/var/lib/postgresql"
size = "20Gi"                       # disque de travail : celui de la machine, sauf `disque = "…"`

[sauvegarde]
vers = ["coffre", "pc"]             # une copie locale, une ailleurs
heure = "03:00"                     # ou toutes_les = "6h"
fuseau = "Europe/Paris"
export = ["bash", "-o", "pipefail", "-c",
  "pg_dumpall -U postgres --clean --if-exists --restrict-key=ruche | grep -vE '^(CREATE|ALTER|DROP) ROLE (IF EXISTS )?postgres( |;)'"]
```

Un service à fichiers, ici PeerTube :

```toml
[sauvegarde]
vers = ["pc"]
dossiers = ["data/config", "data/storage"]   # copiés et rendus dans cet ordre
exclure = ["data/storage/tmp"]
```

L'horaire s'écrit comme celui des futures tâches planifiées, conçu avec elles : `heure`, `jours`, `fuseau`, ou
`toutes_les`. Dans un pod à plusieurs conteneurs, les volumes et `[sauvegarde]` appartiennent au pod ; `export` vise
le conteneur principal, sauf s'il en nomme un autre.

## 3. Stateless et stateful

| | Stateless | Stateful |
|---|---|---|
| Données à garder | aucune | oui |
| Disque | espace de travail au plus près : `[volumes.cache] ephemere = true`, vidé s'il change de machine | disque de travail, gardé |
| Sauvegarde | aucune | oui |
| Changer de machine | librement, par le placement automatique | seulement sur ordre, avec ses données |
| Plusieurs copies | possible | une seule |
| Machine trop chargée | déplacé en premier | servi en premier |

- Les trois dernières lignes sont décidées avec le fil du cluster ; ici, on fixe seulement ce qui
  distingue les deux types.
- **Les fichiers actuels restent valables** *(proposé)* : sans `type`, un service avec un volume est
  stateful, les autres sont stateless. Écrire `stateless` avec un volume à garder est refusé.
- Un stateful **sans** `[sauvegarde]` prend le disque marqué `defaut = true`. S'il n'y en a pas, `ruche apply`
  et `ruche status` avertissent : « aucune sauvegarde ».

## 4. Les trois types de disque

| | VM | NFS | S3 |
|---|---|---|---|
| **Disque de sauvegarde** | oui | oui | oui |
| **Disque de travail** | oui, par défaut | fichiers seulement, sur demande | pas comme un dossier (voir plus bas) |
| Chiffré par Ruche au travail | oui | **non** | non |
| Chiffré par Ruche en sauvegarde | oui | oui | oui |
| Survit à la perte de la machine | non, sauf sur une autre | oui | oui |

**NFS au travail.** Le chiffrement des volumes de Ruche [n'existe pas sur NFS](https://docs.kernel.org/6.15/filesystems/fscrypt.html) :
le serveur NFS lirait les données. Il faut donc l'écrire, `chiffre = false`, pour l'accepter *(proposé)*. Et si
le serveur NFS ne répond plus, l'application se fige. PostgreSQL
[l'admet](https://www.postgresql.org/docs/17/creating-cluster.html), avec des réglages précis des deux
côtés ; je déconseille de commencer par là.

**S3 au travail.** S3 n'est pas un dossier : même l'outil d'Amazon qui le présente ainsi
[ne sait ni modifier un fichier, ni poser un verrou](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mountpoint.html).
Une base y serait impossible. En revanche, des applications savent parler à S3 elles-mêmes, dont
[PeerTube pour ses vidéos](https://docs.joinpeertube.org/admin-remote-storage). Ruche leur donne donc
l'accès : adresse, clé dans un fichier secret, sortie réseau ouverte vers ce seul stockage. **C'est une
bonne voie pour les vidéos** : le disque de dsm01 ne les porterait plus.

### La latence, à chaque consultation

```console
dsm01$ ruche disque
NOM      TYPE  MACHINE  ÉCRITURE        LECTURE  LIBRE        USAGE        ÉTAT
interne  vm    dsm01    4 ms (pire 38)  0,3 ms   34 Go        travail      ⚠ lent par moments pour une base
coffre   vm    dsm01    6 ms (pire 9)   0,4 ms   410 Go       sauvegarde   ✓  même machine que les données
pc       vm    pc       11 ms (pire 25) 2 ms     640 Go       sauvegarde   ✓
nas      nfs   -        -               -        -            sauvegarde   ✗ ne répond plus depuis 12 min
archive  s3    -        85 ms (pire 240) 41 ms   sans limite  sauvegarde   ✓
```

- « Écriture » est le temps d'une petite écriture **confirmée** par le disque, ce qui compte pour une base.
  Valeur médiane et pire des dernières 24 heures.
- Mesure toutes les 5 minutes, et toutes les heures sur S3, où chaque requête peut être facturée. `ruche disque
  mesurer coffre` mesure tout de suite.
- Au-delà de 10 ms, un disque de travail est signalé comme lent pour une base.
- La mesure tourne à part et s'abandonne après 5 s : un NFS muet ne bloque jamais Ruche.

## 5. Le service de sauvegarde

Un processus de Ruche **séparé** de celui qui reçoit les ordres et de celui qui sert les visiteurs. Il démarre
pour une copie et s'arrête ensuite : aucune mémoire au repos, et s'il tombe, les sites continuent.

| Lui | L'application | Les autres parties de Ruche |
|---|---|---|
| lit les volumes, en lecture seule | ne voit ni les copies, ni leurs disques | n'ouvrent pas les disques de sauvegarde |
| écrit sur les disques de sauvegarde | déclare ce qu'il faut garder | lui donnent l'ordre et la clé |

### 5.1 Trois façons de copier

| Réglage | Ce qui se passe | Pour |
|---|---|---|
| `export = […]` | la commande tourne dans l'instance, sa sortie part directement dans la copie | PostgreSQL, MariaDB |
| rien de plus | les dossiers sont copiés pendant que le service tourne | vidéos, images |
| `arret = true` | arrêt, copie, relance | SQLite, application inconnue |

- Copier les fichiers d'une base en marche donne une copie
  [inutilisable](https://www.postgresql.org/docs/17/backup-file.html). Si Ruche reconnaît une base sans `export`
  ni `arret`, il avertit.
- Un export qui échoue n'est jamais rangé comme une copie. D'où `pipefail` : sans lui, `grep` cacherait l'échec
  de `pg_dumpall`.
- Dans un projet, les bases passent avant les fichiers : une vidéo ajoutée entre les deux est en trop, pas
  perdue.
- Seuls les morceaux nouveaux sont envoyés. Une copie manquée (PC éteint, Ruche verrouillé) est rattrapée
  une fois, jamais deux à la fois.
- On garde 7 jours, 4 semaines et 6 mois *(proposé)*.
- L'état de Ruche est copié aussi : objets, secrets, certificats, et les images faites par `ruche harden`, qui
  n'existent nulle part ailleurs.

### 5.2 Le format

Celui de **restic**, écrit par Ruche. Le jour où il faut restaurer, Ruche est peut-être ce qui ne marche plus :
l'outil `restic`, très répandu, sait lire ces copies avec un mot de passe que `ruche sauvegarde cle` donne contre 2
parts.

| Autre voie | Pourquoi pas |
|---|---|
| Format à nous | illisible sans Ruche, et personne pour le contrôler |
| Bibliothèque `rustic_core` | dépend de `option-ext`, en MPL-2.0 |
| Programme `restic` livré à côté | un second programme à installer et à suivre ; reste le repli si l'écriture prend du retard |
| Copier tout le disque de Ruche | bases incohérentes, pas de restauration service par service |

Prix : Ruche assemble lui-même le chiffrement prévu par restic, à partir de bibliothèques existantes. Cette partie
sera relue à part, et `restic` contrôle chaque copie dans nos tests.

### 5.3 Sécurité

- Tout est chiffré **avant** d'arriver sur le disque de sauvegarde. Le PC, le NAS ou le VPS ne voient que des
  tailles et des dates.
- Chaque machine a sa propre clé de copie : le VPS n'ouvre que ses copies.
- Cette clé s'ouvre avec **2 parts sur 3**, rien de plus à garder. `ruche rekey` la remet sous les nouvelles parts.
  Perdre 2 parts, c'est aussi perdre les copies.
- **dsm01 piraté n'efface pas ses anciennes copies.** Un effacement demandé n'a lieu qu'après 30 jours *(proposé)*,
  délai tenu par la machine qui reçoit, ou par le versionnage du stockage S3. Sur NFS et sur un disque de la même
  machine, **cette protection n'existe pas** : il faut donc au moins un disque `vm` d'une autre machine, ou S3.
- Une copie deux fois plus petite que la veille est signalée, et le ménage s'arrête.
- Régler, essayer et restaurer sont réservés aux administrateurs, et inscrits dans l'audit.

## 6. Vérifier

```console
dsm01$ ruche sauvegarde
SERVICE         COPIE LOCALE       COPIE AILLEURS     ESSAI                     REPRISE ESTIMÉE
perso/postgres  coffre, 03:00      pc, 03:00          ✓ hier, contenu identique 40 s
perso/peertube  -                  pc, 03:09          ✓ hier, 7 Go sur 212      config 5 s, vidéos 35 min
perso/redis     ⚠ aucune sauvegarde
```

| Quand | Ce que fait Ruche | Ce que cela prouve |
|---|---|---|
| chaque nuit | le disque de sauvegarde relit 1/30 de ses morceaux | il n'abîme rien |
| chaque semaine | **base** : relancée à part, sans réseau, rechargée par `[load]`, exportée à nouveau, comparée | elle redémarre, à l'identique |
| chaque semaine | **fichiers** : une part est récupérée et comparée | on sait les relire |
| à la demande | projet entier relancé à part | l'application marche avec ces données |

Faute de mémoire pour l'essai, il est reporté et affiché comme tel. La durée mesurée donne la « reprise estimée ».

## 7. Reprendre vite

- `ruche restaurer postgres -n perso` recharge dans un volume neuf, contrôle, **puis** demande l'accord pour
  remplacer. L'ancien volume est gardé 7 jours, `--annuler` y revient.
- Ruche prend la copie la plus rapide : locale d'abord, l'autre si elle manque ou est abîmée. C'est l'intérêt d'en
  avoir deux.
- **Les dossiers reviennent dans l'ordre écrit.** `demarrer_apres = "data/config"` relance l'application sans
  attendre la suite *(proposé, au choix de chaque service)* : PeerTube répondrait en quelques secondes, et ses
  vidéos reviendraient ensuite.
- **Serveur neuf** : `ruche install`, puis `ruche restaurer --machine --depuis <disque>` et 2 parts. Bases d'abord,
  puis applications, puis gros fichiers. L'ancien serveur ne doit plus jamais redémarrer ; s'il répond encore,
  Ruche refuse.
- Dans un cluster, l'état vient des autres machines, plus à jour que la copie.
- Plus tard : garder sur une autre machine une copie **déjà prête**, issue du dernier essai, pour repartir sans
  attendre la recharge. Le RAID entre machines reste aussi pour plus tard. Il ne remplace pas ces copies : il
  recopie aussitôt une erreur ou un effacement.

## 8. Étapes

Une PR par étape, utilisable seule. Plan détaillé écrit.

| Étape | Livre | Preuve |
|---|---|---|
| **1. Sauver et restaurer** | types stateless et stateful, disque `vm` de la machine, latence, service de sauvegarde, restauration d'un service et d'un serveur | en VM : PostgreSQL et fichiers copiés, VM **détruite**, tout revient sur une neuve ; `restic check` sans erreur ; coupure à chaque phase |
| **2. Ailleurs** | disque d'une autre machine, NFS et S3 en sauvegarde, horaire, effacement différé, alertes | source piratée qui n'efface rien ; destination absente puis de retour ; rien de lisible à l'arrivée |
| **3. Essais automatiques** | essais chaque semaine, reprise estimée | export tronqué, morceau altéré, mauvaise image : tous détectés |
| **4. Travailler ailleurs** | accès S3 pour les applications, NFS au travail, copie déjà prête | PeerTube avec ses vidéos sur S3 ; NFS coupé puis rétabli |

L'étape 1 suffit pour le **déménagement de dsm01**, avec un disque USB. D'ici là, rien ne protège dsm01 : copie à la main,
`sudo ruche uninstall` (arrête tout, garde les données), copier `/var/lib/ruche.img` ailleurs, `sudo ruche install`,
`sudo ruche unlock`.

**Dépend des autres fils** : le découpage de Ruche en plusieurs processus (étape 1), le placement (« déplacé en
premier », « copies »), le pod à plusieurs conteneurs et l'horaire des tâches planifiées. Nouveaux champs : un niveau de plus dans la matrice de compatibilité. Codes `R17xx`.

## 9. Essais

Le 2026-12-27, avec un programme jetable :

| Essai | Résultat |
|---|---|
| Copie au format restic écrite en Rust, 2,2 Go, relue par `restic` 0.16.4 | aucune erreur, fichiers identiques |
| Vitesse et mémoire | 115 Mo/s sur un cœur, 50 Mo au plus |
| Morceau abîmé | vu sans avoir la clé |
| PostgreSQL 16, export de 172 Mo, rechargé puis exporté à nouveau | **identique à l'octet** |
| La même chose, avec une base déjà créée par `POSTGRES_DB` | échec, sauf avec `--clean --if-exists` : alors identique (commande du §2 corrigée) |

Puis, au début de l'étape 1 : PostgreSQL 18 (image officielle, avec `POSTGRES_USER` égal à `postgres` puis à un
autre nom) revient identique ; un volume chiffré se lit depuis un processus séparé, sans pouvoir y écrire ; l'index
de 2 To tient dans la mémoire prévue.

**Pas encore essayé** : la vraie base de PeerTube ; NFS et S3.

## 10. Décisions

| # | Question | Proposé |
|---|---|---|
| 1 | Déclarer le type | `type = "stateful"`, déduit si absent |
| 2 | Copies d'un stateful | une locale pour reprendre vite, une ailleurs pour survivre |
| 3 | S3 au travail | l'application s'y connecte elle-même, jamais comme un dossier |
| 4 | NFS au travail | fichiers seulement, non chiffré donc à accepter par écrit, étape 4 |
| 5 | Format des copies | restic, écrit par Ruche |
| 6 | Délai avant effacement réel | 30 jours |
| 7 | Combien garder | 7 jours, 4 semaines, 6 mois |
