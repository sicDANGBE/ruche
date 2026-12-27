# Ruche : plusieurs machines (conception)

- Date : 2026-12-27
- Statut : **validé par romeo le 2026-12-27**, VPS témoin. Plan : `docs/superpowers/plans/2026-12-27-ruche-cluster.md`.
- Décidé par romeo le 2026-12-27 : **maître élu par les trois machines** (et non maître fixe),
  liaison par le **port 443** s'il est efficace, sinon port réservé au cluster.
- Précisé par romeo le même jour : le maître est **choisi** par lui ; les autres ne s'accordent
  pour le remplacer que s'il est perdu, dans un **ordre** connu ; une machine qui ne joint plus
  personne se met en **sauvegarde**.
- Complète la spec du 2026-12-19 (§5, §6.3, §8, §10). Les écarts sont au §11.

## 1. Ce qu'on veut

Relier trois machines et les piloter comme un seul Ruche :

| Machine | Où | Particularité |
|---|---|---|
| dsm01 | chez romeo, derrière la box | **maître choisi** ; ses sites sont joignables d'Internet (443) ; disque interne à surveiller ; remplacée bientôt par un nouveau serveur |
| VPS IONOS | Internet | adresse publique, loué, plus exposé |
| PC | chez romeo | peut être éteint (**supposé**, à confirmer par romeo) |

Réussi si :

1. relier une machine tient en **une commande sur dsm01 et une sur l'autre** ;
2. un `ruche apply` sur dsm01 lance un service sur la machine choisie ;
3. **éteindre le PC, couper la box ou redémarrer dsm01 n'arrête aucun service des autres machines** ;
4. une machine déjà installée, avec ses services, rejoint sans les redémarrer ;
5. si dsm01 disparaît, une autre machine de confiance prend le rôle de maître **seule**, et le
   lui rend à son retour.

Hors sujet ici : copie des volumes entre machines en continu, reprise automatique d'une base
de données sur une autre machine, répartition automatique selon la charge.
**Le cluster ne remplace donc pas les sauvegardes** : si le disque de dsm01 lâche, les données
de ses volumes sont perdues comme aujourd'hui.

## 2. À quoi ça ressemble

```console
romeo@dsm01$ sudo ruche node carte
ruche1.9sX…Qk

root@ionos$ sudo ruche join ruche1.9sX…Qk
✓ en attente de la machine d'empreinte 5f0c…e1, seule acceptée
Sur elle, si ce n'est pas déjà fait :

  sudo ruche node add <nom> ruche1.bT4…zA

romeo@dsm01$ sudo ruche node add ionos ruche1.bT4…zA --temoin
✓ ionos : inscrite

romeo@dsm01$ ruche node
NOM     RÔLE     ÉTAT                    SERVICES  VERSION
dsm01   maître   présent                 9         0.2.0
pc      second   absent depuis 3 h       1         0.2.0
ionos   témoin   présent (24 ms)         2         0.2.0
Maître choisi : dsm01. Ordre de reprise : pc, ionos (relais seulement).
2 machines sur 3 se joignent : modifications possibles.
```

```toml
kind = "service"
name = "site"
namespace = "perso/web"
node = "ionos"        # nouveau ; sans lui : le maître choisi (dsm01)
```

`ruche apply`, `status`, `logs`, `restart`, `stop` et `start` se lancent sur dsm01 ou sur le PC,
quel que soit le maître du moment, et marchent pour les services de toutes les machines.

## 3. Approches

### 3.1 Que veut dire « maître » ? (décidé : B)

| | A. Maître fixe | B. Maître élu à trois (**choisi**) |
|---|---|---|
| Qui décide | dsm01, toujours | le maître choisi (dsm01) ; s'il est perdu, le suivant dans l'ordre, si 2 machines sur 3 s'accordent |
| dsm01 éteint | plus de modification avant une promotion à la main | le PC prend le relais après 30 s environ |
| Une seule machine joignable | dsm01 seul peut encore tout modifier | rien n'est modifiable tant qu'il n'y a pas 2 machines sur 3 |
| Volumes | restent sur leur machine | restent sur leur machine : l'élection ne ramène pas une base |

**Correction de la carte de choix** : elle disait que sans majorité les bases s'arrêtent. Ce
serait vrai si une base pouvait redémarrer seule ailleurs. Ici un volume ne quitte jamais sa
machine sans un ordre : une machine isolée peut donc garder ses bases en marche sans risque de
doublon. **Sans majorité, seules les modifications sont bloquées, aucun service ne s'arrête.**

### 3.2 Port 443 ou port réservé au cluster ? (443, mesuré)

Règle de romeo : le 443 s'il est efficace, sinon un port réservé, le 443 restant aux sites.

Essai du 2026-12-27 : un serveur TLS jetable, avec les bibliothèques et les 2 fils de Ruche,
écoute sur un port partagé avec les sites et sur un port à part. Médiane, et pire cas entre
parenthèses.

| Situation | Partagé avec les sites | Port à part |
|---|---|---|
| Copie entre machines, sans autre charge | 1 510 Mo/s | 1 586 Mo/s |
| Rouvrir le lien, au repos | 3 ms (3) | 3 ms (4) |
| Rouvrir le lien, 50 téléchargements à 3 Go/s au total | 28 ms (48) | 31 ms (46) |
| Rouvrir le lien, 870 nouveaux visiteurs par seconde | 210 ms (1 330) | 59 ms (230) |

Limites : tout tourne sur une seule machine, sans Pingora ni vrai réseau. L'essai compare les
deux ports, il ne prédit pas les temps réels.

- **Débit** : pareil. La limite réelle est l'envoi de la box, commune à tous les ports.
- **Sites très chargés** : un lien déjà ouvert le reste. Le rouvrir est plus lent sur le port
  partagé, mais 1,3 s au pire est loin des 30 s qui font déclarer un maître perdu.
- **Redémarrage** : le proxy et le cluster sont le même programme. Un port à part ne
  protégerait de rien.
- **Ports à ouvrir** : rien de plus avec le 443. Un port à part demande une règle dans le
  panneau IONOS et une dans `ufw` sur dsm01, pour que le PC le joigne.
- **Attaque par saturation du 443** : seul cas où un port à part aide vraiment, car le
  pare-feu peut n'y admettre que les machines connues.

- **Refait dans Ruche** à l'étape 1 (vrai proxy, vrai lien, une machine à 4 cœurs qui joue aussi
  les visiteurs) : 767 nouveaux visiteurs par seconde servis, lien rouvert en 76 ms (médiane) et
  1,1 s au pire sur 117 essais. Sous la limite de 5 s : le 443 reste le choix par défaut.

**Retenu : 443**, avec trois précautions : les échanges du cluster ne traversent pas Pingora
et ne comptent pas dans la limite de débit des visiteurs ; le contrôle a sa propre connexion,
prioritaire, séparée des copies de données ; la mesure est refaite à l'étape 1 dans le vrai
programme, sur trois VM. L'adresse d'une machine contient toujours son port : `ruche node
port <nom> 30001` passe le cluster sur un port réservé, sans rien réinstaller, si la mesure ou
l'usage le demande.

WireGuard, prévu par la spec, est écarté : port UDP à ouvrir, réseaux à renuméroter,
dépendance de plus. Ruche termine déjà TLS lui-même sur 443 et trie par protocole annoncé
(ALPN), comme pour Let's Encrypt : les machines utilisent `ruche-noeud/1` à côté de
`http/1.1`.

## 4. Fonctionnement

### 4.1 Trois votants, deux niveaux de confiance

Les trois machines votent (openraft) et gardent une copie de l'état, secrets chiffrés. Une
modification compte dès que 2 machines sur 3 l'ont écrite. Elles n'ont pas le même rôle :

| Rôle | Machines | Peut |
|---|---|---|
| **de confiance** | dsm01 et PC | être maître, avoir la clé maître en mémoire, recevoir des `apply` |
| **témoin** | VPS | voter, garder la copie chiffrée, faire tourner ses services |

Le témoin n'enlève rien à la disponibilité : avec 2 machines sur 3, il reste toujours une
machine de confiance. Il évite qu'un VPS loué, donc plus exposé, puisse ouvrir tous les
secrets ou commander les machines de la maison. `ruche node role <nom> confiance|temoin` le
change.

- **Le maître est choisi**, avec l'ordre de reprise : `ruche node ordre dsm01 pc ionos`. Le
  premier est le maître et le reste tant qu'il est joignable. Changer l'ordre transfère le
  rôle aussitôt, sans coupure.
- **Il n'est remplacé que s'il est perdu** : les deux autres ne le joignent plus, ni l'une ni
  l'autre, depuis 30 s, et s'accordent. Le deuxième de l'ordre prend la suite. Si une seule
  des deux ne le joint plus, il reste maître. Un redémarrage de Ruche, plus court, ne
  déclenche rien. Aucun service n'attend le maître pour tourner, donc 30 s ne coûtent rien.
- **À son retour**, l'ancien maître se met à jour en copiant ce qu'il a manqué, sans rien
  imposer, puis reprend le rôle après 5 minutes de présence continue, pour éviter les
  allers-retours si sa liaison est instable. Une modification qu'il n'avait pu faire écrire
  par personne avant de tomber n'avait pas été acceptée : elle est abandonnée.
- **Aucun ordre forgé.** Raft suppose que ses membres sont honnêtes. Chaque modification est
  donc signée par la machine de confiance qui l'a acceptée, avec son numéro de suite ; chaque
  machine vérifie avant d'appliquer, et n'accepte ni instantané ni changement de membres venant
  du témoin. Un VPS compromis peut gêner les
  élections, pas donner un ordre ni rejouer un ancien.
- **Ce que la signature ne couvre pas** : un témoin piraté peut voter deux fois, retenir des ordres
  signés ou n'en montrer qu'à une machine. Il peut gêner ou retarder, pas inventer un ordre. Il ne
  remplit jamais une copie vide, et ses messages impossibles (mandat, trou dans le journal) sont
  refusés.
- **Le témoin peut être maître un instant**, dans un seul cas : il est le seul à avoir la
  dernière modification (écrite avec dsm01, qui tombe avant que le PC se rallume). Il la
  transmet au PC, puis lui cède la place. Entre-temps il n'accepte aucune modification. Son
  délai avant candidature est plus long, pour laisser passer les autres.
- **Deux magasins par machine** : l'état du cluster, copié partout, et un petit état local
  (adresses, plages d'uid, jetons des volumes de cette machine). Le second ne demande pas de
  majorité : une machine isolée peut relancer ses propres services.
- Délai avant élection : 30 s pour le deuxième, 60 s pour le témoin, au lieu de 0,3 à 0,6 s.
  Une machine seule garde ses réglages actuels.
- **À deux machines**, la majorité est de 2 : la première panne bloquerait tout. La deuxième
  copie donc sans voter ; le vote à trois commence quand la troisième arrive.
- Trois votants au plus dans cette livraison ; une machine de plus copie sans voter.

### 4.2 Le lien

- Chaque machine a une clé d'identité créée sur place, qui n'en sort jamais. L'état du
  cluster tient le registre `nom → clé publique, rôle`, et chaque machine n'accepte que les clés du registre
  (TLS 1.3, certificat présenté des deux côtés). Pas de certificat qui expire : un PC éteint
  trois mois revient sans rien refaire. Exclure une machine = retirer sa clé.
- Une seule connexion de contrôle par paire, gardée ouverte : ordres, états, présence (un
  battement du maître par seconde ; « absent » après 45 s). Coupée, elle est rappelée après 1 s, 2 s,
  4 s… plafond 60 s.
- Dans chaque paire, **une seule des deux machines a besoin d'être joignable**. Celle qui ne
  l'est pas appelle. Pour lui envoyer une connexion, l'autre le demande par la voie de
  contrôle et elle rappelle aussitôt.
- Une machine peut avoir plusieurs adresses (nom public, adresse locale), essayées dans
  l'ordre, la locale d'abord : le PC joint dsm01 sans sortir de la maison.
- Un visiteur sans clé connue n'atteint rien : la poignée de main échoue avant tout échange.

### 4.3 L'arrivée d'une machine

Révisé le 2026-12-27 à la demande de romeo : un jeton volé doit être inutilisable, et
l'installation doit pouvoir venir d'un dépôt git ou d'Ansible. **Il n'y a donc plus de jeton
secret : rien à voler.**

- Chaque machine a une **carte** publique : sa clé publique et ses adresses (`ruche node carte`).
  La clé privée est créée sur la machine et n'en sort jamais.
- `ruche node add <nom> <carte>`, sur la machine qui a créé le cluster, inscrit cette clé
  précise. `ruche join <carte>`, sur la nouvelle, n'accepte plus que cette autre clé précise.
  L'ordre ne compte pas, refaire la même commande ne change rien.
- Chaque côté prouve sa clé privée. Qui trouve l'adresse, ou vole toutes les cartes, n'obtient
  rien : la poignée de main TLS échoue avant le premier octet utile. L'entrée n'est jamais
  ouverte à une machine inconnue, même un instant.
- **Ce qui reste à protéger est l'authenticité de la carte**, pas son secret : si quelqu'un la
  remplace en chemin par la sienne, c'est lui qui est inscrit. Elle se copie donc par SSH, qui
  vérifie déjà le serveur, ou par un dépôt dont les changements sont relus. Les deux commandes
  montrent la même empreinte.
- Un nom déjà inscrit avec une autre clé est **refusé** (`R1505`), sauf `--remplacer` : machine
  réinstallée, ou quelqu'un qui se fait passer pour elle.
- Une seule des deux machines a besoin d'être joignable, l'une ou l'autre.

**Depuis un dépôt** : `ruche node apply -f machines.toml`, une table `[machines.<nom>]` par
machine avec `carte` et `temoin`. Sans secret, sans question posée. Tout passe ou rien ne change.
Une machine absente du fichier ou dont la clé a changé est seulement signalée ; `--retirer`
l'exclut ou la remplace. Peut l'appliquer : un administrateur de Ruche sur la machine qui a créé
le cluster. **Qui peut modifier le dépôt peut donc faire entrer une machine** : protéger la
branche et relire. `deploy/ansible/relier.yml` fait tout, cartes comprises, par SSH.

### 4.4 Placement

- `node` absent = maître choisi au moment du premier lancement, puis **retenu** : une
  élection ne déplace aucun service.
- Machine inconnue : refusé, avec la liste des noms connus.
- Service sans volume : changer `node` le démarre à la nouvelle place, attend sa sonde,
  bascule, puis arrête l'ancien.
- Service avec volume : changer `node` est refusé, avec renvoi à `ruche move` (§7).
- Jamais de déplacement automatique : une machine absente est peut-être vivante, et deux
  copies d'une même base la corrompent.
- `node` n'entre pas dans l'empreinte de configuration : les services en marche ne sont pas
  remplacés à la mise à jour.

### 4.5 Mode sauvegarde

Une machine qui ne joint **aucune** autre passe en sauvegarde (après 30 s pour un maître, 45 s
pour une autre). Avec trois votants, c'est exactement le cas où elle n'a plus la majorité.

- Ses services, bases comprises, **continuent**, ses sites aussi, et Ruche les relance s'ils
  tombent.
- Elle garde ses données et sa copie de l'état, et **refuse toute modification** : `apply`,
  `delete`, `secret`, `move`. `logs`, `status`, `restart`, `stop`, `start` et `unlock`
  marchent encore pour ses propres services ; `stop` et `start` y restent locaux jusqu'au
  retour.
- `status` affiche « en sauvegarde depuis 12 min : ne joint ni pc ni ionos ».
- Elle rappelle les autres sans arrêt. Dès qu'une répond, elle rattrape son retard et sort
  seule de ce mode.

Arrêter les bases n'apporterait rien : aucune autre machine ne peut les avoir reprises.

« Sauvegarde » ne veut pas dire copie de secours des données : les volumes ne sont toujours
que sur leur machine.

### 4.6 Quand une machine manque

| Ce qui arrive | Effet |
|---|---|
| PC éteint | dsm01 et le VPS font la majorité ; tout marche, sauf les services du PC |
| dsm01 éteint, PC allumé | le PC devient maître ; les services de dsm01 attendent son retour |
| dsm01 éteint, **PC éteint** | le VPS est en sauvegarde |
| Box coupée, PC allumé | dsm01 reste maître avec le PC ; le VPS est en sauvegarde et rattrape au retour |
| Box coupée, **PC éteint** | dsm01 et le VPS sont tous deux en sauvegarde : leurs services tournent, rien n'est modifiable |
| dsm01 redémarre | il demande 2 parts comme aujourd'hui (§5) ; les autres ne sont pas touchés |
| Le VPS redémarre | il reçoit ses secrets d'une machine de confiance déverrouillée, sans intervention ; sinon ses services avec secret, volume ou certificat attendent |

Le PC compte donc beaucoup : **allumé, le cluster supporte une panne ; éteint, il n'en supporte
plus aucune** pour les modifications. `ruche node` l'affiche.

## 5. Secrets et `unlock`

- La clé maître n'existe qu'en mémoire, sur dsm01 et le PC. Chacun demande `ruche unlock`
  (les 2 mêmes parts) après son propre redémarrage. Le VPS ne la demande jamais.
- Une machine de confiance encore verrouillée reçoit quand même, d'une machine déverrouillée,
  les secrets de ses propres services : ils repartent sans attendre.
- **Un maître élu mais verrouillé** peut modifier ce qui ne touche pas aux secrets. Pour les
  secrets et les certificats, lancer `ruche unlock` sur lui. `status` le dit.
- Une machine ne reçoit en clair que ce dont ses services ont besoin (valeurs, clé de ses
  volumes, certificats de ses portes), par le lien, et le garde en mémoire seulement.
- Le VPS stocke la copie **chiffrée** de tous les secrets, qu'il ne peut pas ouvrir. La spec
  (§8.1) demandait qu'ils n'y soient jamais envoyés : c'est le prix de son vote.
- Certificats : la machine qui porte la porte fait la demande Let's Encrypt (c'est elle que le
  nom DNS désigne), puis confie certificat et clé à une machine déverrouillée, qui les scelle.
- L'hébergeur d'un VPS peut techniquement lire la mémoire de la machine louée : ne placer sur
  le VPS que des services dont les secrets peuvent y vivre.

### Exclure une machine

`ruche node evict <nom>`, qui demande la majorité, retire sa voix et sa clé, et affiche les secrets et certificats qu'elle a reçus,
à changer si elle a été compromise. Présente, elle arrête d'abord ses services ; absente,
Ruche prévient qu'ils tournent peut-être encore. Ses volumes restent sur son disque.

## 6. Rattacher un Ruche déjà installé

`ruche join` marche sur une machine vierge, sur un Ruche installé sans service, et sur un
Ruche qui a déjà des services (il doit alors être déverrouillé).

1. La machine envoie la liste de ses objets. Le cluster cherche les conflits : même service
   dans le même namespace, même nom d'hôte dans deux portes, namespace réglé différemment,
   porte contraire au socle du cluster. **Au moindre conflit, rien n'est fait** et la liste
   s'affiche avec le remède.
2. Les objets rejoignent l'état du cluster avec `node = "<nom>"`. Les secrets passent par le
   lien et sont rescellés par la machine qui invite, déverrouillée.
3. Les volumes ne sont pas rechiffrés : leur clé actuelle est confiée au cluster, scellée,
   et rendue à chaque redémarrage. Les jetons d'isolement gardent leur valeur.
4. Les conteneurs ne sont pas touchés, HTTPS non plus.
5. L'ancien état est gardé à part, chemin affiché, jusqu'à ce que romeo le supprime. Les
   anciennes parts n'ouvrent plus que lui.

Une `personne` désigne un compte Unix : elle ne vaut que sur la machine où elle a été déclarée,
sinon le compte 1000 du PC aurait les droits de celui de dsm01.

Ne sont pas repris, et sont listés : personnes, droits, second facteur et socle (`policy`),
qui sont ceux du cluster. Coupure en plein rattachement : la machine reste seule comme avant,
ou est rattachée, jamais entre les deux.

**Conséquence : romeo peut installer Ruche sur le VPS et le PC dès maintenant**, et y lancer
des services. Le plus simple est de donner des namespaces différents à chaque machine.

## 7. Remplacer ou perdre une machine

- **Nouveau serveur à la place de dsm01, sans attendre ce projet.** Tout, identité comprise,
  est dans `/var/lib/ruche` : arrêter Ruche, copier le disque, démarrer sur le nouveau
  serveur, `unlock`, renvoyer le 443 de la box vers lui. Il reprend le nom, la voix et la
  place dans l'ordre. Vu les erreurs du disque de dsm01, la copie est à vérifier (empreintes, `fsck`,
  contrôle des bases). L'ancienne machine ne doit **plus jamais** démarrer avec cette copie :
  elle voterait deux fois.
- **Ou en passant par le cluster** : le nouveau serveur rejoint comme quatrième machine, reçoit
  les services par `ruche move`, puis `ruche node replace dsm01 --par <nom>` échange les voix.
- **Deux machines perdues pour de bon** : plus de majorité, donc plus de modification.
  `ruche node sauver`, sur une machine de confiance, affiche l'âge de sa copie, demande 2
  parts et recrée un cluster dont elle est le seul votant. L'acte est signé par une clé tirée
  de la clé maître et porte un numéro de génération : une machine volée ne peut pas le faire
  sans les parts, et une ancienne machine qui revient voit la génération plus haute et se
  range. À ne lancer que si les autres sont vraiment perdues : les modifications qu'elles
  auraient faites entre-temps seraient oubliées.
- **Déplacer un service avec ses données** : `ruche move <service> -n <ns> --vers <nom>`. Arrêt,
  copie des fichiers par le lien, empreintes comparées, nouveau jeton d'isolement, démarrage,
  sonde. En cas d'échec, il repart à l'ancienne place. L'ancien volume est gardé jusqu'à
  suppression explicite.

## 8. Trafic entre machines

- **Entre services d'un même namespace** (un site sur le VPS, sa base sur dsm01) : le nom
  `postgres` répond une adresse locale du projet, tenue par Ruche, sur les ports déclarés
  du service. Ruche relaie par le lien ; l'autre machine vérifie que le demandeur a une charge
  de ce namespace (ou d'un projet enfant si le service est exporté), puis se connecte. Aucun
  changement dans les services. Aucun autre port, aucun routage entre machines.
- Chaque requête subit l'aller-retour entre les machines : garder une application bavarde et
  sa base ensemble.
- **Entrée** : §8.1. `node = "ionos"` sur une `porte` fait en plus déchiffrer par le VPS, qui
  peut alors répondre une page d'erreur propre quand le service est injoignable.

### 8.1 Une requête arrive au bon service, par n'importe quelle machine

Demandé par romeo le 2026-12-27 : « d'où que vienne une requête », le proxy de Ruche la route.

- Chaque machine connaît toutes les portes (l'état est copié partout). Celle qui reçoit une
  connexion lit le **nom demandé** dans l'annonce TLS. S'il est à elle, elle répond. Sinon, elle
  passe la connexion, **toujours chiffrée**, à la machine du service, par le lien.
- Cette dernière tient le certificat et déchiffre. Le VPS n'a donc **ni certificat, ni clé, ni
  contenu** pour les sites de la maison. WebSocket, gros envois et TLS 1.2 passent tels quels.
- **Let's Encrypt** passe de la même façon : le certificat s'obtient même si le nom DNS désigne
  une autre machine que celle du service.
- L'adresse du visiteur voyage dans l'ouverture du flux, à côté des octets chiffrés. Elle sert à
  `X-Forwarded-For`, à la limite de débit et aux journaux. Venant du témoin, elle n'ouvre rien :
  une porte `tls` à `sources` restreintes est refusée à travers lui.
- Une connexion n'est relayée qu'une fois : pas de boucle si deux machines sont en désaccord.
- Port 80 : la redirection est répondue par la machine d'entrée ; une porte en clair est relayée.
  Ports dédiés (`tls`, 30010 à 30299) : ouverts sur toutes les machines, relayés pareil.
- **Depuis un conteneur** : une sortie permise par un `envol` vers le nom d'une porte du cluster
  va droit au service, sans dépendre de la box.
- **Conséquence** : la box n'envoie le 443 qu'à une machine, mais dsm01 et le PC peuvent tous
  deux avoir des sites publics.

Limites :

- Machine du service injoignable : la connexion est coupée, sans page d'erreur, car la machine
  d'entrée n'a pas le certificat. Les autres sites continuent.
- Machine du service pas encore déverrouillée : ses sites attendent `unlock`, comme aujourd'hui.
- Un même nom partagé par chemins entre services de deux machines : refusé à l'`apply` (`R1524`)
  jusqu'à l'étape 5.
- Une machine vers laquelle pointe un nom DNS peut toujours demander un certificat pour ce nom.
  Un VPS **compromis** pourrait donc le faire pour les sites qui entrent par lui. Un
  enregistrement DNS CAA limité au compte Let's Encrypt de dsm01 l'empêche (§8.2).

Essayé le 2026-12-27 avec le vrai proxy de Ruche derrière un relais jetable sans certificat, sur
une seule machine : WebSocket, envoi de 200 Mio, TLS 1.2, nom inconnu, machine injoignable, et
certificat obtenu de Pebble (serveur de test de Let's Encrypt) à travers le relais.

### 8.2 Machines exposées, machines cachées, et homme du milieu

Précisé par romeo le 2026-12-27 : seules certaines machines sont exposées sur Internet ; le DNS
vise un point d'entrée qui peut en couvrir plusieurs ; la liaison entre machines doit résister à
un homme du milieu.

**Qui est exposé.** `entrée` est un réglage à part du rôle (confiance ou témoin) :
`ruche node entree ionos oui`. Une machine qui n'est pas une entrée ne répond, sur le 443, qu'aux
machines du cluster et aux adresses privées ; derrière une box, aucun port n'est à ouvrir : c'est
elle qui appelle **chaque** entrée et garde le lien ouvert. Conseil : exposer des témoins, garder
les machines de confiance cachées.

**Où déchiffrer le trafic d'un visiteur ?**

| | A. Transmis chiffré jusqu'à la machine du service (**proposé, par défaut**) | B. Déchiffré à l'entrée, puis rechiffré vers le service |
|---|---|---|
| Certificat public et sa clé | sur la machine du service seulement | sur chaque entrée |
| Entrée piratée, sans demander de nouveau certificat | voit le nom demandé, l'adresse et le volume ; peut couper | lit et modifie tout : mots de passe, cookies, pages |
| Plusieurs entrées | rien à partager | clé copiée sur toutes, à changer si une seule est piratée |
| Service injoignable | connexion coupée | page d'erreur propre |
| Limite de débit par adresse, WebSocket | oui, sur la machine du service | oui, à l'entrée |

B reste possible porte par porte (`node = "ionos"`, étape 5). Dans les deux cas, le trajet entre
machines passe par le lien, donc sous une deuxième couche chiffrée.

**Deux sortes d'identité, sans rapport entre elles**

| | Pour qui | Preuve | Durée |
|---|---|---|---|
| Certificat public (Let's Encrypt) | les visiteurs | autorité publique | 90 jours au plus, renouvelé par Ruche |
| Clé de machine | les autres machines | inscrite au registre du cluster | jusqu'à son changement ou à l'exclusion |

Le lien est déjà en **mTLS** : TLS 1.3, chaque côté prouve sa clé. Il n'y a pas d'autorité interne
qui signerait des certificats : la voler permettrait de créer de fausses machines. Chacune compare
la clé présentée à celle du registre, exactement.

**Homme du milieu, cas par cas**

| Où il se place | Ce qui l'arrête |
|---|---|
| Entre deux machines | sa clé n'est pas au registre : la poignée de main échoue des deux côtés. Un proxy d'entreprise qui « inspecte » le TLS coupe le lien, il ne le lit pas |
| Au premier contact | chaque machine attend une clé précise, donnée par la carte de l'autre (§4.3). Voler une carte ne sert à rien. La remplacer en chemin suppose d'avoir déjà percé SSH ou le dépôt, et se voit à l'empreinte |
| À l'entrée, piratée | elle ne lit pas les sites (choix A) et n'a pas de quoi signer un ordre (§4.1) |
| À l'entrée, piratée, qui **demande un certificat** | **le vrai risque restant** : le DNS la désigne, Let's Encrypt lui en donnerait un, et elle lirait alors les sites. Remède : un enregistrement DNS CAA qui n'accepte que le compte Let's Encrypt des machines de service (`accounturi`) et la méthode de Ruche (`validationmethods=tls-alpn-01`). Ruche affiche la ligne à copier et prévient si elle manque |
| Dans le DNS | CAA et `accounturi` ne valent que si la zone est sûre : second facteur chez le registraire, DNSSEC si possible |

**Point d'entrée commun devant plusieurs entrées** (répartiteur ou adresse virtuelle)

- Il doit transmettre le **TCP sans le déchiffrer**. Un répartiteur qui termine le TLS verrait
  tout, et empêcherait Let's Encrypt et le lien entre machines sur la même adresse.
- Sans répartiteur, plusieurs adresses DNS pour le même nom marchent aussi ; le navigateur essaie
  la suivante si une entrée ne répond pas.
- L'adresse du visiteur est alors celle du répartiteur. Ruche lit le protocole PROXY v2, mais
  **seulement** depuis les adresses déclarées (`ruche node entree ionos oui --repartiteur 203.0.113.4`) :
  sinon n'importe qui inventerait la sienne.
- Let's Encrypt peut arriver par n'importe quelle entrée : la demande est transmise à la machine du
  service. Rien à synchroniser entre entrées.
- Le lien entre machines utilise l'adresse propre de chaque entrée, jamais l'adresse commune.
- Ruche ne fournit pas l'adresse virtuelle elle-même (keepalived, ou l'offre de l'hébergeur).

**Machines cachées entre elles**

- dsm01 peut n'avoir aucun port ouvert : il inscrit le VPS, puis c'est lui qui l'appelle.
- Deux machines cachées sur deux sites différents ne peuvent pas s'appeler. Une entrée relaie alors
  leur lien, avec une poignée de main mTLS **de bout en bout** entre elles : l'entrée transporte des
  octets qu'elle ne peut pas lire. dsm01 et le PC, sur le même réseau, n'en ont pas besoin.

**Rien en clair, par construction**

- Le lien n'existe qu'en TLS 1.3 avec clé vérifiée des deux côtés : aucun réglage ne le désactive,
  aucun repli en clair n'est écrit. Les flux et les appels ne prennent qu'une connexion TLS.
- Essais permanents : un relais enregistre tous les octets entre deux machines, et n'y trouve
  que des enregistrements chiffrés après la salutation, sans nom, adresse ni clé publique ;
  un homme du milieu actif, qui répond avec sa propre clé, n'obtient aucun octet.
- Ce qui reste visible : qu'il s'agit de Ruche (`ruche-noeud/1` dans la salutation), les adresses
  et le volume.
- **Ce que cela ne peut pas empêcher** : une machine piratée, ou l'hébergeur d'un VPS, lit ce que
  cette machine déchiffre elle-même. D'où le témoin, qui n'a rien d'autre à lire.

**Changer et retirer une clé**

- `ruche node cle <nom>` : la machine crée une nouvelle clé et la fait inscrire au registre ;
  l'ancienne ne vaut plus dès que la majorité a écrit la nouvelle. Pas de changement automatique :
  une machine éteinte longtemps doit pouvoir revenir.
- `ruche node evict <nom>` coupe le lien aussitôt et retire la clé partout. Une machine absente du
  cluster à ce moment l'apprend à son retour, avant tout autre échange.

**Effet sur le code** : le protocole du lien ne change pas. Les cartes sont dans l'étape 1, l'entrée et le protocole PROXY à l'étape 3, le relais entre machines cachées et le
changement de clé à l'étape 5.

## 9. Décisions

| # | Question | État |
|---|---|---|
| 1 | Qui est maître | **choisi par romeo**, remplacé dans l'ordre s'il est perdu, romeo, 2026-12-27 |
| 2 | Port du cluster | **443**, romeo, 2026-12-27, confirmé par la mesure ; port réservé en réglage |
| 3 | Rôle du VPS | proposé : **témoin**. Il vote, mais ne peut ni ouvrir les secrets ni donner d'ordres |
| 4 | dsm01 et le PC se déverrouillent-ils l'un l'autre ? | proposé : **non**, 2 parts après chaque redémarrage. Oui serait plus confortable, mais un PC volé et rallumé recevrait la clé maître |
| 5 | Volumes quand une machine tombe | proposé : **ils attendent son retour** |
| 6 | Mode sauvegarde | proposé : **les services continuent**, les modifications sont refusées |
| 7 | Retour du maître choisi | proposé : il **reprend le rôle seul** après 5 minutes |
| 8 | Où déchiffrer le trafic des visiteurs (§8.2) | proposé : **sur la machine du service**, l'entrée transmet chiffré |
| 9 | Machines exposées | certaines seulement, romeo, 2026-12-27 ; réglage `entrée` par machine |
| 10 | Arrivée d'une machine | cartes publiques, sans jeton (§4.3), sur l'exigence de romeo du 2026-12-27 |

## 10. Contraintes et contrôles

- Un seul binaire, licences permissives, aucune nouvelle dépendance prévue.
- Une machine seule reste comme aujourd'hui : pas de port en plus, pas de mémoire en plus.
- Objectif au repos : 1 Mio et 0,1 % d'un cœur au plus par machine reliée, mesurés au banc.
- L'état actuel de dsm01 s'ouvre tel quel, et la mise à jour ne remplace aucune instance.
- Versions : le lien accepte la version de protocole précédente ; au-delà, la machine garde
  ses services et s'affiche « à mettre à jour ». Mettre à jour une machine
  à la fois, pour garder la majorité.
- Audit : inscription, arrivée, exclusion, élection, déplacement et envoi de secrets (noms,
  jamais les valeurs) sont écrits. Chaque machine garde sa chaîne et en confie le dernier
  hachage au cluster : un VPS compromis ne peut pas réécrire son passé sans que ça se voie.
- Codes d'erreur `R15xx`.
- `ruche debug` sur un service d'une autre machine : pas dans cette livraison, message clair.

Essayé le 2026-12-27 avec openraft 0.10.2, trois membres dans un même programme, délais divisés
par 5 : reprise par le second, retour de dsm01 sans perte, transfert en 10 ms, redémarrage
court sans changement de maître, maître isolé dont l'écriture en attente est bien abandonnée,
témoin seul à jour qui cède la place, et aucune élection tant que le témoin joint encore
dsm01.

Reste à vérifier tôt : le choix de la configuration TLS d'après l'ALPN (tâche 2 du plan), et le
filtrage par adresse de destination dans le pare-feu de Ruche (étape 5).

## 11. Écarts avec la spec du 2026-12-19

| Spec | Ici | Pourquoi |
|---|---|---|
| WireGuard entre sites (§10.1), ports 30001 à 30003 | 443, ALPN `ruche-noeud/1` | décision 2 |
| Certificats de machine de 24 h (§8.2) | clés inscrites au registre | un PC éteint plus d'un jour ne pourrait pas revenir |
| `ruche join <adresse>` | `ruche join <carte>` | l'adresse seule ne prouve rien |
| Secrets des autres namespaces jamais envoyés à un nœud (§8.1) | copie chiffrée sur le VPS, jamais ouvrable par lui | nécessaire pour qu'il vote |
| Bail qui arrête les services avec état (§6.3) | inutile : un volume ne change jamais de machine seul | une machine isolée garde ses bases |

## 12. Plan par étapes

Chaque étape est une PR utilisable seule, testée avec trois machines virtuelles : une
« publique » et deux derrière un NAT, avec coupures de réseau et de courant. Le plan détaillé,
tâche par tâche, sera écrit après validation de ce document.

| Étape | Livre | Preuve |
|---|---|---|
| **1. Relier** | identité, lien 443 (et port réservé), `node carte`, `node add`, `node apply`, `join` (Ruche sans service), `node`, `node evict`, `relier.yml` | relier 3 machines ; cartes volées inutilisables ; rien en clair ; homme du milieu refusé ; clé inconnue refusée ; box coupée puis rétablie ; mesure du §3.2 refaite dans Ruche |
| **2. Élire** | état copié et voté, modifications signées, maître choisi et ordre de reprise, mode sauvegarde, témoin, `node sauver` | chaque panne du §4.6 ; ordre forgé par le témoin refusé ; témoin seul à jour qui cède la place ; aucune modification acceptée perdue |
| **3. Placer** | `node` sur un service, état local séparé, secrets et volumes en mémoire, certificats, entrée par n'importe quelle machine (§8.1), commandes à distance | PostgreSQL sur le VPS : isolé, il continue et se relance ; redémarré, il repart seul ; aucun secret étranger en clair sur le VPS |
| **4. Rattacher** | `join` d'un Ruche avec services | PostgreSQL et site en marche : même conteneur avant et après, données intactes, puis redémarrage ; chaque conflit refusé sans rien changer ; coupure en plein rattachement |
| **5. Se parler** | services d'un namespace entre machines, `node` sur une porte, relais entre machines cachées, changement de clé | site sur le VPS avec base sur dsm01 dans les deux sens ; namespace étranger refusé |
| **6. Remplacer** | `move`, `node replace` | PostgreSQL déplacé, données comparées ; échec en cours de copie : retour à l'ancienne place |
| **7. Recette** | guide « relier mes machines », mesures au repos, essai sur les vraies machines par romeo | rapport |

Les étapes 1 à 4 donnent le cluster demandé. Le nouveau serveur n'attend pas l'étape 6 (§7).
