# Faire cohabiter deux versions de Ruche

Date : 2026-12-27. Statut : **validée par romeo le 2026-12-27**, codée à l'étape 2 du cluster.
Révisée le même jour avec ses deux demandes : une matrice de compatibilité (4.6) et un plan de mise
à jour progressive pour les correctifs de sécurité (4.7).
Complète la [conception du cluster](2026-12-27-ruche-cluster-design.md), avant la version qui
copiera l'état d'une machine à l'autre.

## 1. Le problème

Pour mettre à jour trois machines, on en met à jour une, puis une autre. Pendant ce temps, et
parfois pendant des semaines si le PC reste éteint, deux versions de Ruche tiennent la même copie
de l'état. Chacune lit ce que l'autre écrit.

Aujourd'hui, ce que l'ancienne ne connaît pas se perd **sans un mot** :

| Ce qui arrive à l'ancienne machine | Ce qu'elle fait aujourd'hui | Constaté par |
|---|---|---|
| Un service avec un réglage ajouté depuis | Elle l'accepte et oublie le réglage | essai : une porte avec un champ inconnu est appliquée |
| Un ordre signé d'un genre ajouté depuis | Elle l'écarte (« signature fausse ») et continue | lecture de `signe.rs` |

Dans les deux cas les machines n'ont plus le même état, et personne ne le sait. Si l'ancienne
devient maître, elle relance les services sans le réglage. Ce réglage peut être une limite ou une
règle de sécurité.

## 2. Ce qu'on veut

- Mettre à jour les machines **dans n'importe quel ordre**, sans couper le cluster.
- Ne **jamais** perdre un réglage en silence : au pire, un refus clair qui dit quelle machine
  mettre à jour.
- Pouvoir revenir à la version d'avant tant qu'aucune nouveauté n'a servi.
- Découvrir tout seul que deux copies diffèrent, quelle qu'en soit la cause.
- Installer un correctif de sécurité vite, une machine à la fois, en suivant un plan.
- Rien à régler.

Hors sujet : mettre à jour les machines automatiquement, et faire durer une vieille version sans
limite.

## 3. Approches

| | Comment | Pour | Contre |
|---|---|---|---|
| A | Exiger la même version partout ; une machine différente est mise de côté | Très simple | Pendant chaque mise à jour il n'y a plus de relève, et un PC éteint bloque |
| **B** | **Un niveau commun : on n'écrit que ce que la plus ancienne sait lire** | Mise à jour une par une ; le refus arrive avant l'écriture | Chaque nouveauté doit être numérotée, ce qu'un essai vérifie |
| C | L'ancienne garde de côté ce qu'elle ne comprend pas | Aucun refus | Elle applique un service sans le réglage qui lui échappe : c'est le défaut actuel, mais affiché |

**Conseillé : B.** C'est ce que font etcd et CockroachDB. A revient à perdre la relève au moment où
on en a le plus besoin.

## 4. Fonctionnement

### 4.1 Le niveau

Un **niveau** est un simple numéro : tout ce que l'état peut contenir à un moment donné. La
première version qui copie l'état est au niveau 1. Ajouter un champ, un genre d'ordre, ou changer
l'effet d'un ordre crée le niveau suivant. Une version qui ne touche pas à l'état garde le même.

- Chaque Ruche connaît les niveaux qu'il sait lire, par exemple « de 1 à 3 ». Il l'annonce au
  maître avec sa version, à chaque liaison. Le maître le retient dans l'état, donc aussi pour une
  machine éteinte.
- L'état porte le **niveau en service**. Le témoin compte comme les autres : il garde une copie.

### 4.2 Le niveau monte au premier usage

Le niveau ne monte ni à la mise à jour, ni après un délai : il monte **quand une nouveauté sert
pour la première fois**, si toutes les machines du registre savent la lire. Sinon, l'écriture est
refusée avant d'entrer dans l'état :

```
$ ruche apply web.toml
error[R1523]: `redemarrage` demande un Ruche plus récent sur ionos (0.5.0, éteinte)
  = aide: mettez ionos à jour, ou retirez-la avec `ruche node evict ionos` ; rien n'a été changé
```

Tant qu'aucune nouveauté n'a servi, revenir à la version précédente marche. Le niveau ne redescend
jamais. Après cela, un Ruche trop ancien refuse de démarrer sur cet état au lieu de l'abîmer. Les
conteneurs déjà lancés continuent. `ruche node` affiche la version de chaque machine, et celle qui
retient les autres.

Une machine seule suit la même règle, sans jamais rencontrer de refus.

### 4.3 L'inconnu est refusé

C'est le filet, si le niveau ne suffit pas (défaut de Ruche, version de développement) :

- Un champ ou un ordre inconnu rend le message illisible. Il est refusé **à la réception**, avant
  d'entrer dans le journal de la machine.
- Elle cesse alors de suivre, sans rien appliquer après le point qu'elle ne comprend pas. Elle ne
  peut pas devenir maître devant une machine qui a la suite. Ses services continuent.
- `ruche node` et `status` le disent : « ionos ne suit plus depuis 14:02 : version trop ancienne ».

### 4.4 Une empreinte pour comparer les copies

Toutes les dix minutes, si l'état a changé, le maître inscrit un ordre « contrôle ». Comme tous les
ordres s'appliquent dans le même ordre, chaque machine calcule l'empreinte (BLAKE3) de son état
**exactement au même point**, puis l'envoie au maître.

- **Copie différente** : la machine refait sa copie à partir du maître, et l'écart est inscrit dans
  le journal d'audit et montré par `status`. Si l'écart revient dans l'heure, elle s'arrête là et
  le signale au lieu de recommencer sans fin.
- **C'est le maître qui diffère des deux autres** : Ruche ne tranche pas seul. Il ne remplace
  aucune copie, le signale, et romeo choisit. Un écart entre le maître et le seul témoin est
  traité comme une copie différente : un témoin piraté ne doit pas pouvoir accuser le maître.

L'empreinte ne contient aucun secret : les secrets sont déjà chiffrés dans l'état. Elle repère une
panne ou un défaut, pas un pirate, qui répondrait ce qu'on attend. Contre lui, ce sont les ordres
signés qui protègent.

### 4.5 Les messages entre machines

Les messages de copie ont leur propre numéro, séparé du niveau. S'ils changent de forme, par
exemple avec une nouvelle version d'openraft, le nouveau Ruche parle encore l'ancienne forme aux
machines qui n'ont que celle-là.

### 4.6 La matrice de compatibilité (décidé par romeo)

Aucune règle fixe du genre « deux versions d'écart » : c'est un fichier du dépôt,
`compatibilite.toml`, qui dit quelles versions vont ensemble. Il est inclus dans chaque Ruche et
repris dans les notes de version.

```toml
[versions."0.6"]
niveaux = "1..3"              # ce qu'elle sait lire de l'état
messages = "1..2"             # formes de messages qu'elle parle
depuis = ["0.4", "0.5"]       # mises à jour directes essayées
```

| avec → | 0.4 | 0.5 | 0.6 |
|---|---|---|---|
| **0.4** | oui | oui | oui, sans les nouveautés |
| **0.5** | oui | oui | oui |
| **0.6** | oui, sans les nouveautés | oui | oui |

(Exemple : ces versions n'existent pas encore.)

- **La plus récente des deux décide** : elle seule peut connaître l'autre. Un « non » laisse la
  machine reliée mais sans copie, avec l'étape à suivre : « passez d'abord par la 0.5 ».
- **Chaque « oui » a été essayé** par la CI avec les vrais binaires publiés. Une case sans essai
  bloque la publication.
- **Un correctif (0.5.0 → 0.5.1) ne change jamais la matrice** : ni niveau, ni forme de message.
  Il se mélange donc toujours avec les autres versions de sa ligne.
- La v0.3.0 relie des machines sans copier l'état : une machine restée en 0.3.0 garde ce
  fonctionnement jusqu'à sa mise à jour.

### 4.7 Le correctif de sécurité : mise à jour progressive, avec un plan (décidé par romeo)

Un correctif de sécurité sort en version corrective, pour chaque ligne encore suivie. On l'installe
donc sans changer de version mineure, une machine à la fois, sans arrêter le cluster. Ruche prépare
le plan à partir de la matrice et de l'état des machines, et ne lance rien :

```
$ ruche node plan 0.5.1
Correctif de sécurité 0.5.1. Compatible avec toutes vos machines (0.5.0).

  1. ionos   témoin            aucun effet sur les services
  2. pc      2e de l'ordre     services gardés, sites coupés ~3 s puis `ruche unlock`
  3. dsm01   maître            pc devient maître, puis dsm01 reprend son rôle après 5 min

Entre deux machines, Ruche attend que la précédente soit reliée, à jour et de même empreinte.
Non faisable maintenant : pc est éteinte. Son tour viendra à son retour.
```

- **Ordre** : témoin, copies, puis maître en dernier. Le maître passe la main avant de s'arrêter.
- **Garde-fous** : jamais deux machines à la fois, ni une étape qui ferait perdre la majorité. Si
  une machine ne revient pas saine, le plan s'arrête là.
- **Suivi** : `ruche node` affiche l'avancement, par exemple « 0.5.1 : 2 machines sur 3, reste
  dsm01 ».
- **Fin** : si la faille touche les échanges entre machines, la matrice marque les anciennes
  versions « à refuser ». Ce refus commence quand toutes les machines sont passées. Une machine
  éteinte pendant ce temps est refusée à son retour jusqu'à sa mise à jour. romeo peut avancer ce
  refus sans l'attendre.
- **Faille qu'un correctif compatible ne peut pas fermer** : la version le dit, et le plan montre
  la coupure nécessaire au lieu de la cacher.

Le plan s'exécute d'abord **à la main**, une commande par machine. L'exécution par le maître vient
avec le pilotage à distance (étape 3) : elle demande des binaires signés, sinon un maître piraté
pourrait installer n'importe quoi partout.

## 5. Ce qui empêche de se tromper en codant

- **Un seul endroit.** Le niveau d'un champ est écrit à côté de sa description, là où `ruche
  explain` les lit. Un champ sans niveau fait échouer les essais.
- **Un champ neuf n'est écrit que s'il est utilisé.** Un service qui n'emploie aucune nouveauté
  s'écrit exactement comme avant, octet pour octet.
- **Un journal de référence par niveau** est gardé dans le dépôt, avec l'empreinte attendue. Chaque
  version doit le rejouer et trouver la même.
- **Un essai avec la vraie version publiée** : la CI télécharge le binaire précédent, monte un
  cluster mélangé, met à jour machine par machine dans les deux ordres, vérifie le refus d'une
  nouveauté, puis le retour en arrière.

## 6. Quand

**Dans la version qui apporte la copie de l'état (étape 2)**, car on ne pourra plus l'ajouter après
coup aux machines installées : le niveau et son contrôle au démarrage, l'annonce des versions, le
refus de l'inconnu, l'ordre de contrôle et l'empreinte, les journaux de référence, la matrice, et
`ruche node plan`.

**Avec la première nouveauté de niveau 2** : le message de refus de 4.2 essayé en vrai et l'essai
avec le binaire publié, qui a besoin d'une première version à comparer.

**Avec le premier correctif de sécurité qui en a besoin** : les anciennes versions « à refuser »
(4.7).

**Avec l'étape 3** : le plan exécuté par le maître, et la signature des binaires.

Coût estimé : quelques octets par machine dans l'état, et une empreinte toutes les dix minutes
au plus : 1 ms pour 200 portes et 1 Mio de données (mesuré le 2026-12-27).

## 7. Décisions

Prises par romeo le 2026-12-27 : la compatibilité dépend d'une **matrice** ; les correctifs de
sécurité passent par une **mise à jour progressive avec un plan**.

À valider : le reste de cette conception, en particulier

1. le niveau commun, qui refuse une nouveauté au lieu de la perdre (approche B) ;
2. sa montée au premier usage, qui laisse le retour en arrière possible ;
3. le plan lancé à la main d'abord, puis par le maître à l'étape 3.
