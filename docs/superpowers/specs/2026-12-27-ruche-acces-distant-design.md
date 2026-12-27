# Ruche : administrer à distance, sans SSH (conception)

- Date : 2026-12-27
- Statut : **à valider par romeo**. Aucun code avant son accord.
- Demande : « peut-on se passer de la connexion SSH obligatoire ? Nous avions parlé d'un port d'administration. »
- Remplace la ligne « Distant » de la spec du 2026-12-19 (§4.4) et le port 30000 (§10.2).
- S'appuie sur le lien entre machines de la PR 24.

## 1. Réponse courte

Oui. La commande `ruche` du PC parle directement à dsm01 ou au VPS, par le port 443, avec une
clé propre à chaque personne. SSH devient facultatif pour piloter Ruche.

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
connexion est refusée avant le premier octet de requête. Cela ne dépend ni du pare-feu ni d'une limite de débit. Il
peut en revanche apprendre que Ruche est là, et une attaque par saturation peut toujours ralentir le 443.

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
| personnes, droits, second facteur, `rekey`, mise à jour de Ruche | clé + code neuf à chaque fois |
| `unlock` | clé + 2 parts. **Pas de code** : son secret est scellé, Ruche verrouillé ne peut pas le vérifier |

Tant que Ruche est verrouillé, seuls `status` et `unlock` répondent à distance.

**Audit.** Chaque action porte la personne, la clé utilisée, l'adresse d'origine et le résultat,
dans le journal chaîné actuel. Sur une seule machine, root peut encore effacer ce journal : cela se
détecte, mais ne se récupère pas. Le cluster ajoute la copie de l'empreinte sur les autres machines.

**Ce que cela n'empêche pas.** Un PC infecté pendant que romeo travaille peut agir à sa place. Et si les
2 parts sont rangées sur le PC avec la clé, voler ce PC et sa phrase de passe suffit à tout ouvrir :
**garder au moins une des deux parts ailleurs.**

## 5. Automatisation (GitOps)

- Un robot est une `personne` avec sa propre clé et `robot = true` : pas de code demandé, mais
  seulement le droit `membre`, dans les namespaces donnés. Ruche refuse de lui donner `admin`.
- Il ne peut donc ajouter ni personne ni droit. Un dépôt git piraté permet de modifier les services
  de ses namespaces, pas de se créer un administrateur.
- La clé privée du robot reste dans le coffre de l'outil (secrets GitHub, par exemple), jamais dans git.

## 6. Première installation sans SSH

La commande d'installation reçoit la clé **publique** de l'administrateur :

```sh
curl -fsSL …/install.sh | sudo sh -s -- --admin ruche-cle1.8Kq…f3
```

1. On la colle dans la console de l'hébergeur, ou dans le script de premier démarrage (cloud-init)
   s'il en propose un. Rien n'y est secret. Les VPS IONOS ont une
   [console à distance](https://www.ionos.com/help/server-cloud-infrastructure/first-steps-vps/using-the-remote-console-for-server-access-vps-vps-linux-vps-windows-and-migrated-cloud-servers/) ;
   cloud-init y est à vérifier.
2. Ruche s'installe sans clé maître (il le fait déjà sans terminal) et n'accepte que cette clé, pour
   une seule action : `ruche --sur ionos init`. **Les 3 parts s'affichent sur le PC**, jamais dans un
   journal du serveur.
3. Le PC doit connaître la carte de la machine. La console l'affiche : on la copie, ou on compare
   l'empreinte. Sauter cette vérification laisserait un intermédiaire se faire passer pour le serveur neuf.

Sur dsm01, déjà installé, un dernier passage par SSH ou à l'écran déclare la clé de romeo.

## 7. Clé perdue ou volée

| Cas | Que faire |
|---|---|
| Clé du PC perdue ou volée | avec la clé de secours, la retirer de `cles` : connexions coupées aussitôt |
| Téléphone perdu | un autre administrateur, ou root sur place : `ruche mfa reinitialiser` |
| Toutes les clés perdues | root sur place ou console de l'hébergeur : déclarer une nouvelle clé |

La clé de secours se crée dès le départ et se garde hors du PC (clé USB rangée). Il n'y a **pas** de
récupération à distance avec les parts seules : ce serait une porte ouverte aux inconnus.

## 8. Port

**443, comme le cluster.** Rien de plus à ouvrir sur la box ou chez IONOS, et l'accès marche depuis
les réseaux qui ne laissent sortir que le 443. Un port réservé n'ajoute pas de protection : c'est la
clé qui protège. Il aide dans un seul cas, un 443 saturé ; ce sera un réglage, le même que celui du cluster.

Un port à part ne survivrait pas non plus à une panne de Ruche : c'est le même programme.

Une machine qui n'est pas joignable d'Internet s'administre depuis son réseau local, puis à travers
le VPS quand l'étape 3 du cluster existera. Le VPS transmet alors des octets qu'il ne peut pas lire.

## 9. Décisions à prendre

| # | Question | Proposé |
|---|---|---|
| 1 | Port | 443, port réservé en réglage |
| 2 | Second facteur | code du téléphone pour modifier (8 h), code neuf pour les actions graves |
| 3 | `unlock` à distance | oui, avec les 2 parts. Sans lui, SSH reste obligatoire après chaque redémarrage |
| 4 | Première installation | `--admin <clé publique>`, puis `init` depuis le PC |
| 5 | Clé perdue | deux clés par personne ; dernier recours, root sur place |

## 10. Étapes

Elles commencent quand l'étape 1 du cluster est fusionnée, car elles réutilisent son code
(`ruche-lien`, tri du 443 par protocole).

| Étape | Livre | Preuve |
|---|---|---|
| **1. Piloter** | clés de personnes, `--sur`, second facteur, `unlock` à distance, audit | clé inconnue, retirée ou de machine refusée ; intermédiaire actif refusé ; octets capturés illisibles ; retrait qui coupe un `logs -f` ; dsm01 redémarré puis déverrouillé du PC |
| **2. Installer** | `install --admin`, `init` à distance, robots | VM neuve menée jusqu'à un site en ligne sans jamais ouvrir SSH |
| **3. Mettre à jour** | mise à jour de Ruche depuis le PC | version non signée refusée ; retour à l'ancienne si la nouvelle ne démarre pas |

L'étape 3 demande d'abord de **signer les versions**, ce qui n'est pas fait aujourd'hui : sans cela,
un compte GitHub piraté pourrait installer ce qu'il veut. D'ici là, mettre Ruche à jour demande encore
SSH ou la console.

Conseil : ne fermer SSH à Internet qu'après avoir réussi un redémarrage et un `unlock` complets sans lui.

## 11. Vérifié dans le code, et à prouver

- L'API ne connaît l'appelant que par son compte Unix, relu à chaque requête : le retrait
  immédiat d'un droit existe déjà, il suffit d'y brancher la clé.
- Le 443 est ouvert avant `unlock` (lu dans `edge.rs`, à prouver par un essai à l'étape 1).
- La clé d'identité d'une machine est un fichier lisible par root seul. Sur un disque non chiffré
  comme celui de dsm01, voler le disque permet d'imiter la machine, comme avec SSH aujourd'hui.
