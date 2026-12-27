# Ruche : sauvegarder et restaurer (conception)

- Date : 2026-12-27
- Statut : **non retenu, mis de côté par romeo le 2026-12-27**, rien n'est codé
- Décidé par romeo le même jour : les sauvegardes passeront plus tard par un **service de données**
  répliqué sur plusieurs machines, avec une part locale et une part confiée à un service de disque
  en vrai RAID. En attendant, la donnée reste sur la machine du service, avec l'option d'un RAID
  entre machines, réglée dans le fichier du service. Ce document reste une base de travail.
- Demande : point 3 de l'étude « Ruche face aux leçons de Kubernetes » : une sauvegarde chiffrée,
  envoyée hors de la machine, avec une restauration réellement vérifiée

Les sorties ci-dessous sont des maquettes, leurs chiffres sont inventés. *(proposé)* marque un
choix que romeo n'a pas encore vu. Les essais déjà faits sont au §10.

## 1. Ce qu'on veut

Si dsm01 brûle cette nuit, un serveur neuf, le programme `ruche` et 2 des 3 parts suffisent pour tout
retrouver : services, secrets, certificats, bases et fichiers.

Réussi si :

1. chaque nuit, une copie chiffrée part vers au moins une autre machine, sans rien lancer à la main ;
2. la machine qui la reçoit **ne peut pas la lire**, et dsm01 piraté **ne peut pas l'effacer** ;
3. Ruche **restaure lui-même la copie à part**, régulièrement, et dit si elle est bonne ;
4. `ruche status` montre une sauvegarde en retard ou ratée, au lieu de se taire ;
5. les données restent récupérables **sans Ruche**, avec un outil courant.

Hors sujet : revenir à une minute précise (archivage continu de PostgreSQL), copier les volumes en
continu, reprendre automatiquement un service sur une autre machine.

**Ce qu'on peut perdre** : ce qui a été écrit depuis la dernière copie, donc un jour au plus par
défaut. `chaque = "6h"` réduit cet écart.

## 2. À quoi ça ressemble

Une fois par serveur, où et quand :

```toml
kind = "sauvegarde"                 # nouveau type d'objet
name = "maison"
namespace = "plateforme"
heure = "03:00"
fuseau = "Europe/Paris"             # obligatoire
garder = { jours = 7, semaines = 4, mois = 6 }

[vers.pc]
machine = "pc"                      # par le lien du cluster

[vers.ionos]
machine = "ionos"
sans = ["perso/videotheque/peertube"]   # trop gros pour le VPS
```

Dans une base, comment l'exporter, à côté de `[load]` qui dit déjà comment la recharger :

```toml
[sauvegarde]
command = ["bash", "-o", "pipefail", "-c",
  "pg_dumpall -U postgres --restrict-key=ruche | grep -vE '^(CREATE|ALTER) ROLE postgres( |;)'"]
```

```console
dsm01$ ruche sauvegarde
SERVICE               DERNIÈRE COPIE         TAILLE   ESSAI DE RESTAURATION
perso/postgres        cette nuit, 03:00      16 Mo    ✓ dimanche : relancée, contenu identique
perso/peertube        cette nuit, 03:01      212 Go   ✓ dimanche : 7 Go relus sur 212
perso/redis           non sauvegardé (choix du fichier)
état de Ruche         cette nuit, 03:00      2 Mo     ✓ dimanche

VERS                  À JOUR AU              PLACE
pc                    cette nuit, 03:09      231 Go, reste 640 Go
ionos                 cette nuit, 03:02      24 Mo, reste 71 Go   sans perso/peertube

dsm01$ sudo ruche restaurer postgres -n perso --de hier
Copie du 26/12 à 03:00, vérifiée le 27/12.
1. Recharge dans un volume neuf, à part : le service actuel continue. ✓ contenu identique
2. Remplacement de la base actuelle ? Elle sera arrêtée quelques secondes,
   et son volume gardé 7 jours. [oui/N]
```

| Commande | Effet |
|---|---|
| `ruche sauvegarde` | montre l'état ; code de sortie 1 si une copie est en retard ou ratée |
| `ruche sauvegarde lancer [service]` | copie maintenant |
| `ruche sauvegarde essai [service]` | restaure à part, vérifie, efface |
| `ruche sauvegarde versions [service]` | liste les copies disponibles |
| `ruche restaurer <service> -n <ns> [--de …]` | remet un service |
| `ruche restaurer --machine --depuis …` | reconstruit un serveur entier |
| `ruche sauvegarde cle` | avec 2 parts, donne le mot de passe pour lire le dépôt avec `restic` |

## 3. Approches

### 3.1 Avec quel moteur ?

| | A. Format à nous | B. Format **restic**, écrit par Ruche (**proposé**) | C. Bibliothèque `rustic_core` | D. Programme `restic` à côté |
|---|---|---|---|---|
| Récupérer ses données sans Ruche | impossible | **oui**, avec `restic`, très répandu | oui | oui |
| Un seul programme | oui | oui | oui | non |
| Licences | oui | oui | **non** : `option-ext` est en MPL-2.0 | oui (BSD) |
| Bibliothèques en plus | aucune | 7 petites, pour le chiffrement | environ 75 | aucune |
| À écrire et à relire | le plus | beaucoup | peu | peu |
| Contrôle indépendant | aucun | **`restic check` dans nos tests** | oui | oui |

B, pour une raison surtout : le jour où il faut restaurer, Ruche est peut-être justement ce qui ne
marche plus. Le format de restic est [documenté](https://restic.readthedocs.io/en/latest/design.html),
et un outil que nous n'avons pas écrit relit chaque dépôt pendant nos tests.

Prix de B : Ruche assemble lui-même le chiffrement prévu par restic (AES-256 et Poly1305), à partir de
bibliothèques existantes. `restic` refuserait un dépôt mal formé, mais ne verrait pas tout, par exemple un
nombre aléatoire réutilisé : cette partie est à relire à part. D reste un repli valable si B prenait du retard. C redeviendrait possible si `rustic_core` retirait sa
dépendance MPL ; son API est de toute façon annoncée comme instable.

### 3.2 Copier quoi ?

| | A. Le disque entier (`ruche.img`) | B. Chaque service à sa façon (**proposé**) |
|---|---|---|
| Base en marche | copie incohérente, sauf arrêt de tout | export cohérent, sans arrêt |
| Restaurer un seul service | non | oui |
| Changer de version de PostgreSQL | non | oui |
| Taille envoyée chaque nuit | tout ce qui a bougé, images comprises | seulement le nouveau |

PostgreSQL est clair : pour copier ses fichiers, le serveur
[doit être arrêté](https://www.postgresql.org/docs/17/backup-file.html), ou le disque figé d'un bloc,
ce qu'ext4 ne sait pas faire seul.

### 3.3 Vers où ?

| | PC | VPS IONOS | Stockage S3 |
|---|---|---|---|
| Survit à un disque ou un serveur perdu | oui | oui | oui |
| Survit à un incendie ou un vol à la maison | **non** | oui | oui |
| Vitesse | réseau local | envoi de la box | envoi de la box |
| Grosses vidéos | selon son disque | selon l'offre louée | oui, payant au Go |
| Toujours allumé | pas sûr | oui | oui |

**Proposé : tout vers le PC, et l'essentiel (bases, état, petits volumes) vers le VPS.** Les vidéos
n'auraient alors qu'une copie, dans la même maison : c'est la limite de ce choix. À titre d'ordre de
grandeur, 200 Go prennent 30 minutes environ vers le PC à 1 Gbit/s, et 9 heures vers le VPS si la box
envoie à 50 Mbit/s. Seule la première copie est aussi longue.

## 4. Ce qui est copié

| Quoi | Comment |
|---|---|
| état de Ruche : objets, secrets, certificats, comptes | lu d'un bloc, à une révision précise |
| identité de la machine et journal d'audit | fichiers |
| images `local/…` faites par `ruche harden` | elles n'existent nulle part ailleurs : sans elles, PostgreSQL ne redémarrerait pas |
| autres images | non : elles sont reprises du registre par leur empreinte |
| volumes | selon le service, ci-dessous |

### 4.1 Quatre façons, une par service

| `[sauvegarde]` | Ce que fait Ruche | Pour |
|---|---|---|
| `command = […]` | lance la commande dans l'instance et copie ce qu'elle écrit, **sans fichier intermédiaire** ; ses volumes ne sont pas copiés | PostgreSQL, MariaDB |
| `mode = "en-marche"` | copie les fichiers pendant que le service tourne | vidéos, images, pièces jointes |
| `mode = "arret"` | arrête le service, copie, relance | SQLite, application inconnue |
| `mode = "aucune"` | rien, et `ruche sauvegarde` l'affiche | caches, Redis sans donnée durable |

- **Un volume oublié est pire qu'un volume copié pour rien.** Un service à volume **sans** section
  `[sauvegarde]` est donc copié en marche, avec la mention « sans garantie » *(proposé)*. Si Ruche y
  reconnaît une base (`PG_VERSION`, `ibdata1`, un fichier SQLite), il avertit : une telle copie peut
  être inutilisable.
- `exclure = ["data/tmp"]` retire des dossiers.
- Une commande qui échoue, ou dont l'instance s'arrête, donne une copie **ratée** : elle n'est jamais
  rangée parmi les versions. D'où `pipefail` dans l'exemple : sans lui, `grep` cacherait l'échec de
  `pg_dumpall`.
- Comme `[load]`, la commande vient du fichier du service, jamais de la requête, et la changer ne
  relance pas l'instance.
- Un fichier modifié pendant sa lecture est relu, trois fois au plus, puis signalé.

### 4.2 PeerTube, PostgreSQL et Redis

- **D'abord la base, ensuite les fichiers** : dans un projet, les exports passent toujours en premier.
  Une vidéo ajoutée entre les deux donne un fichier en trop, sans gravité. Une vidéo **supprimée**
  entre les deux donnerait une fiche sans fichier : rare, et limité à ces quelques minutes.
- PeerTube demande à la fois [la base et le dossier `storage`](https://docs.joinpeertube.org/maintain/migration).
- Sa documentation de déplacement ne parle pas de Redis. Il peut contenir des tâches en attente :
  `mode = "aucune"` les perdrait. Un Redis en RDB [se copie en marche](https://redis.io/docs/latest/operate/oss_and_stack/management/persistence/)
  sans risque ; avec le journal AOF, non, sauf à suspendre sa réécriture.

### 4.3 Seul le nouveau est envoyé

Les fichiers sont découpés en morceaux de 512 Kio à 8 Mio, reconnus par leur empreinte. Un morceau déjà
envoyé ne repart pas. Un fichier dont la taille et les dates n'ont pas bougé n'est pas relu ; une fois
par mois, tout est relu quand même.

## 5. Sécurité

### 5.1 Les clés

- Chaque machine a **son dépôt**, avec sa propre clé, tirée au hasard. Les dépôts ne sont jamais partagés :
  celui du VPS n'ouvre rien d'autre que les données du VPS.
- Cette clé est rangée dans le dépôt, sous un mot de passe **calculé à partir de la clé maître**. Avec 2
  parts et le dépôt, on ouvre tout. Rien de plus à noter ni à perdre.
- `ruche rekey` ajoute l'entrée des nouvelles parts et retire l'ancienne, sans rien renvoyer d'autre. Si
  le PC est éteint à ce moment, `ruche sauvegarde` rappelle que son dépôt attend encore **les
  anciennes parts**.
- Les clés des projets sont rangées dans la copie sous la clé du dépôt, et non sous la clé maître du
  jour. Sinon une copie d'avant un `rekey` serait illisible avec les nouvelles parts.
- Limite : quelqu'un qui a gardé une copie de l'ancien dépôt **et** les anciennes parts l'ouvre toujours.
  Si des parts ont fuité, `ruche sauvegarde nouveau-depot` repart d'une clé neuve.
- **Perdre 2 des 3 parts, c'est perdre aussi les sauvegardes.** `ruche sauvegarde essai` propose de les
  saisir pour s'assurer qu'elles ouvrent bien le dépôt, une fois par an.

### 5.2 Qui peut quoi

| Attaquant | Ce qu'il obtient | Ce qui le limite |
|---|---|---|
| VPS ou PC piraté, ou volé | taille, nombre et dates des morceaux ; il peut détruire sa copie | tout est chiffré avant de partir ; l'autre destination a la sienne |
| dsm01 piraté | lit ses données, comme aujourd'hui ; peut envoyer de fausses copies | **il ne peut ni modifier ni effacer** les anciennes avant 30 jours |
| Service piraté | ne voit ni les autres volumes ni les clés | la lecture se fait dans un processus enfermé (§6) |

**Effacement différé.** dsm01 doit pouvoir faire le ménage, donc demander des effacements. La machine de
destination ne les exécute pas : elle met les morceaux de côté et ne les supprime qu'après 30 jours, à
**sa** propre horloge *(proposé : 30 jours)*. Elle refuse aussi d'écraser un fichier. Un rançongiciel
sur dsm01 laisse donc 30 jours pour réagir. Le délai se règle sur la destination, jamais depuis dsm01.

Sur S3, l'équivalent est le versionnage du stockage et une clé d'accès sans droit de supprimer les
anciennes versions. Ruche vérifie ces deux points et avertit s'ils manquent.

**Chute suspecte.** Si une copie perd plus de la moitié de sa taille d'un jour à l'autre, elle est gardée,
le ménage s'arrête et `ruche status` le dit.

### 5.3 Droits et traces

Régler, essayer et restaurer sont réservés aux administrateurs. L'audit garde qui, quand, quelle version et
l'empreinte de l'export, jamais le contenu.

## 6. Fonctionnement

- **Un processus à part**, lancé pour la copie et qui disparaît ensuite : rien en mémoire le reste du temps,
  et une erreur ne fait pas tomber Ruche, donc pas les sites. Il ne voit que le volume à copier, en
  lecture seule, sans réseau. Un lien piégé placé par une application ne peut donc pas lui faire lire un
  fichier du serveur. Il remet des morceaux déjà chiffrés à Ruche, qui les envoie.
- **Priorité basse** pour le disque, le processeur et le réseau ; `debit = "20Mbit"` plafonne l'envoi.
  Mémoire plafonnée à 256 Mio, objectif 100 Mio.
- **Horaire**, avec les règles proposées par l'étude pour les futures tâches planifiées : fuseau
  obligatoire, jamais deux copies à la fois, un seul rattrapage après un arrêt.
- **Destination absente** (PC éteint) : les autres sont servies, et la copie rattrape à son retour. Après
  2 jours sans copie vers une destination, `ruche status` avertit.
- **Ruche verrouillé** : pas de copie, car les volumes sont illisibles. `ruche status` le dit et la copie
  part après `unlock`.
- **Coupure pendant un envoi** : les morceaux arrivés servent à la suivante. Une version n'existe qu'une fois
  tous ses morceaux confirmés sur le disque de la destination.
- **Ménage** : on garde 7 jours, 4 semaines et 6 mois *(proposé)*. La dernière copie bonne n'est jamais retirée.

### 6.1 Recevoir : le dépôt sur une autre machine

`ruche depot autoriser dsm01 --place 700Gi`, tapé **sur le PC**, ouvre la réception. Sans cet accord, une
machine reliée ne peut rien y écrire. Les morceaux passent par le lien chiffré de la PR 24, donc sans
port ni compte en plus, et l'envoi vers le VPS ne gêne pas les battements du cluster.

Le nom de chaque morceau est l'empreinte de son contenu. **La destination peut donc vérifier son propre
disque sans pouvoir le lire** : elle relit un trentième du dépôt chaque nuit et redemande à dsm01 ce qui
est abîmé, si dsm01 l'a encore.

Autres destinations : `dossier = "/mnt/usb"` (disque branché) et S3, avec les champs déjà utilisés par
`[trace]`.

## 7. Vérifier vraiment

Une sauvegarde est affichée ✓ seulement après une restauration. L'essai suit le même code que la vraie
restauration ; seul le dernier pas, le remplacement, n'est pas fait.

| Niveau | Quand | Ce que Ruche fait | Ce que cela prouve |
|---|---|---|---|
| 1. Arrivée | chaque nuit | la destination confirme chaque morceau par son empreinte | rien n'a été perdu en route |
| 2. Relecture | chaque nuit, 1/30 | relit et compare les empreintes | le disque de la destination tient |
| 3. **Base relancée** | chaque semaine | neuve et isolée du réseau, elle recharge l'export par `[load]`, attend la sonde, puis **exporte à nouveau et compare** | la base redémarre, et son contenu est identique |
| 4. Fichiers | chaque semaine | récupère une part, la déchiffre et compare ; tout avec `--complet` | on sait relire les fichiers |
| 5. Projet entier | à la demande | relance base, cache et application ensemble, isolés, et attend leurs sondes | l'application marche avec ces données |

- La comparaison du niveau 3 ne demande aucun réglage. Essayée avec PostgreSQL (§10). Une base qui
  n'exporte pas deux fois la même chose donne « relancée, contenu non comparable », pas ✓.
- L'instance d'essai utilise la mémoire de son service. S'il n'y en a pas assez de libre, ou pas assez de
  disque, l'essai est **reporté et affiché comme tel**. dsm01 n'avait que 2,6 Gio disponibles : le
  niveau 5 sera sans doute pour le nouveau serveur.
- L'essai lit la copie **depuis la destination**, pas depuis le disque local.

## 8. Restaurer

### 8.1 Un service

1. Volume neuf à côté de l'actuel ; l'export y est rechargé par une instance isolée, ou les fichiers copiés.
2. Contrôles du §7. En cas d'échec, tout s'arrête là et rien n'a changé.
3. Accord demandé, arrêt du service, échange des volumes, relance, attente de la sonde.
4. L'ancien volume est gardé 7 jours ; `ruche restaurer … --annuler` y revient.

Si un secret du service a changé depuis la copie, Ruche le dit avant l'étape 3 : une base restaurée attend
son **ancien** mot de passe. `--avec-secrets` remet aussi celui de l'époque.

`--vers <dossier>` extrait seulement les fichiers, pour en reprendre un seul.

### 8.2 Un serveur entier : le nouveau dsm01

```console
neuf$ curl … | sudo sh                                       # Ruche, sans service
neuf$ sudo ruche restaurer --machine --depuis dossier:/mnt/usb   # ou machine:pc, ou s3:…
2 parts sur 3 : …
Dépôt de dsm01, dernière copie cette nuit à 03:09.
L'ancien dsm01 ne doit plus jamais redémarrer. Est-il éteint pour de bon ? [oui/N]
```

- Depuis le PC, il faut d'abord y inscrire le nouveau serveur (`ruche node add`), puis l'autoriser à lire :
  `ruche depot confier dsm01 --a neuf`. L'identité de l'ancien est dans le dépôt, donc pas encore connue.
- Les services repartent l'un après l'autre, bases d'abord. Un gros volume ne retarde pas les autres.
- **Si l'ancienne machine répond encore, Ruche refuse** : deux machines auraient la même identité.
- **Dans un cluster** (étape 2 et suivantes), l'état vient des autres machines, jamais de la copie, plus
  ancienne : seuls les volumes et l'état local sont repris. L'état de la copie ne sert que si toutes les
  machines de confiance sont perdues.

Pour un déménagement prévu, où l'ancien serveur marche encore, faire une dernière copie services arrêtés :
`ruche sauvegarde lancer --dernier` arrête tout, copie et laisse arrêté. Rien n'est perdu entre les deux.

## 9. Étapes

Chaque étape est une PR utilisable seule. Le plan détaillé vient après validation.

| Étape | Livre | Preuve |
|---|---|---|
| **1. Copier et restaurer** | dépôt au format restic, état, exports, fichiers, destination `dossier`, restauration d'un service et d'une machine, `cle` | en VM : PostgreSQL et fichiers copiés, VM **détruite**, tout revient sur une VM neuve avec 2 parts ; `restic check --read-data` sans erreur ; coupure nette à chaque phase ; lien piégé ignoré |
| **2. Hors de la machine, chaque nuit** | dépôt sur une autre machine par le lien, effacement différé, horaire, ménage, alertes dans `status` | trois VM : source piratée qui n'efface rien ; destination qui ne trouve aucun nom ni contenu en clair ; destination absente puis de retour |
| **3. Essais de restauration** | niveaux 2 à 4 du §7, chaque semaine, puis niveau 5 | export tronqué, morceau altéré, mauvaise image : chacun détecté |
| **4. S3** | envoi vers un stockage S3, contrôle du versionnage | serveur S3 local et un vrai fournisseur |

**Le nouveau serveur arrive dans 7 à 10 jours** : l'étape 1 suffit pour le déménagement, avec un disque USB
ou un dossier du PC monté sur dsm01. **D'ici là, rien ne protège dsm01.** Le plus simple est une copie à la
main : `sudo ruche uninstall` (arrête tout, garde les données), copier `/var/lib/ruche.img` sur le PC, puis
`sudo ruche install` et `sudo ruche unlock`. Elle est chiffrée pour les volumes et les secrets, et s'ouvre
avec les parts du moment.

### Contraintes

- Aucune mémoire en plus au repos, à mesurer au banc.
- Licences permissives seulement ; `aes`, `ctr`, `poly1305` et `scrypt` sont en MIT ou Apache-2.0. La
  lecture de dossiers sera écrite dans Ruche si `walkdir` (Unlicense ou MIT) n'apporte rien.
- `kind = "sauvegarde"` et `[sauvegarde]` sont des ajouts : version mineure, rien à changer dans les fichiers
  actuels. Dans un cluster aux versions mélangées, la règle du point 1 de l'étude s'applique.
- Codes d'erreur `R17xx`. `ruche doctor` (PR 29) reprendra les mêmes contrôles.
- « Mode sauvegarde » désigne déjà, dans la conception du cluster, une machine isolée. Pour éviter la
  confusion, proposé : l'y renommer **mode isolé**, avant que l'étape 2 du cluster ne l'affiche.

## 10. Essais déjà faits

Le 2026-12-27, avec un programme jetable d'une centaine de lignes, hors de Ruche :

| Essai | Résultat |
|---|---|
| Dépôt restic écrit en Rust, relu par `restic` 0.16.4 | `check --read-data` : aucune erreur, 2,2 Go ; fichiers restaurés identiques, nom accentué et fichier vide compris |
| Vitesse et mémoire | environ 115 Mo/s sur un seul cœur ; 50 Mo de mémoire au plus |
| Deuxième entrée de clé ajoutée par `restic` à ce dépôt | acceptée : `rekey` n'a donc pas à renvoyer les données |
| Octet changé dans un morceau | vu **sans la clé**, par le nom du fichier |
| PostgreSQL 16, 172 Mo d'export, avec rôle, extension, vue et lignes modifiées puis supprimées | export, recharge dans une base neuve, nouvel export : **identiques à l'octet**. Recharge en 1,8 s |
| `rustic_core` 0.15.0 | dépend de `option-ext` (MPL-2.0) par `dirs`, sans option pour l'éviter |

**Pas encore vérifié**, à lever tôt dans l'étape 1 : la même comparaison avec PostgreSQL 18 et la vraie base de
PeerTube ; la mémoire de l'index au-delà de 500 Go ; la lecture d'un volume chiffré depuis le processus
enfermé  ; la présence de `bash` dans l'image de romeo ; une base déjà créée au premier
démarrage par `POSTGRES_DB`, que l'export voudrait créer à nouveau. `--restrict-key` n'existe que dans les versions récentes de
PostgreSQL : sans lui, une ligne au hasard change à chaque export et la comparaison échoue.

## 11. Décisions

| # | Question | Proposé |
|---|---|---|
| 1 | Où vont les copies | tout vers le PC, l'essentiel vers le VPS |
| 2 | Format | celui de restic, écrit par Ruche |
| 3 | Service sans section `[sauvegarde]` | copié quand même, « sans garantie » |
| 4 | Délai avant effacement réel | 30 jours, réglé sur la destination |
| 5 | Combien garder | 7 jours, 4 semaines, 6 mois |
| 6 | Essai de restauration | chaque semaine, reporté et affiché si la mémoire manque |
| 7 | Clé du dépôt | ouverte par les 2 parts, rien de plus à garder |
| 8 | « Mode sauvegarde » du cluster | renommé « mode isolé » |

Une information manque, qui peut changer la décision 1 : la taille des vidéos et la place libre sur le PC et
le VPS.
