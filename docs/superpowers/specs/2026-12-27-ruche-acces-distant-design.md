# Ruche : administrer à distance, sans SSH (conception)

- Date : 2026-12-27
- Statut : **retenu par romeo le 2026-12-27**, avec `unlock` à distance et un port d'administration
  invisible d'Internet (§8, repris après sa réponse). Étape 1 codée (PR 26).
- Demande : « peut-on se passer de la connexion SSH obligatoire ? Nous avions parlé d'un port d'administration. »
- Remplace la ligne « Distant » de la spec du 2026-12-19 (§4.4) ; garde le port 30000 prévu au §10.2.
- S'appuie sur le lien entre machines de la PR 24.

## 1. Réponse courte

Oui. La commande `ruche` du PC parle à dsm01 par un port d'administration, 30000, qui n'existe que
sur le réseau local, et au VPS à travers le cluster. Chaque personne a sa propre clé. SSH devient facultatif pour piloter Ruche.

Il reste utile pour ce que Ruche ne gère pas : mises à jour du système, disques, réseau, ou un
Ruche qui ne démarre plus. **Il faut toujours garder un accès de secours** : écran et clavier pour
dsm01, console de l'hébergeur pour le VPS.

## 2. À quoi ça ressemble

```console
romeo@pc$ ruche cle creer                      # une fois ; phrase de passe demandée
Ta clé publique, à déclarer sur tes machines : ruche-cle1.8Kq…f3

romeo@pc$ ruche cible add dsm01 <carte de dsm01>
romeo@pc$ ruche --sur dsm01 status             # lire : la clé suffit
romeo@pc$ ruche --sur dsm01 apply -f site.toml # modifier : code du téléphone, puis 8 h sans le redemander
romeo@pc$ ruche --sur dsm01 unlock             # après un redémarrage : 2 parts
```

```toml
kind = "personne"
name = "romeo"
namespace = "plateforme"
uid = 1000                                       # devient facultatif
cles = ["ruche-cle1.8Kq…f3", "ruche-cle1.Zt4…9a"] # nouveau : PC, et clé de secours
```

Les droits restent les objets `droit` actuels. Le fichier ne contient aucun secret : il va dans git.

## 3. Approches

| | A. Clés inscrites, dans Ruche (**proposé**) | B. Certificats signés par une autorité interne (spec d'origine) | C. VPN (WireGuard) devant l'API actuelle |
|---|---|---|---|
| Retirer un accès | effacer une ligne, effet immédiat | liste de révocation, ou attendre l'expiration | retirer la clé du VPN, puis le compte |
| Vol le plus grave | la clé d'une personne | celle de l'autorité : elle fabrique des administrateurs | la clé d'une personne |
| Qui a fait quoi | la clé donne la personne | le certificat donne la personne | le VPN donne une machine, pas une personne |
| En plus | rien | renouvellements à gérer | un port UDP, un logiciel, un réseau |

A reprend le mécanisme des machines (PR 24) : TLS 1.3, clé prouvée des deux côtés, comparée à une
liste, sans autorité ni date d'expiration.

## 4. Sécurité

**Un inconnu** qui connaît l'adresse et le protocole n'atteint pas l'API : sans clé inscrite, la
connexion est refusée avant le premier octet de requête. Cela ne dépend ni du pare-feu ni d'une limite de débit.
D'Internet, il ne voit même pas le port (§8).

**Interception.** Le PC connaît d'avance la clé de dsm01, et dsm01 celle du PC. Un intermédiaire n'a
ni l'une ni l'autre. Aucun mode en clair, aucun réglage pour en créer un, aucune reprise de session.

**Les personnes et les machines ne se mélangent pas.** Protocole annoncé distinct
(`ruche-admin/1`), listes distinctes : une clé de machine n'administre rien, une clé de personne ne
rejoint pas le cluster. Le VPS témoin, même piraté, n'a donc aucun moyen de commander dsm01 par ici.

**Second facteur** (le code du téléphone, déjà dans Ruche pour le traçage) :

| Action à distance | Demandé |
|---|---|
| lire (`status`, `logs`, `get`) | clé |
| modifier (`apply`, `delete`, `secret`, `restart`…) | clé + code, valable 8 h pour cette clé |
| personnes, droits, second facteur, machines du cluster, `rekey`, mise à jour de Ruche | clé + code de **moins de 5 minutes** (précisé en codant : un code ne sert qu'une fois et change toutes les 30 s, un dossier de cinq droits en aurait demandé cinq) |
| `unlock` | clé + 2 parts. **Pas de code** : son secret est scellé, Ruche verrouillé ne peut pas le vérifier |

Tant que Ruche est verrouillé, seuls `status` et `unlock` répondent à distance (et `init` sur une machine neuve).

**Audit.** Chaque action porte la personne, la clé utilisée, l'adresse d'origine et le résultat,
dans le journal chaîné actuel. Sur une seule machine, root peut encore effacer ce journal : cela se
détecte, mais ne se récupère pas. Le cluster ajoute la copie de l'empreinte sur les autres machines.

**Ce que cela n'empêche pas.** Un PC infecté pendant que romeo travaille peut agir à sa place. Et si les
2 parts sont rangées sur le PC avec la clé, voler ce PC et sa phrase de passe suffit à tout ouvrir :
**garder au moins une des deux parts ailleurs.**

## 5. Automatisation (GitOps)

- Un robot hors du réseau local (GitHub Actions) a besoin du 443 en réglage (§8), ou d'un exécuteur chez soi.
- Un robot est une `personne` avec sa propre clé et `robot = true` : pas de code demandé, mais
  seulement le droit `membre`, dans les namespaces donnés. Ruche refuse de lui donner `admin`.
- Il ne peut donc ajouter ni personne ni droit. Un dépôt git piraté permet de modifier les services
  de ses namespaces, pas de se créer un administrateur.
- La clé privée du robot reste dans le coffre de l'outil (secrets GitHub, par exemple), jamais dans git.

## 6. Première installation sans SSH

Tout part de la [console à distance d'IONOS](https://www.ionos.com/help/server-cloud-infrastructure/first-steps-vps/using-the-remote-console-for-server-access-vps-vps-linux-vps-windows-and-migrated-cloud-servers/),
ou du script de premier démarrage (cloud-init) si l'hébergeur en propose un (à vérifier chez IONOS).

**Un VPS qui rejoint le cluster** (le cas de romeo) :

```sh
curl -fsSL …/install.sh | sudo sh -s -- --rejoindre <carte de dsm01>
```

1. Le VPS s'installe et affiche sa propre carte. Rien n'est secret.
2. Depuis le PC : `ruche --sur dsm01 node add ionos <carte du VPS> --temoin`.
3. Il se relie. Témoin, il n'a **ni clé maître ni parts** : rien d'autre à saisir. Il s'administre
   ensuite du PC, à travers le cluster.

**Une machine seule** reçoit la clé publique de l'administrateur : `--admin ruche-cle1.8Kq…f3`. Elle
n'accepte que cette clé, pour une seule action, `ruche --sur <nom> init` : **les 3 parts s'affichent sur
le PC**, jamais dans un journal du serveur. Hors du réseau local, il faut ajouter `--admin-443` (§8).

La carte de la machine neuve se copie depuis la console. Sans cette vérification, un intermédiaire
pourrait se faire passer pour elle.

Sur dsm01, déjà installé, un dernier passage par SSH ou à l'écran déclare la clé de romeo.

## 7. Clé perdue ou volée

| Cas | Que faire |
|---|---|
| Clé du PC perdue ou volée | avec la clé de secours, la retirer de `cles` : connexions coupées aussitôt |
| Téléphone perdu | un autre administrateur, ou root sur place : `ruche mfa reinitialiser` |
| Toutes les clés perdues | root sur place ou console de l'hébergeur : déclarer une nouvelle clé |

La clé de secours se crée dès le départ et se garde hors du PC (clé USB rangée). Il n'y a **pas** de
récupération à distance avec les parts seules : ce serait une porte ouverte aux inconnus.

## 8. Port d'administration

Choix de romeo le 2026-12-27 : un port réservé, invisible d'Internet. C'est le **30000**.

**Invisible par construction, pas par le pare-feu.** Ruche n'écoute sur ce port qu'aux adresses
**privées** de la machine, IPv4 et IPv6. Sur une adresse publique, rien n'écoute : le port est fermé
comme s'il n'existait pas. En plus, toute demande dont
l'adresse d'origine n'est pas privée est coupée sans réponse : utile chez les hébergeurs qui placent une
adresse publique devant une adresse privée, ou si la box transmet le port par erreur. Les réseaux de conteneurs en sont exclus, et une demande venant d'un
conteneur est refusée. Un pare-feu actif, comme `ufw` sur dsm01, demande une règle pour le réseau
local, donnée par le [guide](../../guide-acces-distant.md).

| Qui sonde | Ce qu'il voit |
|---|---|
| Internet, vers la box | rien : la box ne transmet pas ce port |
| Internet, vers le VPS | port fermé |
| le réseau local, avec un autre protocole (scanner, navigateur) | connexion fermée sans un mot |
| le réseau local, avec le protocole de Ruche mais sans clé inscrite | refus pendant la poignée de main ; il peut savoir que Ruche est là, rien de plus |
| un conteneur | refus |

**Protocole propre à Ruche.** Les échanges ont leur nom et leur format, `ruche-admin/1`, et ce qui ne le
parle pas est écarté tout de suite. Mais le code est public : n'importe qui peut écrire un programme
qui le parle. Ce tri réduit le bruit, il ne protège pas. **La protection vient de la clé**, et le
chiffrement reste TLS 1.3, éprouvé, plutôt qu'une invention maison.

**Administrer le VPS sans rien y ouvrir de plus.** `ruche --sur ionos …` passe par dsm01, ou par le Ruche
du PC, puis par le lien du cluster (443, déjà là). Le PC et le VPS se vérifient l'un l'autre de bout en
bout : la machine du milieu transporte des octets qu'elle ne peut ni lire ni modifier. Il faut que le VPS connaisse
les clés des personnes, donc l'étape 2 du cluster, qui copie l'état.

**Hors de chez soi**, dsm01 n'est pas administrable par défaut : c'est le prix de l'invisibilité.
`ruche admin exterieur oui` ouvre le même accès sur le 443, avec les mêmes clés et le même second
facteur. Désactivé, le 443 répond à `ruche-admin/1` comme à n'importe quel protocole inconnu.

Le port d'administration a sa propre écoute : des sites saturés n'empêchent pas de s'y connecter, et il
répond avant `unlock`. Il ne survit pas à une panne de Ruche, qui reste un seul programme.

## 9. Décisions

| # | Question | Réponse |
|---|---|---|
| 1 | Port | **30000, réseau local seulement**, romeo ; 443 en réglage |
| 2 | Second facteur | code du téléphone pour modifier (8 h), code de moins de 5 minutes pour les actions graves ; retenu avec la conception |
| 3 | `unlock` à distance | **oui, avec les 2 parts**, romeo |
| 4 | Première installation | `--rejoindre` pour un cluster, `--admin` pour une machine seule |
| 5 | Clé perdue | deux clés par personne ; dernier recours, root sur place |

## 10. Étapes

Elles commencent quand l'étape 1 du cluster est fusionnée, car elles réutilisent son code
(`ruche-lien`, cartes). L'administration du VPS à travers le cluster attend en plus son étape 2.

| Étape | Livre | Preuve |
|---|---|---|
| **1. Piloter** | port 30000, clés de personnes, `--sur`, second facteur, `unlock` à distance, audit | clé inconnue, retirée ou de machine refusée ; intermédiaire actif refusé ; octets capturés illisibles ; retrait qui coupe un `logs -f` ; dsm01 redémarré puis déverrouillé du PC ; port fermé sur une adresse publique IPv4 et IPv6, et depuis un conteneur, pare-feu désactivé |
| **2. Installer** | `--sur` à travers le cluster, `--rejoindre`, `--admin`, `init` à distance, 443 en réglage, robots | VM neuve menée jusqu'à un site en ligne sans jamais ouvrir SSH ; machine du milieu qui ne lit ni ne modifie rien |
| **3. Mettre à jour** | mise à jour de Ruche depuis le PC | version non signée refusée ; retour à l'ancienne si la nouvelle ne démarre pas |

L'étape 3 demande d'abord de **signer les versions**, ce qui n'est pas fait aujourd'hui : sans cela,
un compte GitHub piraté pourrait installer ce qu'il veut. D'ici là, mettre Ruche à jour demande encore
SSH ou la console.

Conseil : ne fermer SSH à Internet qu'après avoir réussi un redémarrage et un `unlock` complets sans lui.

## 11. Vérifié dans le code, et à prouver

- L'API ne connaît l'appelant que par son compte Unix, relu à chaque requête : le retrait
  immédiat d'un droit existe déjà, il suffit d'y brancher la clé.
- La clé d'identité d'une machine est un fichier lisible par root seul. Sur un disque non chiffré
  comme celui de dsm01, voler le disque permet d'imiter la machine, comme avec SSH aujourd'hui.
