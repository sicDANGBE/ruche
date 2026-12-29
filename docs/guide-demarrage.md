# Démarrer avec Ruche

Ce guide installe Ruche sur une VM neuve et y lance n8n, PostgreSQL et un site
web en HTTPS. Comptez un quart d'heure, téléchargement des images compris.

Mettre à jour, déplacer les données, retirer Ruche : [guide d'installation](guide-installation.md).
Un problème : `sudo ruche doctor`, et [ce guide](guide-sante.md).
Remplacer un Kubernetes ou vivre à côté : [ce guide](../deploy/ansible/README.md#remplacer-un-kubernetes).

Ensuite : la [référence des objets](reference-objets.md) donne tous les champs, et
[Passer de Kubernetes à Ruche](guide-depuis-kubernetes.md) aide à recréer des
services existants avec leurs données.

## 1. La machine

- Linux 64 bits (x86_64 ou ARM), noyau 5.19 ou plus récent : Debian 13 ou Ubuntu 24.04
  conviennent.
- cgroups v2 (le défaut de ces deux systèmes) et systemd.
- Disque chiffré conseillé (LUKS, souvent proposé par l'hébergeur). Les volumes
  des services sont chiffrés par Ruche dans tous les cas ; le disque chiffré
  protège en plus le système et les images.
- Ports 443 (et 80 seulement si vous l'autorisez pour un hôte) ouverts vers la
  VM, et des noms DNS (`n8n.example.org`, `www.example.org`) qui pointent vers
  son adresse publique.

## 2. Installer

```sh
curl -fsSL https://github.com/sicDANGBE/ruche/releases/latest/download/install.sh | sudo sh
```

La commande contrôle la machine, installe Ruche et le démarre. Elle ne modifie rien
si un contrôle échoue, et dit quoi corriger. Elle pose au plus deux questions :

- **Disque non chiffré** : si le système n'est pas sur LUKS, faut-il continuer ?
- **Les 3 parts de la clé maître** : elles s'affichent une seule fois. **2 suffisent**
  à déverrouiller Ruche, qui ne les garde pas. Rangez-les à trois endroits différents
  (gestionnaire de mots de passe, coffre, une personne de confiance). Sans 2 parts,
  les secrets et les volumes sont perdus.

```sh
ruche status
```

`ruche help` liste les commandes, `ruche help logs` en détaille une. `ruche explain`
liste les types d'objets, `ruche explain service` en donne tous les champs, pour la
version installée et sans Internet. La touche Tab
propose les commandes, les options, et les noms de services et de namespaces que
votre compte peut lire. En bash, il faut le paquet `bash-completion` ; pour zsh et
fish : `ruche help completion`. Elle suit la version installée ; `sudo ruche completion
--mettre-a-jour` la remet à jour seule.

## 3. Après un redémarrage de la machine

```sh
sudo ruche unlock          # collez 2 parts, une par ligne : rien ne s'affiche
```

Après chaque redémarrage de la VM, Ruche démarre verrouillé : rien ne démarre et les
sites ne répondent pas en HTTPS tant que `ruche unlock` n'a pas reçu 2 parts. Un
script peut les envoyer par un tube, une par ligne.

Si c'est Ruche seul qui plante ou redémarre, il revient déverrouillé : systemd garde la
clé en mémoire et la lui rend. Les sites restent ouverts pendant ce temps : un
[second service](guide-installation.md#deux-services-sur-la-machine) reçoit les visiteurs.
`systemctl stop ruche` fait oublier la clé. `ruche status` prévient si votre système ne
permet pas de la garder (il faut Linux 6.5 ou plus récent).

### Changer la clé maître

Une part a été vue, perdue ou envoyée par erreur :

```sh
ruche rekey
```

La commande demande 2 parts actuelles, montre 3 parts neuves, puis redemande 2
des neuves pour vérifier qu'elles sont bien rangées. Tant que cette vérification
n'a pas réussi, rien ne change. Ensuite, seules les nouvelles parts ouvrent
Ruche. Les services continuent de tourner ; secrets, certificats et volumes
gardent leur contenu.

- **Coupure de courant pendant le changement** : l'ancien jeu de parts ou le
  nouveau ouvre Ruche, jamais les deux, jamais aucun. Gardez les deux jusqu'à la
  fin de la commande. Si le ménage du disque n'a pas pu finir, le prochain
  `ruche unlock` le termine.
- **Anciennes copies** : une sauvegarde, une image de VM ou une copie de
  `/var/lib/ruche.img` ou de `/var/lib/ruche/state` faite avant le changement
  s'ouvre toujours avec les anciennes parts, et seulement avec elles. La
  restaurer remet donc les anciennes parts en service. Gardez-la, avec ses
  parts, jusqu'à ce que ces trois points soient vrais :
  1. Ruche a redémarré et `ruche unlock` a accepté les nouvelles parts ;
  2. vos services tournent et vous avez relu leurs données ;
  3. une nouvelle sauvegarde est faite.

  Supprimez-la ensuite avec `shred -u <copie>`, sur le serveur et partout où elle
  a été recopiée, puis détruisez les anciennes parts. Si ces parts ont été vues,
  n'attendez pas : tant que la copie existe, elles ouvrent tout ce qu'elle
  contient.
- **Le disque lui-même** : Ruche réécrit son fichier d'état et efface l'ancien,
  mais un SSD ou un système de fichiers à instantanés peut en garder des
  morceaux. Seul un disque chiffré (LUKS) protège contre quelqu'un qui le
  démonterait.

Les copies faites par Ruche ont leurs propres règles après un changement ou un vol de parts :
[guide des sauvegardes](reference-sauvegarde.md#après-un-ruche-rekey).

Faut-il changer aussi les secrets ? Non, si personne d'autre n'a pu lire le
disque ou une copie : des parts seules n'ouvrent rien. Oui, si une copie a pu
sortir avec 2 parts. Changez alors chaque valeur (`ruche secret set` ou
`ruche secret rotate`), là où elle sert aussi. `ruche rekey` garde les clés de
namespace, qui chiffrent les volumes : celui qui les a déjà tirées d'une copie
lirait encore les volumes et les nouveaux secrets s'il obtenait aussi le disque
actuel. Pour s'en protéger, repartez d'un `ruche init` neuf et rechargez les
données.

## 4. Premiers services

Le dossier `examples/maison` décrit n8n relié à PostgreSQL (volume chiffré),
un site web, leurs entrées HTTPS (`porte`) et les sorties permises à n8n
(`envol`). Remplacez `example.org` par votre domaine, puis :

```sh
ruche apply -f examples/maison --dry-run   # vérification locale, rien n'est envoyé
ruche apply -f examples/maison/1-namespaces --ensemble maison
# L'image officielle de PostgreSQL démarre en root : la corriger d'abord.
ruche harden docker.io/library/postgres@sha256:e7642ac3e515e24afb33f63eb6a21f3326e4c0ae6110129f5ef206ee48502c93 \
  -t postgres -n maison/automatisation
ruche apply -f examples/maison --ensemble maison
ruche status                               # chaque service, et ce qui bloque
ruche logs -f                              # ce que fait Ruche, en continu
```

La référence affichée par `ruche harden` est celle du fichier
`4-services/postgres.toml` sur une machine x86-64 ; sur une machine ARM, recopiez
la vôtre. Le [guide des images](guide-images.md) explique ce que Ruche refuse et
pourquoi.

### Envoyer tout un dossier

`--ensemble` donne un nom au dossier et l'envoie d'un coup :

```sh
ruche apply -f maison --ensemble maison --dry-run   # ce qui changerait, sans rien changer
ruche apply -f maison --ensemble maison             # tout, ou rien
ruche apply -f maison --ensemble maison --retirer   # et supprime ce qui n'y est plus
```

```text
~ service/maison/site/web
! porte/maison/site/ancienne
✓ maison : 1 changé, 9 inchangés (révision 42)
```

- `+` créé, `~` changé, `-` retiré, `!` absent du dossier mais gardé.
- Une erreur dans un seul fichier, et rien ne change. Toutes les erreurs de tous les
  fichiers s'affichent d'un coup.
- `--dry-run` passe les mêmes contrôles que l'envoi, sur l'état réel de Ruche.
- Un objet inchangé n'est pas touché, et son service ne redémarre pas. Un secret écrit
  avec `valeur` compte toujours comme changé : Ruche ne compare pas les secrets.
- `--retirer` ne supprime que des objets de cet ensemble. Les données des volumes restent
  sur le disque. Un dossier vide est refusé : c'est le plus souvent un mauvais chemin.
- Un objet n'a qu'un ensemble. Le changer par `ruche apply` seul, ou depuis un autre
  dossier, est refusé (`R0826`), sauf avec `--prendre`. `ruche get` dit où il est.
- Si deux personnes envoient en même temps, même depuis deux machines du cluster, un
  dossier passe après l'autre, entier.
- Pour des objets déjà en place : ceux qui sont identiques au dossier entrent dans
  l'ensemble au premier envoi ; pour ceux qui diffèrent, ajoutez `--prendre`.
- Un envoi fait 1 Mio au plus, tous fichiers compris.

### Suivre et dépanner un service

```sh
ruche status -n maison                                 # état des services et raison d'une attente
ruche logs n8n -n maison/automatisation                # ses 100 dernières lignes
ruche logs n8n -n maison/automatisation -f             # en continu
ruche logs n8n -n maison/automatisation -p             # l'instance d'avant
ruche get service n8n -n maison/automatisation         # sa configuration (--json pour un script)
ruche restart n8n -n maison/automatisation             # une instance neuve
ruche stop n8n -n maison/automatisation                # l'arrête, sans rien effacer
ruche start n8n -n maison/automatisation               # le relance
```

- Un service qui redémarre en boucle : `ruche logs` montre d'office le journal de
  l'instance qui vient de s'arrêter. Ruche garde celui de la dernière instance
  retirée de chaque service, jusqu'à la suppression du service.
- `restart` ne coupe pas un service sans volume : l'ancienne instance sert jusqu'à
  ce que la nouvelle réponde. Avec un volume, elle s'arrête d'abord. Chaque
  relance est inscrite à l'audit.
- `stop` garde la déclaration, les volumes et les secrets du service. Il reste arrêté
  jusqu'à `ruche start`, même après un redémarrage de Ruche ou du serveur.
  `ruche apply` enregistre une nouvelle déclaration sans le relancer, et le rappelle.
  Le supprimer puis le redéclarer le fait démarrer.
- Pendant l'arrêt, une `porte` HTTPS répond « 503 », et une `porte` TLS ferme la
  connexion. Un certificat déjà obtenu reste renouvelé. S'il n'y en a pas encore, Ruche
  attend la relance pour le demander, et la `porte` ne répond pas.
- `ruche load` envoie une sauvegarde à un service qui déclare une commande `[load]` :
  [exemple avec PostgreSQL](guide-depuis-kubernetes.md#recharger-une-base).
- Lire un journal demande le droit de lire le service, relancer ou arrêter celui de le
  modifier. Une application peut écrire des secrets dans son journal : le droit
  `debug` seul n'y donne pas accès.
- Les lignes ne sont pas datées par Ruche. Sur un terminal, le niveau qu'une ligne
  annonce (`ERROR`, `warn:`…) est mis en couleur ; son texte ne change pas.
- Ruche garde les 16 derniers Mio du journal de chaque instance, et rend le reste au
  disque chaque seconde. Rien ne le fait pendant que le démon est arrêté.
- Quand une instance s'arrête seule, son code de sortie est dans `ruche logs`.

### Le journal de Ruche

Sans nom de service, `ruche logs` montre ce que fait Ruche lui-même, à l'heure de la machine :

```sh
ruche logs                            # les 100 derniers messages
ruche logs -f                         # en continu
ruche logs --niveau erreur            # seulement les erreurs
ruche logs --niveau avertissement     # les erreurs et les avertissements
ruche logs --niveau detail            # tout, y compris chaque appel à l'API
ruche logs --depuis 2h                # ce qui date de moins de 2 heures (30m, 7j…)
```

- Sur un terminal, `ERREUR` est en rouge et `AVERT.` en jaune, le sujet du message en
  gras et les commandes à taper soulignées. Les messages identiques qui se suivent sont
  regroupés : « ↻ 8 fois de suite depuis 23:38:04 ».
- Dans un tube ou un fichier, chaque message garde sa ligne datée, sans couleur.
  `--couleur toujours` garde la mise en forme (`ruche logs --couleur toujours | less -R`) ;
  `--couleur jamais` ou la variable `NO_COLOR` retire les couleurs.
- `TZ=UTC ruche logs` affiche les heures en UTC.
- Si le démon est arrêté ou ne démarre pas, la même commande, lancée en root, lit
  le journal sur le disque (`--data` si le dossier n'est pas `/var/lib/ruche`).
- Il occupe au plus 16 Mio : les messages les plus anciens s'effacent. Les détails
  ont leur propre fichier et ne chassent jamais une erreur.
- Il nomme tous les services et cite les dernières lignes d'une instance arrêtée :
  il est réservé à l'administrateur de la plateforme.

Le certificat de chaque `porte` est demandé à Let's Encrypt (défi TLS-ALPN sur
le port 443) dès que le nom DNS pointe vers la VM ; `ruche logs` affiche
« certificat obtenu pour … » quand c'est fait.

## 5. Ce qu'il faut savoir ensuite

- Une erreur dans un fichier est signalée avec sa ligne et la correction
  proposée ; `--dry-run` permet de tout vérifier avant d'envoyer.
- Les secrets (`kind = "secret"`) ne sortent jamais en clair de `ruche get` ni
  du journal d'audit (`ruche audit list`, `ruche audit verify`). Leur valeur n'est jamais écrite sur le
  disque : elle passe directement du démon au conteneur.
- Un service reçoit ses secrets en fichiers avec la section `[secrets]`
  (`pg-password = "/run/secrets/pg-password"`) : lisibles du seul utilisateur de
  l'application, en mémoire, absents de son environnement. Beaucoup d'images
  acceptent alors `POSTGRES_PASSWORD_FILE` au lieu de `POSTGRES_PASSWORD`.
  `NOM = { secret = "…" }` dans `[env]` marche toujours, avec un avertissement.
- **Mise à jour depuis le jalon 1** : cette version écrivait les secrets résolus
  dans `instances/<id>/spec.json`, lisible par les autres comptes de la machine.
  Le démon nettoie ces fichiers à son démarrage et l'annonce dans
  `ruche logs`. Si d'autres comptes ont pu ouvrir une session sur cette
  machine, ou si son disque a été sauvegardé ou copié, changez ces secrets.
- Un namespace neuf n'accepte que des images durcies, contrôlées à l'`apply`. Un
  namespace du jalon 1 garde le niveau `compat`, sans contrôle, tant que vous
  n'écrivez pas `niveau = "durci"` : voir le [guide des images](guide-images.md).
- La racine des conteneurs est en lecture seule : une image qui écrit hors de
  ses volumes déclare ses dossiers éphémères avec `tmpfs = ["/chemin"]`. Chacun
  tient 64 Mio ; pour plus, `tmpfs = [{ path = "/chemin", size = "256Mi" }]`, qui vaut
  aussi pour `/tmp` et `/run`. Ce qui y est écrit compte dans `memory`.
- `generer = 32` ne tire une valeur que si le secret n'existe pas : le réappliquer ne
  change rien. Pour une valeur neuve : `ruche secret rotate <nom> -n <namespace>`,
  puis changez-la aussi dans la base qui l'utilise. Exception : changer son `usage`
  en tire une neuve, pour qu'un secret de service ne passe pas au débogage.
- Une sonde est une page (`http`), un port (`tcp`) ou une commande lancée dans
  l'instance (`exec = ["pg_isready"]`). `command` et `args` changent la commande de
  démarrage de l'image : voir la [référence](reference-objets.md#service).
- Depuis la machine elle-même, seul `root` joint l'adresse d'un conteneur. Un
  autre compte attend sans réponse. Pour charger une base, préférez `ruche load` ; sinon,
  lancez `sudo psql -h <adresse> -U <rôle>`, et non `psql` ou `sudo -u postgres psql`. L'adresse est
  dans `/var/lib/ruche/instances/<id>/net.json`.
- La somme des `memory` peut dépasser la mémoire de la machine : `ruche apply` prévient
  alors (`W0244`) sans refuser. Ruche compte un dixième de la machine, entre 256 Mio et
  1 Gio, pour le système.
- Un namespace qui contient encore quelque chose ne se supprime pas (`R0824`) : Ruche liste
  ce qu'il reste.
- Mettre à jour un service sans volume ne coupe personne : l'ancienne instance quitte le
  proxy et le DNS dès que la nouvelle est prête, puis s'arrête 6 s plus tard au moins.
- Les conteneurs n'ont pas droit à `io_uring`, comme sous Docker. PostgreSQL 18 marche avec
  son réglage d'origine, pas avec `io_method = io_uring`.
- Une application qui ne répond plus à sa sonde ne reçoit plus de visiteurs, mais n'est pas
  relancée tout de suite : ils reviennent dès qu'elle répond. Au bout de 5 minutes de
  silence, Ruche la relance ; `relance_apres` dans `[probe]` change ce délai. Une
  application qui s'arrête d'elle-même est relancée aussitôt.
- Une sonde attend 2 s. Pour un service plus lent, écrivez `timeout = "10s"` dans
  `[probe]`.
- Un service qui a un volume n'a jamais deux instances actives à la fois.

## 6. Donner accès à d'autres personnes

Sans rien faire, seul root peut parler à Ruche. Pour que chacun ait son nom dans
l'audit et seulement ses droits :

1. un groupe `ruche`, puis un compte Unix par personne (jamais de compte
   partagé), et un redémarrage du démon pour qu'il ouvre sa socket au groupe :

   ```
   groupadd --system ruche
   useradd -m -G ruche alice
   systemctl restart ruche && ruche unlock
   ```

2. la personne et ses droits, dans des fichiers d'objets :

   ```toml
   api = "ruche/v1"
   kind = "personne"
   name = "alice"
   namespace = "plateforme"
   uid = 1001              # id -u alice
   ```

   ```toml
   api = "ruche/v1"
   kind = "droit"
   name = "alice-site"
   namespace = "maison/site"
   personne = "alice"
   droits = ["membre", "debug"]
   ```

Alice se connecte en SSH avec son compte (ou se passe de SSH : [guide](guide-acces-distant.md)) et utilise `ruche` directement. Les
droits valent pour le namespace nommé et ses projets : `membre` gère services,
portes, envols, secrets et configs ; `admin` (niveau 2 ou `plateforme`) gère aussi les
droits ; `debug` ouvre un conteneur de débogage ; `debug-tracer` permet de tracer
l'instance réelle et n'est jamais implicite, même pour root. Être dans le groupe
sans objet `personne` ne donne aucun droit. Retirer un droit agit à la requête
suivante, et chaque changement reste dans l'audit (`ruche audit list`).

### Second facteur

Tracer une instance réelle demande un code d'application d'authentification
(TOTP, 6 chiffres), en plus du droit :

```
root$  ruche mfa inviter alice     # code à usage unique, valable 24 h
alice$ ruche mfa enroler           # demande ce code, affiche le secret, exige un premier code
```

Un code ne sert qu'une fois, et cinq codes faux de suite bloquent quinze
minutes, même si le démon redémarre. Téléphone perdu :
`ruche mfa reinitialiser alice`, puis une nouvelle invitation. L'heure du nœud
doit être juste (NTP).

Pour ouvrir une session, tracer un service ou vérifier qui l'a fait :
[Déboguer un service](guide-debogage.md).

## 7. Plusieurs copies, et retour en arrière

`copies = 2` en tête d'un `service` garde deux instances en marche. Les visites se
partagent entre elles. Si l'une tombe, les suivantes passent par l'autre pendant que Ruche
la refait. Une mise à jour ou un `ruche restart` les remplace une par une.

- Un service à volume n'a qu'une copie (`R0217`) : deux bases sur les mêmes fichiers les
  abîmeraient.
- Laissez une seule copie à une application qui garde ses sessions en mémoire, ou qui
  lance elle-même des tâches à heure fixe : chaque copie les lancerait.
- Chaque copie prend sa mémoire : deux copies à 512 Mio en demandent 1 Gio.
- Elles sont toutes sur la même machine : elles protègent d'une application qui tombe, pas
  d'une machine qui s'arrête.
- Une copie peut mourir en pleine visite. Une page demandée est alors redemandée à l'autre ;
  un formulaire envoyé ne l'est pas, car il a pu être enregistré : le visiteur voit une erreur.

Ruche garde les 5 dernières versions de chaque service :

```sh
ruche historique blog -n maison/site              # numéro, date, auteur, ce qui a changé
ruche revenir blog -n maison/site                 # la version d'avant
ruche revenir blog -n maison/site --version 7     # une version précise
```

`revenir` ne touche ni aux données d'un volume, ni aux secrets, ni aux objets `config`.
Corrigez aussi le fichier du service : le prochain `ruche apply` remet ce qu'il contient.

## 8. Partager la machine entre équipes

Chaque équipe est un `namespace` de niveau 2. Son responsable y est `admin` : il crée ses projets,
envoie ses services et donne des droits sans vous. `[quota]` fixe ce qu'il peut prendre, pour que ses
voisins gardent leur part :

```toml
api = "ruche/v1"
kind = "namespace"
name = "boutique"
namespace = "plateforme"
ports_tcp = 2            # ports `tls` dédiés, pour toute l'équipe

[quota]
cpu = "4"                # cœurs que ses services se partagent, sur chaque machine
memory = "8Gi"           # somme des `memory` de ses services et de ses tâches
disque = "100Gi"         # somme des `size` de ses volumes
debit_disque = "50Mi"    # lus, et autant d'écrits, par seconde, sur chaque machine
projets = 10             # nombre de projets, même non déclarés
```

Seul un `admin` de `plateforme` change le quota d'une équipe. Celle-ci peut découper le sien : un
projet accepte aussi `cpu`, `memory` et `disque` dans `[quota]`, sans pouvoir dépasser celui de l'équipe (`R0836`).

Ce qui dépasserait est refusé à l'envoi (`R0834`), avec le compte exact. Rien de ce qui tourne ne
s'arrête, et ce qui fait baisser le total passe toujours. Un service arrêté par `ruche stop` ne
compte plus dans la mémoire, mais garde son disque. Une tâche compte même entre deux passages, pour qu'elle ait sa place à l'heure dite.

`ruche quota` montre où en est chaque équipe :

```
ÉQUIPE              PROMIS      ACCORDÉ
boutique
  processeur        partagé     4 cœurs
  mémoire           7 Gio       8 Gio       87 %
    boutique/site   5 Gio       6 Gio       83 %
    boutique/admin  2 Gio       sans limite
  disque            30 Gio      100 Gio     30 %
    boutique/site   30 Gio      sans limite
  débit du disque   partagé     50 Mio/s
  projets           3           10          30 %
  ports `tls`       1           2           50 %
```

- Un membre ne voit que son équipe et ses propres projets.
- Pendant une mise à jour, l'ancienne et la nouvelle instance prennent de la mémoire ensemble. Si
  l'équipe est pleine, ses mises à jour passent l'une après l'autre.
- `ruche apply` prévient si un quota est plus petit que ce qui est déjà promis (`W0834`), ou si les
  quotas réunis dépassent la mémoire ou le disque des machines (`W0835`).
- Une machine qui rejoint le cluster y entre avec ses services, même si l'équipe dépasse alors son
  quota : ils tournaient déjà. L'équipe ne peut plus rien ajouter tant qu'elle dépasse.
- Sans `[quota]`, rien ne change : l'équipe n'a pas de limite.

`cpu` et `debit_disque` ne refusent rien : au-delà, les services de l'équipe ralentissent, et ceux des
voisins gardent leur vitesse.

- Quand la machine est pleine, chaque équipe reçoit selon son `cpu`, quel que soit le nombre de ses
  services. Un service d'une équipe sans `cpu` pèse comme un cœur : donnez un `cpu` à toutes.
- Un changement vaut tout de suite. Mais un service déjà lancé quand l'équipe reçoit son premier
  `cpu` ou `debit_disque` n'y entre qu'à son prochain lancement : `ruche restart` pour ne pas attendre.
- Une session de débogage ne compte pas dans la part de l'équipe.
- `debit_disque` demande le contrôleur `io` des cgroups, présent dans Debian et Ubuntu. S'il manque,
  `ruche status` et `ruche doctor` disent « débit non imposé » (`W1609`).

Avec `disque`, tout volume nouveau ou changé doit avoir un `size` (`R0835`) : c'est lui qui est
compté, et le noyau empêche le volume de le dépasser. `size` ne descend pas sous ce que le volume
occupe déjà (`R0843`). Un service déjà déclaré sans `size` continue,
et `ruche quota` le nomme.

Sur une machine où une équipe a un quota `disque` et des volumes, les images ne prennent jamais la
place promise aux volumes. Quand elle manque, Ruche efface d'abord les images qui ne servent plus,
puis refuse la nouvelle (`R0838`). La version en marche continue de servir, et une image déjà
installée est toujours acceptée.

### Effacer les données d'un ancien service

Supprimer un service garde ses données. Elles comptent toujours dans le disque de l'équipe, et le
service les retrouve s'il revient sous le même nom. Pour les voir, puis les effacer pour de bon :

```sh
ruche volume -n boutique/site                      # volumes, et ceux laissés par d'anciens services
ruche volume delete ancien/data -n boutique/site   # redemande le nom ; `--oui` dans un script
```

Ruche refuse d'effacer un volume qu'un service déclare encore, même arrêté (`R0837`). Un namespace
ne se supprime qu'une fois ses volumes effacés (`R0824`), sinon une autre équipe du même nom en
hériterait.

Dans un cluster, la commande se lance de n'importe quelle machine de confiance ; celle qui porte le
volume doit être reliée. Une machine coupée des autres n'efface rien. Si le lien casse au mauvais
moment, Ruche dit que le résultat est inconnu (`R0842`) : relancez la même commande. D'ici là, aucun
service ne reprend ce volume (`R0841`).
