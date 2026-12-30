# Sauvegarder et restaurer

Ruche copie vos services sur un disque, chiffrés, et sait remonter un serveur entier avec ce
disque et **2 de vos 3 parts** de la clé maître. Sans 2 parts, les copies sont perdues aussi.

**Ruche copie de lui-même dès qu'un disque a un horaire** : deux lignes, au premier chapitre. Sans
elles, rien ne part seul.

Dans l'ordre : [le premier disque](#1-le-premier-disque), [ce qu'il faut copier](#2-dire-quoi-copier),
[la copie](#3-copier), [remettre un service](#4-restaurer-un-service),
[changer de serveur](#5-déménager-sur-un-serveur-neuf),
[tout perdu sauf le disque](#6-tout-est-perdu-sauf-le-disque), [les limites](#7-limites).
Le reste, et tous les messages : [les détails](reference-sauvegarde.md).

## 1. Le premier disque

**Prenez un disque sain.** Un disque qui a déjà coupé, ralenti ou rendu des erreurs ne doit pas
porter vos seules copies. Avec le paquet `smartmontools`, sur le disque que montre `lsblk` :

```sh
lsblk -o NAME,SIZE,MODEL,FSTYPE,MOUNTPOINTS
sudo smartctl -H -A /dev/sdX          # certains boîtiers USB demandent d'ajouter : -d sat
```

« PASSED » ne suffit pas. Sur un disque dur ou un SSD SATA, si `Reallocated_Sector_Ct`, `Current_Pending_Sector` ou
`Offline_Uncorrectable` n'est pas à 0, prenez un autre disque.

Formatez-le en ext4. **Cela efface tout ce qu'il contient** : relisez deux fois son nom.

```sh
sudo mkfs.ext4 -L coffre /dev/sdX1
sudo mkdir -p /mnt/coffre
echo 'LABEL=coffre /mnt/coffre ext4 defaults,nofail 0 2' | sudo tee -a /etc/fstab
sudo systemctl daemon-reload
sudo mount /mnt/coffre
findmnt /mnt/coffre                   # doit afficher le disque
```

`nofail` : le serveur démarre même si le disque est débranché.

Déclarez-le, dans `coffre.toml`. `machine` est le nom de ce serveur, dans la colonne
MACHINE de `sudo ruche disque` :

```toml
api = "ruche/v1"
kind = "disque"
name = "coffre"
namespace = "plateforme"
type = "vm"
machine = "serveur"
dossier = "/mnt/coffre"
usage = "sauvegarde"
defaut = true
heure = "03:00"
fuseau = "Europe/Paris"
```

```sh
sudo ruche apply -f coffre.toml
```

- `defaut = true` : il reçoit tous les services qui ont un volume, même sans réglage.
- `heure` et `fuseau` : chaque nuit à 3 h, Ruche y copie tout ce qui y va, et son propre état.
  [Autres horaires](#laisser-ruche-copier).

Un disque branché au serveur ne protège ni du feu, ni du vol, ni d'un pirate devenu root. Ayez-en
deux, et gardez-en toujours un ailleurs. Avec une seconde machine reliée, copiez aussi
[sur son disque](reference-sauvegarde.md#sur-le-disque-dune-autre-machine) : la première, même piratée,
ne peut pas y détruire ses anciennes copies. Sans seconde machine, [un stockage S3](reference-sauvegarde.md#dans-un-stockage-s3)
fait le même travail, **si le seau garde les anciennes versions et si la clé ne peut pas les effacer** : c'est à
vous de le régler. [Un NAS en NFS](reference-sauvegarde.md#sur-un-serveur-nfs) convient aussi, mais un pirate peut y
détruire les copies.

## 2. Dire quoi copier

Un service à fichiers n'a rien à régler. **Une base de données, si** : ses fichiers copiés en
marche sont inutilisables.

### PostgreSQL

Dans le fichier du service :

```toml
[load]
command = ["psql", "-U", "postgres", "-d", "postgres", "-v", "ON_ERROR_STOP=1"]

[sauvegarde]
vers = ["coffre"]
export = ["bash", "-o", "pipefail", "-c",
  "pg_dumpall -U postgres --clean --if-exists --restrict-key=ruche | grep -vE '^(CREATE|ALTER|DROP) ROLE (IF EXISTS )?postgres( |;)'"]
```

Copiez ces lignes telles quelles : `export` fait la copie, `[load]` la recharge.

| Morceau | Sans lui |
|---|---|
| `bash -o pipefail` | un export raté passe pour réussi : seul le code de `grep` compte |
| `--clean --if-exists` | la recharge échoue si l'image crée la base au démarrage (`POSTGRES_DB`) |
| `--restrict-key=ruche` | deux exports de la même base diffèrent toujours, et Ruche ne peut plus les comparer |
| le `grep` | la recharge efface le rôle qui la fait |

- `export` ne copie que la base : ce qui est dans un autre volume du même service n'est pas copié, et
  `ruche apply` le dit (`W0249`).
- Avec `POSTGRES_USER = "autre"`, remplacez `postgres` par `autre` après `-U` (deux fois) et dans le
  `grep` ; gardez `-d postgres`.
- `--restrict-key` existe depuis les versions 13.22, 14.19, 15.14, 16.10 et 17.6. Plus ancien :
  mettez d'abord l'image à jour.
- Essayez avant de compter dessus : `sudo ruche sauvegarde lancer base -n maison/site`.

### PeerTube

Sa base est PostgreSQL : réglez-la comme ci-dessus. Pour l'application, qui garde ses réglages et ses
vidéos dans deux volumes :

```toml
[volumes.config]
path = "/config"

[volumes.data]
path = "/data"

[sauvegarde]
vers = ["coffre"]
dossiers = ["config", "data"]
exclure = ["data/tmp"]
demarrer_apres = "config"
```

Avec `demarrer_apres`, une restauration relance PeerTube dès que ses réglages sont là ; ses vidéos
arrivent ensuite : [repartir avant la fin](#repartir-avant-la-fin).

`dossiers` et `exclure` s'écrivent « nom du volume, puis chemin ». Un volume que `dossiers` ne nomme pas
n'est pas copié : `ruche apply` le dit (`W0249`). Quand vous copiez tout le projet,
la base passe avant les fichiers : une vidéo ajoutée entre les deux est en trop, pas perdue.

### Redis

```toml
[sauvegarde]
vers = ["coffre"]
arret = true
```

Ruche arrête Redis, qui écrit alors ses données, copie le volume, et le relance. Comptez quelques
secondes d'arrêt. S'il ne sert que de cache, écrivez plutôt `ephemere = true` dans son volume : rien
n'est copié. `arret = true` convient aussi à SQLite et à une application que vous ne connaissez pas.

## 3. Copier

```sh
sudo ruche sauvegarde lancer            # l'état de Ruche, puis tous les services
sudo ruche sauvegarde                   # où en sont les copies
```

`✓` : tout y est. `⚠` : la copie est écrite, mais il y manque quelque chose. `✗` : rien n'a été
écrit, les copies d'avant sont intactes. La première copie est longue ; les suivantes n'ajoutent que
ce qui a changé.

### Laisser Ruche copier

L'horaire s'écrit dans le disque. Il vaut pour l'état de Ruche et pour chaque service qui y va :

```toml
heure = "03:00"                       # ou, à la place des trois : toutes_les = "6h"
fuseau = "Europe/Paris"
jours = ["lundi", "jeudi"]            # sans cette ligne : tous les jours
```

Un service qui doit suivre un autre rythme a le sien dans `[sauvegarde]`, avec les mêmes mots ; il
passe alors avant celui du disque :

```toml
[sauvegarde]
vers = ["coffre"]
toutes_les = "1h"
```

- `sudo ruche sauvegarde` donne la date de la prochaine copie, au fuseau du serveur, ou
  dit qu'il n'y a pas d'horaire.
- Machine éteinte à l'heure dite : une seule copie, 5 minutes après son retour. Ruche verrouillé :
  elle attend `sudo ruche unlock`, et `ruche sauvegarde` le dit.
- Disque débranché, dépôt occupé, autre machine ou serveur absent : Ruche réessaie seul après 15 min,
  30 min, 1 h, puis toutes les 2 h, jusqu'à l'heure suivante ; et dès que le disque est remonté.
- **Pour être prévenu sur votre téléphone** si deux copies de suite manquent :
  [`sudo ruche alerte set`](guide-sante.md#être-prévenu-sur-son-téléphone). `ruche status` et
  `ruche sauvegarde` [le disent aussi](guide-sante.md#sauvegardes).
- Vous aviez un `cron` pour cela ? Retirez-le : `sudo rm /etc/cron.d/ruche-sauvegarde`.

**Les vieilles copies partent seules.** Ruche garde, pour chaque service, une copie par jour pendant
7 jours, par semaine pendant 4 semaines et par mois pendant 6 mois, et toujours la dernière complète. Ce qu'il retire
reste 30 jours dans la `corbeille` du dépôt : [comment le remettre](reference-sauvegarde.md#la-corbeille).
La place n'est rendue qu'après : surveillez-la avec `sudo ruche disque`.

Si une copie fait moins de la moitié de la précédente, Ruche ne retire plus rien pour ce service et
le dit dans `ruche status`. Vérifiez ses données, puis, si c'est voulu :
`sudo ruche sauvegarde accepter base -n maison/site`. Même chose si des données sont abîmées :
[que faire](reference-sauvegarde.md#quand-le-ménage-refuse).

### La copie se recharge-t-elle ?

Une fois par semaine, Ruche recharge la dernière copie de chaque base dans une instance à part, sans
réseau, l'exporte à nouveau et compare. Il faut un `export` et un `[load]`. D'un service copié par ses
fichiers, il en relit une part sur chaque disque. Le service n'est pas touché. `ruche sauvegarde` montre
le résultat, et un échec part dans les alertes.

Pour ne pas attendre une semaine :

```sh
sudo ruche sauvegarde essayer base -n maison/site
```

[Comment, et que faire si c'est différent](reference-sauvegarde.md#lessai-de-chaque-semaine).

**Et l'application avec ?** Sans nom de service, tout le projet est relancé à part avec ses copies, et
chaque service doit devenir prêt :

```sh
sudo ruche sauvegarde essayer -n maison/site
```

Ses services reçoivent leurs vrais secrets, mais rien ne sort de l'essai : ni courriel, ni paiement. Les vrais
continuent. [Ce qu'il faut, et ses limites](reference-sauvegarde.md#essayer-un-projet-entier).

`ruche sauvegarde` donne aussi le temps qu'une restauration prendrait, [une fois
mesuré](reference-sauvegarde.md#la-reprise-estimée).

## 4. Restaurer un service

```sh
sudo ruche sauvegarde lister base -n maison/site              # ses copies, et leur numéro
sudo ruche restaurer base -n maison/site                      # la dernière
sudo ruche restaurer base -n maison/site --copie 1f3a9c2e     # une plus ancienne
```

Ruche relit la copie dans un volume neuf pendant que le service continue, puis montre ce qui sera
perdu et **demande l'accord**. Avant lui, rien ne change. Si le service ne repart pas, l'ancien volume
revient tout seul ; sinon il est gardé 7 jours, Ruche en marche :

```sh
sudo ruche restaurer base -n maison/site --annuler            # revient à l'ancien
```

- `--annuler` alterne entre les deux derniers volumes. Les plus anciens sont dans `_gardes`, au chemin
  affiché.
- Un service qui n'avait pas de volume avant : `--annuler` le remet sans lui, et il en recrée un vide.
- Copie incomplète, ou abîmée et remplacée par une plus ancienne : la commande le dit **avant**
  l'accord. Lisez sa date.

Il faut la place d'un second volume. Essayez une fois, un jour calme : une copie jamais restaurée
n'est qu'un espoir.

### Repartir avant la fin

200 Go de vidéos mettent des heures à revenir d'un disque USB. Si l'application supporte qu'elles
manquent un moment, nommez les dossiers dont elle a besoin pour démarrer :

```toml
[sauvegarde]
vers = ["coffre"]
demarrer_apres = ["data/config"]
```

`ruche restaurer`, et `ruche restaurer --machine`, relancent alors le service dès que ces dossiers sont
revenus et vérifiés. Tous les autres dossiers existent déjà, mais vides, et se remplissent pendant qu'il
tourne. Un fichier n'apparaît qu'une fois entier.

- **Ce que l'application écrit reste** : un fichier qu'elle a créé ou modifié n'est jamais remplacé.
- **Un fichier créé puis effacé avant l'arrivée de celui de la copie revient** : Ruche ne peut pas savoir
  qu'il a été effacé.
- **Un dossier que l'application efface, déplace ou refait** avant l'arrivée de ses fichiers ne les reçoit
  pas. `ruche status` donne leur nombre, `ruche sauvegarde` nomme le dossier.
- `ruche status` et `ruche sauvegarde` disent ce qui manque, et le temps estimé.
- Machine éteinte, disque débranché, service arrêté : tout reprend là où cela en était, seul. Rebranché,
  un disque est réessayé dans les 10 minutes.
- **Aucune copie du service pendant ce temps** (`R1750`) : elle n'aurait pas tout. Les copies reprennent à la fin.
- S'il manque alors des fichiers, elles se disent incomplètes, et la dernière complète est gardée.
- **Aucun ménage non plus sur ce disque**, pour aucun service : si la suite reste bloquée, il se remplit.
- `--annuler` marche toujours, pendant et après.
- Le disque ne reviendra pas, ou ces fichiers ne servent plus ? `sudo ruche restaurer video -n maison/site --renoncer`
  garde le service sans eux, et les copies se disent complètes. **C'est définitif** : pour les ravoir, il
  faudra tout restaurer à nouveau.

**Jamais pour une base de données**, ni pour une application qui, au démarrage, efface de sa base ce
qu'elle ne trouve pas sur le disque. [Les détails](reference-sauvegarde.md#repartir-avant-la-fin).

## 5. Déménager sur un serveur neuf

Avec un disque USB, préparé [comme le premier](#1-le-premier-disque), et vos parts.

**Sur l'ancien :**

1. Copiez tout, services en marche. C'est la partie longue.

   ```sh
   sudo ruche sauvegarde lancer
   ```

2. Le jour du déménagement, prévenez, puis recopiez : c'est court. Continuez seulement si chaque
   ligne est `✓`. **Ce qui sera écrit après cette copie ne suivra pas.**
3. Arrêtez tout de suite Ruche et ses services. Ses données restent sur l'ancien : n'y touchez pas.

   ```sh
   sudo ruche sauvegarde lancer
   sudo ruche uninstall
   sudo umount /mnt/coffre
   ```

**Sur le neuf**, une fois le disque rebranché :

4. [Installez Ruche](guide-installation.md), sans rien déclarer. Il donne 3 parts : elles ne
   serviront plus, ne les confondez pas avec les vôtres.
5. Montez le disque et restaurez :

   ```sh
   sudo mkdir -p /mnt/coffre
   sudo mount LABEL=coffre /mnt/coffre
   sudo ruche restaurer --machine --depuis /mnt/coffre
   ```

   La commande demande 2 parts **de l'ancien**, montre ce que contient la copie et ce qu'il faut savoir
   avant de dire oui, puis fait taper le nom de l'ancien pour confirmer qu'il est éteint. Si elle nomme
   un disque à brancher, faites-le d'abord : il a peut-être les copies les plus récentes. Les bases
   reviennent d'abord, puis les autres services, du plus petit au plus gros.
6. Contrôlez : `sudo ruche status`, puis chaque site et ses données.
7. Faites pointer vos noms de domaine, ou le port 443 de la box, vers le neuf.
8. Remettez la ligne de `/etc/fstab` : Ruche ne la copie pas. L'horaire, lui, revient avec le disque
   déclaré.

- **Coupée ou en partie ratée ?** Relancez la même commande : elle reprend, et ne réessaie que ce
  qui manque. Un bilan qui commence par `⚠` nomme ce qui n'est pas revenu, ou revenu d'une copie plus
  ancienne : lisez-le avant de continuer. Il donne aussi la date de la copie rendue à chaque service.
- **Parts refusées ?** Après un `ruche rekey`, ce sont les nouvelles ; mais si le disque n'a reçu aucune
  copie depuis, il veut encore **celles d'avant**. La commande dit quel dépôt demande lesquelles.
- **Vous préférez garder l'ancien ?** Tant qu'aucun service n'est revenu sur le neuf :
  `sudo ruche restaurer --machine --abandonner`. L'ancien peut alors copier de nouveau et
  redémarrer ; le neuf est [à réinstaller](reference-sauvegarde.md#y-renoncer).
- Le serveur neuf prend le nom et l'identité de l'ancien dans Ruche, **avec ses parts**.
- Il lui faut Internet : les images publiques sont tirées de nouveau. Celles faites par `ruche harden`
  sont dans la copie.
- **N'effacez l'ancien qu'après plusieurs jours, et une copie faite par le neuf. Ne le relancez
  jamais** : deux serveurs avec la même identité se gêneraient.

## 6. Tout est perdu, sauf le disque

Il vous faut ce disque et 2 parts. Sur une machine neuve, faites les étapes 4 à 8 ci-dessus : ce sont
les mêmes. Vous retrouvez l'état de la dernière copie.

**Le disque a brûlé aussi, mais vous copiez dans un stockage S3** : à l'étape 5, rien à monter. Il faut
2 parts et la clé d'accès du stockage, qu'on vous demande :
[la commande](reference-sauvegarde.md#depuis-un-stockage-s3). De même avec un NAS en NFS, sans clé d'accès :
[la commande](reference-sauvegarde.md#depuis-un-serveur-nfs).

**Vos copies sont chez une autre machine reliée** : elle les rend dans un dossier, avec `ruche disque rendre` :
[la marche à suivre](reference-sauvegarde.md#la-machine-des-services-est-perdue).

**Sans Ruche**, sur n'importe quelle machine Linux : les copies sont au format de
[restic](https://restic.net). Avec le programme `ruche`, sans l'installer, et le dossier
`machine-…` du disque :

```sh
ls /mnt/coffre
sudo ./ruche sauvegarde cle --depuis /mnt/coffre/machine-1-1    # 2 parts, puis un mot de passe
```

Puis dans un terminal root (`sudo -s`) :

```sh
read -rs RESTIC_PASSWORD              # collez le mot de passe : rien ne s'affiche
export RESTIC_PASSWORD
restic -r /mnt/coffre/machine-1-1 check --read-data
restic -r /mnt/coffre/machine-1-1 snapshots
restic -r /mnt/coffre/machine-1-1 restore latest --tag service=maison/site/app --target /root/relu
restic -r /mnt/coffre/machine-1-1 dump --tag service=maison/site/base latest /export > base.sql
unset RESTIC_PASSWORD
```

`export` est le nom du fichier où Ruche range ce qu'écrit la commande `export` : ici, du SQL. Ce mot de
passe ouvre toutes les copies : ne le gardez pas, 2 parts le redonnent.

Si restic refuse (avant le `unset`) :

| Il dit | Faites |
|---|---|
| `repository is already locked` : une copie a été coupée net | `restic -r … unlock --remove-all`, **seulement si aucune copie ne tourne** sur ce disque, puis `check` |
| un index ne se lit pas | `restic -r … repair index`, puis `check --read-data` |

`unlock` sans `--remove-all` laisse un verrou de moins de 30 minutes, ou abîmé. Une copie coupée
n'abîme pas celles d'avant.

## 7. Limites

**L'essai de chaque semaine ne lance pas vos applications** : il recharge les bases, et relit une part des
fichiers. `ruche sauvegarde essayer -n <projet>` les lance, à la demande.

**Un pirate devenu root efface aussi le disque branché** : gardez-en un débranché, ou copiez aussi
[sur une autre machine](reference-sauvegarde.md#sur-le-disque-dune-autre-machine).

**Le format**

- Un morceau abîmé ne se voit qu'en le lisant. Ruche relit tout en 30 jours, et répare depuis un second
  disque s'il y en a un : [détails](reference-sauvegarde.md#la-vérification-des-copies). Dans un S3, il n'en
  relit qu'une petite part chaque nuit.
- Si le disque revient en entier à un état ancien, rien ne le montre, sauf la date de la dernière copie.
- La même clé écrit et lit : ce qui peut copier peut lire toutes les copies. Après un vol de parts :
  [quoi faire](reference-sauvegarde.md#des-parts-ont-été-volées).
- Sans la clé, on voit le nombre, la taille et la date des fichiers du dépôt, et le nom de la machine.
- Un dossier de plus de 200 000 fichiers n'est pas copié ; la copie est alors marquée incomplète.
- Les volumes d'une `tache` ne sont pas copiés : gardez dans un service ce qui doit revenir.
- Tubes et sockets ne sont pas copiés : les applications les recréent.

**La latence** : `sudo ruche disque` montre le temps d'une écriture confirmée. Au-delà de 10 ms sur
`interne`, une base sera lente ; sur le disque de sauvegarde, cela n'allonge que les copies. Une
mesure ne prouve pas qu'un disque est sain.

**Essayé, et pas essayé** : à chaque changement de Ruche, une machine est détruite puis remontée depuis son
disque, avec PostgreSQL 18, Redis, des fichiers de toutes sortes et une image `local/…`, et tout est
comparé. Un serveur est aussi effacé par un faux pirate, puis perdu : ses fichiers reviennent de l'autre machine. Pas essayés : un vrai PeerTube, `demarrer_apres` avec une vraie application, MySQL et MariaDB, des volumes de plusieurs centaines de Go.
