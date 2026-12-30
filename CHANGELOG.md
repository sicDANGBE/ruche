# Journal des versions

Ce qui change pour vous à chaque version de Ruche. Pour mettre à jour :
[guide d'installation](docs/guide-installation.md#mettre-à-jour).

## Règle des numéros

Ruche suit [SemVer](https://semver.org/lang/fr/) : `MAJEUR.MINEUR.CORRECTIF`. Ce que le
numéro garantit : les commandes et leurs options, les fichiers que vous déclarez, l'API
locale, les données sur le disque, et le dialogue entre machines.

Tant que Ruche est en `0.x` :

| Passage | Contenu |
|---|---|
| 0.2.0 → 0.2.1 | des corrections seulement, rien à changer chez vous |
| 0.2.1 → 0.3.0 | des ajouts, et parfois un changement incompatible, alors décrit sous **À faire en mettant à jour** |

La `1.0.0` sortira quand tout cela sera stable. Ensuite, un ajout augmentera le deuxième
nombre, et un changement incompatible le premier.

Un seul ajout suffit pour qu'une version ne soit plus un simple correctif. Une version
publiée ne change plus : une erreur se corrige dans la suivante.

## [Non publié]

## [0.6.0] - 2026-12-30

En bref :

- **Les sauvegardes se font seules**, à l'heure dite, sur un disque, une autre machine du cluster, un
  stockage S3 ou un NAS. Une copie ratée se réessaie, et votre téléphone le dit.
- **Ruche essaie vos copies pour vous** : chaque semaine, vos bases sont rechargées à part et
  comparées, et ce qu'un disque a abîmé est réparé depuis un autre.
- **Plusieurs équipes se partagent une machine** : un quota fixe la part de chacune.
- **Le dépôt Git fait foi** : ce qui est changé à la main revient au dernier commit.
- **Moins de coupures** : la nouvelle image arrive avant l'arrêt d'un service à volume.

Lisez **À faire en mettant à jour**, plus bas, avant d'installer.

### Ajouté

#### Sauvegarder et restaurer

- **Copies à heure fixe** : `heure = "03:00"` et `fuseau = "Europe/Paris"`, ou `toutes_les = "6h"`, dans un
  `disque` pour tout ce qui y va, ou dans `[sauvegarde]` pour un seul service. Machine éteinte ou Ruche
  verrouillé à l'heure dite : une seule copie au retour. `ruche sauvegarde` donne la prochaine, et
  l'audit les inscrit au nom de Ruche. Si un `cron` le faisait, retirez-le.
  [Guide](docs/guide-sauvegarde.md#laisser-ruche-copier).
- **Une copie ratée se réessaie et se dit** : disque débranché, dépôt occupé, autre machine ou serveur
  absent, Ruche recommence après 15 min, 30 min, 1 h, puis toutes les 2 h, et dès que le disque est
  remonté. Un service à `arret = true` n'est jamais arrêté pour un disque absent.
  [Référence](docs/reference-sauvegarde.md#à-heure-fixe).
- **Ruche essaie seul vos copies** : une fois par semaine, la dernière copie de chaque base qui a
  un `export` et un `[load]` est rechargée dans une instance à part, sans réseau, exportée à nouveau et
  comparée ; d'un service copié par ses fichiers, une part est relue. Le service n'est pas touché, et
  passe avant pour le processeur, la mémoire et le disque. Colonne ESSAI de `ruche sauvegarde` ; `R1687`,
  `W1688` et `W1689` disent une copie qui ne se recharge pas, qui diffère, ou pas essayée depuis deux
  semaines. Un disque débranché en route ou une image introuvable reporte l'essai, sans accuser la copie. Un
  export qui change à chaque fois est dit « non comparable ».
  `sudo ruche sauvegarde essayer <service> -n <projet>` en lance un tout de suite, avec `--depuis <disque>`
  pour choisir la copie.
  [Référence](docs/reference-sauvegarde.md#lessai-de-chaque-semaine).
- **Essayer un projet entier** : `sudo ruche sauvegarde essayer -n <projet>` relance à part tous ses services
  avec leurs dernières copies. Ils se joignent par leurs noms et chacun doit devenir prêt ; rien ne sort,
  ni courriel ni paiement. Seulement à la demande : il faut la place et la mémoire d'un projet de plus.
  [Référence](docs/reference-sauvegarde.md#essayer-un-projet-entier).
- **Reprise estimée** : la colonne REPRISE ESTIMÉE de `ruche sauvegarde` dit combien de temps
  prendrait la restauration de chaque service, d'après les durées mesurées ; « inconnue » sinon.
  [Référence](docs/reference-sauvegarde.md#la-reprise-estimée).
- **Les problèmes de copies arrivent sur votre téléphone** si `ruche alerte` est réglé : deux copies
  prévues manquées, dernière copie complète trop vieille, données copiées nulle part ou seulement sur la
  même machine, disque bientôt plein, ménage arrêté. `ruche sauvegarde`, `ruche status`, `ruche doctor` et
  `ruche monitor` disent la même chose. [Codes](docs/guide-sante.md#sauvegardes).
- **Copier sur le disque d'une autre machine du cluster** : nommez-le dans `vers`, puis lancez
  `ruche disque accepter` sur la machine qui l'a, et de nouveau si son dossier ou sa part change. Une machine piratée ne
  peut pas y détruire ses anciennes copies : ce qu'elle efface reste 30 jours chez l'autre, et
  `ruche restaurer --avant <date>` retrouve tout ce qui y était arrivé. Un témoin peut porter le disque, et
  n'en lit rien. Le débit laisse la moitié du lien aux sites (`debit_max`), et une machine prend au plus
  la moitié du disque (`part_max`). `ruche disque rendre` rend les copies d'une machine perdue, et
  `ruche disque mettre-de-cote` laisse repartir dans un dépôt neuf une machine qui a été piratée.
  [Référence](docs/reference-sauvegarde.md#sur-le-disque-dune-autre-machine).
- **Copier dans un stockage S3**, AWS ou compatible (`type = "s3"`) : chiffré avant de partir, avec une clé d'accès
  gardée dans un `secret`. `ruche disque` signale un seau sans versions, ou une clé qui peut effacer les
  anciennes. Un cache sur la machine tient le coût : 20 requêtes au plus pour une copie sans rien de neuf.
  `ruche restaurer --machine --depuis https://…` remonte un serveur neuf sans rien y déclarer ; la clé est
  tapée, ou lue dans un fichier (`--cle-s3`), et remplace celle de la copie. Deux Ruche sans lien ne
  se mêlent pas au même endroit (`R1744`). Essayé avec MinIO, pas avec AWS.
  [Référence](docs/reference-sauvegarde.md#dans-un-stockage-s3).
- **Copier sur un NAS en NFS 4.2 ou 4.1** (`type = "nfs"`), sans rien monter ni installer : seul le processus qui copie
  voit le dossier, et le NAS ne reçoit que des données chiffrées. S'il ne répond plus, ni les services, ni
  les autres disques, ni l'arrêt de Ruche ne l'attendent. Il n'a pas d'effacement différé : un pirate qui tient la
  machine peut y détruire les copies. `ruche restaurer --machine --depuis nfs://serveur/export` remonte un
  serveur neuf. Essayé avec le serveur NFS de Linux, pas avec un NAS du commerce.
  [Référence](docs/reference-sauvegarde.md#sur-un-serveur-nfs).
- **Repartir avant la fin d'une restauration** : `demarrer_apres = "data/config"`, dans `[sauvegarde]`, relance
  le service dès que ces dossiers sont revenus ; les vidéos arrivent pendant qu'il tourne. Ce que l'application
  écrit entre-temps reste, une coupure reprend là où elle en était, `ruche status` dit ce qui manque,
  et `--annuler` reste possible. Aucune copie du service pendant ce temps (`R1750`) ;
  celles d'après se disent incomplètes s'il manque des fichiers. `ruche restaurer <service> --renoncer` n'attend
  plus le reste, pour de bon. Pas pour une base de données, et pas essayé avec
  une vraie application. [Guide](docs/guide-sauvegarde.md#repartir-avant-la-fin).
- **Les vieilles copies partent seules** : Ruche garde 7 jours, 4 semaines et 6 mois de copies pour
  chaque service, et toujours la dernière complète. Ce qu'il retire reste 30 jours dans la `corbeille`
  du dépôt et peut être remis. Si une copie rétrécit de plus de moitié, plus rien n'est retiré pour ce
  service jusqu'à `ruche sauvegarde accepter <service>`, qui montre d'abord ce que vous acceptez ; de
  même si ses données sont abîmées. Une horloge qui saute ne vide pas la corbeille. `ruche status` dit
  quand le ménage n'y arrive plus. Au premier ménage, les copies déjà accumulées suivent la même règle.
  [Référence](docs/reference-sauvegarde.md#le-ménage-des-vieilles-copies).
- **Vos copies se vérifient et se réparent seules** : chaque nuit, un trentième de chaque dépôt est relu ;
  chaque semaine, des fichiers sont récupérés et comparés à ce que la copie annonce. Ce qu'un disque a
  abîmé est repris d'un autre disque du service, et rien n'est effacé avant. Sinon, `W1690` nomme les
  services et les copies touchés ; `W1691` dit un dépôt pas relu depuis 30 jours. Dans un S3,
  seule une petite part est relue, 2 Go par mois environ.
  Rien à régler. [Référence](docs/reference-sauvegarde.md#la-vérification-des-copies).

#### Partager la machine entre équipes

- **Un quota par équipe** : `[quota]` dans un `namespace` limite la mémoire, le disque et le
  nombre de projets d'une équipe. Son responsable y fait ce qu'il veut ; ce qui prendrait la part des
  voisins est refusé à l'envoi, avec le compte exact. Le processeur (`cpu`) et le débit du disque
  (`debit_disque`) se partagent : au-delà, ses services ralentissent et ceux des voisins gardent leur
  vitesse. Une image trop grosse ne prend pas la place promise aux volumes (`R0838`). `ruche quota`
  montre où chacun en est.
  [Guide](docs/guide-demarrage.md#8-partager-la-machine-entre-équipes).
- **`ruche volume`** montre où sont les données et ce qu'elles prennent, celles d'anciens services
  comprises, et `ruche volume delete` efface ces dernières. `ruche delete service` le rappelle.
  [Guide](docs/guide-demarrage.md#effacer-les-données-dun-ancien-service).

#### Suivre un dépôt Git

- **Le dépôt Git fait foi** : un objet qu'il déclare, changé ou supprimé à la main, est remis comme
  dans le dernier commit en quelques secondes. `ruche depot` montre ce qui l'a été, et ce que le dépôt
  n'a plus. `ruche depot pause <nom>` suspend le suivi pendant un incident, `ruche depot reprendre
  <nom>` le reprend. [Guide](docs/guide-depot-git.md#changer-quelque-chose-à-la-main).

#### Le reste

- `ruche image empreinte <image:étiquette>` donne la ligne à recopier dans un service, sans télécharger
  l'image.

### Changé

- `size` limite aussi le nombre de fichiers d'un volume, un par tranche de 16 Kio : des millions de
  fichiers vides ne bloquent plus les autres services. Un volume qui en a déjà trop n'est pas
  bloqué, et `ruche status` le signale.
  [Guide](docs/guide-installation.md#limiter-la-taille-des-volumes).
- Un namespace qui contient encore des données d'anciens services ne se supprime plus : effacez-les
  d'abord avec `ruche volume delete`.
- `ports_tcp` d'une équipe vaut pour l'équipe et ses projets réunis, et non plus pour chacun. Les
  ports déjà ouverts restent ; seul un port de plus est refusé.
- Une mise à jour, demandée ou ordonnée par le maître, laisse finir la copie ou la restauration en cours
  au lieu de la couper. L'attente est bornée, et dite.
- `ruche apply` ne prévient plus (`W0248`) quand `vers` nomme le disque d'une autre machine du cluster :
  la copie y va. Il prévient encore si cette machine n'est pas dans le cluster, et (`W0252`) quand un service
  commence à se copier chez une autre machine, qui doit d'abord l'accepter.
- `ruche --sur <machine> disque accepter` est refusé : lancez `sudo ruche disque accepter <nom>` sur la machine
  qui a le disque. Elle ouvre un de ses dossiers aux autres, un compte à distance ne suffit plus.

### Corrigé

- Un service à volume s'arrêtait avant que sa nouvelle image soit téléchargée, si elle n'était pas déjà
  sur la machine : la coupure durait autant que le téléchargement. L'image arrive maintenant d'abord,
  et une image introuvable n'arrête plus rien. Un téléchargement ne retient plus les autres services.
- `ruche restart` ou `ruche tache lancer`, juste après `ruche apply`, pouvait être refusé (`R1531`) par
  l'autre machine du cluster, qui n'avait pas encore reçu la déclaration. Elle l'attend maintenant.

### À faire en mettant à jour

- Lancez `sudo ruche update` sur le **maître** : les autres machines en 0.5.0 suivent, 10 min après.
  Aucune part n'est demandée si Ruche est déverrouillé.
- Dès le premier `[quota]`, le premier `disque` de type `s3` ou `nfs`, le premier `heure`, `toutes_les`, `debit_max` ou `part_max` d'un `disque`, ou le premier horaire
  ou `demarrer_apres` dans `[sauvegarde]`, l'état ne se relit plus avec une 0.5 : **y revenir devient impossible**, même après les
  avoir retirés. Dans un cluster, Ruche les refuse (`R1523`) tant qu'une machine n'est pas en 0.6.0.
- Tant que rien de cette liste n'a servi, revenir à la 0.5.0 : `sudo systemctl stop ruche ruche-entree`, puis son
  `ruche install`, puis `sudo ruche unlock`.
- Attendez que la mise à jour se dise réussie avant de vous servir de cette liste : dans les 5 premières minutes,
  un retour automatique trouverait un état que la 0.5 ne lit pas.
- Un service nommait déjà dans `vers` le disque d'une autre machine du cluster ? Sur celle-ci, lancez
  `sudo ruche disque accepter <nom>` : rien n'y part avant.
- Une 0.3 ou une 0.4 passe d'abord par la 0.5.

## [0.5.0] - 2026-12-28

En bref :

- **Vos données se sauvegardent** sur un disque, chiffrées, et un serveur perdu se remonte depuis ce
  disque. L'horaire automatique viendra ; d'ici là, lancez `ruche sauvegarde lancer`.
- **Le cluster fait vivre vos services** : ils se parlent d'une machine à l'autre, et un service sans
  données repart ailleurs si sa machine tombe.
- **Plus besoin de SSH** : `ruche --sur dsm01 …` administre une machine depuis votre poste.
- **Les sites restent en ligne** même quand `ruche` est arrêté, verrouillé ou se met à jour.
- **Déployer en poussant un commit**, plusieurs copies d'un service, tâches planifiées, réglages.
- **Suivre la santé** : consommation en direct, essais du disque et du réseau, alertes au téléphone.

Lisez **À faire en mettant à jour**, plus bas, avant d'installer.

### Ajouté

#### Sauvegarder et restaurer

- **`ruche sauvegarde lancer`** copie les données de vos services sur un disque, chiffrées et
  au format de restic. La copie tourne dans un processus enfermé, qui ne voit que le dépôt et,
  en lecture seule, les volumes à copier. Bases de données par `export`, ou service arrêté le
  temps de la copie avec `arret = true`. 384 Mio de mémoire au plus, pour copier comme pour restaurer.
  Pas encore d'horaire.
  [Guide](docs/guide-sauvegarde.md).
- **`ruche restaurer <service>`** remet un service comme il était à sa dernière copie, ou à une
  autre (`--copie`, `--depuis`). La copie est vérifiée dans un volume neuf pendant que le service
  continue ; une base est rechargée à part et comparée. Vous donnez l'accord en voyant ce qui sera
  perdu. Si le service ne repart pas, l'ancien volume revient ; sinon il est gardé 7 jours, et
  `--annuler` alterne entre les deux derniers. Un volume gardé que Ruche ne connaît plus est signalé,
  jamais effacé. Un verrou abîmé ou un disque plein n'empêche pas de restaurer.
  [Guide](docs/guide-sauvegarde.md#4-restaurer-un-service).
- **`ruche restaurer --machine --depuis <dossier du disque>`** remonte un serveur perdu sur un Ruche
  neuf, avec 2 parts de l'ancien : état, secrets, certificats, images, puis chaque service et ses
  volumes. Coupée, elle reprend ; un service en échec n'arrête pas les autres et le bilan le nomme.
  `--abandonner` y renonce tant qu'aucun service n'est revenu, et rend ses disques à l'ancien.
  Le bilan donne la date de la copie rendue à chaque service, et commence par `⚠` si un volume manque ou
  si une copie abîmée a été remplacée par une plus ancienne.
  L'ancien serveur, s'il se rallume, n'écrit plus sur ces copies et `ruche status` le dit. Dans un
  cluster qui marche encore, seuls les volumes perdus reviennent.
  [Guide](docs/guide-sauvegarde.md#5-déménager-sur-un-serveur-neuf).
- Le [guide des sauvegardes](docs/guide-sauvegarde.md) suit l'ordre où on s'en sert : premier disque,
  PostgreSQL, PeerTube, Redis, restaurer un service, déménager avec un disque USB, tout perdu sauf le
  disque. Les détails et les messages sont dans [un second fichier](docs/reference-sauvegarde.md).
  À chaque changement de Ruche, une machine est détruite puis remontée depuis son disque.
- Dans un cluster, chaque machine copie ses services vers ses propres disques, et nomme ceux des
  autres. Ce qu'un témoin porte n'est pas sauvegardé, et `ruche status` le dit. `ruche apply` prévient
  (`W0248`) si `vers` nomme un disque d'une autre machine.
  [Référence](docs/reference-sauvegarde.md#dans-un-cluster).
- `ruche sauvegarde` montre où en sont les copies de chaque service, et `ruche sauvegarde lister`
  celles d'un service. `ruche apply` (`W0245`) et `ruche status` préviennent quand un service a des
  données et aucune sauvegarde. `ruche apply` prévient aussi quand `dossiers` ou `export` laisse un
  volume hors des copies (`W0249`).
- Sans service nommé, `ruche sauvegarde lancer` copie aussi l'état de Ruche : objets, secrets,
  certificats, identité de la machine et images `local/…`. Une copie d'avant un `ruche rekey`
  s'ouvre avec les parts d'aujourd'hui. La clé maître n'y est jamais. Une image
  dont une couche manque ou est abîmée est nommée, et n'empêche pas de copier le reste.
- `ruche harden` garde les archives des couches d'origine, pour que l'image durcie se copie
  entière : comptez en plus la taille de l'image compressée. Pour une image déjà durcie, relancez
  le même `ruche harden`.
- **`ruche disque`** montre les disques et leur latence mesurée : le temps d'une écriture
  confirmée (médiane, et pire de toutes sur 24 h), la lecture sans la mémoire du système, la
  place libre, et ce qui cloche, même un disque figé puis revenu.
  `ruche disque mesurer <nom>` mesure tout de suite.
- `ruche disque accepter` confirme un disque de sauvegarde neuf ou remplacé : Ruche refuse
  d'écrire dans un dossier où son disque n'est pas monté.
- `ruche sauvegarde cle --renouveler` : après un vol de parts, les copies repartent dans un
  dépôt neuf, sous une clé neuve.
- Nouvel objet `disque` : un endroit où ranger des copies. Un service dit ce qu'il faut copier
  dans `[sauvegarde]`, s'il a des données à garder avec `type`, et quels volumes peuvent se
  perdre avec `ephemere = true`. Seul un administrateur de la plateforme change `[sauvegarde]`.
  Vos fichiers actuels restent valables. [Référence](docs/reference-objets.md#disque).
- `ruche sauvegarde cle` donne, contre 2 parts de la clé maître, le mot de passe qui ouvre les
  copies avec le programme `restic`, même sans serveur. `--machine <nom>` donne celui d'une autre
  machine du cluster. [Guide](docs/guide-sauvegarde.md).
- Une machine seule qui a déjà un disque de sauvegarde ne peut pas rejoindre un cluster : ses
  copies n'y seraient plus lisibles (`R1503`).

#### Décrire et déployer ses services

- `ruche apply` prévient (`W0246`) quand un nom d'hôte est servi par deux machines.
- **Réglages** : un objet `config` garde des fichiers et des valeurs, comme un ConfigMap de
  Kubernetes. Un service les reçoit par `[configs]` (des fichiers dans un dossier) ou `env_de`
  (des variables). Changer une `config` remplace l'instance ; si sa sonde échoue, l'ancienne revient
  avec ses anciens réglages. `{ depuis = "nginx.conf" }` prend un fichier à côté du TOML.
  [Guide](docs/guide-depuis-kubernetes.md#les-réglages), `ruche explain config`.
- **Envoyer tout un dossier d'un coup, ou rien** : `ruche apply -f maison --ensemble maison`.
  Une erreur dans un fichier ne change rien, et l'ordre des fichiers ne compte plus.
  `--dry-run` montre ce qui serait créé, changé ou retiré ; `--retirer` supprime ce qui n'est
  plus dans le dossier, sans toucher aux données. Un objet n'a qu'un ensemble : le changer
  d'ailleurs est refusé, sauf avec `--prendre`. Les règles des sauvegardes valent aussi pour un
  dossier, et `ruche restaurer --machine` rend à chaque objet son ensemble.
  [Guide](docs/guide-demarrage.md#envoyer-tout-un-dossier).
- **Déployer en poussant un commit** : un objet `depot` nomme un dépôt Git, et Ruche le lit chaque
  minute, sans port à ouvrir. Un commit signé par une clé que vous avez déclarée passe seul, tout
  ou rien ; un autre attend `ruche depot accepter`. `ruche depot` montre ce qui est en service et
  ce qui bloque. [Guide](docs/guide-depot-git.md).
- **Une panne ne relance plus tout le monde** : une application qui ne répond plus à sa sonde ne
  reçoit plus de visiteurs, et ils reviennent dès qu'elle répond. Elle n'est relancée qu'après
  5 minutes de silence ; `relance_apres` dans `[probe]` change ce délai.
  [Guide](docs/guide-depuis-kubernetes.md#les-sondes).
- `[demarrage]` dans un service : une sonde à part pour savoir quand l'application est prête, avec
  sa durée `max`. Au lancement, la sonde est essayée chaque seconde : un service prêt sert plus tôt.
- **Plusieurs copies d'un service** : `copies = 2` partage les visites entre deux instances, et une
  mise à jour les remplace une par une. Si une copie tombe, le proxy passe à l'autre. Pas pour un
  service à volume. Elles sont toutes sur la même machine pour l'instant.
  [Guide](docs/guide-demarrage.md#7-plusieurs-copies-et-retour-en-arrière).
- **Revenir en arrière** : `ruche historique` montre les 5 dernières versions d'un service, et
  `ruche revenir` remet la précédente.
- **Plusieurs conteneurs dans un service** : `[containers.<nom>]` place un cache ou un envoi de
  journaux à côté de l'application, joignable par `localhost`. Il démarre avant elle, s'arrête
  après elle, et est relancé seul s'il tombe. Il garde son image, ses limites et ses secrets.
  [Guide](docs/guide-depuis-kubernetes.md#plusieurs-conteneurs).
- **Tâches planifiées** : un objet `tache` lance un programme à heure dite (`heure = "03:00"` et
  un fuseau) ou toutes les tant de minutes, comme un CronJob de Kubernetes. Jamais deux fois en
  même temps, arrêtée après `duree_max`, rattrapée au retour de la machine avec `rattrapage`.
  `ruche tache` montre les 10 derniers résultats, `ruche tache lancer` la lance tout de suite.
  Une tâche et un service d'un même projet ne peuvent pas porter le même nom (`R0833`).
  [Guide](docs/guide-depuis-kubernetes.md#les-tâches-planifiées).

#### Cluster

- **Un service survit à la perte de sa machine.** Dans un cluster, un service sans volume et sans
  `node` va seul là où il y a de la place. Sa machine ne répond plus : il repart ailleurs en une
  demi-minute, et y revient sans coupure à son retour. `ailleurs = true` le permet à un service qui
  nomme sa machine, et `ruche node auto pc non` empêche Ruche de placer quoi que ce soit sur pc.
  [Guide](docs/guide-cluster.md#choisir-la-machine-dun-service).
- **Le maître met les autres machines à jour** : 10 minutes après lui, une par une. Chacune vérifie
  la signature, reçoit le programme du maître si elle ne peut pas le télécharger, et revient seule à
  l'ancienne version si la nouvelle ne marche pas ; tout s'arrête alors. `ruche update --suspendre`
  et `--reprendre`. Une machine en 0.4 ou avant ne suit pas : passez-y à la 0.5.0 à la main, une
  dernière fois. [Guide](docs/guide-cluster.md#mettre-à-jour).
- **Chaque service sur la machine de votre choix** : `node = "ionos"` dans sa déclaration. Sans
  volume, il change de machine sans coupure ; avec un volume, Ruche refuse plutôt que de le séparer
  de ses données. [Guide](docs/guide-cluster.md#choisir-la-machine-dun-service).
- **Un site répond par n'importe quelle machine du cluster** : la requête est passée, encore
  chiffrée, à celle qui a le service. `ruche node entree` choisit les machines exposées sur Internet,
  avec ou sans répartiteur de charge devant elles, une fois toutes les machines en 0.5.
  [Guide](docs/guide-cluster.md#choisir-les-machines-exposées-sur-internet).
- Une machine verrouillée ou témoin fait tourner ses services : une machine déverrouillée lui remet
  leurs secrets, en mémoire seulement et inscrits dans l'audit.
- `logs`, `restart`, `stop` et `start` marchent depuis n'importe quelle machine de confiance, et
  `ruche status` montre où est chaque service.
- `ruche node` donne la ligne DNS (CAA) qui empêche une machine piratée d'obtenir un certificat pour
  vos sites.
- `ruche audit verify --node <nom>` vérifie d'ici le journal d'audit d'une autre machine.
- **Une machine qui a déjà des services peut entrer dans un cluster**, sans relancer ses conteneurs
  ni toucher à ses données. Si quelque chose ne va pas avec ceux du cluster, rien ne change et tout
  s'affiche avec le remède. [Guide](docs/guide-cluster.md#relier-une-machine-qui-a-déjà-des-services).
- Les services se parlent d'une machine à l'autre par leur nom, comme sur une seule : `postgres:5432`
  marche où que tourne `postgres`, et continue s'il change de machine. Il doit déclarer ses `ports`.
  [Guide](docs/guide-cluster.md#un-service-en-appelle-un-autre).

#### Administrer sans SSH

- Administrer une machine depuis votre poste, sans SSH : `ruche --sur dsm01 status`. Chaque
  personne a sa clé (`ruche cle`, champ `cles` de `personne`), modifier demande un code du
  téléphone, et `ruche unlock` marche aussi à distance. Le port 30000 n'est ouvert que sur
  le réseau local, et seulement si une clé est déclarée. Lancer une copie ou restaurer un service
  marche aussi à distance ; `ruche sauvegarde cle` et `ruche restaurer --machine`, non :
  [guide](docs/guide-acces-distant.md).
- Administrer un serveur loué à travers une machine de la maison, sans rien y ouvrir :
  `ruche cible add ionos --par dsm01`, puis `ruche --sur ionos status`. La machine du milieu ne
  peut ni lire ni changer ce qui passe.
  [Guide](docs/guide-acces-distant.md#un-serveur-loué-à-travers-une-machine-de-la-maison).
- Installer une machine sans SSH : `ruche install --rejoindre <carte>` la relie au cluster,
  `ruche install --admin <clé>` laisse créer sa clé maître depuis votre poste, avec
  `ruche --sur <machine> init`.
  [Guide](docs/guide-acces-distant.md#installer-une-machine-sans-ssh).
- Administrer depuis l'extérieur de chez vous, par le 443, si vous l'ouvrez :
  `ruche --sur dsm01 admin exterieur oui`. Fermé par défaut.
  [Guide](docs/guide-acces-distant.md#depuis-lextérieur-de-chez-vous).
- Mettre Ruche à jour depuis votre poste : `ruche --sur dsm01 update`. La machine vérifie la
  signature, garde sa clé, et revient seule à l'ancienne version si la nouvelle ne va pas.
  [Guide](docs/guide-acces-distant.md#mettre-ruche-à-jour).
- Déployer depuis un dépôt git : une `personne` avec `robot = true` applique ses fichiers sans code
  du téléphone, avec le seul droit `membre`.
  [Guide](docs/guide-acces-distant.md#un-robot-qui-déploie-gitops).

#### Rester en ligne

- **Les sites tiennent quand `ruche` tombe.** Un second service, `ruche-entree`, reçoit les
  visiteurs : il continue, téléchargements et noms entre services compris, si `ruche` plante, est
  arrêté ou verrouillé. Il tourne sans root, sans la clé maître ni les données.
  [Guide](docs/guide-installation.md#deux-services-sur-la-machine).
- `ruche doctor` signale une entrée arrêtée (`R1615`), et `ruche status` montre les deux services.
- Si une instance d'un service ne répond pas, la visite va aussitôt à la suivante du même service.
- **Une mise à jour ne coupe plus les longs téléchargements** si `ruche-entree` n'a pas changé d'une
  version à l'autre : il n'est alors pas relancé. Cela vaut à partir de la mise à jour suivante.

#### Surveiller

- `sudo ruche test disque` écrit et relit pour vérifier que le disque rend bien ce qu'on lui
  confie, puis relit les images et le journal d'audit. `--complet` relit tout le disque.
- `sudo ruche test reseau` ouvre de vraies connexions : entre deux conteneurs d'essai, vers
  chaque site par son nom, vers les registres et Let's Encrypt.
  [Guide](docs/guide-sante.md#essayer-le-réseau).
- Ruche surveille seul le disque, le câble, la mémoire, l'horloge et les pare-feu, toutes les
  5 minutes, et écrit dans `ruche logs` ce qui apparaît ou disparaît.
- `sudo ruche monitor` montre en direct ce que consomment la machine et chaque service (CPU,
  mémoire, volumes, trafic, relances), avec leurs courbes sur 24 h.
  [Guide](docs/guide-sante.md#suivre-la-consommation).
- `sudo ruche doctor --cluster` examine toutes les machines reliées depuis une seule, et
  `sudo ruche test reseau --cluster` fait joindre vos sites par les autres, comme un visiteur.
  [Guide](docs/guide-sante.md#toutes-les-machines-à-la-fois).
- `sudo ruche alerte set` prévient votre téléphone (ntfy, Discord, Slack, ou tout outil qui reçoit
  du JSON) quand un problème apparaît ou est réglé, quand Ruche attend `ruche unlock` et quand une
  autre machine ne répond plus. [Guide](docs/guide-sante.md#être-prévenu-sur-son-téléphone).

#### Le reste

- `sudo ruche completion --mettre-a-jour` remet à jour l'autocomplétion seule, et
  `ruche help completion` explique comment elle suit la version installée.

### Changé

- `ruche update` et `ruche install` mettent aussi à jour l'autocomplétion de zsh et de fish si
  elle est installée, et `ruche uninstall` la retire. Avant, seul bash était traité.
- Un `envol` vers un site que Ruche sert lui-même y va directement, sans passer par Internet.
- Un témoin oublie la clé maître dès que son rôle change.
- Les conteneurs ne peuvent plus faire d'appels système « x32 », une seconde numérotation que le
  noyau garde sur PC et que le filtre ne connaissait pas. Presque aucun programme ne s'en sert.
- `systemctl stop ruche` ne coupe plus les sites. Pour les couper aussi :
  `systemctl stop ruche ruche-entree`.

### Corrigé

- **Arrêter le maître ne laisse plus le cluster sans maître.** Dans de rares cas, la machine qui
  prenait la suite rendait aussitôt le rôle à celle qui s'éteignait, et il fallait quelques secondes
  aux autres pour en choisir une. Une mise à jour du maître pouvait aussi le montrer.
- Un service `export` d'une équipe se joint depuis ses projets. Avant, son nom répondait mais la
  connexion était bloquée. Il doit déclarer ses `ports`.
- Le départ d'une instance ne gêne plus, quelques secondes, l'accès des autres au DNS et à Internet.
- Un ordre donné en sauvegarde, puis annulé par un autre, ne revient plus après coup.
- `ruche doctor`, sur une machine reliée, annonçait en panne les services qui tournent sur une autre.
  Il ne parle plus que des siens, et dit de quelle machine sont les parts à donner à `ruche unlock`.
- `ruche doctor` ne met plus sur le compte du disque actuel des erreurs d'avant son montage, donc
  parfois celles d'un ancien disque.
- Un service coupé pendant sa création (plantage ou arrêt de `ruche` à cet instant) restait
  « en attente », état inconnu, jusqu'au redémarrage de la machine. Il est maintenant refait.
- `ruche doctor` ne se plaint plus d'un programme qui tient le même port à une autre adresse.
- Une nouvelle version qui s'arrête à chaque lancement est abandonnée, et l'ancienne reprend. Un
  service à volume restait alors éteint.
- `ruche install --admin` pouvait s'arrêter sur « identité de la machine », quand le démon créait
  cette identité au même instant.
- `ruche apply` sur une machine qui reçoit encore l'état du cluster attend 5 secondes au plus, puis
  demande de relancer (`R1535`). Il pouvait placer un service sans savoir où il tourne déjà.

### À faire en mettant à jour

- Lancez `sudo ruche update` sur **chaque** machine : une machine en 0.4.0 ne suit pas encore le
  maître. Aucune part n'est demandée si Ruche est déverrouillé. À partir de la version suivante,
  le maître seul suffira.
- Pour revenir à la 0.4.0 : `sudo systemctl stop ruche ruche-entree`, puis l'ancien `ruche install`,
  puis `sudo ruche unlock`. Ce n'est plus possible dans le cas suivant.
- Dès la première `config`, la première `personne` avec des `cles`, le premier `node` dans une
  déclaration, la première machine choisie par Ruche, le premier `disque`, le premier `depot`, le
  premier service avec `[sauvegarde]`, `type`, `ephemere`, `[demarrage]`, `relance_apres`,
  `[containers.x]` ou `copies`, la première `tache`, ou le premier `--ensemble`, l'état ne
  se relit plus avec une version plus ancienne : **revenir à la 0.4.0 devient impossible**, même
  après les avoir retirés. Dans un cluster, Ruche les refuse (`R1523`) tant qu'une machine n'est pas
  en 0.5.0.
- Une application figée, qui était relancée après 30 secondes environ, l'est maintenant après
  5 minutes. Pour l'ancien comportement : `relance_apres = "0s"` dans `[probe]`.

### Limites

- Une `config` n'est pas chiffrée : un mot de passe reste un `secret`.
- Pas encore essayés : `ruche alerte` avec les vrais ntfy, Discord et Slack ; le suivi d'un dépôt Git
  privé de GitLab.com, ou dans un cluster ; l'ensemble du cluster sur de vraies machines éloignées.
- La première mise à jour vers cette version refuse les visites pendant une seconde au plus, le
  temps que `ruche-entree` prenne les ports. Les suivantes ne refusent plus rien.

## [0.4.0] - 2026-12-27

### Ajouté

- **`sudo ruche update`** met la machine à jour depuis la dernière version publiée, et
  `ruche update --verifier` dit s'il y en a une. Cette version-ci s'installe encore avec la
  commande d'installation ; les suivantes se prendront avec `ruche update`.
  Elle refuse une version qui n'est pas signée par la clé de Ruche.
  [Guide](docs/guide-installation.md#mettre-à-jour).
- **Ruche survit à ses plantages** : il se relance seul et revient déverrouillé, donc les
  sites aussi. `ruche unlock` ne sert plus qu'après un redémarrage de la machine ou un
  `systemctl stop ruche`. La clé maître reste en mémoire, jamais sur le disque. Il faut
  Linux 6.5 ou plus récent ; sinon rien ne change, et `ruche status` le dit.
- `ruche install` met à jour sans demander de parts, si Ruche est déverrouillé.
- **Mettre à jour Ruche ne refuse plus de visites** : ses ports restent ouverts, et les visiteurs
  qui arrivent pendant la relance attendent un instant. Les réponses en cours ont une seconde pour
  finir ; un téléchargement plus long est coupé. Après un plantage, seules les visites en cours
  sont perdues. Cela vaut à partir de la mise à jour suivante.
- `ruche status` dit si Ruche a planté, et l'audit garde chaque reprise.
- **Un vrai cluster** : chaque machine reliée tient une copie des réglages. Si le maître est perdu,
  la suivante prend la suite, puis le maître choisi reprend son rôle à son retour. Il faut trois
  machines pour cela. `ruche node ordre` choisit le maître, `ruche node role` change le rôle d'une
  machine. [Guide](docs/guide-cluster.md#le-maître-et-ce-qui-se-passe-en-cas-de-panne).
- `apply`, `delete` et les autres commandes se lancent sur n'importe quelle machine de confiance.
- **Mode sauvegarde** : une machine qui ne joint plus les autres garde ses services en marche et
  refuse les changements ; `ruche status` le dit.
- Si la machine qui fait tourner les services est perdue, `ruche node evict <son nom>` sur le maître
  du moment les reprend. Ceux qui ont un volume restent à l'arrêt : leurs données sont sur l'autre.
- `ruche node sauver` refait le cluster à partir d'une seule machine, avec 2 parts de la clé maître.
- `ruche node plan` montre dans quel ordre mettre à jour les machines. `compatibilite.toml` dit
  quelles versions vont ensemble, et une nouveauté qu'une machine plus ancienne ne lit pas est
  refusée au lieu de se perdre.
- Les copies sont comparées entre elles ; une copie abîmée est refaite toute seule.
- Ruche efface tout seul les images que plus aucun service n'utilise depuis 7 jours, et
  l'écrit dans son journal. Rien n'est effacé dans les 7 jours qui suivent la mise à jour.
  L'image de chaque service déclaré, celle de sa version précédente et les images faites
  par `ruche harden` restent toujours.
- `ruche apply` prévient (`W0244`) quand les services se voient promettre plus de mémoire
  que la machine n'en a. L'envoi passe quand même.
- `ruche doctor` cherche ce qui ne va pas sur une machine (disque et câble, Ruche, services,
  réseau, certificats, autres machines) et dit quoi faire. Il marche aussi quand Ruche est
  arrêté, verrouillé ou figé. `--rapport` écrit un fichier à joindre à une demande d'aide.
- `ruche status` signale les services en panne et renvoie vers `ruche doctor`.

### Changé

- Le playbook Ansible n'est plus proposé pour installer ni mettre à jour Ruche. `relier.yml`
  reste, pour relier des machines.
- `ruche install --rester-verrouille` arrête Ruche avant de le relancer, pour qu'il
  oublie la clé.
- L'hibernation (mise en veille sur le disque) est refusée par Linux tant que Ruche est
  déverrouillé. La veille simple marche toujours.
- Un champ inconnu est aussi refusé quand il arrive par l'API ou d'une autre machine.
- `ruche node` montre l'état de chaque copie, et pourquoi il en manque une.
- Un namespace qui contient encore des services, des volumes ou d'autres objets ne se
  supprime plus : Ruche refuse (`R0824`) et liste ce qu'il reste. Avant, ses services
  continuaient de tourner sans namespace.
- Les conteneurs n'ont plus droit à `io_uring`, une partie du noyau souvent visée par des
  attaques, que Docker refuse aussi. Cela vaut pour chaque service à son prochain
  redémarrage. PostgreSQL 18 n'est touché que si vous avez réglé `io_method = io_uring` :
  revenez alors à `worker`, sa valeur d'origine.

### Corrigé

- Sur une Debian 13 neuve, Ruche ne démarrait pas tant que personne n'avait ouvert de session
  (`délégation des contrôleurs`).
- Si les vidages mémoire étaient activés, un plantage de Ruche écrivait la clé maître sur
  le disque.
- Les `porte` de type `tls` (30010 à 30299) sont joignables de l'extérieur : le pare-feu de
  Ruche gardait leurs ports fermés. **Celles déjà déclarées s'ouvrent à la mise à jour**,
  et Ruche y coupe les adresses hors de `sources` (ou de `sources_tcp`). Ouvrez aussi le
  port dans le pare-feu de la machine, de la box ou de l'hébergeur.
- Si un autre programme efface ou modifie les règles de pare-feu de Ruche, elles sont
  remises en une seconde environ et le journal le signale. Avant, elles restaient absentes
  jusqu'au redémarrage de Ruche ou au changement suivant.
- Mettre à jour un service sans volume ne coupe plus de requêtes : l'ancienne instance
  cesse d'abord de recevoir du trafic, puis s'arrête au moins 6 s plus tard. Avant, elle
  recevait l'ordre de s'arrêter alors que des requêtes lui arrivaient encore.

### À faire en mettant à jour

- Cette mise à jour demande encore 2 parts ; les suivantes, non.
- **Pour revenir à la 0.3.0, lancez d'abord `sudo systemctl stop ruche`**, puis son
  `ruche install`, puis `sudo ruche unlock`. Sans cet arrêt, systemd plante et il faut éteindre la
  machine. Remplacer le seul binaire ne suffit pas : Ruche refuserait de démarrer.
- **Machines déjà reliées en 0.3.0** : mettez-les à jour une par une. Celles sans service prennent
  alors les réglages du maître ; déverrouillez-les ensuite avec **ses** parts. Une machine qui a déjà
  ses services les garde, sans copie.
- Une fois les réglages copiés, on ne revient pas à la 0.3.0. Une machine seule le peut, tant
  qu'elle n'a pas reçu de nouveau projet depuis la mise à jour : la 0.3.0 lui donnerait des adresses
  et des identifiants déjà pris.

### Limites

- Les services tournent tous sur la machine qui a créé le cluster. Leur choix machine par machine
  arrive dans la version suivante.

## [0.3.0] - 2026-12-27

### Ajouté

- **Relier plusieurs machines** par un lien chiffré sur le port 443, à la main ou avec
  Ansible : `ruche node carte`, `ruche node add`, `ruche join`, puis `ruche node` pour les
  voir. Une seule des deux machines doit être joignable depuis l'autre.
  [Guide](https://github.com/sicDANGBE/ruche/blob/v0.3.0/docs/guide-cluster.md).
- `ruche explain` décrit chaque type d'objet et chaque champ : rôle, valeur par défaut,
  valeurs permises, exemple. Il décrit la version installée, sans Internet.
  `ruche explain porte --exemple` donne un fichier de départ, et `ruche explain pod`
  l'équivalent d'un mot de Kubernetes. Un champ inconnu dans un fichier renvoie vers la
  bonne page.
- `ruche logs` est plus lisible dans un terminal : niveaux en couleur, date en titre de
  journée, messages identiques regroupés. `--couleur auto|toujours|jamais` règle la
  couleur.
- `ruche logs --depuis 2h` (`30m`, `7j`…) limite le journal de Ruche à une période.
- Quand Ruche remplace une instance dont la sonde échoue, son journal dit pourquoi : la
  sonde, le nombre d'échecs et la dernière erreur.

### Changé

- `ruche logs` donne l'heure de la machine, et non plus l'heure UTC, y compris dans un
  tube ou un fichier.
- Un Ruche verrouillé écrit un seul avertissement au démarrage, au lieu d'une erreur par
  service.
- Une même adresse ne peut plus avoir que 256 connexions HTTPS en cours d'ouverture ;
  celles déjà ouvertes ne comptent pas. Seul un répartiteur de charge placé devant Ruche
  peut s'en approcher.

### Corrigé

- `curl … | sudo sh` restait figé après la question sur le disque avec le nouveau sudo
  d'Ubuntu (sudo-rs, par défaut depuis la 25.10).
- Quand trop de fichiers étaient ouverts, le port 443 se fermait jusqu'au redémarrage de
  Ruche. Il reste ouvert, et Ruche prend la limite la plus haute permise.
- Un WebSocket était parfois coupé quand le service répondait très vite.

### À faire en mettant à jour

- Rien pour une machine seule.
- Pour en relier plusieurs, mettez-les toutes en 0.3.0 au moins : la 0.2.0 ne sait pas se
  relier.

### À savoir

- Les machines reliées se reconnaissent et se surveillent, mais chacune garde ses propres
  services. Reprendre ceux d'une machine en panne viendra dans une version suivante.
- Les liens entre machines ont été essayés sur des machines simulées, pas encore sur de
  vrais serveurs.

## [0.2.0] - 2026-12-27

### Ajouté

- `ruche stop` et `ruche start` arrêtent et relancent un service en gardant sa
  déclaration, ses volumes et ses secrets. L'arrêt tient après un redémarrage.
- Le `size` d'un volume est imposé : un service ne peut plus remplir le disque des
  autres. `ruche status` prévient dès 90 %.
- `ruche install` nomme le programme qui occupe déjà le port 443 ou 80.

### Changé

- Un `size` inférieur à 1 Mio est refusé : `size = "5"`, sans unité, voulait dire
  5 octets.

### À faire en mettant à jour

- Rien d'obligatoire. Sur un disque installé avant cette version, `size` n'est pas encore
  imposé et `ruche status` le dit. Pour l'activer :
  [Limiter la taille des volumes](https://github.com/sicDANGBE/ruche/blob/v0.2.0/docs/guide-installation.md#limiter-la-taille-des-volumes).

### À savoir

- Revenir à la 0.1.0 relancerait les services arrêtés avec `ruche stop`.

## [0.1.0] - 2026-12-27

Première version publiée, pour x86_64 et ARM 64 bits, sur une seule machine.

### Ajouté

- **Installation** : une commande installe Ruche ou le met à jour, sans Ansible.
  `ruche uninstall` le retire. Les données tiennent dans un fichier de taille fixe ou sur
  un disque dédié, agrandi sans arrêt.
- **Services** : conteneurs isolés décrits en fichiers TOML, sondes HTTP, TCP ou par
  commande, volumes chiffrés, relance après une panne ou une coupure de courant.
- **Sites** : HTTPS sur le port 443, avec des certificats Let's Encrypt automatiques. Le
  port 80 reste fermé, sauf autorisation. Les sorties vers Internet se déclarent.
- **Secrets** : chiffrés par une clé maître en 3 parts, dont 2 suffisent.
  `ruche rekey` la change.
- **Images** : seules celles des registres autorisés entrent ; `ruche harden` corrige une
  image pour un projet durci.
- **Au quotidien** : `ruche status`, `logs`, `restart`, `load`, aide en français,
  autocomplétion et journal d'audit.
- **Débogage** : `ruche debug` ouvre des outils à côté d'un service, sans y toucher.
- **Depuis Kubernetes** : un guide et un inventaire pour recréer ses services.

[Non publié]: https://github.com/sicDANGBE/ruche/compare/v0.6.0...main
[0.6.0]: https://github.com/sicDANGBE/ruche/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/sicDANGBE/ruche/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/sicDANGBE/ruche/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/sicDANGBE/ruche/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/sicDANGBE/ruche/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/sicDANGBE/ruche/releases/tag/v0.1.0
