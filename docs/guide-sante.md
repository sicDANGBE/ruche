# Quand quelque chose ne va pas

```sh
sudo ruche doctor
```

La commande examine la machine, puis dit ce qui ne va pas, la cause d'abord, et quoi faire. Elle
ne modifie rien, prend une dizaine de secondes au plus, et marche aussi quand Ruche est arrêté,
verrouillé ou ne répond plus.

| Signe | Sens |
|---|---|
| ✗ | un problème : quelque chose ne marche pas, ou des données sont en danger |
| ⚠ | un avertissement : tout marche encore, à corriger bientôt |
| ✓ | examiné, rien à signaler |
| ? | **non examiné**, avec la raison |

- Un seul thème : `ruche doctor disque` (ou `demon`, `systeme`, `reseau`, `services`,
  `certificats`, `machines`).
- `--detail` montre chaque contrôle réussi, `--json` sert aux scripts. Code de sortie : 0 rien,
  1 avertissement, 2 problème, 3 rien n'a pu être vu.
- **Demander de l'aide** : `sudo ruche doctor --rapport sante.txt` écrit un fichier sans nom de
  domaine ni adresse IP. Les noms de vos services y restent : relisez-le avant de l'envoyer.
- Pour l'état du câble et l'usure des disques : `sudo apt install smartmontools`.

`doctor` ne fait passer aucun trafic d'essai et ne relit pas tout le disque : il ne voit que ce
qui a déjà laissé une trace.

## Suivre la consommation

```sh
sudo ruche monitor
```

L'écran montre, toutes les 2 secondes, la machine puis chaque service : CPU (100 % vaut un cœur),
mémoire et volumes avec leur limite, trafic, et relances subies depuis 24 h. Un problème vu par les
[contrôles réguliers](#contrôles-réguliers) y est rappelé en haut.

- `c`, `m`, `n` trient par CPU, mémoire ou nom. Les flèches et Entrée ouvrent un service et ses
  courbes de 24 h ; Échap revient, `q` quitte.
- `ruche monitor postgres -n perso` ouvre un service directement.
- `--une-fois` affiche une fois et s'arrête, `--json` sert aux scripts.
- Quelqu'un qui n'est pas administrateur ne voit que les services de ses namespaces.

Ruche garde un point par minute, en mémoire seulement : les courbes repartent de zéro quand il
redémarre. Un blanc dans une courbe est un moment où le service ne tournait pas. La colonne DISQUE
reste vide si la [taille des volumes](guide-installation.md#limiter-la-taille-des-volumes) n'est pas
imposée. Pour garder des mois de mesures, `--json` peut alimenter un autre outil.

## Toutes les machines à la fois

Quand des machines sont [reliées](guide-cluster.md), une seule suffit pour les voir toutes :

- `sudo ruche doctor --cluster` examine celle-ci, puis demande à chacune son propre examen. Ce
  qu'une autre machine dit est affiché, jamais ses remèdes : piratée, elle pourrait vous dicter une
  commande. Lancez `sudo ruche doctor` sur la machine en cause.
- `sudo ruche test reseau --cluster` fait joindre les sites de cette machine par les autres, comme
  un visiteur. Une machine placée ailleurs, par exemple un VPS, dit ce que votre box cache.
- `sudo ruche monitor` montre aussi le CPU, la mémoire et les problèmes en cours des autres.

Un témoin répond aux autres machines, mais n'apprend d'elles qu'un mot : rien à signaler,
avertissement ou problème. Une machine absente est dite absente, sans attente. Une machine qui a une
version plus ancienne de Ruche ne sait pas répondre.

## Disque en panne

Codes `R1601`, `W1601` (erreurs vieilles de plus d'un jour), `R1606` et `W1606` (le disque annonce
sa panne, ou fatigue), `R1607` (il ne répond plus ou n'est plus là).

Un disque qui renvoie des erreurs peut lâcher d'un moment à l'autre, et chaque écriture l'use.
**Copiez avant tout essai de réparation.**

1. Arrêtez tout, services compris : `sudo ruche uninstall`. Les données sont gardées.
   `systemctl stop ruche` ne suffit pas, car les conteneurs continueraient d'écrire.
2. Copiez le fichier de Ruche sur un autre disque. `ddrescue` (paquet `gddrescue`) saute les
   zones illisibles au lieu de s'arrêter :

   ```sh
   sudo ddrescue /srv/ssd/ruche.img /srv/autre/ruche.img /srv/autre/ruche.carte
   ```

3. Vérifiez **la copie**, jamais l'original : `sudo e2fsck -f /srv/autre/ruche.img`.
4. Repartez dessus : `sudo ruche install --disque /srv/autre/ruche.img`, puis `sudo ruche unlock`.
5. Vérifiez vos bases avec leurs propres outils avant d'effacer l'ancien disque.

Le compte de `doctor` porte sur le journal du noyau des 7 derniers jours, ou depuis le démarrage
sur une machine sans journal conservé. Si le fichier de Ruche a été remonté depuis les erreurs, `doctor`
n'accuse plus le disque actuel : elles viennent peut-être de celui que vous avez quitté.

## Câble du disque

Code `W1602`. Des données arrivent abîmées entre le disque et la carte mère, et sont redemandées.
Le disque est souvent sain. Machine éteinte, rebranchez le câble SATA aux deux bouts, ou
changez-le, puis relancez `doctor` le lendemain.

Le compteur du disque (« erreurs CRC en tout ») ne redescend jamais, même avec un câble neuf. Seules
des erreurs récentes comptent.

## Disque hôte plein

Codes `R1603` (plein) et `W1603` (peut se remplir).

Le fichier de Ruche prend sa place au fur et à mesure. Si le disque qui le porte se remplit avant,
les écritures de Ruche échouent avec `os error 5`, exactement comme si le disque était en panne.

- **Avant** : libérez de la place, ou réservez-la avec la commande que `doctor` donne. Rien à arrêter.
- **Après** : libérer ne suffit pas, le système de fichiers de Ruche est souvent abîmé. Libérez de la
  place, puis suivez [Disque en panne](#disque-en-panne) : la copie se fait sans erreur, et
  `e2fsck` la répare.

## Système de fichiers abîmé

Code `R1604`. Le noyau a noté des erreurs, ou a passé le disque en lecture seule pour protéger ce
qui reste. S'il y a aussi un `R1601`, c'est la cause. Sinon (coupure de courant, disque plein),
suivez [Disque en panne](#disque-en-panne) à partir de l'étape 1.

## Place et volumes

- `R1605`, `W1605` : l'espace de Ruche est plein, ou à plus de 90 %. Il s'agrandit sans arrêt :
  [Donner plus de place](guide-installation.md#donner-plus-de-place).
- `W1608` : les tailles de volumes ne sont pas imposées :
  [Limiter la taille des volumes](guide-installation.md#limiter-la-taille-des-volumes).
- `W1609` : une équipe a un `debit_disque`, mais ce noyau ou ce disque ne permet pas de l'imposer.
- `R1614` : le disque de Ruche n'est pas monté. N'initialisez surtout pas un nouveau Ruche à sa place.

## Contrôles réguliers

Ruche refait seul ces contrôles toutes les 5 minutes, et interroge SMART une fois par heure. Il écrit
dans son journal ce qui change : un problème qui apparaît, ou qui n'est plus vu.

```console
$ sudo ruche logs --niveau avertissement
```

Un problème qui va et vient est dit trois fois par jour au plus. Les pannes des services et les refus
de certificat y sont déjà, dites au moment où elles arrivent. Les compteurs d'erreurs de câble sont
gardés dans `sante.json`, dans le dossier de données : `doctor` sait ainsi lesquelles sont nouvelles.

## Être prévenu sur son téléphone

```console
$ sudo ruche alerte set
Adresse (https://…) :
Alertes envoyées à ntfy.sh (ntfy)
Vérifiez qu'un message arrive : `sudo ruche alerte essai`
```

Ruche envoie à cette adresse ce que ses contrôles réguliers voient apparaître et ce qui est réglé.
S'y ajoutent ce que `doctor` sait des services, [des copies](#sauvegardes), des certificats, du verrou
et des autres machines.

| Adresse | Où la trouver |
|---|---|
| ntfy (`https://ntfy.sh/<sujet>`, ou votre serveur `ntfy.…`) | choisissez un sujet long et impossible à deviner, et abonnez-y l'application : qui connaît le sujet lit les messages |
| Discord | réglages du salon, Intégrations, Webhooks |
| Slack | une application avec « Incoming Webhooks » |
| tout autre outil, comme n8n | il reçoit du JSON : `machine`, `texte`, et `annonces` avec `code`, `titre`, `regle` |

Ruche devine la forme d'après l'adresse ; sinon : `--forme ntfy|discord|slack|json`.

- Un message porte le nom de la machine, le code et le titre du problème. Le titre nomme parfois un
  service, un site ou un disque. Ni secret, ni extrait de journal.
- L'adresse contient souvent un jeton : elle n'est ni affichée, ni mise au journal ou à l'audit. Elle
  est dans `alerte.json`, dans le dossier de données, que seul root lit. Seulement en `https://`.
- Un problème est annoncé une fois revu au contrôle suivant, une minute plus tard. Un avertissement
  doit durer 4 minutes. Le délai total est donc de 1 à 10 minutes.
- Un même problème est annoncé trois fois par jour au plus.
- Une alerte part aussi quand Ruche est verrouillé, donc après chaque redémarrage de la machine : c'est
  le moment de lancer `ruche unlock`. Si l'envoi échoue, Ruche réessaie au contrôle suivant ;
  `ruche alerte` le dit.
- Après un redémarrage de Ruche, les problèmes en cours sont annoncés de nouveau.
- `--sans W1660` tait un code ; à répéter pour plusieurs. Utile si une machine s'éteint tous les soirs.

**Une machine éteinte ou sans Internet ne peut rien envoyer.** Dans un cluster, les autres annoncent
son absence : réglez l'alerte sur deux machines au moins, chacune a la sienne. Avec une seule machine,
seul un service extérieur, qui visite votre site, peut vous dire qu'elle est tombée.

## Essayer le disque

`sudo ruche test disque` écrit et relit 64 Mio, puis relit les images et le journal d'audit, en
moins d'une minute. `--complet` relit aussi tout ce qui a été écrit sur le disque de Ruche, pour
trouver les secteurs morts avant qu'une base n'en ait besoin ; il laisse passer les services et
s'arrête par Ctrl-C.

L'essai est refusé si `doctor` voit déjà le disque en panne, car le relire peut l'achever :
copiez d'abord. Il ne prouve pas que le contenu de vos bases est juste : elles ont leurs outils.

- `R1623` : le disque rend autre chose que ce qui a été écrit, ou refuse d'écrire. Mémoire, câble ou
  disque : ne faites plus confiance à cette machine avant d'avoir trouvé lequel.
- `W1623` : confirmer une écriture prend plus de 10 ms. Les bases de données seront lentes.
- `R1625` : la chaîne du journal d'audit est rompue, par le disque ou par quelqu'un.

## Images abîmées

Code `R1624`. Des fichiers d'images ne se lisent plus, ou plus comme à l'arrivée. Réglez d'abord la
cause (disque, câble). Ruche ne remplace pas seul une image déjà là : changez l'image du service
pour une autre version, puis revenez-y quand Ruche a effacé l'ancienne.

## Essayer le réseau

`sudo ruche test reseau` ouvre de vraies connexions, en une dizaine de secondes, sans toucher à vos
services :

1. entre deux conteneurs vides, créés pour l'essai puis retirés, comme deux services d'un projet ;
2. vers chaque site par son nom, comme un visiteur. Ruche compare le certificat reçu au sien, et
   sait ainsi si c'est bien lui qui répond ;
3. vers les registres d'images de vos namespaces et vers Let's Encrypt, sans rien leur demander.

Aucun autre service d'Internet n'est interrogé. Il ne peut donc pas dire si un site est joignable de
partout : seulement ce que cette machine voit. Avec `--cluster`, vos autres machines essaient aussi.

- `R1622` : deux conteneurs d'un même projet ne se joignent pas. Un pare-feu les coupe, et l'essai
  dit lequel quand il le reconnaît.
- `R1621` : le nom d'un site mène à une autre machine. Changez son adresse chez votre fournisseur
  de nom de domaine. `R1626` : il ne mène nulle part.
- `R1627` : l'adresse est la bonne, mais la réponse n'est pas celle de Ruche.
- `W1622` : le site ne répond pas depuis cette machine. Beaucoup de box refusent qu'une machine passe
  par sa propre adresse publique : essayez depuis un téléphone en 4G avant de chercher plus loin.
- `R1629` : le site ne répond ni d'ici, ni depuis une machine du cluster placée ailleurs. Vos
  visiteurs n'y arrivent donc pas non plus : renvoyez le port 443 vers la bonne machine.
- `W1624` : un registre ou Let's Encrypt ne répond pas. `R1628` : la machine ne traduit plus aucun nom.

## Ruche lui-même

- `R1610` : arrêté, planté, figé ou absent. Les conteneurs déjà lancés continuent.
- `R1611` : verrouillé, comme après un démarrage de la machine ou un arrêt de Ruche :
  `sudo ruche unlock`. Une machine reliée à d'autres demande les parts de celle qui a créé le cluster.
- `W1612` : le binaire a été remplacé, mais l'ancien tourne encore.
- `W1613` : il redémarre souvent.
- `R1615` : le service `ruche-entree`, qui reçoit les visiteurs, n'est pas relié à Ruche.
  `sudo journalctl -u ruche-entree` dit pourquoi.

## Services

- `R1620` : un service ne marche pas. `W1620` : il marche, avec une réserve : ancienne version, volume
  presque plein, une de ses copies qui ne répond pas, ou ses sauvegardes à regarder
  (`ruche sauvegarde`).
- `W1621` : le noyau l'a tué parce qu'il dépassait son `memory`.
- `W1670` : une équipe, ou un projet, a promis 90 % de sa mémoire ou plus. Le prochain envoi peut
  être refusé : [les quotas](guide-demarrage.md#8-partager-la-machine-entre-équipes).
- `W1671` : des équipes n'ont pas de limite de mémoire, de processeur ou de débit du disque, alors
  que d'autres en ont une.

## Sauvegardes

Dès qu'un disque de sauvegarde est déclaré. `ruche sauvegarde`, `ruche status`, `ruche doctor`,
`ruche monitor` et les alertes disent la même chose, chaque machine pour ses propres copies.

- `R1680` : deux copies prévues de suite ont manqué, ou une seule que rien n'a refaite en un jour ; ou
  la machine s'éteint à chaque fois avant la fin de la copie. Le
  détail dit pour quels services, depuis quand, et pourquoi. Avant cela, `ruche sauvegarde` montre
  déjà l'échec et l'heure du nouvel essai.
- `W1681` : la dernière copie complète est trop vieille. Les suivantes sont écrites, mais il y manque
  quelque chose ; ou, sans horaire, rien n'a été copié depuis 30 jours.
- `W1682` : un service garde des données et n'est copié nulle part ; ou il n'a ni copie, ni horaire.
- `W1683` : toutes les copies d'un service sont sur la machine où il tourne. Un vol ou un feu
  emporterait tout. Une autre machine, un S3 ou un NFS suffit. Vous gardez un second disque ailleurs ?
  Ruche ne peut pas le savoir : `sudo ruche alerte set --sans W1683`.
- `W1684` : le disque sera plein dans 14 jours ou moins, d'après la place libre après chaque jour de
  copies. Seulement si la baisse est régulière, sur 5 jours au moins. Une fois dit, il le reste tant
  que ce n'est pas à plus de 21 jours.
- `W1685` : [le ménage ne peut plus se faire](reference-sauvegarde.md#quand-le-ménage-refuse). Les copies
  continuent, mais les vieilles restent.
- `R1687` : à l'[essai de chaque semaine](reference-sauvegarde.md#lessai-de-chaque-semaine), la copie
  d'une base ne se recharge pas. Une restauration échouerait de même : corrigez, recopiez, puis
  `ruche sauvegarde essayer <service> -n <namespace>`.
- `W1688` : elle se recharge, mais la base obtenue ne donne plus le même export : `export` ou `[load]`
  oublie peut-être des données. Un export qui change à chaque fois n'alerte que s'il en manque nettement.
- `W1689` : la copie d'un service n'a pas été essayée depuis deux semaines. Le détail dit pourquoi : mémoire ou
  disque trop pleins, disque de sauvegarde absent ou qui refuse l'accès, image introuvable, copies trop fréquentes, Ruche verrouillé.
- `W1690` : un disque a [abîmé des copies](reference-sauvegarde.md#un-disque-qui-abîme-ses-copies), et aucun
  autre disque n'a pu les réparer, ou pas encore. Le détail nomme les services et les copies touchés. Sur la machine qui
  prête son disque, il dit seulement combien de fichiers, et de quelle machine.
- `W1691` : un dépôt n'est plus relu depuis 30 jours, souvent parce que son disque n'est jamais branché assez
  longtemps, ou qu'il ne rend plus rien. Le détail dit la dernière cause. Une copie abîmée ne se verrait pas.

## Réseau

- `R1630` : les règles de pare-feu de Ruche ont été effacées par un autre programme, et Ruche n'arrive
  pas à les remettre. D'habitude il le fait seul, en une seconde environ.
- `W1631` : Docker coupe les liaisons entre services d'un même projet. La règle proposée vaut pour
  Docker avec iptables, son réglage habituel.
- `W0014` : il manque des règles à ufw. `R0012` : un autre programme tient le port 443.
  `R0013` : le réseau des conteneurs, 10.88.0.0/16, sert déjà.

`doctor` lit les règles sans essayer de connexion. Pour essayer vraiment :
[`sudo ruche test reseau`](#essayer-le-réseau).

## Certificats

- `R1640` : expiré, ou refusé par Let's Encrypt. Le nom doit mener à cette machine, et le port 443
  lui arriver d'Internet. Ruche réessaie seul, de moins en moins souvent.
- `W1640` : le renouvellement échoue, mais le certificat actuel vaut encore.

## Machine

- `W1650` : mémoire presque pleine. `W1651` : horloge non synchronisée.
- `R1650` : systemd, qui lance tout sur la machine, s'est arrêté après une erreur interne. Seul un
  redémarrage le remet en marche.
- `R1651` : le noyau démarre sans le contrôleur `cpu`, `memory` ou `pids`. C'est le réglage d'origine
  de certains Raspberry Pi pour `memory`.
- `R0001`, `R0002`, `R0003` : le noyau n'offre plus ce que Ruche exige, par exemple après un
  changement de noyau.
- `W0015` : Kubernetes tourne à côté.

## Machines du cluster

- `R1660` : une machine refuse le lien. `W1660` : elle est absente, ou a une autre version.
- `R1661` : cette machine est en sauvegarde, faute de maître. Ses services continuent. `W1661` : la
  copie des réglages d'une machine manque ou diffère.

Voir aussi [Relier plusieurs machines](guide-cluster.md#en-cas-de-problème).
