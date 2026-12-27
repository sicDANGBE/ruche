# Ruche : plusieurs machines (conception)

- Date : 2026-12-27
- Statut : **en attente de validation par romeo**. Rien n'est codé.
- Complète la spec du 2026-12-19 (§5, §6.3, §8, §10). Les écarts sont au §11.

## 1. Ce qu'on veut

Relier trois machines et les piloter comme un seul Ruche :

| Machine | Où | Particularité |
|---|---|---|
| dsm01 | chez romeo, derrière la box | **maître** ; ses sites sont joignables d'Internet (443) ; disque interne à surveiller ; remplacée bientôt par un nouveau serveur |
| VPS IONOS | Internet | adresse publique, loué, plus exposé |
| PC | chez romeo | peut être éteint (**supposé**, à confirmer par romeo) |

Réussi si :

1. relier une machine tient en **une commande sur dsm01 et une sur l'autre** ;
2. un `ruche apply` sur dsm01 lance un service sur la machine choisie ;
3. **éteindre le PC, couper la box ou redémarrer dsm01 n'arrête aucun service des autres machines** ;
4. une machine déjà installée, avec ses services, rejoint sans les redémarrer ;
5. le rôle de maître passe à une autre machine sans tout réinstaller.

Hors sujet ici : copie des volumes entre machines en continu, reprise automatique d'une base
de données sur une autre machine, répartition automatique selon la charge.
**Le cluster ne remplace donc pas les sauvegardes** : si le disque de dsm01 lâche, les données
de ses volumes sont perdues comme aujourd'hui.

## 2. À quoi ça ressemble

```console
romeo@dsm01$ sudo ruche node invite ionos
Sur l'autre machine, dans les 15 minutes :

  sudo ruche join ruche1.8Kq…f3

root@ionos$ sudo ruche join ruche1.8Kq…f3
✓ dsm01 joint par maison.example.org:443, identité vérifiée
✓ cette machine s'appelle « ionos » et suit dsm01

romeo@dsm01$ ruche node
NOM     RÔLE     ÉTAT                    SERVICES  VERSION
dsm01   maître   présent                 9         0.2.0
ionos   suiveur  présent (24 ms)         2         0.2.0
pc      suiveur  absent depuis 3 h       1         0.2.0
```

```toml
kind = "service"
name = "site"
namespace = "perso/web"
node = "ionos"        # nouveau ; sans lui : la machine maître
```

`ruche status`, `logs`, `restart`, `stop` et `start` se lancent sur dsm01 et marchent pour les
services de toutes les machines.

## 3. Approches

### 3.1 Que veut dire « maître » ? (décision 1)

| | A. Maître fixe (**proposé**) | B. Vote à trois (Raft complet) |
|---|---|---|
| Qui décide | dsm01, toujours | celui que 2 machines sur 3 élisent |
| dsm01 éteint | les services des autres continuent ; on ne peut rien modifier, sauf à promouvoir une autre machine à la main | un autre maître est élu seul |
| PC éteint **et** box coupée | rien ne s'arrête | chaque machine est seule : plus de majorité, donc plus aucune modification possible, **même à la maison** ; pour rester sûr, les bases de données doivent s'arrêter |
| Volumes | restent sur leur machine | restent sur leur machine : l'élection ne ramène pas la base de dsm01 |
| Secrets | le VPS ne reçoit que les siens | le VPS doit garder tout l'état, et pouvoir être élu |

Le vote convient à trois serveurs toujours allumés. Si le PC reste allumé en permanence, il
devient défendable : dsm01 et le PC gardent la majorité quand la box coupe. Mais il ne sauve
pas les volumes, et le VPS devrait garder tout l'état. Avec un PC parfois éteint et une box entre
les machines, il ajoute des arrêts sans sauver les données. openraft reste dans Ruche : la
voie B pourra s'ajouter plus tard, avec trois vrais serveurs, sans tout refaire.

### 3.2 Par où passent les échanges ? (décision 2)

| | A. TLS mutuel sur le port 443 (**proposé**) | B. WireGuard (spec du 19 décembre, §10.1) |
|---|---|---|
| À ouvrir | rien de plus que pour les sites | UDP 30003 au moins sur le VPS (Ruche et panneau IONOS) |
| Machine derrière une box | elle appelle, l'autre répond par la même voie | pareil, avec un envoi régulier pour garder le passage |
| Réseaux | chaque machine garde ses adresses `10.88.x.x` ; deux Ruche déjà installés n'ont rien à changer | il faut des plages différentes par machine, donc renuméroter |
| Ce qui passe | seulement les connexions que Ruche a autorisées | tout paquet, à filtrer ensuite |
| Débit | un peu plus de processeur pour les gros transferts | meilleur |
| Dépendances | aucune nouvelle | `defguard_wireguard_rs` |

Ruche termine déjà TLS lui-même sur 443 et trie par protocole annoncé (ALPN), comme pour
Let's Encrypt : les machines utilisent `ruche-noeud/1` à côté de `http/1.1`.

## 4. Fonctionnement

### 4.1 Un maître, des suiveurs

- Le **maître** détient l'état complet, la clé maître (après `unlock`) et l'API qui modifie.
- Un **suiveur** reste un Ruche entier : il a son propre petit état local, où le maître écrit
  **sa part seulement** (ses services, leurs namespaces, portes et envols). Réconciliateur,
  réseau, DNS et proxy lisent cet état local comme aujourd'hui. C'est ce qui le laisse vivre
  seul quand le maître est absent, et ce qui limite le code à écrire.
- Sur un suiveur, `apply`, `delete`, `secret` et `rekey` sont refusés avec le nom de la machine
  où les lancer. Root sur le VPS ne peut donc rien faire à dsm01. `status` et `logs` y
  montrent les services locaux.

### 4.2 Le lien

- Chaque machine a une clé d'identité créée sur place, qui n'en sort jamais. Le maître tient
  le registre `nom → clé publique`, et chaque machine n'accepte que les clés du registre
  (TLS 1.3, certificat présenté des deux côtés). Pas de certificat qui expire : un PC éteint
  trois mois revient sans rien refaire. Exclure une machine = retirer sa clé.
- Une seule connexion de contrôle par paire, gardée ouverte : ordres, états, présence (un
  échange toutes les 15 s ; « absent » après 45 s). Coupée, elle est rappelée après 1 s, 2 s,
  4 s… plafond 60 s.
- Dans chaque paire, **une seule des deux machines a besoin d'être joignable**. Celle qui ne
  l'est pas appelle. Pour lui envoyer une connexion, l'autre le demande par la voie de
  contrôle et elle rappelle aussitôt.
- Une machine peut avoir plusieurs adresses (nom public, adresse locale), essayées dans
  l'ordre, la locale d'abord : le PC joint dsm01 sans sortir de la maison.
- Un visiteur sans clé connue n'atteint rien : la poignée de main échoue avant tout échange.

### 4.3 L'invitation

`ruche node invite <nom> [--adresse hôte:port]` donne un jeton valable 15 minutes, une seule
fois : adresses du maître, empreinte de sa clé, secret à usage unique. Sans `--adresse`,
Ruche propose les noms des portes de dsm01, déjà joignables d'Internet, et son adresse
locale. `ruche join` sans jeton le demande au clavier, pour ne pas le laisser dans
l'historique. Rien n'est changé sur la nouvelle machine avant que tout soit vérifié.

### 4.4 Placement

- `node` absent = machine maître au moment du premier lancement, puis **retenu** : promouvoir
  une autre machine ne déplace aucun service.
- Machine inconnue : refusé, avec la liste des noms connus.
- Service sans volume : changer `node` le démarre à la nouvelle place, attend sa sonde,
  bascule, puis arrête l'ancien.
- Service avec volume : changer `node` est refusé, avec renvoi à `ruche move` (§7).
- Jamais de déplacement automatique : une machine absente est peut-être vivante, et deux
  copies d'une même base la corrompent.
- `node` n'entre pas dans l'empreinte de configuration : les services en marche ne sont pas
  remplacés à la mise à jour.

### 4.5 Quand une machine manque

| Ce qui arrive | Effet |
|---|---|
| PC éteint | ses services sont « absents » dans `status`, les autres continuent |
| Box coupée | dsm01, PC et VPS gardent chacun leurs services, relances après panne comprises. Les liaisons maison ↔ VPS attendent |
| dsm01 redémarre | les suiveurs continuent ; ils reprennent les ordres après `ruche unlock` sur dsm01 |
| dsm01 perdu | les suiveurs continuent ; restaurer dsm01, ou promouvoir une machine de secours (§7) |
| Un suiveur redémarre, maître présent | il redemande ses clés et repart **sans intervention** |
| Un suiveur redémarre, maître absent ou verrouillé | ses services sans secret, volume ni certificat repartent ; les autres attendent le maître |

La dernière ligne est le prix de « aucune clé sur le disque ». Voir la décision 3 au §9.

## 5. Secrets et `unlock`

- **Un seul `ruche unlock`, sur le maître.** Les suiveurs n'ont pas de parts à saisir.
- Le maître déchiffre et envoie à chaque suiveur, par le lien, ce dont ses services ont
  besoin : valeurs des secrets, clé de ses volumes, certificats de ses portes. Jamais la clé
  maître, jamais une clé de namespace, jamais un secret d'un service placé ailleurs (§8.1 de
  la spec).
- Le suiveur les garde **en mémoire seulement**.
- Certificats : la machine qui porte la porte fait la demande Let's Encrypt (c'est elle que le
  nom DNS désigne), puis confie certificat et clé au maître, qui les scelle.
- L'hébergeur d'un VPS peut techniquement lire la mémoire de la machine louée : ne placer sur
  le VPS que des services dont les secrets peuvent y vivre.

### Exclure une machine

`ruche node evict <nom>` retire sa clé et affiche les secrets et certificats qu'elle a reçus,
à changer si elle a été compromise. Présente, elle arrête d'abord ses services ; absente,
Ruche prévient qu'ils tournent peut-être encore. Ses volumes restent sur son disque.

## 6. Rattacher un Ruche déjà installé

`ruche join` marche sur une machine vierge, sur un Ruche installé sans service, et sur un
Ruche qui a déjà des services (il doit alors être déverrouillé).

1. La machine envoie la liste de ses objets. Le maître cherche les conflits : même service
   dans le même namespace, même nom d'hôte dans deux portes, namespace réglé différemment,
   porte contraire au socle du maître. **Au moindre conflit, rien n'est fait** et la liste
   s'affiche avec le remède.
2. Les objets rejoignent l'état du maître avec `node = "<nom>"`. Les secrets passent par le
   lien et sont rescellés par le maître.
3. Les volumes ne sont pas rechiffrés : leur clé actuelle est confiée au maître, qui la scelle
   et la rendra à chaque redémarrage. Les jetons d'isolement gardent leur valeur.
4. Les conteneurs ne sont pas touchés, HTTPS non plus.
5. L'ancien état est gardé à part, chemin affiché, jusqu'à ce que romeo le supprime. Les
   anciennes parts n'ouvrent plus que lui.

Ne sont pas repris, et sont listés : personnes, droits, second facteur et socle (`policy`),
qui sont ceux du maître. Coupure en plein rattachement : la machine reste seule comme avant,
ou est rattachée, jamais entre les deux.

**Conséquence : romeo peut installer Ruche sur le VPS et le PC dès maintenant**, et y lancer
des services. Le plus simple est de donner des namespaces différents à chaque machine.

## 7. Changer de maître

**Nouveau serveur à la place de dsm01, sans rien attendre de ce projet.** Tout, identité
comprise, est dans `/var/lib/ruche` : arrêter Ruche, copier le disque, démarrer sur le nouveau
serveur, `unlock`, renvoyer le 443 de la box vers lui. Il reprend le nom et le rôle ; les
suiveurs le reconnaissent. Vu les erreurs du disque de dsm01, la copie est à vérifier
(empreintes, `fsck`, contrôle des bases). L'ancienne machine ne doit plus jamais redémarrer
avec cette copie.

**Machine de secours**, pour garder deux machines ou parer une panne :

- `ruche node secours <nom>` fait suivre à une machine **tout** l'état, toujours chiffré
  (membre « apprenant » d'openraft, qui ne vote pas). C'est à réserver à une machine de
  confiance : le nouveau serveur ou le PC, **pas le VPS**.
- `ruche node promote <nom>` : transfert préparé, maître et secours présents, 2 parts
  demandées sur le nouveau. L'ancien devient suiveur ; les services ne bougent pas.
- `ruche node promote --urgence`, lancé sur la machine de secours quand le maître est perdu :
  affiche l'âge de sa copie, puis demande 2 parts. L'acte est signé par une clé tirée de la
  clé maître et porte un numéro de génération. Sans les parts, une machine de secours volée
  ne peut pas prendre le pouvoir. Les suiveurs n'obéissent qu'à la plus haute génération ;
  l'ancien maître, s'il revient, la voit et se range en suiveur. Coupé de tous, il se croit
  encore maître de ses propres services : comme rien ne se déplace seul, aucun volume n'est
  en double.

**Déplacer un service avec ses données** : `ruche move <service> -n <ns> --vers <nom>`. Arrêt,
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
- **Entrée par une autre machine** : `node = "ionos"` sur une `porte` fait entrer le trafic par
  le VPS vers un service de dsm01, sans exposer l'adresse de la maison. Le VPS déchiffre alors
  ce trafic. Sans `node`, la porte suit son service.

## 9. Décisions

| # | Question | Proposé |
|---|---|---|
| 1 | Maître fixe ou vote à trois | **maître fixe**, promotion à la main |
| 2 | Liaison par 443 ou WireGuard | **443** |
| 3 | Un suiveur peut-il garder ses secrets sur son disque pour redémarrer sans le maître ? | **non** par défaut. Une option par machine pourra suivre ; elle rendrait ces secrets lisibles à qui copie le disque |
| 4 | Volumes quand une machine tombe | **ils attendent son retour**, rien ne se déplace seul |
| 5 | Un suiveur peut-il modifier le cluster ? | **non**, tout se fait sur le maître |

## 10. Contraintes et contrôles

- Un seul binaire, licences permissives, aucune nouvelle dépendance prévue.
- Une machine seule reste comme aujourd'hui : pas de port en plus, pas de mémoire en plus.
- Objectif au repos : 1 Mio et 0,1 % d'un cœur au plus par machine reliée, mesurés au banc.
- L'état actuel de dsm01 s'ouvre tel quel, et la mise à jour ne remplace aucune instance.
- Versions : le lien accepte la version de protocole précédente ; au-delà, le suiveur garde
  ses services et s'affiche « à mettre à jour ». Mettre à jour le maître en premier.
- Audit : invitation, arrivée, exclusion, promotion, déplacement et envoi de secrets (noms,
  jamais les valeurs) sont écrits. Chaque machine garde sa chaîne et en confie le dernier
  hachage au maître : un VPS compromis ne peut pas réécrire son passé sans que ça se voie.
- Codes d'erreur `R13xx`.
- `ruche debug` sur un service d'un suiveur : pas dans cette livraison, message clair.

À vérifier tôt, avant de bâtir dessus :

1. choisir la configuration TLS d'après l'ALPN annoncé (certificat client exigé des machines
   seulement) sans gêner les visiteurs ni Let's Encrypt ;
2. le pare-feu de Ruche ne sait pas encore filtrer par adresse de destination, nécessaire aux
   adresses locales du §8 ;
3. le retour d'un ancien maître dans openraft après une promotion d'urgence.

## 11. Écarts avec la spec du 2026-12-19

| Spec | Ici | Pourquoi |
|---|---|---|
| WireGuard entre sites (§10.1), ports 30001 à 30003 | 443, ALPN `ruche-noeud/1` | décision 2 |
| Certificats de machine de 24 h (§8.2) | clés inscrites au registre | un PC éteint plus d'un jour ne pourrait pas revenir |
| `ruche join <adresse>` | `ruche join <jeton>` | l'adresse seule ne prouve rien |
| Raft entre toutes les machines (§5) | maître seul votant, secours apprenant, suiveurs sans Raft | décision 1 et §8.1 |
| Bail qui arrête les services avec état (§6.3) | inutile : un volume ne change jamais de machine seul | une box coupée n'arrête pas les bases |

## 12. Plan par étapes

Chaque étape est une PR utilisable seule, testée avec trois machines virtuelles : une
« publique » et deux derrière un NAT, avec coupures de réseau et de courant. Le plan détaillé,
tâche par tâche, sera écrit après validation des décisions 1 et 2.

| Étape | Livre | Preuve |
|---|---|---|
| **1. Relier** | identité, lien 443, `node invite`, `join` (Ruche sans service), `node`, `node evict` | relier 3 VM ; jeton expiré, réutilisé ou modifié refusé ; clé inconnue refusée ; box coupée puis rétablie |
| **2. Placer** | `node` sur un service, envoi de la part de chacun, secrets et volumes en mémoire, certificats, `status`/`logs`/`restart`/`stop`/`start` à distance | PostgreSQL sur un suiveur ; maître éteint : il continue et se relance après une panne ; suiveur redémarré : il repart seul ; aucun secret étranger ni sur son disque ni reçu |
| **3. Rattacher** | `join` d'un Ruche avec services | PostgreSQL et site en marche : même conteneur avant et après, données intactes, puis redémarrage ; chaque conflit refusé sans rien changer ; coupure en plein rattachement |
| **4. Se parler** | services d'un namespace entre machines, `node` sur une porte | site sur le VPS avec base sur dsm01 dans les deux sens ; namespace étranger refusé |
| **5. Changer de maître** | `node secours`, `promote`, `promote --urgence`, `move` | maître détruit, promotion, ancien maître rallumé ; PostgreSQL déplacé, données comparées |
| **6. Recette** | guide « relier mes machines », mesures au repos, essai sur les vraies machines par romeo | rapport |

Les étapes 1 à 3 donnent le cluster demandé. Le nouveau serveur n'attend pas l'étape 5 (§7).
