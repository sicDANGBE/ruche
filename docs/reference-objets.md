# Référence des objets `ruche/v1`

Tous les champs acceptés, leur valeur par défaut et leurs limites. La même aide est
dans le binaire, sans Internet et pour la version installée : `ruche explain` liste
les types, `ruche explain service.probe` détaille une section,
`ruche explain service --exemple` donne un fichier de départ. Pour une première
installation, lisez plutôt le [guide de démarrage](guide-demarrage.md) ;
pour reprendre des manifestes, [Passer de Kubernetes à Ruche](guide-depuis-kubernetes.md).

## Règles communes

```toml
api = "ruche/v1"
kind = "service"                      # le type d'objet
name = "web"
namespace = "maison/site"             # où il vit
```

- Un fichier TOML décrit **un seul objet**. Ces quatre champs sont obligatoires.
- Un champ inconnu est une erreur, avec sa ligne et une proposition. Contrôlez
  avant d'envoyer : `ruche apply -f dossier/ --dry-run`.
- Seul, `--dry-run` ne vérifie que les fichiers. Avec `--ensemble`, Ruche contrôle
  aussi ce qui dépend de lui : namespaces, parents, images, noms déjà pris.
- `ruche apply -f dossier/` envoie les fichiers `.toml` un par un, dans l'ordre
  alphabétique, sous-dossiers compris. Un objet ne peut alors citer que ce qui
  existe déjà : numérotez vos dossiers comme dans `examples/maison`.
- `ruche apply -f dossier/ --ensemble maison` envoie tout d'un coup, ou rien, et
  l'ordre ne compte plus. [Guide](guide-demarrage.md#envoyer-tout-un-dossier).

<!-- début : écritures (tiré de crates/ruche-config/src/schema.rs, ne pas modifier ici) -->

| Valeur | Écriture |
|---|---|
| nom | 1 à 32 caractères parmi `a-z`, `0-9` et `-`, sans tiret au début ni à la fin |
| namespace | `plateforme` (la racine), `equipe` ou `equipe/projet` ; pas de niveau en plus |
| CPU | `"2"` cœurs ou `"500m"` (millièmes) ; pas de virgule |
| taille | entre guillemets, un entier suivi de `Ki`, `Mi`, `Gi` ou `Ti` ; sans unité, des octets |
| durée | entre guillemets, un entier suivi de `ms`, `s`, `m` ou `h` |
| port | entier de 1 à 65535, sans guillemets |
| image | `registre/dépôt@sha256:…`. Une étiquette (`:latest`) est refusée. Écrivez `docker.io/library/nginx`, pas `nginx` : Ruche n'ajoute pas `library/`. |
| commande | liste de textes, le programme en premier, sans shell : ni `$VAR`, ni `\|`. N'y mettez pas de secret : elle se lit dans la configuration et dans la liste des processus. |
| texte ou secret | `"texte"`, avec les guillemets même pour un nombre, ou `{ secret = "nom" }` |

<!-- fin : écritures -->

<!-- début : objets (tiré de crates/ruche-config/src/schema.rs, ne pas modifier ici) -->

## `namespace`

Une équipe ou un projet, et ce qui y est permis.

- Vit dans : `plateforme` pour une équipe, l'équipe pour un projet
- Dans Kubernetes : Namespace

```toml
api = "ruche/v1"
kind = "namespace"
name = "maison"
namespace = "plateforme"
registres = ["docker.io", "ghcr.io"]
domaines = ["example.org"]
ports_tcp = 0

[images]
niveau = "durci"
```

Une équipe se crée dans `plateforme`, un projet dans son équipe. Un service va dans un projet ; dans l'équipe s'il doit servir à plusieurs projets (`export`).

Un projet hérite de son équipe. S'il écrit ses propres valeurs, il ne peut que restreindre : ni registre, ni domaine, ni port en plus, ni niveau moins strict.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `registres` | liste de textes | aucun | registres d'où les images peuvent venir. **Sans cette liste, aucune image n'entre.** |
| `domaines` | liste de textes | aucun | noms que les `porte` peuvent exposer. `example.org` couvre aussi ses sous-domaines ; `*.example.org` ne couvre qu'eux. |
| `ports_tcp` | entier | `0` | nombre de ports dédiés permis aux `porte` de type `tls`, 290 au plus |

### `[images]`

Exigence envers les images. Sans cette section, une équipe neuve est au niveau `durci`, et un projet suit son équipe.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `niveau` | choix | obligatoire | contrôle fait sur chaque image : [guide des images](guide-images.md). `"durci"` : refuse les images non conformes au profil Ruche. `"compat"` : accepte toute image épinglée d'un registre permis |

### `[trace]`

Copie des traces de débogage vers un stockage S3, pour ce namespace et ses projets : [guide de débogage](guide-debogage.md).

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `url` | texte | obligatoire | adresse du seau, `https://hôte/seau`, avec un préfixe si besoin |
| `region` | texte | obligatoire | région du stockage |
| `identifiant` | texte | obligatoire | identifiant de la clé d'accès |
| `secret` | nom | obligatoire | `secret` du même namespace qui contient la clé d'accès |
| `retention_jours` | entier | `365` | jours pendant lesquels rien ne peut être effacé, de 1 à 3650 |

### `[quota]`

Enveloppe de l'équipe et de tous ses projets. Au-delà, un envoi est refusé, ou les services ralentissent (`cpu`, `debit_disque`) ; Ruche n'arrête rien pour un quota, mais un service trop ralenti peut échouer à sa sonde et être relancé.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `cpu` | CPU | aucun | cœurs que ses services se partagent, sur chaque machine. Rien n'est refusé : au-delà, ils ralentissent. Quand la machine est pleine, chaque équipe reçoit selon ce nombre. |
| `memory` | taille | aucun | total de la mémoire déclarée, avec les copies, les conteneurs ajoutés et les tâches. Un service arrêté ne compte pas. |
| `disque` | taille | aucun | total des volumes : leur `size`, qui devient obligatoire, et ceux qu'un service supprimé a laissés. Un service arrêté compte. |
| `debit_disque` | taille | aucun | octets lus, et autant d'écrits, par seconde sur chaque machine. Au-delà, ses services attendent. Dans une équipe seulement. |
| `projets` | entier | aucun | nombre de projets de l'équipe, de 1 à 255. Dans une équipe seulement. |

## `service`

Une application : une image, en une ou plusieurs copies.

- Vit dans : un projet, ou une équipe pour servir à tous ses projets
- Dans Kubernetes : Deployment, StatefulSet, Service

```toml
api = "ruche/v1"
kind = "service"
name = "app"
namespace = "maison/site"
ports = [8080]
tmpfs = ["/var/cache/app", { path = "/tmp", size = "128Mi" }]

[image]
ref = "docker.io/organisation/app@sha256:0000000000000000000000000000000000000000000000000000000000000000"

[resources]
cpu = "500m"
memory = "256Mi"

[probe]
http = "/healthz"
port = 8080

[env]
DB_HOST = "postgres"
DB_PASSWORD_FILE = "/run/secrets/db"

[secrets]
db-password = "/run/secrets/db"

[volumes.data]
path = "/var/lib/app"
size = "5Gi"

[sauvegarde]
vers = ["coffre"]
dossiers = ["data"]
```

Les services d'un même projet se joignent par leur nom. Pour être visible de l'extérieur, il faut une `porte` ; pour joindre Internet, un `envol`.

La racine du conteneur est en **lecture seule**. L'application n'écrit que dans ses volumes, ses `tmpfs`, `/tmp` et `/run`.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `node` | nom | aucun | machine du cluster où tourne le service, parmi celles que montre `ruche node`. Sans lui, Ruche choisit celle qui a le plus de place, et en change si elle ne répond plus. Un service avec des volumes, une section `[sauvegarde]` ou `type = "stateful"`, lui, va sur le maître choisi et n'en bouge jamais seul : [guide du cluster](guide-cluster.md). |
| `ailleurs` | `true` ou `false` | `false` | avec `node` : le service peut tourner sur une autre machine quand la sienne ne répond plus, ou n'a pas la place quand il est déclaré ; il y revient ensuite. Refusé avec des volumes, `[sauvegarde]` ou `type = "stateful"`. |
| `copies` | entier | `1` | instances en marche ensemble, de 1 à 20. Les visites se partagent entre elles, et une mise à jour les remplace une par une. À laisser à 1 pour une application qui garde des sessions en mémoire ou lance ses propres tâches ; toujours 1 avec un volume. |
| `ports` | liste de ports | aucun | ports où l'application écoute. Une `porte` ne peut viser qu'un port de cette liste, et un service d'une autre machine ou d'un autre projet n'en joint pas d'autre. |
| `type` | choix | aucun | le service a-t-il des données à garder ? Sans ce champ, un service avec un volume à garder est `stateful`, les autres `stateless`. `"stateless"` : rien à garder ; refusé avec un volume qui n'est pas `ephemere`, ou avec `[sauvegarde]`. `"stateful"` : des données à garder |
| `command` | commande | aucun | programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image. Son `CMD` est alors ignoré, comme dans Kubernetes. Sans lui, l'image décide. Le changer relance l'instance. |
| `args` | commande | aucun | remplace le `CMD` de l'image. Sans lui, l'image décide. Le changer relance l'instance. |
| `export` | `true` ou `false` | `false` | service placé dans une équipe : le rend joignable depuis ses projets, sous le nom `<service>.<equipe>.ruche.internal` |
| `trace` | choix | `"refuse"` | traçage de l'instance réelle : [guide de débogage](guide-debogage.md). `"refuse"` : personne ne peut tracer ce service. `"autorise"` : permet `ruche debug --tracer`, avec le droit `debug-tracer` |
| `env_de` | liste de noms | aucun | objets `config` du même namespace dont les `[valeurs]` deviennent des variables. Si deux donnent la même, la dernière l'emporte ; `[env]` l'emporte sur toutes. |
| `tmpfs` | liste de dossiers | aucun | dossiers en mémoire où l'application peut écrire. Ce qui y est écrit compte dans `memory` et disparaît avec l'instance. |
| `tmpfs.path` | texte | obligatoire | chemin absolu dans le conteneur. Écrit seul, sans `size`, il n'a pas besoin des accolades. |
| `tmpfs.size` | taille | `"64Mi"` | taille maximale, au plus la mémoire du service |

### `[image]`

L'image à lancer. Une image corrigée par `ruche harden` s'appelle `local/<nom>@sha256:…`. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `ref` | image | obligatoire | image et son empreinte, d'un des `registres` du namespace |
| `exceptions` | liste de textes | aucun | défauts d'image acceptés, un par un. Règles et codes : [guide des images](guide-images.md) |

### `[resources]`

Ce que l'application peut consommer. Ce sont des plafonds, pas des réservations. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `cpu` | CPU | obligatoire | temps de processeur au plus |
| `memory` | taille | obligatoire | mémoire au plus. Une application qui la dépasse est arrêtée puis relancée. |

### `[probe]`

Comment savoir si l'application répond. Tant que la sonde échoue, la `porte` n'envoie personne vers le service. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `http` | texte | un seul parmi `http`, `tcp` et `exec` | page qui doit répondre un code 200 à 399. Ruche l'appelle en HTTP/1.0 avec `Host: <adresse>:<port>` : une application qui filtre les noms d'hôte doit l'accepter. |
| `tcp` | `true` ou `false` | un seul parmi `http`, `tcp` et `exec` | la connexion au port doit s'ouvrir |
| `exec` | commande | un seul parmi `http`, `tcp` et `exec` | commande lancée dans l'instance, qui doit sortir avec le code 0 |
| `port` | port | obligatoire avec `http` et `tcp` | port interrogé |
| `interval` | durée | `"10s"` | entre deux essais |
| `timeout` | durée | `"2s"` | attente d'une réponse |
| `failures` | entier | `3` | échecs de suite avant de ne plus envoyer personne à l'instance, 100 au plus |
| `relance_apres` | durée | `"5m"` | temps sans réponse, une fois les visiteurs écartés, avant de relancer l'instance. `"0s"` : tout de suite. |
| `start_period` | durée | `"60s"` | temps laissé au démarrage. Allongez-le pour une base qui s'initialise. Sans effet avec `[demarrage]`. |

Écrivez `http`, `tcp` ou `exec`, un seul des trois.

Une commande `exec` a les droits, les limites et les fichiers de l'application, secrets compris, et les textes de `[env]`. Elle ne reçoit pas les secrets placés dans `[env]`. Au bout de `timeout`, elle est tuée et compte comme un échec. Si elle ne peut pas être lancée, `ruche logs` dit pourquoi.

Une instance qui ne répond plus n'est pas relancée aussitôt : Ruche ne lui envoie plus personne, et les visiteurs reviennent dès qu'elle répond. Une base en panne deux minutes ne fait donc relancer aucun de ses clients.

### `[demarrage]`

Comment savoir si l'application est prête, au lancement. Essayée chaque seconde, elle laisse ensuite la place à `[probe]`. Sans cette section, `[probe]` sert aussi au démarrage.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `http` | texte | un seul parmi `http`, `tcp` et `exec` | page qui doit répondre un code 200 à 399. Ruche l'appelle en HTTP/1.0 avec `Host: <adresse>:<port>` : une application qui filtre les noms d'hôte doit l'accepter. |
| `tcp` | `true` ou `false` | un seul parmi `http`, `tcp` et `exec` | la connexion au port doit s'ouvrir |
| `exec` | commande | un seul parmi `http`, `tcp` et `exec` | commande lancée dans l'instance, qui doit sortir avec le code 0 |
| `port` | port | obligatoire avec `http` et `tcp` | port interrogé |
| `timeout` | durée | `"2s"` | attente d'une réponse |
| `max` | durée | `"60s"` | temps laissé au démarrage. Au-delà, l'ancienne version reprend ; s'il n'y en a pas, l'instance est relancée. |

Utile quand démarrer prend plus de temps que répondre, ou se vérifie autrement : fin d'une migration, cache rempli.

### `[env]`

Variables d'environnement de l'application.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<NOM>` | texte ou secret | aucun | valeur de la variable `NOM`. `NOM = { secret = "db-password" }` y place un secret, avec un avertissement, car l'environnement d'un processus se lit plus facilement qu'un fichier. |

### `[secrets]`

Secrets remis à l'application sous forme de fichiers. C'est la voie conseillée, avec les variables en `_FILE` que beaucoup d'images acceptent.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | fichier où l'application lit ce `secret` du même namespace, directement dans `/run/secrets/` |

### `[configs]`

Fichiers de réglages, pris dans des objets `config` du même namespace.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | dossier où poser les fichiers de cette `config`, hors des volumes, des `tmpfs` et de `/tmp`, `/run`, `/dev`, `/proc`, `/sys` |

Les fichiers s'ajoutent à ceux que l'image a déjà dans ce dossier, et remplacent ceux du même nom. L'application les lit sans pouvoir les modifier.

Changer une `config` remplace l'instance, comme changer le service. Si la nouvelle échoue à sa sonde, l'ancienne version revient, avec ses anciens réglages.

### `[volumes.<nom>]`

Dossiers dont le contenu est gardé.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `path` | texte | obligatoire | dossier dans le conteneur, en chemin absolu |
| `size` | taille | aucun | taille maximale, au moins `1Mi`. Sans elle, le volume peut remplir tout l'espace de Ruche. |
| `ephemere` | `true` ou `false` | `false` | espace de travail, dont le contenu peut se perdre : il n'est jamais copié |

Un volume appartient à son service, il ne se partage pas. Il est chiffré et reste sur le disque quand le service est supprimé.

Au-delà de `size`, l'écriture échoue dans l'application (« Disk quota exceeded »), et les autres services gardent leur place. Donnez de la marge à une base de données : PostgreSQL s'arrête quand il ne peut plus écrire. `ruche status` prévient dès 90 %.

Changer `size` relance l'instance. `size` limite aussi le nombre de fichiers et de dossiers : un par tranche de 16 Kio, 1024 au moins.

Un volume qui dépasse déjà la taille demandée reste **sans plafond**, pour ne pas bloquer l'application. `ruche status` le signale : augmentez `size`, ou libérez de la place puis lancez `ruche restart`.

Il faut un disque avec quotas. Sinon `ruche status` affiche « taille non imposée » : [les activer](guide-installation.md#limiter-la-taille-des-volumes).

### `[sauvegarde]`

Ce que Ruche copie de ce service, et sur quels disques.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `vers` | liste de textes | obligatoire | noms des `disque` qui reçoivent une copie : de cette machine, d'une autre machine du cluster (`sudo ruche disque accepter <nom>` y est alors à lancer une fois), S3 ou NFS. Deux valent mieux, dont un ailleurs. |
| `export` | commande | aucun | commande lancée dans l'instance ; ce qu'elle écrit sur sa sortie est la copie |
| `dossiers` | liste de textes | aucun | seuls dossiers à copier, rendus dans cet ordre : le nom d'un volume gardé, puis un chemin |
| `exclure` | liste de textes | aucun | dossiers à laisser de côté, écrits de même |
| `arret` | `true` ou `false` | `false` | arrête le service pendant la copie, puis le relance |
| `demarrer_apres` | liste de textes | aucun | dossiers qui suffisent au service pour repartir, écrits de même : `ruche restaurer` le relance dès qu'ils sont là, et le reste arrive ensuite. Un seul s'écrit aussi sans crochets |
| `heure` | texte | avec `fuseau` ; jamais avec `toutes_les` | heure de la copie automatique, de `"00:00"` à `"23:59"`, dans le fuseau `fuseau`. Dans un cluster, chaque machine y ajoute un décalage qui ne change pas, 10 minutes au plus |
| `fuseau` | texte | obligatoire avec `heure` | fuseau horaire de `heure`, par son nom IANA |
| `jours` | liste de textes | aucun | jours de copie, de `"lundi"` à `"dimanche"`, avec `heure`. Sans lui, tous les jours |
| `toutes_les` | durée | aucun | à la place de `heure` : intervalle entre deux copies, de `"1m"` à `"168h"`, compté depuis minuit UTC |

Seul un administrateur de la plateforme ajoute, change ou retire cette section. Les autres renvoient le service avec la section telle quelle.

Sans `export`, il faut au moins un volume gardé. Sans `export` ni `dossiers`, tous les volumes gardés sont copiés, pendant que le service tourne. Une base de données demande `export`, ou `arret = true` : ses fichiers copiés en marche sont inutilisables.

`export` ne va ni avec `dossiers`, ni avec `exclure`, ni avec `arret = true`, ni avec `demarrer_apres`.

`demarrer_apres` est pour une application qui supporte des fichiers absents, comme des vidéos ; jamais pour une base de données. Ses dossiers doivent être copiés : dans `dossiers` s'il est écrit, et hors d'`exclure`. [Ce qui se passe pendant ce temps](guide-sauvegarde.md#repartir-avant-la-fin).

### `[containers.<nom>]`

Conteneurs ajoutés à côté du principal, 5 au plus. Ils tournent sur la même machine, et chacun joint les autres par `localhost`. Ils servent à ce qui ne vit pas séparément : un cache local, un envoi de journaux. Une application et sa base restent deux services.

Les conteneurs ajoutés démarrent avant le principal et s'arrêtent après lui. L'un d'eux tombe : il est relancé seul. Le changer remplace l'instance entière.

Chacun garde son image, ses limites, sa racine en lecture seule et ses secrets. Il ne voit un volume du service que s'il le demande. Leur mémoire s'ajoute à celle du service.

Les `porte`, les sondes et `ruche debug` ne s'adressent qu'au conteneur principal. `ruche logs` les montre tous.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `image` | image | obligatoire | image et son empreinte, soumise aux mêmes contrôles que celle du service |
| `exceptions` | liste de textes | aucun | manques acceptés de cette image, comme dans `[image]` |
| `cpu` | CPU | obligatoire | temps de processeur au plus |
| `memory` | taille | obligatoire | mémoire au plus. S'il la dépasse, lui seul est arrêté, puis relancé. |
| `probe_tcp` | port | aucun | port qui répond quand il est prêt : le principal l'attend pour démarrer. Sans lui, le principal part dès que ce conteneur tourne. |
| `command` | commande | aucun | programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image |
| `args` | commande | aucun | remplace le `CMD` de l'image |
| `tmpfs` | liste de textes | aucun | dossiers en mémoire où il peut écrire, 64 Mio au plus chacun |

### `[containers.<nom>.env]`

Ses variables d'environnement. Celles du principal ne lui sont pas données.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<NOM>` | texte ou secret | aucun | valeur de la variable `NOM`. `NOM = { secret = "db-password" }` y place un secret, avec un avertissement, car l'environnement d'un processus se lit plus facilement qu'un fichier. |

### `[containers.<nom>.secrets]`

Ses secrets, en fichiers.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | fichier où l'application lit ce `secret` du même namespace, directement dans `/run/secrets/` |

### `[containers.<nom>.volumes]`

Volumes du service qu'il voit aussi.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | chemin où il voit ce volume, déclaré par `[volumes.<nom>]` |

### `[containers.<nom>.configs]`

Ses fichiers de réglages, pris dans des objets `config`.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | dossier où poser les fichiers de cette `config`, hors des volumes, des `tmpfs` et de `/tmp`, `/run`, `/dev`, `/proc`, `/sys` |

### `[load]`

La commande qui reçoit, sur son entrée standard, ce qu'envoie `ruche load <service>`.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `command` | commande | obligatoire | programme et arguments |

Elle est lancée dans l'instance prête, comme une sonde `exec`. Elle est écrite ici, et non choisie à l'envoi : personne ne peut lancer autre chose dans le service. Ajouter ou changer `[load]` ne relance pas l'instance. Exemple complet : [recharger une base](guide-depuis-kubernetes.md#recharger-une-base).

`ruche load` demande le droit de modifier le service. L'audit garde qui, quand, la commande, la taille et l'empreinte SHA-256 de l'envoi, jamais son contenu. Ruche n'en garde aucune copie. Une interruption tue la commande.

## `porte`

L'entrée depuis l'extérieur : un nom, vers un service.

- Vit dans : le projet du service
- Dans Kubernetes : Ingress, IngressRoute

```toml
api = "ruche/v1"
kind = "porte"
name = "app"
namespace = "maison/site"

[ecoute]
hote = "app.example.org"

[vers]
service = "app"
port = 8080
```

### `[ecoute]`

Ce que voit l'extérieur : le nom, et le protocole. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `type` | choix | `"https"` | protocole exposé. `"https"` : site web, sur le port 443. `"tls"` : autre protocole, sur un port dédié |
| `hote` | texte | obligatoire | nom exact, couvert par les `domaines` du namespace |
| `chemin` | texte | `"/"` | avec `https` : début du chemin servi par cette `porte` |
| `http` | choix | `"refuse"` | avec `https` : que faire des visiteurs du port 80. `"refuse"` : le port 80 reste fermé. `"redirection"` : renvoie vers HTTPS. `"clair"` : sert sans chiffrer, refusé tant que `hsts` est actif |
| `sources` | liste de textes | aucun | avec `tls` : adresses admises. Obligatoire sauf si la `policy` en fixe. |
| `certificat_client` | choix | `"facultatif"` | avec `tls` : certificat demandé au client. `"facultatif"` : le client n'a pas à en présenter. `"requis"` : refuse un client sans certificat |

Le certificat vient de Let's Encrypt : le nom doit pointer vers le serveur et le port 443 être joignable d'Internet. Sans certificat, la `porte` ne répond pas.

Une `porte` `tls` reçoit un port entre 30010 et 30299, pris sur `ports_tcp`. `ruche logs` dit lequel. Ruche l'ouvre dans son propre pare-feu et coupe aussitôt les adresses non admises ; ouvrez-le aussi dans celui de la machine (`ufw`…), de la box ou de l'hébergeur.

### `[vers]`

Le service qui répond, **du même projet** et déjà envoyé. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `service` | nom | obligatoire | nom du service |
| `port` | port | obligatoire | un des `ports` de ce service |

## `envol`

La sortie vers Internet : les noms qu'un namespace peut joindre.

- Vit dans : une équipe, et le projet qui sort
- Dans Kubernetes : NetworkPolicy

```toml
api = "ruche/v1"
kind = "envol"
name = "api"
namespace = "maison"

[vers]
domaines = ["api.example.com", "*.example.net"]
ports = [443]
```

Sans `envol`, un service ne joint aucun nom extérieur. Une sortie de projet doit aussi être permise par un `envol` de son équipe : il en faut donc deux, comme dans `examples/maison/3-envols`.

L'application sort par le proxy de Ruche, dont elle reçoit l'adresse dans `HTTPS_PROXY`. Si elle ignore cette variable, elle ne sort pas : voir [Joindre Internet](guide-depuis-kubernetes.md#joindre-internet).

### `[vers]`

Les destinations permises. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `domaines` | liste de textes | obligatoire | noms permis. `api.example.com` ne couvre que ce nom ; `*.example.net` ses sous-domaines. |
| `ports` | liste de ports | `[443]` | ports permis |

## `secret`

Un mot de passe ou une clé, gardé chiffré.

- Vit dans : le namespace des services qui l'utilisent
- Dans Kubernetes : Secret

```toml
api = "ruche/v1"
kind = "secret"
name = "db-password"
namespace = "maison/site"
generer = 32
```

Pour imposer une valeur existante sans l'écrire dans un fichier : `ruche secret set`, voir [Reprendre un secret](guide-depuis-kubernetes.md#reprendre-un-secret).

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `generer` | entier | `generer` ou `valeur`, pas les deux | longueur d'une valeur tirée au hasard, 4096 au plus. Réappliquer le fichier ne la change pas. |
| `valeur` | texte | `generer` ou `valeur`, pas les deux | valeur en clair. Déconseillé : elle reste dans votre fichier. |
| `usage` | choix | `"service"` | à qui le secret est destiné. `"service"` : aux services du namespace. `"debug"` : aux sessions de débogage seulement |
| `remplace` | nom | aucun | avec `usage = "debug"` : le secret du service que celui-ci remplace |

## `policy`

Les règles du serveur, valables pour tous.

- Vit dans : `plateforme` seulement

```toml
api = "ruche/v1"
kind = "policy"
name = "serveur"
namespace = "plateforme"
tls_min = "1.2"
hsts = true
limite_par_ip = 100
```

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `tls_min` | choix | `"1.2"` | version de TLS la plus ancienne acceptée. `"1.2"` : convient à presque tous les clients. `"1.3"` : refuse les clients anciens |
| `hsts` | `true` ou `false` | `true` | dit aux navigateurs de n'utiliser que HTTPS |
| `limite_par_ip` | entier | `100` | requêtes par seconde et par adresse ; `0` retire la limite |
| `sources_tcp` | liste de textes | aucun | adresses admises par les `porte` `tls` qui n'ont pas de `sources` |

### `[debug]`

Images et dépôts réservés au débogage, permis dans tous les namespaces : [guide de débogage](guide-debogage.md).

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `outils` | image | aucun | image d'outils de `ruche debug` |
| `outils_trace` | image | aucun | image d'outils du traçage |
| `depots` | liste de textes | aucun | noms des dépôts de paquets qu'une session peut joindre |

## `personne`

Un compte de la machine, ou quelqu'un qui administre à distance avec sa clé.

- Vit dans : `plateforme` seulement
- Dans Kubernetes : User

```toml
api = "ruche/v1"
kind = "personne"
name = "alice"
namespace = "plateforme"
uid = 1001
```

Sans objet `droit`, une personne ne peut rien faire. Suite : [Donner accès à d'autres personnes](guide-demarrage.md#6-donner-accès-à-dautres-personnes), [Administrer sans SSH](guide-acces-distant.md).

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `uid` | entier | obligatoire sans `cles` | numéro du compte Linux (`id -u alice`), unique sur sa machine, différent de 0 |
| `node` | nom | aucun | machine du cluster où est ce compte. Sans lui : celle qui a créé le cluster. |
| `cles` | liste de textes | obligatoire sans `uid` | clés publiques données par `ruche cle` sur ses postes, 8 au plus, pour administrer à distance ; une clé n'appartient qu'à une personne |
| `robot` | `true` ou `false` | `false` | programme qui déploie seul (GitOps) : aucun code du téléphone, mais une clé sans `uid`, et le seul droit `membre` |

## `droit`

Ce qu'une personne peut faire dans un namespace.

- Vit dans : le namespace concerné ; vaut aussi pour ses projets
- Dans Kubernetes : Role, RoleBinding

```toml
api = "ruche/v1"
kind = "droit"
name = "alice-site"
namespace = "maison/site"
personne = "alice"
droits = ["membre", "debug"]
```

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `personne` | nom | obligatoire | nom de la `personne` |
| `droits` | liste de choix | obligatoire | ce que cette personne peut faire dans ce namespace et ses projets. `"membre"` : gérer services, portes, envols, secrets et configs ; jamais sur `plateforme`. `"admin"` : gérer aussi les droits ; seulement sur une équipe ou `plateforme`. `"debug"` : ouvrir un conteneur de débogage. `"debug-tracer"` : tracer l'instance réelle, avec un second facteur |

## `config`

Des réglages, en fichiers ou en variables, remis à des services.

- Vit dans : le namespace des services qui l'utilisent
- Dans Kubernetes : ConfigMap

```toml
api = "ruche/v1"
kind = "config"
name = "reglages"
namespace = "maison/site"

[fichiers]
"app.conf" = """
port = 8080
langue = fr
"""

[valeurs]
LANGUE = "fr"
```

Une `config` n'est **pas chiffrée**, et tout membre du namespace peut la lire. Un fichier qui contient un mot de passe est un `secret`, remis par `[secrets]`.

Un service la reçoit par `[configs]` (fichiers) ou `env_de` (variables). La changer remplace ses instances. Tant qu'un service s'en sert, elle ne se supprime pas.

`[fichiers]`, `[valeurs]` ou les deux. 256 Kio au plus, en texte UTF-8.

### `[fichiers]`

Fichiers à donner aux services, par `[configs]`.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | contenu du fichier de ce nom, en texte. `{ depuis = "app.conf" }` le lit à côté de ce fichier TOML, ou dans un sous-dossier, au moment de `ruche apply`. |

### `[valeurs]`

Variables à donner aux services, par `env_de`.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<NOM>` | texte | aucun | valeur de la variable de ce nom, entre guillemets même pour un nombre |

## `tache`

Un programme lancé à heure dite, qui finit.

- Vit dans : un projet, ou une équipe
- Dans Kubernetes : CronJob, Job

```toml
api = "ruche/v1"
kind = "tache"
name = "nettoyage"
namespace = "maison/site"
command = ["/app/nettoyer", "--vieux"]

[horaire]
heure = "03:00"
jours = ["lundi", "jeudi"]
fuseau = "Europe/Paris"
rattrapage = "2h"
duree_max = "30m"

[image]
ref = "docker.io/organisation/app@sha256:0000000000000000000000000000000000000000000000000000000000000000"

[resources]
cpu = "500m"
memory = "256Mi"
```

Elle s'écrit comme un `service`, sans port ni sonde : personne ne la joint. Elle joint les services du projet par leur nom, et Internet par un `envol`.

Une seule machine la lance, jamais deux fois en même temps. Elle a réussi si son programme sort avec le code 0. Un échec ne la relance pas : elle repart à l'heure suivante, ou tout de suite par `ruche tache lancer <nom>`.

`ruche status` montre le prochain départ et le dernier résultat, `ruche tache <nom>` les 10 derniers, `ruche logs <nom>` ce qu'elle a écrit la dernière fois. `ruche stop <nom>` la suspend.

Une tâche et un service du même namespace ne portent pas le même nom.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `node` | nom | aucun | machine du cluster qui lance la tâche. Elle seule la lance. Sans lui, une nouvelle tâche va sur le maître choisi et y reste : [guide du cluster](guide-cluster.md). |
| `command` | commande | aucun | programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image. Son `CMD` est alors ignoré. |
| `args` | commande | aucun | remplace le `CMD` de l'image. Sans lui, l'image décide. |
| `env_de` | liste de noms | aucun | objets `config` du même namespace dont les `[valeurs]` deviennent des variables. Si deux donnent la même, la dernière l'emporte ; `[env]` l'emporte sur toutes. |
| `tmpfs` | liste de dossiers | aucun | dossiers en mémoire où le programme peut écrire. Ce qui y est écrit compte dans `memory` et disparaît à la fin. |
| `tmpfs.path` | texte | obligatoire | chemin absolu dans le conteneur. Écrit seul, sans `size`, il n'a pas besoin des accolades. |
| `tmpfs.size` | taille | `"64Mi"` | taille maximale, au plus la mémoire du service |

### `[horaire]`

Quand lancer la tâche : à une heure dite (`heure`), ou à intervalle régulier (`toutes_les`). Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `heure` | texte | un seul parmi `heure` et `toutes_les` | heure de départ, de `"00:00"` à `"23:59"`, dans le fuseau `fuseau` |
| `fuseau` | texte | obligatoire avec `heure` | fuseau horaire de `heure`, par son nom IANA. `"UTC"` ignore les changements d'heure. |
| `jours` | liste de choix | aucun | jours de départ, avec `heure`. Sans lui, tous les jours. `"lundi"`, `"mardi"`, `"mercredi"`, `"jeudi"`, `"vendredi"`, `"samedi"`, `"dimanche"` |
| `toutes_les` | durée | un seul parmi `heure` et `toutes_les` | intervalle, de `"1m"` à `"168h"`. Il se compte depuis minuit UTC, pas depuis la déclaration : `"15m"` part à :00, :15, :30 et :45. |
| `rattrapage` | durée | `"0s"` | retard admis si la machine était éteinte, ou Ruche verrouillé, à l'heure dite. Au retour, la tâche part une seule fois, même si plusieurs passages ont manqué. Une minute de retard est toujours admise. |
| `duree_max` | durée | `"1h"` | temps au plus d'une exécution. Au-delà, elle est arrêtée. |

Changement d'heure : la tâche part une fois, et une seule, chaque jour dit. Une heure qui n'existe pas ce jour-là (02:30 au printemps) devient l'heure suivante ; une heure qui existe deux fois compte la première fois.

Si la précédente tourne encore, le passage est sauté. `ruche status` montre les passages sautés et manqués.

Changer l'horaire ne lance rien pour les heures déjà passées.

### `[image]`

L'image à lancer. Une image corrigée par `ruche harden` s'appelle `local/<nom>@sha256:…`. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `ref` | image | obligatoire | image et son empreinte, d'un des `registres` du namespace |
| `exceptions` | liste de textes | aucun | défauts d'image acceptés, un par un. Règles et codes : [guide des images](guide-images.md) |

### `[resources]`

Ce que le programme peut consommer. Ce sont des plafonds, pas des réservations. Obligatoire.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `cpu` | CPU | obligatoire | temps de processeur au plus |
| `memory` | taille | obligatoire | mémoire au plus. Une application qui la dépasse est arrêtée puis relancée. |

### `[env]`

Variables d'environnement du programme.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<NOM>` | texte ou secret | aucun | valeur de la variable `NOM`. `NOM = { secret = "db-password" }` y place un secret, avec un avertissement, car l'environnement d'un processus se lit plus facilement qu'un fichier. |

### `[secrets]`

Secrets remis au programme sous forme de fichiers.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | fichier où l'application lit ce `secret` du même namespace, directement dans `/run/secrets/` |

### `[configs]`

Fichiers de réglages, pris dans des objets `config` du même namespace.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `<nom>` | texte | aucun | dossier où poser les fichiers de cette `config`, hors des volumes, des `tmpfs` et de `/tmp`, `/run`, `/dev`, `/proc`, `/sys` |

### `[volumes.<nom>]`

Dossiers dont le contenu est gardé d'une exécution à l'autre.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `path` | texte | obligatoire | dossier dans le conteneur, en chemin absolu |
| `size` | taille | aucun | taille maximale, au moins `1Mi`. Sans elle, le volume peut remplir tout l'espace de Ruche. |

Un volume appartient à sa tâche. Elle n'accède pas à ceux d'un service : elle le joint par son nom, comme une autre application.

Il n'est pas dans les copies de `ruche sauvegarde`, qui ne prennent que les services.

## `disque`

Un endroit où Ruche range les copies des services.

- Vit dans : `plateforme` seulement

```toml
api = "ruche/v1"
kind = "disque"
name = "coffre"
namespace = "plateforme"
type = "vm"
machine = "dsm01"
dossier = "/mnt/disque2"
usage = "sauvegarde"
heure = "03:00"
fuseau = "Europe/Paris"
```

Un service le nomme dans `[sauvegarde]` : `ruche explain service.sauvegarde`. Tant qu'un service le nomme, il ne se supprime pas.

Un disque de la même machine ne protège pas de la perte de cette machine.

Avec `heure` et `fuseau`, ou `toutes_les`, Ruche y copie de lui-même son état et les services qui y vont. Un service qui a son propre horaire dans `[sauvegarde]` suit le sien. Sans aucun horaire, rien ne part seul : `ruche sauvegarde lancer`.

Un `s3` se joint de chaque machine. La clé d'accès va dans un `secret` de `plateforme`, `identifiant:clé`. Le seau garde ses anciennes versions, et la clé ne peut pas les effacer : `ruche disque` signale l'inverse. [Droits à donner](reference-sauvegarde.md#dans-un-stockage-s3).

Un `nfs` se joint aussi de chaque machine. Il ne reçoit que des données chiffrées, mais n'a pas d'effacement différé : un pirate qui tient la machine peut y détruire les copies.

Le nom `interne` est pris : c'est le disque de Ruche dans `ruche disque`.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `type` | choix | obligatoire | sorte de disque. `"vm"` : un dossier d'une machine. `"s3"` : un seau d'un stockage compatible S3, que chaque machine joint elle-même. `"nfs"` : un export d'un serveur NFS 4.2 ou 4.1, que Ruche monte lui-même, le temps de copier |
| `machine` | nom | obligatoire avec `type = "vm"` | machine où se trouve ce dossier |
| `dossier` | texte | obligatoire avec `type = "vm"` | chemin absolu du dossier, hors de `/var/lib/ruche` |
| `adresse` | texte | obligatoire avec `type = "s3"` | adresse du stockage, `https://hôte` ou `https://hôte:port`. `http://` demande `reseau_local = true` |
| `region` | texte | obligatoire avec `type = "s3"` | région du seau ; pour MinIO, `"us-east-1"` sauf réglage |
| `seau` | texte | obligatoire avec `type = "s3"` | nom du seau (`bucket`), déjà créé, avec ses versions gardées |
| `prefixe` | texte | aucun | avec `type = "s3"` : dossier dans le seau ; sans lui, sa racine |
| `secret` | nom | obligatoire avec `type = "s3"` | `secret` de `plateforme` qui contient la clé d'accès, sur une ligne : `identifiant:clé` |
| `reseau_local` | `true` ou `false` | `false` | avec `type = "s3"` : accepte que l'adresse soit celle d'une machine du réseau local, comme un MinIO à la maison. Sans lui, une adresse privée est refusée |
| `serveur` | texte | obligatoire avec `type = "nfs"` | nom ou adresse du serveur NFS |
| `export` | texte | obligatoire avec `type = "nfs"` | chemin absolu que ce serveur exporte ; ne le montez pas vous-même |
| `usage` | choix | obligatoire | à quoi sert ce disque. `"sauvegarde"` : il reçoit des copies |
| `defaut` | `true` ou `false` | `false` | reçoit les copies des services `stateful` qui n'ont pas de `[sauvegarde]` ; un seul par machine, et un `s3` ou un `nfs` vaut pour toutes |
| `heure` | texte | avec `fuseau` ; jamais avec `toutes_les` | heure de la copie automatique, de `"00:00"` à `"23:59"`, dans le fuseau `fuseau`. Dans un cluster, chaque machine y ajoute un décalage qui ne change pas, 10 minutes au plus |
| `fuseau` | texte | obligatoire avec `heure` | fuseau horaire de `heure`, par son nom IANA |
| `jours` | liste de textes | aucun | jours de copie, de `"lundi"` à `"dimanche"`, avec `heure`. Sans lui, tous les jours |
| `toutes_les` | durée | aucun | à la place de `heure` : intervalle entre deux copies, de `"1m"` à `"168h"`, compté depuis minuit UTC |
| `debit_max` | taille | aucun | avec `type = "vm"` : octets par seconde, au plus, que chaque autre machine du cluster envoie sur ce disque, `"64Ki"` au moins ; sans lui, la moitié de ce que le lien sait porter ; les copies de cette machine et les restaurations ne sont pas bridées |
| `part_max` | entier | aucun | avec `type = "vm"` : part du disque que chaque autre machine du cluster peut occuper, corbeille comprise, de 1 à 95 centièmes ; sans elle, 50 |

## `depot`

Un dépôt Git que Ruche lit et applique tout seul.

- Vit dans : `plateforme` seulement
- Dans Kubernetes : Application, AppProject, GitRepository, Kustomization

```toml
api = "ruche/v1"
kind = "depot"
name = "maison"
namespace = "plateforme"
url = "https://gitlab.com/exemple/maison.git"
branche = "main"
dossier = "ruche"
acces = "jeton-depot"
namespaces = ["maison/site"]
signatures = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB"]
```

Ruche lit la branche toutes les minutes, sans port à ouvrir, puis applique tout le dossier, ou rien : [guide](guide-depot-git.md).

Le dépôt agit comme un membre des `namespaces` nommés : il y gère services, portes, envols, secrets, configs et tâches, et rien d'autre. N'y mettez ni `namespace`, ni `personne`, ni `droit`.

Un `secret` avec `valeur` est refusé : le mot de passe resterait dans l'historique de Git. Utilisez `generer`, puis `ruche secret set` si besoin.

| Champ | Forme | Défaut | Rôle |
|---|---|---|---|
| `url` | texte | obligatoire | adresse HTTPS du dépôt, sans mot de passe |
| `branche` | texte | `"main"` | branche suivie. Seul son dernier commit compte. |
| `dossier` | texte | `""` | dossier du dépôt où sont les objets, sous-dossiers compris ; sans lui, tout le dépôt |
| `acces` | nom | aucun | pour un dépôt privé : `secret` de `plateforme` qui contient un jeton en lecture seule, `jeton` ou `utilisateur:jeton` |
| `namespaces` | liste de textes | obligatoire | seuls namespaces où le dépôt peut écrire, projets compris ; jamais `plateforme` |
| `signatures` | liste de textes | aucun | clés publiques SSH `ed25519` dont les commits signés passent seuls. Les autres commits, ou tous sans cette liste, attendent `ruche depot accepter`. |
| `retirer` | `true` ou `false` | `false` | supprime les objets absents du dépôt ; sinon, ils restent. Les données des volumes restent toujours. |

<!-- fin : objets -->
