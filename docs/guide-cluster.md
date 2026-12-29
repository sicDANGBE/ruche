# Relier plusieurs machines

Exemple de bout en bout : **dsm01**, à la maison, sera le maître ; **pc**, à la maison aussi ;
**ionos**, un serveur loué, le seul exposé sur Internet.

> **Ce que fait cette version** : les machines tiennent toutes une copie des réglages, et une autre
> prend la suite si le maître est perdu. Un site répond par n'importe laquelle. Un service **sans
> volume** va seul là où il y a de la place, et repart ailleurs en une demi-minute si sa machine ne
> répond plus. Un service **avec un volume** reste sur sa machine, avec ses données : si elle
> s'arrête, il s'arrête.

## Avant de commencer

- Ruche installé et démarré sur chaque machine : [guide d'installation](guide-installation.md).
- dsm01 peut avoir ses services : rien n'y est touché. Les machines qui **rejoignent** aussi :
  voir [Relier une machine qui a déjà des services](#relier-une-machine-qui-a-déjà-des-services).
- Pour chaque paire de machines, **une seule** doit pouvoir joindre l'autre sur le port 443.
  Ici, ionos est joignable de partout, et dsm01 et pc se voient dans la maison : **aucun port à
  ouvrir sur la box**. Chez l'hébergeur, ouvrez 443/tcp vers ionos dans le panneau.

## Relier, à la main

Chaque machine a une **carte** : sa clé publique et ses adresses. On donne à chacune la carte de
l'autre.

```console
dsm01$ sudo ruche node carte
ruche1.9sX…Qk

ionos$ sudo ruche join ruche1.9sX…Qk
  sudo ruche node add <nom> ruche1.bT4…zA      ← la commande à lancer sur dsm01

dsm01$ sudo ruche node add ionos ruche1.bT4…zA --temoin
```

Sur une machine où Ruche n'est pas encore installé, `ruche install --rejoindre ruche1.9sX…Qk` fait
les deux d'un coup.

De même pour pc, sans `--temoin`. Le lien se fait ensuite seul, en une minute au plus :

```console
dsm01$ ruche node
NOM    RÔLE    ÉTAT             COPIE  ENTRÉE    VERSION
dsm01  maître  présent (ici)    vote   Internet  0.4.0
pc     second  présent (2 ms)   vote   Internet  0.4.0
ionos  témoin  présent (24 ms)  vote   Internet  0.4.0
```

`--temoin` est à mettre pour un serveur loué : il vote et garde une copie chiffrée des réglages,
mais ne peut ni ouvrir les secrets ni donner d'ordres. Il reçoit seulement ceux des services que
vous placez sur lui, et les garde en mémoire.

Sur pc, lancez `ruche unlock` avec **les parts de dsm01** : les réglages, secrets compris, sont
maintenant les mêmes. Ceux que pc avait avant sont mis de côté et reviennent s'il quitte le cluster.

### Relier une machine qui a déjà des services

Les commandes sont les mêmes. Avant, déverrouillez les **deux** machines, celle qui arrive avec ses
propres parts : ses secrets sont rescellés par le cluster.

```console
pc$ sudo ruche unlock          # les parts de pc
pc$ sudo ruche join ruche1.9sX…Qk
✓ dsm01 joint, identité vérifiée (…)
✓ cette machine s'appelle « pc » dans le cluster
✓ 2 services repris, toujours sur elle
```

- Ses conteneurs ne sont **pas relancés**, ses données ne bougent pas, et un service arrêté reste
  arrêté. Ses tâches planifiées la suivent aussi. Ses déclarations reçoivent `node = "pc"` : ajoutez-le à vos fichiers. Pendant quelques
  secondes, elle refuse les changements (`R1533`).
- Ne sont pas repris, et sont affichés : personnes, droits, seconds facteurs et `policy`. Ce sont
  ceux du cluster. Une machine sans aucun service ni donnée ne garde pas non plus ses namespaces.
- **Si quelque chose ne va pas ensemble, rien ne change d'aucun côté**, et `join` affiche tout d'un
  coup avec le remède (`R1532`) : même service, même secret ou même nom de site des deux côtés,
  namespace réglé autrement, port déjà pris, porte ou service oublié qui se mêlerait à ceux qui
  arrivent. Corrigez et relancez la même commande. Le plus simple est de donner à chaque machine ses
  propres namespaces.
- **Pour faire revenir une machine sortie du cluster**, supprimez d'abord d'un côté ce que les deux
  déclarent : ses services y sont encore, en attente d'elle.
- Une coupure de courant au milieu ne casse rien : la machine est seule comme avant, ou reliée. Si
  `ruche node` dit qu'elle a été coupée, déverrouillez-la.
- Ensuite, elle s'ouvre avec **les parts du cluster**. Gardez quand même les siennes : elles seules
  ouvrent son état d'avant, rangé là où `join` l'affiche. Il revient si elle quitte le cluster, tel
  qu'il était en y entrant.

### Copier les cartes sans se faire piéger

Une carte n'est **pas secrète** : la voler ne donne aucun accès, il faudrait la clé privée, qui ne
quitte jamais sa machine. Mais si quelqu'un la **remplaçait** par la sienne en chemin, c'est sa
machine que vous inscririez. Copiez-la donc d'un terminal SSH à l'autre, et comparez les
empreintes que les deux commandes affichent.

## Choisir la machine d'un service

```toml
kind = "service"
name = "blog"
node = "ionos"
```

- **Sans `node`, Ruche choisit** : un service sans volume va avec ceux de son projet s'il y a la
  place, sinon sur la machine qui a le plus de mémoire libre. Déclaré de nouveau, il reste où il est.
  Avec un volume, il va sur le maître choisi.
- Avec `node`, il ne tourne que là. Ajoutez `ailleurs = true` s'il préfère cette machine sans en
  dépendre : il part si elle ne répond plus, et y revient.
- **Sans volume**, changer `node` le déplace : la nouvelle machine le démarre pendant que l'ancienne
  répond encore, puis prend la suite.
- **Avec un volume**, Ruche refuse (`R1527`) : ses données ne le suivraient pas. Copiez-les,
  supprimez le service, déclarez-le sur l'autre machine, puis rechargez-les.
- Les services qui partagent un nom d'hôte (`site.fr/` et `site.fr/api`) doivent être sur la même
  machine (`R1528`).

Aucune machine ne convient : `ruche apply` refuse et dit pourquoi pour chacune (`R1534`). Ruche ne
met jamais de lui-même un service qui lit un secret sur un témoin, ni un service sur une machine
d'un autre type de processeur. Pour une machine souvent éteinte :

```sh
sudo ruche node auto pc non     # Ruche n'y place plus rien ; ce qui y tourne y reste
```

`ruche status` montre la machine de chaque service. `logs`, `restart`, `stop` et `start` marchent
depuis n'importe quelle machine de confiance. `debug`, `load` et `restaurer` se lancent sur celle du
service ; sinon Ruche dit laquelle (`R1529`). Les copies aussi se font sur chaque machine, vers ses
propres disques ou ceux d'une autre : [sauvegarder un cluster](reference-sauvegarde.md#dans-un-cluster). Un témoin ne commande que ses propres services.

### Un service en appelle un autre

Rien à changer : `postgres:5432` marche depuis un site du même projet, où que tourne `postgres`, et
continue de marcher s'il change de machine. Deux conditions :

- le service appelé déclare ses `ports`. Sans eux, il ne se joint que depuis sa propre machine ;
  `ruche logs` le signale ;
- la connexion est en TCP. Rien ne passe en UDP d'une machine à l'autre.

Un service `export` d'une équipe se joint aussi depuis ses projets, sur toutes les machines, sous le
nom `cache.maison.ruche.internal`.

La connexion passe par le lien, donc chiffrée. La machine de `postgres` vérifie à chaque fois que
l'autre fait tourner un service de ce projet, que ce projet y a droit et que le port est déclaré :
les autres projets n'y accèdent pas.

- Ouvrir une connexion coûte quelques allers-retours entre les machines, et chaque requête en coûte
  un. Gardez ensemble une application bavarde et sa base.
- Machine du service débranchée : ses connexions sont coupées en 40 secondes au plus. Pendant un
  redémarrage du service, une nouvelle connexion l'attend 5 secondes.
- Redémarrer Ruche sur une des deux machines coupe ces connexions ; l'application se reconnecte.
- 250 connexions à la fois par projet et par machine, et 1000 en tout vers les autres machines.

## Choisir les machines exposées sur Internet

Une requête peut arriver par n'importe quelle machine : elle est passée, **encore chiffrée**, à celle
qui a le site. Le certificat et sa clé ne sont que sur la machine du site. Si celle-ci redémarre, les
visiteurs l'attendent, dix secondes au plus.

Ici, seul ionos doit recevoir Internet. Sur le maître :

```sh
sudo ruche node entree dsm01 non
sudo ruche node entree pc non
```

Faites ensuite mener le DNS de **tous** vos sites à ionos. La box garde ses ports fermés. dsm01 et
pc répondent encore aux appareils de la maison, et à eux seuls. Dès qu'une machine est cachée, une
machine ajoutée plus tard l'est aussi, jusqu'à `ruche node entree <nom> oui`.

Si ionos s'arrête, les sites ne répondent plus d'Internet. Pour l'éviter, exposez deux machines : deux
adresses dans le DNS, ou un répartiteur de charge devant elles.

### Avec un répartiteur de charge

Réglez-le en **TCP**, ports 443 et 80, sans certificat, avec le **protocole PROXY version 2** : il ne
déchiffre rien, et Ruche connaît la vraie adresse du visiteur. Puis, pour chaque machine derrière
lui, donnez son adresse :

```sh
sudo ruche node entree ionos oui --repartiteur 10.0.0.5
```

Un répartiteur déclaré qui n'envoie pas cet en-tête est refusé. La même chose venant d'une autre
adresse aussi : personne ne se fait passer pour un autre visiteur.

### Protéger vos noms (CAA)

Une machine d'entrée piratée ne lit pas le trafic, mais elle pourrait demander un certificat pour vos
sites. Un enregistrement DNS l'en empêche : il ne permet qu'au compte de Ruche d'en obtenir.
`ruche node` affiche la ligne exacte à ajouter pour chaque site qui ne l'a pas. Si le site change de
machine vers un témoin, ou l'inverse, la ligne change : `ruche node` le dit.

## Relier depuis un dépôt git ou Ansible

Tout se fait sans question posée, sans secret, et se relance sans effet.

**Avec Ansible**, dans l'[inventaire](../deploy/ansible/inventaire.exemple.yml), mettez le nom de la
machine maître dans `ruche_maitre`, et `ruche_temoin: true` sous le serveur loué, puis :

```sh
ansible-playbook relier.yml
```

Chaque machine prend le début de son nom d'inventaire (`pc.example.org` devient `pc`) ; pour un
inventaire en adresses IP, ou pour choisir, ajoutez `ruche_nom: pc` sous elle.

Pour cacher une machine d'Internet : `ruche_entree: false`. Pour un répartiteur devant elle :
`ruche_entree: true` et `ruche_repartiteurs: ["10.0.0.5"]`.

Les cartes sont lues par SSH, qui vérifie déjà chaque serveur.

**Avec un fichier dans un dépôt**, `machines.toml` :

```toml
[machines.dsm01]
carte = "ruche1.9sX…Qk"
entree = false                    # cachée d'Internet

[machines.ionos]
carte = "ruche1.bT4…zA"
temoin = true
entree = true
# repartiteurs = ["10.0.0.5"]     # s'il y en a un devant
# auto = false                    # Ruche n'y place rien de lui-même
```

```sh
sudo ruche node apply -f machines.toml     # sur dsm01
sudo ruche join ruche1.9sX…Qk              # sur chaque autre machine, une fois
```

- Une erreur dans le fichier : rien ne change.
- Une machine **retirée** du fichier, ou dont la **clé a changé**, est seulement signalée. Ajoutez
  `--retirer` pour l'exclure ou la remplacer (Ansible : `-e ruche_retirer=true`).
- **Qui peut modifier ce fichier peut faire entrer une machine dans le cluster.** Protégez la
  branche et faites relire les changements.

## Adresses

Ruche devine les adresses de la carte : les noms de vos portes, puis les adresses des cartes
réseau. Pour les choisir, une fois pour toutes :

```sh
sudo ruche node carte --adresse maison.example.org --adresse 192.168.50.20
```

Sur la machine maître, cela corrige aussi l'adresse que les autres ont apprise. Sur une autre,
redonnez ensuite sa nouvelle carte au maître : `ruche node add <nom> <carte>`.

## Retirer une machine

```sh
sudo ruche node evict pc     # sur le maître du moment
```

Sa clé n'ouvre plus rien, aussitôt. Elle retrouve l'état qu'elle avait avant d'entrer dans le
cluster ; ses données restent sur elle, mais celles d'un volume créé **depuis** ne s'ouvrent
qu'avec les clés du cluster : copiez-les avant. Si elle était
éteinte, lancez la même commande sur elle à son retour pour qu'elle oublie le cluster.

**Machine réinstallée** : sa clé a changé, `node add` la refuse d'abord (`R1505`). Vérifiez que
c'est bien elle, puis relancez avec `--remplacer`.

## Le maître, et ce qui se passe en cas de panne

Le premier de l'ordre est le maître. Vous le choisissez, et personne ne le remplace tant qu'il
répond :

```sh
sudo ruche node ordre dsm01 pc ionos     # sur le maître ; effet immédiat
```

`apply`, `delete` et les autres commandes se lancent sur n'importe quelle machine de confiance :
elles vont au maître toutes seules. Seules celles qui changent les machines (`node add`, `evict`,
`ordre`, `role`, `entree`, `auto`, `port`) se lancent sur le maître.

| Panne | Effet |
|---|---|
| pc ou ionos s'arrête | ses services sans volume repartent ailleurs en une demi-minute ; ceux qui ont un volume, ou un `node` sans `ailleurs`, s'arrêtent |
| dsm01 s'arrête | pc devient maître en moins d'une minute, puis reprend les services de dsm01 comme ci-dessus. Au retour de dsm01, il reprend son rôle après 5 minutes |
| dsm01 et pc s'arrêtent | ionos, témoin, passe en sauvegarde |
| une machine ne joint plus personne | elle passe **en sauvegarde** |

**Au retour de la machine**, un service parti ailleurs y revient dès qu'il y est de nouveau prêt, sans
coupure. Après 10 minutes d'absence il reste où il est, sauf s'il la nomme avec `node` et
`ailleurs` : il y revient quand elle est là depuis 10 minutes. Les services qui partagent un nom d'hôte ne se
séparent pas : si l'un d'eux attend cette machine, les autres y reviennent aussi. Si aucune machine n'a la place, il part
quand même là où il en manque le moins. Pendant une coupure de réseau, il peut tourner des deux côtés
à la fois : sans volume, chacun sert les siens.

Avec deux machines, seul le maître peut reprendre les services de l'autre, et aucune ne remplace l'autre : il en faut trois pour savoir laquelle
est vraiment en panne.

**En sauvegarde**, les services de la machine continuent, et `logs`, `status`, `restart` et `unlock`
marchent. `stop` et `start` aussi : les autres l'apprendront à leur retour. Tout autre changement est
refusé (`R1520`). Elle en sort seule dès qu'une autre répond.

```console
dsm01$ ruche status
⚠ en sauvegarde depuis 12 min : ne joint ni pc ni ionos
```

« Sauvegarde » ne veut pas dire copie de vos données : un volume n'est que sur sa machine.

### dsm01 est perdue pour de bon

pc est alors le maître. Sur pc :

```sh
sudo ruche node evict dsm01
```

Les services de dsm01 sans volume et sans `node` sont déjà repartis. Ceux qui ont un volume restent
**à l'arrêt**, car leurs données sont sur dsm01. Rétablissez-les, puis `ruche start`. Ceux qui nomment
dsm01 dans `node` attendent que vous choisissiez une autre machine. Si dsm01 a été réinstallée, inscrivez-la avec
`ruche node add dsm01 <carte> --remplacer` : l'effet est le même. Ruche refuse les deux (`R1511`)
tant que dsm01 répond. Ne le faites pas pour une simple coupure de réseau : dsm01 fait encore tourner
ses services de son côté.

### Les autres machines sont perdues pour de bon

Sur la machine de confiance qui reste :

```sh
sudo ruche node sauver
```

Ruche montre ce qui sera perdu, puis demande le nom de la machine et 2 parts de la clé maître. Elle
devient alors le maître d'un cluster neuf, avec tous vos réglages. Si les services tournaient
ailleurs, ceux qui ont des volumes restent **à l'arrêt** : rétablissez leurs données, puis
`ruche start`. Les autres démarrent ici.

À ne faire que si les autres sont vraiment perdues. Rallumées, elles ne rejoignent pas ce cluster ;
si elles sont plusieurs, elles continuent l'ancien de leur côté. Sur chacune, lancez
`ruche node evict <son nom>`, puis inscrivez-la à nouveau.

## Mettre à jour

Sur le maître :

```console
$ sudo ruche update
Ruche 0.5.0 → 0.5.1   notes : https://github.com/sicDANGBE/ruche/releases/tag/v0.5.1
✓ téléchargé, signature vérifiée
✓ Ruche 0.5.1 installé
Les autres suivront dans 10 minutes, une par une : pc, ionos.
```

Dix minutes plus tard, le maître fait suivre les autres : le témoin d'abord.
`ruche node` dit où en est chacune.

- **Une à la fois.** Le maître attend que la précédente soit revenue, à jour, avec sa copie et ses
  services prêts. Il n'en arrête jamais une si les restantes ne suffisent plus à élire un maître :
  une machine éteinte peut donc faire attendre les autres.
- **Chacune vérifie elle-même la signature** et refuse une version plus ancienne. L'ordre du maître
  dit seulement quand. Un témoin ne peut rien ordonner.
- **Une copie ou une restauration en cours** retarde la machine, et `ruche node` le dit : 6 heures au
  plus. Les autres passent avant elle. Une copie commencée pendant le téléchargement a 5 minutes pour finir.
- **Sans accès à GitHub**, une machine reçoit le programme du maître, par le lien du cluster.
- **Si l'une échoue, tout s'arrête.** Elle remet seule sa version précédente si la nouvelle n'est
  pas saine en 5 minutes. `ruche node` dit laquelle et pourquoi. Une fois corrigé :
  `sudo ruche update --reprendre`.
- **Garder les autres dans leur version** : `sudo ruche update --suspendre`, sur n'importe quelle
  machine de confiance, jusqu'à `--reprendre`.
- **Ce qui ne suit pas tout seul** : une machine verrouillée, une dont le noyau est antérieur à
  Linux 6.5, ou un Ruche en 0.4 ou avant (une dernière fois). `ruche node` le dit : lancez-y
  `sudo ruche update`.

`ruche node plan` montre l'ordre et ses effets, sans rien lancer. Ordres, réussites et échecs sont
dans l'audit de chaque machine.

- **Quelles versions vont ensemble** : [`compatibilite.toml`](../compatibilite.toml), aussi inclus
  dans Ruche. Une version trop éloignée reste reliée, sans copie des réglages, et `ruche node` dit
  par laquelle passer.
- **Une nouveauté qu'une machine plus ancienne ne sait pas lire** est refusée à l'`apply` (`R1523`),
  avec le nom de cette machine. Rien ne se perd en silence.
- **Revenir à la version d'avant** marche tant qu'aucune nouveauté n'a servi. Exception : une fois
  l'état copié entre machines, on ne revient pas à la 0.3.0.
- Ruche **compare les copies** toutes les 10 minutes, si quelque chose a changé. Une copie qui
  diffère de celle du maître est refaite, et c'est écrit dans `ruche audit list`.

## Ce qui protège le lien

- TLS 1.3, où chaque côté prouve sa clé. Aucun réglage ne le désactive, il n'existe pas de mode en
  clair.
- Qui connaît l'adresse, le port et même toutes les cartes est refusé pendant la poignée de main.
- Quelqu'un placé entre deux machines ne lit rien et ne peut rien changer. Il voit seulement
  qu'elles se parlent, et combien.
- Limite : une machine piratée, ou l'hébergeur d'un serveur loué, peut lire ce que **cette**
  machine déchiffre. N'y placez que des services dont les secrets peuvent y vivre.

La clé d'une machine est dans `/var/lib/ruche/noeud.cle`, lisible par root seul. Ne la copiez pas :
deux machines avec la même clé se gênent, et Ruche le signale (`R1504`). Elle est déjà, chiffrée,
dans les [copies de l'état de Ruche](reference-sauvegarde.md#létat-de-ruche).

### Vérifier l'audit d'une autre machine

```sh
ruche audit verify --node ionos
```

ionos envoie son journal, et la vérification se fait ici, avec l'empreinte que le cluster en garde.
Une ligne changée ou une fin effacée se voit donc, même si ionos est piraté (`R1202`).

## Un port réservé, si besoin

Les liens passent par le 443, avec les sites. Pour les en séparer :

```sh
sudo ruche node port ionos 30001     # 443 pour revenir
```

Ouvrez alors 30001/tcp dans le pare-feu de la machine et chez l'hébergeur. Le 443 reste en secours.

## Rétablir le maître depuis une sauvegarde

Rien de plus à faire : son registre l'emporte sur celui des autres machines, même plus récent. Les
machines inscrites **depuis** la sauvegarde sont à inscrire à nouveau, et celles **exclues** depuis
à exclure à nouveau : vérifiez `ruche node`.

## En cas de problème

| `ruche node` montre | À vérifier |
|---|---|
| `attend d'être inscrite` | `ruche node add` n'a pas été lancé sur la machine maître, ou avec une autre carte |
| `n'a pas de copie de l'état : elle a déjà ses propres sauvegardes` | ses copies ne s'ouvriraient plus : voir le [guide des sauvegardes](reference-sauvegarde.md#entrer-dans-un-cluster-en-sortir) |
| `elle a des services : déverrouillez-la` | `ruche unlock` sur elle, avec ses propres parts |
| `ses services restent chez elle : …` | [ce qui ne va pas ensemble](#relier-une-machine-qui-a-déjà-des-services) ; `ruche join` sur elle, avec la même carte, donne les remèdes |
| `sa copie ne suit plus` | version trop ancienne : mettez-la à jour |
| `sa copie diffère … même refaite` | disque ou mémoire de cette machine |
| un site répond `502` | sa machine est absente : `ruche node`, puis `ruche status` |
| `attendus d'une autre machine` (dans `ruche status`) | aucune machine de confiance reliée n'est déverrouillée : `ruche unlock` sur l'une d'elles |
| `absent` | la machine est éteinte, ou aucune des deux ne joint l'autre : port 443, adresses (`ruche node --json`) |
| `refusé : une autre machine utilise déjà l'identité` | le disque a été copié : arrêtez l'une des deux |
| `refusé : versions trop éloignées` | mettez Ruche à jour, une machine à la fois |

Le détail des essais de connexion est dans `ruche logs --niveau detail`.
