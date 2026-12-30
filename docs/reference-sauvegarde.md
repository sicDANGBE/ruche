# Sauvegardes : tous les détails

Pour commencer, et pour chaque cas pas à pas : le [guide des sauvegardes](guide-sauvegarde.md).
Ici, ce que fait chaque commande, ses limites, et [tous les messages](#messages).

## Faire une copie

1. Branchez et montez le disque, puis déclarez-le avec un objet
   [`disque`](reference-objets.md#disque). Avec `defaut = true`, il reçoit tous les services qui
   ont des données à garder ; sinon, nommez-le dans `[sauvegarde]` de chaque service.
2. Lancez la copie, en administrateur de la plateforme :

```sh
sudo ruche sauvegarde lancer                        # l'état de Ruche, puis tous les services
sudo ruche sauvegarde lancer -n maison/site         # les services d'un projet
sudo ruche sauvegarde lancer base -n maison/site    # un seul service
```

- `✓` : tout y est. `⚠` : la copie est écrite, mais **ne comptez pas dessus** ; la suite dit ce
  qui manque. `✗` : rien n'a été écrit, les copies d'avant sont intactes. Dans les deux derniers
  cas, la commande échoue.
- Un disque absent n'empêche pas de copier sur les autres.
- Des fichiers modifiés pendant la copie sont comptés à la fin de la ligne. La copie reste bonne ;
  s'ils doivent aller ensemble (une base, un index), voyez [Bases de données](#bases-de-données).
- Couper la commande n'arrête pas la copie. Arrêter Ruche, si : relancez-la ensuite.
- Relancer la même commande pendant qu'une copie tourne en prépare une seule de plus, quel que
  soit le nombre de fois.
- Une copie après l'autre sur un même disque. La première est longue, les suivantes n'ajoutent
  que ce qui a changé.
- Pendant une copie, les services passent d'abord. Elle prend 384 Mio de mémoire au plus,
  comme une restauration.

### À heure fixe

L'horaire s'écrit dans un `disque`, ou dans `[sauvegarde]` d'un service : `heure` avec `fuseau`, et
`jours` au besoin ; ou `toutes_les`. [Exemples](guide-sauvegarde.md#laisser-ruche-copier).

| Copie | Horaire suivi |
|---|---|
| service qui a le sien | le sien, vers tous ses disques |
| service sans horaire | celui de chaque disque où il va |
| état de Ruche | celui de chaque disque de cette machine, et il part aussi avec tout service copié, sur les mêmes disques |

- C'est la même copie qu'avec `ruche sauvegarde lancer`. L'audit l'inscrit au nom de `ruche`.
- Un passage à la fois. S'il dure plus que l'intervalle, un seul le suit, pas un par heure manquée.
- Après un arrêt de la machine, un déverrouillage, ou un arrêt de Ruche en pleine copie : une seule
  copie rattrape tout, 5 minutes après, le temps que les services reviennent. Un passage coupé ne
  refait pas les services déjà copiés.
- Coupée ainsi plusieurs fois sans jamais finir, elle est annoncée au bout d'un jour (`R1680`) :
  laissez la machine allumée plus longtemps, ou changez l'`heure`.
- Une copie prévue pendant que la restauration du service continue n'est pas manquée : elle part dès
  que tout est arrivé, ou dès `--renoncer`.
- Écrire, changer ou remettre un horaire ne lance rien pour une heure déjà passée.
- Changement d'heure : une copie par jour, même si 02:30 n'existe pas cette nuit-là ou existe deux
  fois. `toutes_les` se compte depuis minuit UTC.
- Copie prévue ratée, et cause qui peut passer seule (disque débranché ou absent, dépôt verrouillé,
  autre machine absente, réseau ou serveur muet) : nouvel essai après 15 min, 30 min, 1 h, puis toutes
  les 2 h, jusqu'à l'heure suivante. `ruche sauvegarde` donne l'heure du prochain. Seul ce qui a manqué
  est refait, et une copie lancée à la main entre-temps annule l'essai.
- Un disque de cette machine qu'on remonte relance aussitôt les copies qui l'attendaient : le noyau
  l'annonce. Un NAS ou un S3 qui revient attend le prochain essai.
- Rien n'est réessayé si attendre n'y change rien : export en échec, droit refusé, clé refusée,
  réglage à corriger, disque plein.
- `arret = true` : Ruche ouvre le dépôt avant d'arrêter le service. Disque absent : le service ne s'arrête
  pas. Si la copie échoue une fois le service arrêté, un seul nouvel essai peut l'arrêter encore avant
  l'heure suivante.
- Horloge de la machine corrigée : pas de copie en double si elle recule un peu, et pas d'attente si
  elle revient de loin.
- Dans un cluster, chaque machine part avec un décalage à elle, 10 minutes au plus, toujours le même.
  `ruche sauvegarde` montre l'heure vraie.

### L'état de Ruche

Sans rien nommer, `ruche sauvegarde lancer` copie aussi, sous le nom `ruche/machine`, de quoi
remonter ce serveur ailleurs. Il va sur **chaque** disque de sauvegarde de cette machine, avant
les services (bases de données d'abord), et encore après eux si un objet, un certificat ou une clé a
changé entre-temps.

| Dans la copie | Pas dans la copie |
|---|---|
| tous vos objets, les secrets, les certificats HTTPS, le registre du cluster | la clé maître : gardez vos parts |
| l'identité de cette machine, les plages d'uid de vos projets | les données des services : elles ont leurs propres copies |
| les options de `ruche server` (ports, miroirs, ACME, administration à distance, cgroup) | les journaux des services, les sessions de débogage |
| la fin du journal d'audit : 1000 lignes, 1 Mio au plus | le journal d'audit entier |
| vos images `local/…` déclarées ou employées, et leur version précédente | les autres images : le registre les redonne |

- Les secrets y restent chiffrés, sous une clé que 2 parts et le `ruche.cle` du disque ouvrent.
  Une copie d'avant un [`ruche rekey`](#après-un-ruche-rekey) s'ouvre avec les parts du
  `ruche.cle` d'aujourd'hui.
- Ruche doit être déverrouillé (`R1400`).
- Une machine témoin ne copie pas l'état : elle n'ouvre aucun secret. Déclarez un disque sur une
  machine de confiance.
- Un service `machine` d'un projet `ruche` n'est pas copié (`R1724`) : ce nom est pris.
- **Image `local/…` incomplète** (`⚠`) : l'archive d'une de ses couches n'est pas sur cette
  machine. `ruche harden` garde ces archives, sauf si le registre ne répondait pas, ou si l'image a
  été faite par un Ruche plus ancien. Relancez le même `ruche harden` : il les tire de nouveau, et
  l'image garde son empreinte. Si le registre ne donne plus l'image d'origine, elle ne reviendra pas.
- **Couche `perdue`** : `ruche harden` l'avait faite ici, et aucun registre ne l'a. Relancez aussi le
  même `ruche harden`.
- Une image abîmée sur cette machine est écartée et nommée ; le reste de la copie est bon.
- Dans un cluster, une image `local/…` n'est que sur la machine de son service : les autres la
  nomment (`↳`), et leur copie reste bonne. Copiez donc l'état depuis chacune. « État peut-être
  ancien » (`⚠`) : cette machine ne joint plus les autres, elle copie ce qu'elle sait.

### Dans un cluster

Chaque machine copie **ses** services, ceux qui y ont leurs volumes, vers **ses** disques, et vers
[ceux d'une autre machine](#sur-le-disque-dune-autre-machine) que leur `vers` nomme :

- déclarez un disque par machine, avec `defaut = true` sur chacun : un disque par défaut ne sert
  qu'à la sienne. `vers` peut nommer celui de n'importe quelle machine du cluster ; si elle n'y est
  pas, c'est signalé (`W0248`) et ces copies échouent (`R1720`) ;
- écrivez l'horaire dans chacun de ces disques, ou lancez `sudo ruche sauvegarde lancer` sur chaque machine. Les services des autres sont nommés
  (`↳`), sans que ce soit un échec ;
- `ruche restaurer`, `ruche sauvegarde lister` et `ruche sauvegarde lancer <service>` se lancent sur
  la machine du service ; ailleurs, Ruche dit laquelle (`R1529`) ;
- **ce qu'un témoin porte n'est pas sauvegardé** : il n'a pas de clé de copie. `ruche apply`
  (`W0245`) et `ruche status` le disent. Gardez les services à données sur une machine de confiance ;
- un service supprimé puis déclaré sur une autre machine y repart avec des volumes vides. Les anciens
  volumes et les copies restent sur l'ancienne machine, et plus rien ne les y copie.

### Sur le disque d'une autre machine

Nommez ce disque dans `vers`, en plus de celui d'ici :

```toml
[sauvegarde]
vers = ["coffre", "chez-pc"]          # « chez-pc » : un disque de la machine « pc »
```

Puis, **sur la machine qui a le disque**, une fois :

```sh
sudo ruche disque accepter chez-pc
```

Elle montre le dossier et la part ouverts aux autres machines, et les retient chez elle. Sans cela, ou s'ils
changent dans la déclaration (`ruche apply` le dit, `W0252`), elle refuse (`R1745`) : une machine piratée qui sait écrire l'état du cluster
ne choisit donc pas où copier, ni combien. Cette commande ne se lance pas à distance. Relancez-la aussi si
cette machine a été réinstallée.

Branchez le disque avant. Si le dossier est à ce moment sur le disque du système, la commande le dit, et les
copies y sont acceptées ; sinon, elles sont refusées le jour où le disque n'est plus monté.

Rien d'autre à régler. Les octets passent par le lien du cluster, l'état de Ruche suit le même chemin,
et `lancer`, `lister`, `restaurer` et le ménage s'emploient comme avec un disque d'ici. Un témoin peut
porter le disque, mais n'y copie rien. C'est même le meilleur choix, si vous en avez un : il
n'ouvre aucun secret, et piraté, il ne lit pas ces copies.

**Ce qu'une machine piratée ne peut pas faire à ses anciennes copies.** Celle qui a le disque ne la
croit pas :

- elle ne voit que son dossier, `machine-<son numéro>-…`, jamais celui d'une autre ;
- ce qu'elle efface va dans une corbeille que tient la machine qui a le disque, 30 jours comptés à
  l'horloge de celle-ci. Elle ne peut ni la vider, ni remplacer un fichier ;
- chaque fichier est comparé à l'empreinte qu'il annonce avant d'être rangé ;
- elle occupe au plus la moitié du disque, corbeille comprise (`part_max`), et 5 % restent libres. Seuls ses
  verrous peuvent dépasser, de 1 Mio : sans eux, un dépôt plein ne pourrait plus faire son ménage.

**Ce que peut la machine qui a le disque.** Elle reçoit des fichiers chiffrés, et voit leur
nombre, leur taille et leur date. Un témoin n'en a jamais la clé ; une machine de confiance déverrouillée
peut la demander (`ruche sauvegarde cle --machine`). Elle peut aussi tout effacer, ou prétendre avoir gardé
ce qu'elle a perdu : seule une relecture le montre. **Un pirate qui tient les deux machines efface tout** :
gardez aussi un disque débranché.

**Revenir après un piratage**, avec une date d'avant :

```sh
sudo ruche restaurer base -n maison/site --depuis chez-pc --avant 2026-12-20
```

Compte tout ce qui était **arrivé** chez « pc » avant ce jour à 0 h, même effacé depuis ; rien de ce qui est
arrivé après. L'heure de la machine piratée ne compte pas. Écrivez `"2026-12-20 14:30"` pour une heure.
Vous avez 30 jours. Ici, `demarrer_apres` ne sert pas : « pc » vide sa corbeille à son heure, donc tout est
rendu avant de repartir. L'accord le dit.

Restaurez d'abord. Ensuite, si la machine assainie ne peut plus copier (dépôt plein de parasites, ou `R1713`
alors qu'aucun autre serveur n'a repris ces copies), faites-la repartir dans un dépôt neuf. Sur celle qui a
le disque :

```sh
sudo ruche disque mettre-de-cote /mnt/disque2/machine-2-*
sudo ruche disque accepter chez-pc            # ici, puis sur la machine assainie
```

Rien n'est effacé : le dépôt devient `machine-2-1.de-cote-<date>`. Il ne compte plus dans la part, plus rien
n'y vide la corbeille, et `ruche disque rendre` le lit toujours. Effacez-le à la main quand il ne sert plus.
La commande refuse tant qu'une machine s'en sert.

Une machine qui dit « attendez » sans jamais répondre est abandonnée au bout de 30 minutes (`R1742`) : les
autres copies passent.

**Le débit.** Sans réglage, Ruche mesure ce que le lien porte, puis envoie à la moitié. Pour mesurer, un
paquet de 16 Mio part à pleine vitesse, toutes les 10 minutes au plus. `debit_max = "5Mi"` dans le disque
fixe la limite, sans mesure. Une restauration n'est pas freinée.

**Le lien se coupe.** Ruche le rouvre et continue pendant quelques minutes. Au-delà, la copie échoue
(`R1742`) et n'est jamais dite faite. La suivante ne renvoie pas ce qui est arrivé, à 5 minutes de
travail près. Les deux machines doivent avoir un Ruche qui sait faire : sinon `R1742` le dit.

#### La machine des services est perdue

Ou sortie du cluster. Sur celle qui a le disque :

```sh
sudo ruche disque rendre /mnt/disque2/machine-2-1 --vers /mnt/usb/perdu     # --avant, au besoin
```

Le dépôt rendu, `/mnt/usb/perdu/machine-2-1`, est ordinaire : portez le dossier sur le serveur neuf et
[remontez-le](#remonter-un-serveur-entier) avec `--depuis /mnt/usb/perdu`, ou lisez-le avec `restic`.
`ruche restaurer --machine --depuis` prend un dossier, pas le nom d'une autre machine. Il faut la place
d'une seconde copie, et le dépôt d'origine ne change pas. Les fichiers portent leur date d'arrivée,
dont `--avant` se sert : si vous déplacez un dépôt vous-même, employez `cp -a`.

**Celle qui a le disque, ou une autre, marche encore ?** Elle garde l'état du cluster : `--cluster-perdu` est
refusé (`R1712`). Le serveur neuf vient dans ce cluster :

1. Si la machine perdue était le maître et que personne ne l'a remplacé, sur une machine de confiance qui
   reste : [`sudo ruche node sauver`](guide-cluster.md#les-autres-machines-sont-perdues-pour-de-bon). Il
   refuse (`R1525`) pendant la première minute. Sinon : `sudo ruche node evict <la perdue>`.
2. [Inscrivez le serveur neuf](guide-cluster.md#relier-à-la-main), puis déverrouillez-le.
3. Dans chaque service à reprendre, mettez `node = "<le neuf>"`, retirez de `vers` le disque perdu, puis
   `ruche apply`.
4. Sur le neuf, sans autre option : `sudo ruche restaurer --machine --depuis /mnt/usb/perdu`.

**Il ne reste qu'un témoin ?** Il n'ouvre pas les secrets et ne peut pas refaire le cluster. Arrêtez-y Ruche
(`sudo systemctl stop ruche`), remontez le serveur neuf avec `--cluster-perdu`, puis relancez Ruche sur le
témoin, [inscrivez-le de nouveau](guide-cluster.md#les-autres-machines-sont-perdues-pour-de-bon), et
`sudo ruche disque accepter` y rouvre son disque.

- **Remonté ainsi**, le serveur neuf ne marque que la copie rendue, pas le dépôt d'origine : l'ancien, s'il se
  rallume, y copie encore. Éteignez-le pour de bon.
- **Exclue du cluster**, une machine ne vient plus : son dossier et sa corbeille restent sur ce disque sans
  fin, à effacer à la main. Admise à nouveau, elle reçoit un autre numéro et ne voit plus ses anciennes
  copies : seul `ruche disque rendre` les donne.

### Dans un stockage S3

AWS, ou un service compatible comme MinIO : toutes les machines le joignent, et rien n'est à monter.

```toml
api = "ruche/v1"
kind = "disque"
name = "archive"
namespace = "plateforme"
type = "s3"
adresse = "https://s3.eu-west-3.amazonaws.com"
region = "eu-west-3"
seau = "mes-copies"                   # déjà créé
prefixe = "ruche"                     # facultatif : un dossier dans le seau
secret = "cle-s3"
usage = "sauvegarde"
```

La clé d'accès est un `secret` de `plateforme`, sur une seule ligne, `identifiant:clé` :

```sh
sudo ruche secret set cle-s3 -n plateforme     # tapée, jamais écrite dans la commande
```

**Préparez le seau pour qu'un pirate ne puisse pas y détruire vos copies.** Ruche ne le fait pas pour vous :

1. Activez le versionnage : un fichier effacé garde son ancienne version.
2. Faites une clé pour Ruche, avec ces droits et rien d'autre : `s3:ListBucket` et
   `s3:GetBucketVersioning` sur le seau ; `s3:GetObject`, `s3:PutObject` et `s3:DeleteObject` sur ses
   objets.
3. Refusez en plus, en toutes lettres (`"Effect": "Deny"`) : `s3:DeleteObjectVersion`,
   `s3:BypassGovernanceRetention`, `s3:PutBucketVersioning` et `s3:PutLifecycleConfiguration`. **Sur MinIO, c'est
   obligatoire** : sans ce refus, `s3:DeleteObject` efface aussi les anciennes versions.
4. Posez une règle qui efface les anciennes versions après 30 jours au moins
   (`NoncurrentVersionExpiration`). Sans elle, la place n'est jamais rendue. Ces jours s'ajoutent aux
   30 jours de la [corbeille](#la-corbeille).

`ruche disque` signale un seau sans versions, et une clé qui peut effacer les anciennes. S'il n'a pas pu le
vérifier, il le dit, avec la raison. Il ne vérifie pas les trois autres droits du point 3, ni la règle du
point 4.

- **Un `prefixe` par Ruche.** Les machines d'un même cluster le partagent. Un autre Ruche, sans lien avec
  celui-ci, doit avoir le sien : au même endroit, il refuse de copier (`R1744`) et n'y écrit rien.
- **Stockage chez vous** : `reseau_local = true`. Sans lui, une adresse privée est refusée, même si le nom
  en change plus tard. Il permet aussi `http://`, vers une adresse locale seulement : les copies restent chiffrées,
  et la clé d'accès ne circule pas, mais rien ne prouve que c'est le bon serveur. Les adresses 169.254.0.0/16 et
  fe80::/10 sont toujours refusées.
- **Sur une autre machine que les données** : si un service de ce serveur-ci est le stockage, les copies
  brûlent avec lui. Ruche ne le reconnaît pas. Il ne reconnaît pas non plus un seau déjà déclaré sous un
  autre nom de serveur (`R1710` compare ce qui est écrit).
- **Certificat de votre propre autorité** : ajoutez-la à celles du système
  (`/usr/local/share/ca-certificates/`, puis `update-ca-certificates`) de chaque machine.
- Le stockage doit savoir refuser de remplacer un fichier (`If-None-Match`). Sinon, Ruche s'arrête avant
  la première copie.
- Le processus qui copie n'a pas de réseau : Ruche lui ouvre des connexions vers cette adresse, et vers
  aucune autre.
- **Coût** : une copie de service sans rien de neuf fait 20 requêtes au plus jusque vers 16 Go de copies,
  puis une de plus par 16 Go ; et une de plus juste après une copie qui a apporté du neuf. La mesure en fait
  une quinzaine par heure et par machine. Pour cela, Ruche garde ce que chaque copie relit, chiffré, dans
  `/var/lib/ruche/cache-copies` : 1 Gio environ par stockage. Il l'efface s'il reste moins de 2 Gio, et
  dans l'heure quand le disque n'est plus déclaré. Effacer ce dossier est sans danger.
- **Coût de la vérification** : tout relire serait facturé. Chaque nuit, Ruche contrôle donc par la liste
  que chaque fichier est là, avec sa taille, et n'en relit que 64 Mio tirés au sort : 2 Go par mois et par
  machine au plus, et 64 Mio de plus par service et par semaine, listes de dossiers comprises. S'y ajoute la
  liste de tout le dépôt, relue chaque nuit : 3 Mo environ pour 60 000 petits fichiers. Une vingtaine de
  requêtes par nuit pour un petit dépôt, plus une par copie gardée, et jusqu'à 2 000 par essai de la semaine.
  Après un échec, Ruche attend la nuit suivante, et un tirage n'est payé qu'une fois par jour. Un fichier abîmé à taille égale peut donc rester longtemps
  inconnu : gardez une copie ailleurs. Voir [La vérification des copies](#la-vérification-des-copies).
- **Ce cache ne cache pas une panne** : la taille de chaque fichier est comparée à chaque copie, et trois fichiers,
  les plus anciennement relus, sont redemandés au stockage. Vérifier, restaurer et ranger ne s'en servent
  jamais.
- Avec `defaut = true`, il sert à toutes les machines : aucune autre ne peut alors avoir de disque par
  défaut (`R1707`).
- Chaque machine n'écrit que dans son dossier, `machine-<numéro>-…`, mais **la clé ouvre tout le seau** : une
  machine piratée peut effacer les copies des autres. Le versionnage permet de les remettre.
- `--avant` ne montre pas ici ce qui a été effacé, et se fie à la date écrite par la machine. Après un piratage,
  remettez d'abord les anciennes versions avec les outils du stockage.

### Sur un serveur NFS

Un NAS qui exporte un dossier en NFS 4.2 ou 4.1 : toutes les machines le joignent.

```toml
api = "ruche/v1"
kind = "disque"
name = "nas"
namespace = "plateforme"
type = "nfs"
serveur = "nas.maison"                # nom ou adresse
export = "/volume1/copies"            # le chemin que le NAS exporte
usage = "sauvegarde"
```

**Ne le montez pas vous-même** : Ruche le monte pour le seul processus qui copie, le temps de la copie.
Rien d'autre sur la machine ne le voit, et il n'y a aucun paquet à installer. Il faut le NFS 4 dans le noyau
de la machine (module `nfsv4`). Ruche demande la version 4.2 au serveur, puis la 4.1 s'il ne sait pas
mieux ; jamais la 4.0 ni la 3.

**Pas d'effacement différé.** Un pirate qui tient une machine peut détruire ses copies, et celles des autres
machines dans le même export. La [corbeille](#la-corbeille) ne l'arrête pas. `ruche disque` le rappelle.
Faites sur le NAS des instantanés (« snapshots ») que ces machines ne peuvent pas effacer, ou copiez aussi
[sur une autre machine](#sur-le-disque-dune-autre-machine) ou [dans un S3](#dans-un-stockage-s3).

- **Un export par Ruche.** Les machines d'un même cluster le partagent. Un autre Ruche, sans lien avec
  celui-ci, doit avoir le sien : au même endroit, il refuse de copier (`R1744`) et n'y écrit rien.
- **Sur une autre machine que les données** : Ruche ne voit pas qu'un export est le sien, ni que deux noms, ou
  un nom et une adresse, mènent au même serveur.
- **Droits** : n'exportez ce dossier qu'à vos machines Ruche. La plupart des serveurs ramènent `root` à
  `nobody` (`root_squash`) : gardez ce réglage, et donnez le dossier à `nobody`, fermé aux autres
  (`chown nobody`, `chmod 700`).
- **Ce que voit le serveur** : des fichiers chiffrés, leur taille et leur date. Le NFS lui-même n'est ni
  chiffré ni protégé par un mot de passe : gardez-le sur votre réseau. `ruche apply` prévient si `serveur` est une
  adresse publique (`W0250`) ; il ne le sait pas si c'est un nom.
- **Le serveur ne répond plus** : la copie en cours est abandonnée (`R1720`), en quelques minutes. Les services,
  les autres disques et l'arrêt de Ruche n'attendent pas. À son retour, il n'y a rien à réparer.
- Avec `defaut = true`, il sert à toutes les machines : aucune autre ne peut alors avoir de disque par
  défaut (`R1707`). Chacune écrit dans son dossier, `machine-<numéro>-…`.
- `--avant` se fie à la date écrite par la machine, et ne montre pas ce qui a été effacé.

### Bases de données

Les fichiers d'une base qui écrit ne se relisent pas toujours. Donnez-lui une commande
d'export, lancée dans son conteneur : ce qu'elle écrit sur sa sortie est la copie.

```toml
[sauvegarde]
vers = ["coffre"]
export = ["bash", "-o", "pipefail", "-c",
  "pg_dumpall -U postgres --clean --if-exists --restrict-key=ruche | grep -vE '^(CREATE|ALTER|DROP) ROLE (IF EXISTS )?postgres( |;)'"]
```

**Si la commande contient un tube (`|`), gardez `bash -o pipefail`** : sans lui, seul le dernier
programme compte, et l'échec de `pg_dumpall` passerait pour une réussite.

Il faut une instance prête : un service qui tourne mais ne répond plus à sa sonde n'est pas exporté
(`R1722`). Rien n'est gardé si :

- la commande échoue, ou le conteneur s'arrête en route ;
- elle réussit sans rien écrire ;
- un programme qu'elle a lancé écrit encore 30 s après elle ;
- le tout dure plus de 6 h.

Ce que la commande écrit sur sa sortie d'erreur ne s'affiche que chez celui qui lance la copie :
ni le journal ni l'état ne le gardent.

Avec plusieurs `copies`, une seule instance prête fait l'export. Un service à volume n'en a qu'une
(`R0217`). `export` se lance dans le conteneur principal, jamais dans un conteneur ajouté.

Sans export, `arret = true` arrête le service, conteneurs ajoutés compris, le temps de copier ses
fichiers, puis le relance, même si la copie échoue. S'il a tourné pendant la copie, rien n'est gardé. **Il reste arrêté 1 h au
plus, tous disques compris** : au-delà, il repart et la copie échoue (`R1723`). C'est le cas d'un volume trop gros, ou
d'un disque des données qui se fige : employez alors `export`, ou une copie sans arrêt.

Si vous arrêtez Ruche pendant ce temps, il relance d'abord le service, et attend 10 s au plus
qu'il tourne. **Au-delà, après `systemctl stop ruche`, le service reste arrêté jusqu'à
`ruche unlock`** : cet arrêt fait oublier la clé maître à la machine. Après un plantage ou un
`systemctl restart ruche`, il repart tout seul.

Ruche signale une base PostgreSQL, MySQL ou MariaDB copiée en marche, sans `export` ni `arret`.

### Un volume hors des copies

`dossiers` ne copie que ce qu'il nomme, et `export` que la base. Si un volume à garder reste dehors,
`ruche apply` le dit (`W0249`), puis chaque copie (`↳`). Ajoutez-le à `dossiers`, mettez-le dans un
autre service, ou écrivez `ephemere = true` si son contenu peut se perdre.

### Un verrou ou un index abîmé

- Un verrou illisible arrête les copies 30 min au plus : ensuite, Ruche l'ignore, comme un verrou
  périmé. Pour ne pas attendre, si rien ne copie sur ce disque : `restic unlock --remove-all`. Un
  verrou vide ne compte pas.
- Le verrou laissé par une copie ou un ménage de cette machine, coupé net, est enlevé tout de suite par
  la copie suivante. Tout autre verrou compte 30 min : celui de `restic`, d'une autre machine, ou d'avant
  un redémarrage de celle-ci, car une machine clonée aurait le même.
- Un index illisible arrête les copies et les restaurations de ce dépôt : `restic repair index` le
  refait à partir des données.

Le mot de passe à donner à `restic` : [Lire les copies sans Ruche](#lire-les-copies-sans-ruche).

### Un disque qui ne répond plus

La copie est abandonnée (`R1720`) si le disque ne répond pas en 60 s au début, puis s'il n'avance
plus pendant 10 min ; 2 min si le service est arrêté (`arret = true`). Un disque lent n'est pas
abandonné : il suffit qu'il avance de 4 Mio dans ce délai. Le service repart, et les copies
suivantes ont leur tour. Tant que l'abandonnée n'a pas lâché ce disque, elles échouent
aussitôt.

### Le bon disque

Un disque débranché laisse un dossier vide : y copier remplirait le disque du serveur en
faisant croire que tout va bien. Ruche refuse donc :

- un dossier où il ne retrouve pas ses copies (`R1703`) ;
- pour la première copie, un dossier du même système de fichiers que le système ou les données
  (`R1721`). Une autre partition du même disque passe : vérifiez que c'est bien un autre disque.

Vérifiez avec `findmnt <dossier>`. Si le disque est neuf, ou si ce dossier est vraiment celui que
vous voulez :

```sh
sudo ruche disque accepter coffre
```

Sur le disque, chaque machine a son dossier, `machine-<numéro>-<numéro de clé>` : c'est lui, le
« dossier du dépôt » dans la suite.

## Où en sont les copies

```console
$ sudo ruche sauvegarde
SERVICE           COPIE LOCALE                 COPIE AILLEURS  ESSAI                            REPRISE ESTIMÉE
ruche/machine     2026-12-28 à 03:00 (coffre)  -               -                                -
maison/site/base  2026-12-28 à 03:01 (coffre)  -               ✓ hier 11:42, contenu identique  40 s
maison/site/docs  2026-12-28 à 03:02 (coffre)  -               ✓ hier 16:05, 1 Gio sur 42 Gio   config 5 s, le reste 35 min
maison/site/web   -                            -               -                                -
  ⚠ aucune sauvegarde : ses données ne sont copiées nulle part

Projet maison/site relancé à part : ✓ hier 18:20, 3 service(s) prêts
```

- « Locale » : sur un disque de cette machine. « Ailleurs » : sur celui d'une autre machine, ou dans
  un stockage S3 ou un serveur NFS. Les disques ne sont pas lus : c'est ce que Ruche sait de ses dernières copies.
- `⚠ incomplète`, `⚠ échec` : la dernière copie n'est pas sûre ; la ligne dit de quand date la
  dernière bonne, et la suite dit pourquoi. « Nouvel essai » : Ruche recommencera seul à cette heure.
- « Essai » : la dernière fois que la copie d'une base a été [rechargée à part](#lessai-de-chaque-semaine), ou
  qu'une part des fichiers a été relue et comparée. `✓` seulement si c'est bon, et depuis moins de 8 jours ;
  pas non plus si le contenu n'est [pas comparable](#lessai-de-chaque-semaine).
- « Reprise estimée » : le temps que prendrait `ruche restaurer`, d'après ce qui a été mesuré ici
  ([comment](#la-reprise-estimée)). « Inconnue » tant que rien n'a été mesuré.
- « Projet … relancé à part » : le dernier [essai d'un projet entier](#essayer-un-projet-entier).
- **`⚠ aucune sauvegarde`** : ce service a des données, et rien ne les copie. `ruche apply`
  (`W0245`) et `ruche status` le disent aussi. Déclarez un disque avec `defaut = true`, ou
  `[sauvegarde]` dans le service ; si ces données ne comptent pas, `ephemere = true` sur le volume.
- Chacun voit les services qu'il peut lire ; l'état de Ruche, l'administrateur seulement.
  `--json` pour un script.
- Au démarrage d'un cluster, une machine ne sait pas encore ce qu'elle fait tourner : elle ne dit alors
  rien des horaires.

Sous le tableau vient ce qui ne va pas, une ligne par problème et quoi faire :

```console
✗ maison/site/base : copies prévues manquées sur « coffre » (R1680) : 2 passages de suite, depuis le …
  = aide : …
```

`ruche status`, `ruche doctor`, `ruche monitor` et les [alertes](guide-sante.md#être-prévenu-sur-son-téléphone)
disent la même chose : [tous les codes](guide-sante.md#sauvegardes). Sans disque de sauvegarde, rien de tout cela.

`sudo ruche sauvegarde lister base -n maison/site` relit les disques et donne le numéro, la date et
la taille de chaque copie du service.

## Le ménage des vieilles copies

Une fois par jour et par disque, après une copie réussie, Ruche retire les vieilles copies. Il garde,
pour chaque service et pour l'état de Ruche, la dernière copie :

- de chacun des 7 derniers jours qui en ont une ;
- de chacune des 4 dernières semaines qui en ont une (du lundi au dimanche) ;
- de chacun des 6 derniers mois qui en ont un.

Jours, semaines et mois sont ceux de l'heure UTC. Restent aussi, quoi qu'il arrive :

- la dernière copie complète, même très vieille. Une copie incomplète n'en fait jamais partir une complète ;
- une copie datée du futur ;
- les copies d'une autre machine, celles faites par `restic`, et celles qu'il a étiquetées ;
- les dépôts d'avant un `ruche sauvegarde cle --renouveler` : effacez-les à la main ;
- les copies faites sous un ancien nom de la machine.

Un service supprimé garde donc ses dernières copies, sans limite de temps.

Pour garder une copie pour toujours : `restic -r <dossier du dépôt> tag --add garder <numéro>`.

Le ménage passe après tout le monde : il attend qu'aucune copie ni restauration ne se serve du
disque, et s'arrête si l'une d'elles arrive. Il reprend plus tard.

### Une copie qui rétrécit

Si une copie fait moins de la moitié de la précédente, rien n'est plus retiré pour ce service : ses
données ont peut-être été perdues, et les bonnes copies sont alors les vieilles. `ruche status` et
`ruche sauvegarde` le disent. Vérifiez le service, puis, si c'est voulu (la commande montre ce que vous
acceptez, avec les tailles, et demande de taper « accepter ») :

```sh
sudo ruche sauvegarde accepter base -n maison/site
sudo ruche sauvegarde accepter machine -n ruche       # l'état de Ruche
```

Ce que vous avez accepté est retenu sur cette machine seulement. Après un `ruche restaurer --machine`, le
serveur neuf l'a oublié : les mêmes alertes peuvent revenir, vérifiez et acceptez de nouveau.

### La corbeille

Rien n'est effacé tout de suite. Ce qui est retiré va dans `corbeille/<date>/`, dans le dossier du
dépôt, et y reste 30 jours. **Sa place n'est donc rendue qu'après 30 jours.**

Ces jours sont comptés de ménage en ménage, 7 au plus d'un coup, et non d'après l'heure seule : une
horloge qui saute ne vide pas la corbeille. Un disque rarement branché la vide donc bien plus tard. Si des
données gardées sont [abîmées](#quand-le-ménage-refuse), le délai passe à 60 jours.

Pour remettre toutes les copies de la corbeille, quand rien ne copie sur ce disque, dans un terminal
root. Il faut autant de place libre que la corbeille en prend (`du -sh corbeille`, puis `df -h .`) :

```sh
cd /mnt/coffre/machine-1-1
cp -a corbeille/*/. .
restic -r . check                     # avec le mot de passe de `ruche sauvegarde cle`
```

Prenez bien toutes les dates : une copie retirée un jour partage des données avec celles des jours
suivants. Elles reviennent dans `ruche sauvegarde lister` et se restaurent. Le ménage suivant les
retirera de nouveau : étiquetez celles à garder. Un `restic prune` lancé entre-temps peut avoir effacé
une partie de leurs données.

Un paquet qui ne sert plus qu'en partie est récrit sans ce qui est de trop. Cela prend d'abord de la
place : le ménage y va petit à petit, et ne récrit plus rien sous 5 % de libre.

Disque plein ? Le ménage se fait quand même, sauf ce qui demande de la place. Pour en avoir tout de
suite, vous pouvez effacer le dossier `corbeille` : les copies gardées n'en ont pas besoin, mais celles
qui ont été retirées sont alors perdues.

### Quand le ménage refuse

Il ne retire rien s'il n'est pas sûr de lui. `ruche sauvegarde` et `ruche status` disent pourquoi :

- **le dépôt sert à quelqu'un** (`R1740`) : `restic`, ou une autre machine. Il réessaie seul, et
  `ruche status` n'en parle que si cela dure depuis 20 h.
- **des données sont abîmées** (`R1741`, avec le nom du service) : les vieilles copies de ce service
  restent toutes, celles des autres sont triées comme d'habitude.
  1. Relancez une copie du service : elle renvoie ce qui est abîmé, si le service l'a encore.
  2. Le ménage du lendemain le voit, et l'alerte part.
  3. Si elle reste, le service n'a plus ces données. `accepter` montre combien de blocs sont abîmés, et
     dans quelles copies ; restaurez ailleurs ce qui peut l'être, puis renoncez au reste :
     `sudo ruche sauvegarde accepter base -n maison/site`. Si d'autres blocs s'abîment ensuite, une
     nouvelle alerte le dit.
- **un index, une copie ou un dossier ne se lit pas** (`R1741`) : rien n'est plus retiré, pour personne.
  Un index : `restic repair index`. Une copie illisible : effacez son fichier dans `snapshots/`, elle est
  perdue de toute façon. Sinon, `restic check` dit quoi.
- **la date a sauté de plus de 31 jours depuis le dernier ménage** (`R1741`) : vérifiez l'heure
  (`timedatectl`). Si elle est bonne, il n'y a rien à faire : le ménage reprend à la prochaine copie d'un
  autre jour, même des mois plus tard. Un disque branché moins d'une fois par mois est donc nettoyé une
  fois sur deux.
- **la plupart des copies sont datées du futur** (`R1741`) : remettez la machine à l'heure.

## La vérification des copies

Un disque peut abîmer ce qu'il garde sans rien dire. Ruche le cherche seul, chaque jour à partir de 2 h UTC,
ou plus tard si la machine était éteinte. Rien à régler, et rien ne tourne sans disque de sauvegarde.

| Où est le disque | Chaque nuit |
|---|---|
| sur cette machine, ou un NFS | un trentième de chaque dépôt est relu en entier : tout l'est en 30 jours, même s'il grandit |
| sur une autre machine | c'est elle qui relit, sans la clé, et qui laisse à la vôtre le nom des fichiers abîmés |
| dans un S3 | présence et taille de tout, et 64 Mio relus au hasard ([coût](#dans-un-stockage-s3)) |

- **Chaque semaine**, au moment de [son essai](#lessai-de-chaque-semaine), pour chaque service et chaque disque, des fichiers tirés au sort sont récupérés de la
  dernière copie et comparés à ce qu'elle annonce : 3 % de la copie au plus, 2 000 fichiers au plus, et jamais
  plus de 1 Gio lu (256 Mio depuis une autre machine, 64 Mio depuis un S3). Vos fichiers d'aujourd'hui ne servent pas : ils ont
  le droit d'avoir changé. Un export de base n'est pas concerné.
- **Un gros fichier peut n'être jamais tiré au sort** : sous 270 Mio de copie environ, un seul de ses blocs peut
  dépasser les 3 %. Un petit fichier est alors pris à sa place. La relecture de nuit couvre ce gros fichier, sauf dans
  un S3, où seul le tirage de 64 Mio peut le voir abîmé.
- **Un bloc qui a disparu** ne se voit pas en relisant ceux qui restent : une fois par semaine, Ruche compare aussi
  la liste de ses blocs à ce qui est sur le disque.
- **Une erreur de lecture** est relue avant d'être dite. Un fichier que le disque refuse n'arrête pas les
  autres ; si plus rien ne se lit, Ruche ne dit pas les copies abîmées, il réessaie la nuit suivante.
- **Vos services d'abord** : 32 Mio par seconde au plus, et jamais plus de la moitié du temps du disque. Une
  copie, un ménage, une restauration ou un essai l'arrêtent en une seconde environ ; elle reprend où elle en était, même après un
  redémarrage. À ce débit, 80 To tiennent en 30 jours.
- Une machine qui se sert de ses copies chez vous n'en suspend que la relecture, une heure par jour au plus.
- **Les anciens dépôts**, d'avant `cle --renouveler`, sont relus aussi, mais jamais réparés.
- Verrouillé, Ruche relit quand même. Comparer des fichiers et réparer attendent `ruche unlock`.

### Un disque qui abîme ses copies

Ruche répare seul, la nuit suivante, si le service est copié sur deux disques. Il reprend de l'autre ce qui
manque, et ne l'accepte que si c'est exactement le même contenu. Il écrit le bon bloc, le relit, et
seulement ensuite le ménage passe l'ancien à la [corbeille](#la-corbeille). Rien n'est effacé avant, et une
coupure ne fait rien perdre. Jusqu'à ce ménage, après la prochaine copie, `restic check --read-data` se plaint
encore de l'ancien bloc : vos copies sont pourtant réparées.

Une nuit répare 4 Gio au plus sur un disque de la machine, 256 Mio ailleurs. S'il en reste, `W1690` le dit et
la nuit suivante continue, chaque bloc à son tour.

Ce qui ne se répare pas est dit (`W1690`), avec les services et les copies touchés :

1. `sudo ruche sauvegarde lancer <service> -n <namespace>` : la copie renvoie ce que le service a encore, au lieu de
   le croire présent. L'alerte part la nuit suivante.
2. Si elle reste, le service n'a plus ces données : voir [Quand le ménage refuse](#quand-le-ménage-refuse).
3. Regardez le disque : `sudo smartctl -a /dev/sdX`. Un disque qui a abîmé un fichier en abîmera d'autres.

- Un **dossier** abîmé, c'est-à-dire la liste de ses fichiers, ne se reprend de l'autre disque que si sa
  liste y est identique. Avec un fichier de plus de 512 Kio dedans, elle ne l'est pas : c'est la prochaine copie
  qui la récrit. L'autre disque, lui, restaure toujours tout.
- **Le fichier d'une copie** (`snapshots/…`) ne se reprend pas d'un autre disque : `W1690` dit combien de copies
  ne s'ouvrent plus. Les autres copies restent bonnes.
- **Un index ou une clé** : `restic repair index` refait un index. Une clé perdue ne se refait pas.
- La machine qui prête son disque dit seulement combien de fichiers sont abîmés, et de quelle machine.
- `W1691` : un dépôt n'est plus relu depuis 30 jours. Laissez le disque branché quelques heures de suite.

## Restaurer

```sh
sudo ruche restaurer base -n maison/site
```

Réservé aux administrateurs de la plateforme, et inscrit dans l'audit avant de commencer, puis avant
l'échange. Dans l'ordre :

1. Ruche prend la dernière copie, sur le disque de la machine d'abord. Si elle manque ou si elle est
   abîmée, il essaie les autres disques ; si leur copie est plus ancienne, il le dit.
   S'il ne sait pas de quand datent les copies d'un disque, comme sur un serveur remonté, il les
   regarde et prend la plus récente.
2. Il la relit et la vérifie dans un **volume neuf**, à côté de l'ancien. Le service continue. Il
   faut donc la place d'un second volume : sinon, `R1727` avant de commencer.
3. Une copie par `export` est rechargée dans une instance à part, sans réseau, par la commande
   [`[load]`](reference-objets.md#load) du service. Ruche refait l'export et le compare à la copie.
4. **Il demande l'accord** : date et taille de la copie, et ce qui sera perdu (« tout ce qui a été
   écrit depuis 03:00 »). Jusque-là, Ctrl-C ou toute autre réponse ne change rien.
5. Le service s'arrête, les volumes sont échangés, il redémarre. **S'il ne redevient pas prêt,
   l'ancien volume revient tout seul** (`R1732`). Il a 5 minutes pour l'être, plus son `start_period`
   ou le `max` de son `[demarrage]`.

L'ancien volume est gardé 7 jours, et prend de la place pendant ce temps. Ces jours se comptent Ruche
en marche : machine éteinte, ils n'avancent pas. Après un échec (`R1732`), c'est le volume restauré qui
est gardé 7 jours : comptez aussi sa place. Pour revenir à l'ancien :

```sh
sudo ruche restaurer base -n maison/site --annuler
```

Ce qui a été écrit depuis la restauration est alors gardé 7 jours à son tour. `--annuler`, dans un
autre terminal, arrête aussi une restauration qui attend l'accord. Il refuse (`R1731`) si un des volumes
gardés a disparu.

- `--annuler` alterne entre les deux derniers volumes. Les plus anciens sont dans `_gardes`, au chemin
  affiché.
- Un service sans ancien volume : `--annuler` le remet sans ce volume, il en recréera un vide.
- Un volume gardé que Ruche ne connaît plus est signalé par `ruche status`, et jamais effacé.
- Si la liste de ce que Ruche a gardé ne se lit plus, les services à volumes restent arrêtés jusqu'au
  redémarrage de Ruche ; c'est dit.

| Option | Effet |
|---|---|
| `--copie 1f3a9c2e` | une copie plus ancienne ; les numéros : `ruche sauvegarde lister` |
| `--depuis usb` | ce disque, et lui seul |
| `--avant 2026-12-20` | rien de plus récent ; sur [le disque d'une autre machine](#sur-le-disque-dune-autre-machine), même ce qui a été effacé depuis, et `demarrer_apres` n'y sert pas |
| `--renoncer` | n'attend plus les fichiers qui arrivent encore ([repartir avant la fin](#repartir-avant-la-fin)) |

- **Copie incomplète** : la commande liste ce qui manque, donne la dernière copie complète s'il y en
  a une, et demande de taper « restaurer quand même ».
- **Disque de sauvegarde plein ou en lecture seule, verrou abîmé, ou autre programme qui s'est réservé
  le dépôt** : la restauration marche, sans verrou, et le dit. N'effacez pas de copies avec `restic`
  pendant ce temps.
- Un volume que la copie ne contient pas reste comme il est ; c'est dit avant l'accord.
- **Copie abîmée** : si une plus ancienne la remplace, ou si une copie illisible était peut-être la
  dernière, c'est dit avant l'accord, avec les dates.
- **Copie datée du futur** : l'horloge d'ici ou celle d'alors est fausse. Regardez les autres copies avec
  `ruche sauvegarde lister` avant de dire oui.
- Les fichiers reviennent avec propriétaires, droits, dates et attributs. Un attribut `trusted.*`
  ne revient pas, et c'est signalé. Les tubes et sockets ne sont pas copiés : l'application les
  recrée.
- Si Ruche s'arrête en route, le service retrouve au démarrage un volume entier : l'ancien tant que
  l'échange n'est pas fini, le restauré ensuite. `--annuler` revient alors à l'ancien.
- **Les volumes d'avant n'ont pas pu être remis** (`R1735`) : le service reste arrêté, `ruche status` dit
  pourquoi. `--annuler`, ou un redémarrage de Ruche, réessaie.
- Taille seulement annoncée (copie faite par `restic`, ou par un Ruche d'avant) : si la place semble
  manquer, Ruche avertit sans refuser.
- **Après `ruche sauvegarde cle --renouveler`**, les copies d'avant restent dans la liste et se restaurent
  avec `--copie`, sans les anciennes parts. N'effacez pas l'ancien dépôt trop tôt.
- Le service doit encore être déclaré, avec les mêmes volumes. L'état de Ruche (`ruche/machine`)
  revient avec [le serveur entier](#remonter-un-serveur-entier).

### Repartir avant la fin

`demarrer_apres`, dans `[sauvegarde]`, nomme les dossiers qui suffisent au service pour démarrer
([exemple](guide-sauvegarde.md#repartir-avant-la-fin)). La restauration a alors deux temps :

1. Le volume neuf reçoit **tous** les dossiers, avec leurs droits, et les fichiers de ceux de
   `demarrer_apres`. Puis l'accord, l'échange et l'attente du service, comme d'ordinaire : s'il ne repart
   pas, l'ancien volume revient.
2. Pendant qu'il tourne, `ruche __coffre`, enfermé, relit et vérifie le reste. Il prépare chaque fichier
   hors du volume, dans `volumes/<projet_service>/.suite`, puis l'y met d'un seul renommage. Cet atelier est
   chiffré comme le volume, et compte dans sa `size`.

| L'application a… | Alors |
|---|---|
| créé ou modifié le fichier | le sien reste |
| effacé un fichier déjà arrivé | il ne revient pas |
| effacé, déplacé ou refait un dossier | les fichiers qui devaient y arriver n'arrivent pas, et sont comptés comme manquants |
| remis à la place d'un dossier un autre, plus ancien, du même volume | de même : Ruche suit le dossier, pas son nom |
| remplacé un dossier par un lien | rien n'est écrit à travers |
| créé puis effacé un fichier **pas encore arrivé** | celui de la copie arrive : Ruche ne peut pas le savoir |

- **Coupures** : Ruche, la machine ou le disque peuvent s'arrêter n'importe quand. Au retour, seul un petit lot
  est à refaire ; un très gros fichier coupé en route reprend à son début.
- **Service arrêté ou mis à jour** : le reste arrive quand même. **Service supprimé** : le reste attend qu'il soit
  déclaré à nouveau.
- **`--annuler`** remet l'ancien volume. L'incomplet est gardé 7 jours avec ce qui lui manque : un second
  `--annuler` y revient, et la suite continue : le ménage garde la copie d'où elle vient. L'ancien
  volume ne vieillit pas tant que tout n'est pas arrivé.
- **Copies** : refusées pour ce service jusqu'à la fin (`R1750`), à la main comme à l'heure fixe. Le ménage du
  disque d'où viennent les fichiers attend aussi.
- **Plusieurs volumes** : chacun a sa suite. En restaurer un seul, avec une copie qui ne contient que lui,
  n'arrête pas celle des autres.
- **Fichier illisible dans la copie, ou dossier disparu du volume** : les autres arrivent. `ruche status`,
  `ruche sauvegarde` et l'accord d'une autre restauration disent combien manquent ; `ruche sauvegarde` nomme les
  premiers. Les copies du service se disent incomplètes, et le ménage garde la dernière complète, jusqu'à
  `--renoncer`. Si c'est la liste des dossiers qui ne se lit pas, la suite attend.
- **`--renoncer` est définitif** : ni la suite, ni la liste de ce qui manque ne reviennent, et le ménage peut
  retirer la copie. `ruche restaurer` avec `--copie` la rend encore, en entier, tant qu'elle existe.
- **Un disque figé tient la suite** : une autre restauration, `--annuler` et `--renoncer` attendent une minute,
  puis refusent (`R1720`) sans rien toucher. Deux processus n'écrivent jamais dans un même volume.
- **Le disque ne répond pas** : elle réessaie seule, toutes les 10 minutes au plus. Elle ne passe pas à la
  copie d'un autre disque.
- **Tant qu'elle dure, aucun ménage sur ce disque**, pour aucun service : il se remplit. Bloquée, elle le dit dans
  `ruche status`. Si le disque ou la copie ne reviendra pas : `--renoncer`.
- La date d'un dossier change quand un fichier y arrive. Jusqu'à la fin, un fichier qui a plusieurs noms (lien dur)
  en montre un de plus.
- Un dossier de `demarrer_apres` absent de la copie, ou `--avant` sur le disque d'une autre machine : tout est
  rendu avant de repartir, et c'est dit avant l'accord.

### Recharger une base

`[load]` doit accepter ce que `export` écrit. Avec l'export [ci-dessus](#bases-de-données) :

```toml
[load]
command = ["psql", "-U", "postgres", "-d", "postgres", "-v", "ON_ERROR_STOP=1"]
```

L'instance à part n'a pas les conteneurs ajoutés du service : la base doit démarrer sans eux.

Sans `[load]`, une copie par `export` ne se restaure pas (`R1729`). Si le nouvel export n'est pas
identique à la copie, Ruche le dit avant l'accord : la base peut dater ou trier autrement ses
exports, contrôlez-la après la restauration.

### L'essai de chaque semaine

Une copie jamais rechargée ne vaut peut-être rien. Une fois par semaine, Ruche prend la dernière copie
de chaque base qui a un `export` et un `[load]`, et fait la première moitié de `ruche restaurer` :
instance à part, sans réseau, volumes neufs, nouvel export, comparaison. Puis il efface tout. Ni le
service ni ses volumes ne sont touchés, rien n'est lu ni écrit dans la base en service.

Un service copié par ses fichiers suit le même calendrier : une part en est relue sur chacun de ses
disques et comparée à ce que la copie annonce ([combien](#la-vérification-des-copies)). Une différence est
réparée la nuit suivante, puis essayée de nouveau ; sinon, `W1690`.

- **Quand** : toujours au même moment de la semaine, tiré du nom du service. Machine éteinte : au
  retour, une seule fois. Un service neuf attend son premier moment.
- **Un service à la fois**, chaque machine pour les siennes. Une copie, une restauration, un arrêt ou une
  mise à jour de Ruche passe devant : l'essai s'arrête et reprend plus tard.
- **Reporté** s'il ne resterait pas 10 % de la mémoire libre, ou, la base écrite une seconde fois, 10 % du
  disque des volumes (20 Gio au plus). Si l'une ou l'autre vient à manquer en route, il s'arrête et rend tout.
  Des fichiers sont comparés sans rien écrire : un disque des volumes presque plein ne les gêne pas.
  De même si le disque de sauvegarde n'est pas là, refuse l'accès ou cesse de répondre en route, si l'image du
  service ne s'obtient pas, ou si l'essai n'a pas fini en 24 h (retenté le lendemain). Rien n'est alors dit de la
  copie. Sinon, il est retenté après 1 h, puis de moins en moins souvent, au moins une fois par jour. Deux
  semaines sans essai : `W1689`.
- **Vos services d'abord** : processeur au poids le plus bas, et 64 Mio lus et autant d'écrits par seconde au
  plus sur le disque des volumes. Ce frein demande le contrôleur `io` des cgroups et un disque simple, comme
  `debit_disque` ; sinon, le journal dit « disque de l'essai non freiné » et l'essai a lieu quand même. Une vraie
  restauration n'est pas freinée. Un essai ne compte dans le quota d'aucune équipe.
- **Une base sur plusieurs disques** : chacun son tour. Celui dont la copie était mauvaise passe d'abord, une semaine
  sur deux, et toujours si vous lancez l'essai à la main. Une mauvaise copie reste dite tant qu'une autre du
  même disque n'est pas passée ; « non comparable » n'y suffit pas après un « contenu différent ».
- **Le résultat reste sur cette machine**, avec la durée, pour les 10 derniers. Aucune donnée : des
  tailles et des nombres de lignes.

À la main, par un administrateur : `sudo ruche sauvegarde essayer base -n maison/site`, avec
`--depuis usb` pour choisir le disque.

```console
✓ maison/site/base : copie du 2026-12-28 à 03:01 (« coffre ») rechargée, contenu identique ; 12 Mio en 21 s
```

**Contenu différent** (`W1688`) : la suite donne les lignes et les tailles. Moins de lignes une fois
rechargée : `[load]` en perd. Plus de lignes : l'export de la copie était coupé, recopiez. Pour voir
lesquelles, comparez l'export de la copie, tiré par restic
([comment](guide-sauvegarde.md#6-tout-est-perdu-sauf-le-disque)), à celui de la base. Ne comptent pas :
la date et la version que `pg_dump` et `mysqldump` écrivent dans leur en-tête et leur dernière ligne, et les mêmes
lignes dans un autre ordre. Juste après une mise à jour majeure de la base, l'export peut s'écrire autrement : recopiez,
puis essayez de nouveau.

**Contenu non comparable** : la copie se recharge, mais votre `export` change à chaque fois, même sans rien toucher (il
écrit une date, par exemple). Ruche ne peut pas dire si tout y est, et n'affiche pas de `✓`. S'il manque nettement
plus que ce qui change d'un export à l'autre, c'est `W1688`. Pour être fixé, retirez de l'export ce qui change.

Un `export` qui oublie toujours les mêmes données donne deux fois la même chose : l'essai le dit identique.
Relisez votre commande, il ne peut pas la juger.

### Essayer un projet entier

```sh
sudo ruche sauvegarde essayer -n maison/site
```

Sans nom de service, c'est tout le projet : un mot avant `-n` est toujours un service, même s'il porte le
nom du projet. Ruche rend la dernière copie de chaque service dans des volumes neufs, puis lance tous les
services ensemble, à part. Ils se joignent par leurs noms, comme en vrai, et chacun doit devenir prêt
d'après sa propre sonde. Celui qui s'arrête parce que la base n'est pas encore là est relancé. À la fin, tout
est effacé.

```console
✓ base : copie du 2026-12-28 à 03:01 (« coffre »), prêt en 21 s
✓ web : prêt en 34 s
✓ maison/site : 2 service(s) prêts, en 62 s ; tout est effacé
```

- **Rien ne sort.** Le projet à l'essai a son propre réseau, que rien ne relie à celui de la machine : ni
  courriel, ni paiement, ni appel, même vers un domaine d'un `envol`. Aucun port n'est ouvert.
- **Les secrets sont les vrais**, sinon les services ne démarreraient pas. Ils ne sont donnés qu'à ces
  instances. Ce qu'elles écrivent n'est ni montré ni gardé : en cas d'échec, vous avez le code et ce que
  dit la sonde.
- **Vos services et leurs volumes ne sont pas touchés**, et continuent de tourner.
- **La place et la mémoire sont comptées avant** : ses données une seconde fois, et toutes les limites
  `memory` du projet, en laissant 10 % de la mémoire et du disque libres (20 Gio de disque au plus). Sinon il
  est refusé, sans rien commencer.
- Une copie, une restauration, une mise à jour ou un arrêt de Ruche l'arrête. Si Ruche est tué, le
  démarrage suivant efface ce qui reste.
- `⚠` : tout est prêt, mais une restauration perdrait quelque chose ; la ligne dit quoi.

Ruche ne le lance jamais seul. Ce qu'il ne montre pas :

- Un service à qui il faut Internet, ou un service d'un autre projet, pour démarrer échoue ici, et ce n'est
  pas la faute de la copie.
- Les tâches, les conteneurs ajoutés et les services arrêtés ne sont pas lancés ; un service à plusieurs
  copies n'en a qu'une. La réponse les nomme.
- Un volume sans copie démarre vide : c'est dit.
- Entre eux, les services à l'essai se joignent sur tous leurs ports, déclarés ou non.
- Un projet dont une partie tourne sur une autre machine ne s'essaie pas (`R1724`).

### La reprise estimée

Ruche ne devine rien : il retient la durée de la dernière vraie mesure, par disque.

- **Une base** : toute la recharge à part, celle d'un essai ou d'une restauration.
- **Des fichiers** : la dernière restauration ; à défaut, la vitesse de lecture du dernier essai.
- **Avec `demarrer_apres`**, deux temps : avant que le service reparte, puis pour le reste.
- **« Inconnue »** : jamais mesuré, ou la mesure est trop petite pour la taille d'aujourd'hui, ou le service
  est passé des fichiers à un `export` depuis, ou l'inverse.

Le premier disque de `vers` compte. Le temps de donner votre accord et celui que met le service à
démarrer n'y sont pas. Juste après une copie, un essai peut lire plus vite que le disque : l'estimation est
alors trop courte. Une grosse base peut au contraire revenir plus vite que dit : son essai est freiné, sa
restauration non.

## Remonter un serveur entier

Le serveur a brûlé, il reste son disque de sauvegarde et 2 de ses 3 parts. Sur une machine neuve :

1. Éteignez l'ancien serveur **pour de bon**, s'il existe encore.
2. [Installez Ruche](guide-installation.md), sans rien déclarer. Laissez de côté les 3 parts qu'il
   donne : elles ne serviront plus.
3. Montez le disque de sauvegarde, puis :

```sh
sudo ruche restaurer --machine --depuis /mnt/coffre
```

La commande demande **2 parts de l'ancien serveur**, puis montre ce que contient la copie, sans rien
changer : sa date, chaque service et la date de sa dernière copie, les images que leur registre n'a
plus, un processeur différent, les disques de l'ancien qui ne sont pas branchés. Elle demande ensuite le nom de l'ancien serveur, pour confirmer qu'il
est éteint. Après seulement :

1. l'état revient : objets, secrets, certificats, identité, options de `ruche server`, images
   `local/…` ; Ruche redémarre et se déverrouille ;
2. les bases de données, l'une après l'autre ;
3. les autres services, du plus petit au plus gros. Chacun repart dès que ses données sont là.

- **L'historique des services revient aussi** (`ruche historique`). Il date de la copie. `ruche revenir`
  suit les règles d'un `ruche apply` : seul un administrateur change `[sauvegarde]`, et une version
  dont l'image `local/…` n'était plus gardée est refusée. Il ne rend jamais de données.
- **Un service en échec n'arrête pas les autres.** Il reste arrêté, plutôt que de repartir vide, et le
  bilan le nomme avec la raison. Relancer la même commande ne réessaie que ceux-là.
- **Le bilan commence par `✓` seulement si tout est revenu.** Copie incomplète, volume absent de la copie,
  copie abîmée remplacée par une plus ancienne, image perdue : il commence par `⚠`, dit quoi, et la
  commande finit avec le code 1. Il donne aussi la date de la copie rendue à chaque service.
- **Dernière copie de l'état abîmée** : la précédente est prise, et c'est dit avant l'accord, avec sa
  date. Ruche en essaie 10 ; au-delà, choisissez avec `--copie`.
- **Plusieurs disques** : branchez-les tous. Si la copie de l'état n'en connaît pas un, la commande le
  nomme avant l'accord. Ruche regarde les dépôts vraiment présents, et prend pour chaque service la
  copie la plus récente.
- **Plusieurs dépôts sur le disque** (après `ruche sauvegarde cle --renouveler`) : vos parts sont essayées
  sur tous. Si aucun ne s'ouvre, la commande dit de quand date `ruche.cle` dans chacun : les parts qui
  l'ouvrent sont celles de ce jour-là.
- **Image `local/…` perdue** (abîmée sur le disque, ou absente de la copie) : les autres reviennent. Le
  bilan la nomme ; refaites-la ici avant de relancer ses services.
- **Un service relancé à la main pendant la restauration** garde les volumes qu'il a, et n'est pas remis
  (`R1738`). Pour le remettre : `ruche stop <service>`, puis la même commande.
- **Coupée, la commande reprend où elle en était** : relancez-la. Elle redemande 2 parts si Ruche est
  verrouillé ou si l'état n'était pas encore en place. Avant que l'état change, `--copie` peut encore
  désigner une autre copie ; après, c'est la même jusqu'au bout.
- **Les parts de l'ancien serveur restent les bonnes.** Détruisez celles de `ruche install`.
- Un service arrêté avant la copie retrouve ses données et reste arrêté.
- Une adresse d'écoute que ce serveur n'a pas n'est pas reprise ; la commande le dit. Si c'est celle de
  `--admin`, l'administration à distance reste fermée, jamais plus ouverte qu'avant.
- Les clés déclarées dans `personne` reviennent, et l'identité du serveur aussi : votre poste le reconnaît.
  Si son adresse a changé, [mettez votre cible à jour](guide-acces-distant.md#5-réglages-et-pannes).
- L'accès [de l'extérieur, par le 443](guide-acces-distant.md#depuis-lextérieur-de-chez-vous), n'est pas
  repris : il reste comme sur ce serveur-ci, donc fermé s'il est neuf. `ruche admin exterieur oui` l'ouvre.
- Sans systemd, Ruche ne change pas vos options : la commande affiche celles de l'ancien, à donner à
  `ruche server`.
- **Copie d'avant un `ruche sauvegarde cle --renouveler`** : si le dépôt neuf n'a pas encore de copie de
  l'état, tout revient depuis l'ancien. La commande le dit, et nomme le dépôt plus récent : ses copies se
  lisent avec `restic`. Le serveur remonté reprend alors une clé remplacée : relancez `ruche sauvegarde cle
  --renouveler`, la commande le rappelle.
- `--copie <numéro>` : une copie plus ancienne de `ruche/machine`. Les services reviennent alors à leur
  copie de la même époque.
- `--depuis` accepte aussi le dossier du dépôt, `/mnt/coffre/machine-1-1` : il le faut si le disque a
  les copies de plusieurs machines.
- Refusé si ce serveur a déjà un service (`R1711`).

**Si l'ancien serveur se rallume**, il ne copie plus : chaque restauration marque les disques branchés,
et il refuse d'y écrire (`R1713`), même dans un dépôt neuf. Sur le disque d'une autre machine, seul le dépôt
marqué le refuse.
`ruche status` le dit en première ligne, dès la première mesure du
disque ou la première copie. Ses services tournent quand
même, et se disputeraient les mêmes noms et adresses : éteignez-le. Un disque qui n'était pas branché
pendant la restauration est marqué à la première copie du serveur neuf.

### Y renoncer

```sh
sudo ruche restaurer --machine --abandonner
```

- **Si l'état n'a pas encore changé**, la restauration est oubliée. Rien n'a bougé ici.
- **S'il est en place, mais qu'aucun service n'est revenu**, elle demande le nom de l'ancien serveur, puis
  lui rend le droit de copier sur ses disques : il peut redémarrer. Celui-ci a son identité : il reste
  arrêté et ne copie plus (`R1739`). Pour en refaire un serveur : `sudo ruche uninstall
  --effacer-donnees`, puis `sudo ruche install`.
- Un disque n'était pas branché : branchez-le et relancez la même commande.
- **Dès qu'un service est revenu, c'est refusé** : il a peut-être déjà écrit. Relancez plutôt la
  restauration.

### Quand il était dans un cluster

- **Le cluster marche encore** (la machine qui portait les services est perdue, une autre les a repris) :
  montez le disque sur celle-ci et lancez la même commande. L'état du cluster, plus récent que la copie,
  ne change pas ; seuls reviennent les volumes des services arrêtés faute de données. Ceux qui tournent
  ne sont pas touchés. Si un `ruche rekey` a eu lieu depuis la dernière copie sur ce disque, il ne
  s'ouvre plus ainsi : relisez-le avec `restic` et les parts d'avant. Un service dont la machine est
  sortie du cluster attend d'abord que vous lui en donniez une : `node`, puis `ruche apply`.
- **Toutes les machines sont perdues** : ajoutez `--cluster-perdu`. Ce serveur repart seul avec l'état
  copié ; les autres sortent du cluster et devront y être inscrites de nouveau. Sans cette option, la
  commande refuse (`R1733`). Seuls les services de l'ancien serveur reviennent. Ceux des autres machines
  gardent leur `node` et ne tournent nulle part. Ceux qui ont des volumes à garder sont arrêtés, et
  nommés à la fin de la commande. Pour chacun, donnez-lui ce serveur (`node`, puis `ruche apply`), puis :
  - pour retrouver ses données, montez le disque qui a les copies de sa machine et lancez
    `sudo ruche restaurer --machine` ;
  - pour repartir à vide : `ruche start <service>`.
- Si l'ancien serveur, ou une machine dite perdue, répond encore sur le réseau, elle refuse (`R1712`).
  Une machine qui était seule n'a pas d'adresse connue : Ruche ne peut pas vérifier, et le dit.

### Depuis un stockage S3

Rien à monter ni à déclarer sur le serveur neuf. Donnez l'adresse, le seau et le préfixe :

```sh
sudo ruche restaurer --machine --depuis https://s3.eu-west-3.amazonaws.com/mes-copies/ruche --region eu-west-3
```

La clé d'accès est demandée, sans s'afficher. Pour un script, `--cle-s3 FICHIER` la lit dans un fichier que
vous seul pouvez lire (`chmod 600`), sur une ligne : `identifiant:clé`. Elle ne se donne jamais dans la
commande. Stockage chez vous : ajoutez `--reseau-local`. `--abandonner` la demande de nouveau.

Gardez cette clé **hors du serveur**, avec vos parts : elle est dans les copies, mais il la faut pour les lire.

**Après un piratage, changez cette clé** avant de remonter. La nouvelle, tapée ou lue dans `--cle-s3`,
remplace celle que portait la copie, et les copies suivantes s'en servent. Si la commande a été coupée,
relancez-la avec `--cle-s3`. Sans ce fichier, une fois Ruche reparti : `ruche secret set <nom> -n plateforme`.

La commande ne regarde pas les autres stockages ni les autres NFS que nommait l'ancien serveur : elle les
liste. Si l'un d'eux a des copies plus récentes, partez de lui.

### Depuis un serveur NFS

Rien à monter ni à déclarer non plus. Donnez le serveur et l'export :

```sh
sudo ruche restaurer --machine --depuis nfs://nas.maison/volume1/copies
```

Le serveur neuf doit avoir le droit de joindre cet export : ajoutez son adresse sur le NAS si elle a changé.

## Voir les disques

```console
$ sudo ruche disque
NOM      TYPE  MACHINE  ÉCRITURE        LECTURE  LIBRE    USAGE       ÉTAT
interne  vm    dsm01    14 ms (pire 38) 0,3 ms   34 Gio   travail     ⚠
  ↳ lent pour une base
coffre   vm    dsm01    6 ms (pire 9)   0,4 ms   410 Gio  sauvegarde  ✓
  ↳ même machine que les données
Écriture : médiane et pire des dernières 24 h.
```

`interne` est le disque où Ruche et vos services travaillent ; il est toujours là. « Écriture »
est le temps d'écrire 4 Kio et que le disque le **confirme** : c'est ce qui compte pour une base.
Chaque mesure en fait cinq. Ruche donne la médiane des 24 dernières heures, et la pire : la plus
longue de toutes ces écritures, une par une. Un disque qui n'a pas répondu compte pour 5 s, ou 20 s par le réseau, et
reste signalé 24 h. Ruche garde ces mesures en mémoire : après un redémarrage, ou pour un disque
neuf, la sortie dit depuis quand elles durent.

« Lecture » est le temps de lire 4 Kio pris au hasard, sans passer par la mémoire du système :

- sur `interne`, dans `/var/lib/ruche/ruche.lecture`, un fichier de 64 Mio au plus que Ruche garde
  pour cela. Il grandit par morceaux de 8 Mio, et seulement s'il reste plus de 1 Gio libre ;
- sur un disque de sauvegarde, dans les copies écrites depuis plus d'une heure. Rien n'y est ajouté.

Un `~` devant : au moins une lecture des 24 dernières heures n'a pas pu se faire ainsi (pas encore
de copie assez ancienne, pas de place, disque qui le refuse). La valeur vient peut-être de la
mémoire, elle est alors bien trop belle.

- Dès qu'un disque est déclaré, Ruche mesure toutes les 5 minutes ; un S3 ou un NFS, toutes les heures. Sans disque, seulement quand
  vous consultez : rien ne tourne au repos.
- `sudo ruche disque mesurer coffre` mesure tout de suite. Administrateur de la plateforme
  seulement, et inscrit dans l'audit. `--json` pour un script.
- Un disque de sauvegarde n'est mesuré qu'après sa première copie, et seulement si ses copies y
  sont : un disque débranché n'est jamais écrit.
- La mesure tourne à part et s'abandonne après 5 s. Un disque figé ne bloque pas Ruche. Le fichier
  `ruche.mesure` qu'elle peut y laisser est effacé par la mesure suivante.
- Un disque d'une autre machine est affiché sans mesure.
- Un stockage S3 est mesuré toutes les heures, et abandonné après 20 s : chaque requête est facturée, et passe
  par Internet. « Écriture » est l'envoi d'un petit fichier, réseau compris. Sa machine est `-`, et sa
  place « sans limite ».
- Un serveur NFS est mesuré comme un disque d'ici, réseau compris. Sa machine est `-`.

| À l'écran | Que faire |
|---|---|
| lent pour une base | plus de 10 ms par écriture, en médiane : une base y sera lente |
| même machine que les données | si la machine brûle, ces copies aussi : ayez deux disques, et gardez-en un débranché, ailleurs ; ou copiez aussi [sur une autre machine](#sur-le-disque-dune-autre-machine) |
| ne répond plus depuis … | vérifiez le disque, son câble ou le réseau |
| n'a pas répondu à une mesure … | il est revenu ; si cela se répète, mêmes vérifications |
| le disque n'est pas monté, depuis … | montez-le, voir [Le bon disque](#le-bon-disque) |
| plein à plus de 90 % | faites de la place, ou changez de disque |
| pas d'effacement différé | c'est un NFS : [ce qu'il faut faire](#sur-un-serveur-nfs) |
| versionnage absent du seau | [l'activer](#dans-un-stockage-s3) |
| la clé peut effacer aussi les anciennes versions | [lui retirer ce droit](#dans-un-stockage-s3) |
| `ruche.cle` pas à jour | après un `ruche rekey` : gardez les anciennes parts jusqu'à la prochaine copie |

## La clé des copies

Tout est chiffré avant d'arriver sur le disque de sauvegarde. Qui trouve ce disque n'y voit
que des tailles et des dates.

- Chaque machine a sa clé, créée au hasard. Il n'y a rien de plus à garder : **2 des 3 parts
  de la clé maître l'ouvrent**.
- **Perdre 2 parts, c'est perdre les copies**, comme le reste. Personne ne peut les rouvrir.
- Une copie de cette clé, chiffrée par la clé maître, est posée à côté des copies, dans le
  fichier `ruche.cle`. Sans parts, elle ne sert à rien. Avec 2 parts, elle suffit même si le
  serveur a brûlé.
- Une machine témoin n'a pas de clé de copie et n'en ouvre aucune. Une machine de confiance
  déverrouillée connaît la clé maître : elle peut ouvrir celles de toutes les machines.

## Lire les copies sans Ruche

Les copies sont au format de [restic](https://restic.net), un programme très répandu. Il lui
faut un mot de passe, que Ruche donne contre 2 parts :

```sh
sudo ruche sauvegarde cle
```

Dans un terminal, il s'affiche sur un écran à part, effacé quand vous validez. Vers un fichier
ou un tube, la sortie standard ne reçoit que lui.

Pour les copies d'une autre machine du cluster, même perdue, depuis une machine de confiance :

```sh
sudo ruche sauvegarde cle --machine pc
```

Si elle est sortie du cluster, donnez son numéro à la place de son nom : il est affiché avec
le mot de passe, et écrit dans `ruche.cle`.

Tout a brûlé sauf le disque ? Sur n'importe quelle machine Linux, avec le programme `ruche`,
sans l'installer, et le dossier du dépôt :

```sh
sudo ./ruche sauvegarde cle --depuis /mnt/usb/machine-1-1
```

Ensuite, dans un terminal root (`sudo -s`) :

```sh
read -rs RESTIC_PASSWORD
```

Collez le mot de passe et validez : rien ne s'affiche, et il n'entre pas dans l'historique du
terminal. Puis :

```sh
export RESTIC_PASSWORD
restic -r /mnt/usb/machine-1-1 snapshots
unset RESTIC_PASSWORD
```

Dans un stockage S3, prenez d'abord `ruche.cle` dans le dossier `machine-…` avec l'outil de votre
stockage, et donnez à `--depuis` le dossier où vous l'avez mis. Puis `restic` lit le stockage lui-même, avec
la clé d'accès dans `AWS_ACCESS_KEY_ID` et `AWS_SECRET_ACCESS_KEY` :

```sh
restic -r s3:https://s3.eu-west-3.amazonaws.com/mes-copies/ruche/machine-1-1 snapshots
```

L'état de Ruche est un seul fichier : deux lignes de JSON, puis un tar des images. Il contient la
clé d'identité de la machine : ne le laissez pas traîner. Pour revoir vos objets :

```sh
restic -r /mnt/usb/machine-1-1 dump --tag service=ruche/machine latest /export \
  | sed -n 2p | jq .objets
```

Disque monté en lecture seule : ajoutez `--no-lock` à la commande `restic`. `repository is already locked`
après une copie coupée net : `restic unlock --remove-all`, si aucune copie ne tourne sur ce disque.

Ce mot de passe ouvre à lui seul toutes les copies du dépôt, et il ne change pas. Ne le
gardez pas : 2 parts le redonnent. La commande est réservée aux administrateurs de la
plateforme, et chaque demande est inscrite dans l'audit, sans le mot de passe.

## Après un `ruche rekey`

Les nouvelles parts ouvrent aussi les anciennes copies : la clé des copies reste la même,
seule sa protection change. La copie suivante réécrit `ruche.cle` sur chaque disque. **Tant qu'un
disque débranché n'a pas été réécrit, il s'ouvre avec les parts d'avant** : gardez-les jusqu'à la
prochaine copie sur chacun. À la fin, `ruche rekey` donne le nom des disques déclarés.

### Des parts ont été volées

`ruche rekey` ne suffit pas pour les copies. Le voleur a pu copier l'ancien `ruche.cle` avant :
avec 2 anciennes parts, il en tire le mot de passe, qui n'a pas changé. S'il a pu lire un
disque de sauvegarde :

1. `sudo ruche rekey` : les parts volées n'ouvrent plus Ruche ;
2. `sudo ruche sauvegarde cle --renouveler`, sur chaque machine qui a des copies, **dans cet
   ordre** : la prochaine copie va dans un dépôt neuf, avec une clé neuve. Elle reprend tout :
   il faut autant de place que la première fois ;
3. vérifiez la nouvelle copie, puis effacez l'ancien dossier. D'ici là, il se lit avec
   `ruche sauvegarde cle --depuis <ancien dossier>` et **les parts d'avant le `rekey`** : gardez-les
   tant que vous le gardez.

Ce que le voleur a déjà recopié reste lisible pour lui : changez aussi les secrets et les mots
de passe que ces copies contiennent.

## Entrer dans un cluster, en sortir

- **Entrer** : une machine seule qui a un disque de sauvegarde déclaré, ou une clé de copie, est
  refusée par `ruche join` (`R1503`). Elle prendrait les réglages du cluster et y recevrait une
  autre clé : ses copies ne s'ouvriraient plus avec son nouveau mot de passe. Reliez d'abord les
  machines, déclarez les disques ensuite. La machine qui crée le cluster, elle, garde tout.
- **Sortir** : sa clé de copie reste dans l'état du cluster (`--machine <son numéro>`) et dans
  `ruche.cle`. De nouveau seule, elle en crée une autre : donnez-lui un dossier de sauvegarde
  neuf, et gardez l'ancien avec les parts du cluster.

## Messages

Un dossier envoyé avec `ruche apply --ensemble` suit les mêmes règles, sur ce qu'il laisserait en
place : un disque peut arriver, ou partir, dans le même envoi que le service qui le cite.

| Code | Ce qui se passe | Que faire |
|---|---|---|
| `W0248` | `vers` nomme le disque d'une machine absente du cluster | l'y inscrire, ou citer un autre disque |
| `W0249` | un volume à garder n'est pas dans les copies | voir [Un volume hors des copies](#un-volume-hors-des-copies) |
| `W0250` | un serveur NFS à une adresse publique : rien n'est chiffré en route | son adresse sur votre réseau ou dans un VPN, ou un S3 en `https://` |
| `W0251` | le secret d'un disque S3 n'existe pas encore | `ruche secret set <nom> -n plateforme` |
| `W0252` | un service commence à se copier chez une autre machine, ou ce disque a changé de dossier, de machine ou de part : elle n'ouvre rien aux autres sans accord | sur la machine qui l'a : [`sudo ruche disque accepter <nom>`](#sur-le-disque-dune-autre-machine) |
| `R1401` | les parts ne vont pas | 2 parts différentes de l'ancien serveur ; après un `ruche rekey`, les nouvelles, mais **celles d'avant** si le disque n'a reçu aucune copie depuis |
| `R1529` | ce service est sur une autre machine | lancer la même commande sur celle que nomme le message |
| `R1503` | une machine qui a des sauvegardes veut rejoindre un cluster | voir [plus haut](#entrer-dans-un-cluster-en-sortir) |
| `R1714` | aucun disque de sauvegarde déclaré | déclarer un objet [`disque`](reference-objets.md#disque) |
| `R1715` | `ruche.cle` absent ou abîmé | vérifier le dossier, ou prendre un autre disque |
| `R1716` | `ruche.cle` écrit par un Ruche plus récent | prendre la dernière version du programme |
| `R1717` | la machine est témoin | `ruche sauvegarde cle --machine <nom>`, sur une machine de confiance |
| `R1718` | la clé n'a pas pu être lue ou créée | relancer, puis essayer `--depuis` |
| `R1719` | nom inconnu, ou machine sans clé de copie | voir `ruche node` ; machine sortie du cluster : son numéro |
| `R1400` | Ruche est verrouillé | `ruche unlock`, puis relancer |
| `R1703` | ce n'est pas le bon disque, ou il n'est pas monté | le monter ; s'il a été remplacé : [`ruche disque accepter`](#le-bon-disque) |
| `R1701` | `type` et le contenu du service ne vont pas ensemble | suivre l'aide du message, ou retirer `type` |
| `R1702` | `[sauvegarde]` ou `[load]` impossible | suivre l'aide du message ; `ruche explain service` |
| `R1704` | choisir le disque d'un volume n'est pas encore possible | retirer `disque`, ou écrire `usage = "sauvegarde"` |
| `R1705` | objet `disque` impossible | suivre l'aide du message ; `ruche explain disque` |
| `R1706` | `vers` nomme un disque qui n'existe pas | déclarer le disque d'abord |
| `R1707` | cette machine a déjà un disque par défaut ; un stockage S3 ou un NFS compte pour toutes | retirer `defaut = true` de l'un des deux |
| `R1708` | ce disque reçoit encore des copies, ou ce secret ouvre un disque | le retirer d'abord de `vers` ; pour le secret, supprimer d'abord le disque |
| `R1709` | changer `[sauvegarde]` demande d'administrer la plateforme | remettre la section, ou demander à un administrateur |
| `R1710` | deux disques d'une machine ont le même dossier, ou l'un dans l'autre ; de même deux préfixes d'un seau, ou deux exports d'un serveur NFS | donner à chacun le sien |
| `R1711` | ce serveur a déjà un service | remonter l'ancien sur un Ruche neuf, voir [Remonter un serveur entier](#remonter-un-serveur-entier) |
| `R1712` | l'ancien serveur, ou une machine de son cluster, répond encore | l'éteindre pour de bon, puis relancer |
| `R1713` | ces copies ont été restaurées ailleurs, ou quelqu'un a changé le numéro du dépôt | si un autre serveur a remplacé celui-ci, l'éteindre ; sinon, voir [Revenir après un piratage](#sur-le-disque-dune-autre-machine) |
| `R1720` | disque introuvable, ou qui ne répond pas ou plus | le brancher et le monter, puis relancer ; un S3 : son adresse, son seau, sa clé, `reseau_local` ; un NFS : son adresse, l'export et ses droits |
| `R1721` | le dossier est sur le même système de fichiers que le système ou les données | y monter le disque, ou [accepter ce dossier](#le-bon-disque) |
| `R1722` | l'export a échoué, n'a rien écrit ou n'a pas fini, ou aucune instance n'est prête | essayer la commande dans le service ; `ruche logs <service>` |
| `R1723` | la copie n'a pas pu s'écrire | la suite du message dit pourquoi ; les copies d'avant sont intactes |
| `R1724` | rien à copier, ou la machine du service est un témoin | déclarer un disque sur cette machine, ou `[sauvegarde]` dans le service ; pas de données sur un témoin |
| `R1725` | copie interrompue | la relancer |
| `R1726` | aucune copie, ou ce numéro n'existe pas | `ruche sauvegarde lister <service>` |
| `R1727` | pas assez de place pour un volume neuf | en libérer, ou augmenter `size` ; rien n'a changé |
| `R1728` | la restauration a échoué ; le service garde ses données | essayer `--copie` ou `--depuis` |
| `R1729` | la base n'a pas pu être rechargée ; le service garde ses données | corriger `[load]`, voir [Recharger une base](#recharger-une-base) |
| `R1730` | restauration arrêtée avant l'accord | rien n'a changé |
| `R1731` | une restauration de ce service est déjà en cours, ou il n'y a rien à annuler | attendre, ou `--annuler` |
| `R1732` | le service ne repartait pas avec la copie : l'ancien volume est revenu | `ruche logs`, puis une copie plus ancienne |
| `R1733` | la copie vient d'un cluster | voir [Quand il était dans un cluster](#quand-il-était-dans-un-cluster) |
| `R1734` | la restauration du serveur s'est arrêtée en route | corriger la cause, relancer la même commande sans `--abandonner` : elle reprend |
| `R1735` | les volumes d'avant n'ont pas pu être remis ; le service est arrêté | rien n'est effacé : `--annuler`, ou redémarrer Ruche, réessaie |
| `R1736` | le service a changé depuis l'accord | rien n'a changé pour ses données ; relancer |
| `R1737` | `ruche.generation` est illisible, ou son numéro est absurde | si ce serveur n'a jamais été remonté ailleurs, effacer ce fichier du dépôt ; la copie suivante le refait. `ruche restaurer --machine` passe outre, le dit, et le refait |
| `R1738` | le service a été relancé à la main : ses volumes ne sont pas remis | `ruche stop <service>`, puis relancer la même commande |
| `R1739` | ce serveur porte une restauration abandonnée | `sudo ruche uninstall --effacer-donnees`, puis `sudo ruche install` |
| `R1740` | quelque chose se sert du dépôt, ou une coupure y a laissé un verrou | rien : ménage et copies prévues réessaient seuls ; relancer une copie faite à la main ; voir [Un verrou ou un index abîmé](#un-verrou-ou-un-index-abîmé) |
| `R1741` | le ménage refuse : quelque chose ne se lit pas, ou la date a sauté | voir [Quand le ménage refuse](#quand-le-ménage-refuse) |
| `R1742` | l'autre machine, qui a le disque ou qui copie sur celui d'ici, ne répond pas ou plus | `ruche node` ; relancer, ou attendre la copie suivante : ce qui est arrivé ne sera pas renvoyé |
| `R1743` | la clé d'accès du stockage S3 manque ou ne se lit pas | `ruche secret set <nom> -n plateforme`, sur une ligne : `identifiant:clé` |
| `R1744` | un autre Ruche copie déjà à cet endroit d'un S3 ou d'un NFS | donner à ce disque un autre `prefixe`, ou un autre export ; rien n'y a été écrit |
| `R1745` | personne n'a confirmé ce disque, ou son nouveau dossier ou sa nouvelle part, sur la machine qui l'a | y lancer [`sudo ruche disque accepter <nom>`](#sur-le-disque-dune-autre-machine) |
| `R1687` | la copie de cette base ne se recharge pas | corriger `export` ou `[load]`, recopier, puis `ruche sauvegarde essayer` ([détails](#lessai-de-chaque-semaine)) |
| `W1688` | rechargée, la base ne donne pas le même export | comparer `export` et `[load]` ([détails](#lessai-de-chaque-semaine)) |
| `W1689` | aucun essai depuis deux semaines | régler ce que dit le détail, ou `ruche sauvegarde essayer` |
| `W1690` | un disque a abîmé des copies, et rien n'a pu tout réparer | regarder ce disque avec `smartctl -a`, recopier ce qui manque ([détails](#un-disque-qui-abîme-ses-copies)) |
| `W1691` | un disque n'est plus relu depuis trente jours | le laisser branché quelques heures ; la relecture reprend seule ([détails](#un-disque-qui-abîme-ses-copies)) |
| `R1750` | pas de copie : une restauration n'a pas fini de rendre les fichiers de ce service | attendre, `ruche status` dit combien ; ou `ruche restaurer <service> --renoncer` ([détails](#repartir-avant-la-fin)) |
