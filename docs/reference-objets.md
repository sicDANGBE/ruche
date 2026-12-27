# Référence des objets `ruche/v1`

Tous les champs acceptés, leur valeur par défaut et leurs limites. Pour une
première installation, lisez plutôt le [guide de démarrage](guide-demarrage.md) ;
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
- `--dry-run` ne vérifie que les fichiers : l'existence du namespace, d'un secret
  ou d'un parent, et le contenu des images, sont contrôlés à l'envoi.
- `ruche apply -f dossier/` lit les fichiers `.toml` dans l'ordre alphabétique,
  sous-dossiers compris. Un objet ne peut citer que ce qui existe déjà :
  numérotez vos dossiers comme dans `examples/maison`.

| Valeur | Écriture |
|---|---|
| nom | 1 à 32 caractères parmi `a-z`, `0-9` et `-`, sans tiret au début ni à la fin |
| namespace | `plateforme` (la racine), `equipe` ou `equipe/projet` ; pas de niveau en plus |
| CPU | `"2"` cœurs ou `"500m"` (millièmes) ; pas de virgule |
| taille | entier suivi de `Ki`, `Mi`, `Gi` ou `Ti`, ou en octets |
| durée | entier suivi de `ms`, `s`, `m` ou `h` |

## `namespace`

Une équipe se crée dans `plateforme`, un projet dans son équipe. Un service va
dans un projet ; dans l'équipe s'il doit servir à plusieurs projets (`export`).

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

| Champ | Défaut | Rôle |
|---|---|---|
| `registres` | aucun | registres d'où les images peuvent venir. **Sans cette liste, aucune image n'entre.** |
| `domaines` | aucun | noms que les `porte` peuvent exposer. `example.org` couvre aussi ses sous-domaines ; `*.example.org` ne couvre qu'eux. |
| `ports_tcp` | `0` | nombre de ports dédiés permis aux `porte` de type `tls`, 290 au plus |
| `[images] niveau` | `durci` | `durci` refuse les images non conformes, `compat` les accepte : [guide des images](guide-images.md) |
| `[trace]` | aucun | copie des traces de débogage vers un stockage S3 : `url` (`https://hôte/seau`), `region`, `identifiant`, `secret`, `retention_jours` (365) : [guide de débogage](guide-debogage.md) |

Un projet hérite de son équipe. S'il écrit ses propres valeurs, il ne peut que
restreindre : ni registre, ni domaine, ni port en plus, ni niveau moins strict.

## `service`

Une application : une image, **une seule instance**.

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
```

| Champ | Défaut | Rôle |
|---|---|---|
| `ports` | aucun | ports où l'application écoute. Une `porte` ne peut viser qu'un port de cette liste. |
| `command` | celle de l'image | programme et arguments lancés à la place de l'`ENTRYPOINT` de l'image. Son `CMD` est alors ignoré, comme dans Kubernetes. |
| `args` | ceux de l'image | remplace le `CMD` de l'image : `args = ["postgres", "-c", "shared_buffers=256MB"]` |
| `export` | `false` | service placé dans une équipe : le rend joignable depuis ses projets, sous le nom `<service>.<equipe>.ruche.internal` |
| `trace` | `"refuse"` | `"autorise"` permet `ruche debug --trace` sur ce service |
| `tmpfs` | aucun | dossiers en mémoire où l'application peut écrire, 64 Mio chacun ou `size`. Ce qui y est écrit compte dans `memory`. |

La racine du conteneur est en **lecture seule**. L'application n'écrit que dans
ses volumes, ses `tmpfs`, `/tmp` et `/run`.

`command` et `args` sont des listes, sans shell : ni `$VAR`, ni `|`. N'y mettez
pas de secret : ils se lisent dans la configuration et dans la liste des processus.
Les changer relance l'instance.

### `[image]`

| Champ | Rôle |
|---|---|
| `ref` | obligatoire, `registre/dépôt@sha256:…`. Une étiquette (`:latest`) est refusée. Écrivez `docker.io/library/nginx`, pas `nginx` : Ruche n'ajoute pas `library/`. |
| `exceptions` | défauts d'image acceptés, un par un : `["P10:/chemin/exact"]`. Règles et codes : [guide des images](guide-images.md) |

Une image corrigée par `ruche harden` s'appelle `local/<nom>@sha256:…`.

### `[resources]`

`cpu` et `memory`, tous deux obligatoires. Ce sont des plafonds. Une application
qui dépasse `memory` est arrêtée puis relancée.

### `[probe]`

Obligatoire. Tant que la sonde échoue, la `porte` n'envoie personne vers le service.

| Champ | Défaut | Rôle |
|---|---|---|
| `http` + `port` | | la page doit répondre un code 200 à 399. Ruche l'appelle en HTTP/1.0 avec `Host: <adresse>:<port>` : une application qui filtre les noms d'hôte doit l'accepter. |
| `tcp = true` + `port` | | la connexion doit s'ouvrir |
| `exec` | | la commande, lancée dans l'instance, doit sortir avec le code 0 : `exec = ["pg_isready", "-U", "postgres"]` |
| `interval` | `"10s"` | entre deux essais |
| `timeout` | `"2s"` | attente d'une réponse |
| `failures` | `3` | échecs de suite avant de remplacer l'instance |
| `start_period` | `"60s"` | temps laissé au démarrage. Allongez-le pour une base qui s'initialise. |

Écrivez `http`, `tcp` ou `exec`, un seul des trois. Une commande `exec` a les droits,
les limites et les fichiers de l'application, secrets compris, et les textes de
`[env]`. Elle ne reçoit pas les secrets placés dans `[env]`. Au bout de `timeout`,
elle est tuée et compte comme un échec. Si elle ne peut pas être lancée,
`ruche logs` dit pourquoi.

### `[env]` et `[secrets]`

`[env]` contient des textes : `PORT = "8080"`, avec les guillemets même pour un
nombre. `NOM = { secret = "db-password" }` y place la valeur d'un secret, avec un
avertissement, car l'environnement d'un processus se lit plus facilement qu'un fichier.

`[secrets]` remet un secret sous forme de fichier : `nom = "/run/secrets/fichier"`,
directement dans `/run/secrets/`. C'est la voie conseillée, avec les variables en
`_FILE` que beaucoup d'images acceptent.

### `[volumes.<nom>]`

| Champ | Défaut | Rôle |
|---|---|---|
| `path` | obligatoire | dossier dans le conteneur |
| `size` | aucun | taille maximale, au moins `1Mi` : `size = "5Gi"`. Sans elle, le volume peut remplir tout l'espace de Ruche. |

Un volume appartient à son service, il ne se partage pas. Il est chiffré et reste
sur le disque quand le service est supprimé.

Au-delà de `size`, l'écriture échoue dans l'application (« Disk quota exceeded »), et
les autres services gardent leur place. Donnez de la marge à une base de données :
PostgreSQL s'arrête quand il ne peut plus écrire. `ruche status` prévient dès 90 %.

- Changer `size` relance l'instance.
- Un volume qui dépasse déjà la taille demandée reste **sans plafond**, pour ne pas
  bloquer l'application. `ruche status` le signale : augmentez `size`, ou libérez de la
  place puis lancez `ruche restart`.
- `size` compte les octets, pas le nombre de fichiers.
- Il faut un disque avec quotas. Sinon `ruche status` affiche « taille non imposée » :
  [les activer](guide-installation.md#limiter-la-taille-des-volumes).

### `[load]`

```toml
[load]
command = ["psql", "-U", "postgres", "-q", "-o", "/dev/null", "-v", "ON_ERROR_STOP=1"]
```

La commande qui reçoit, sur son entrée standard, ce qu'envoie `ruche load <service>`.
Elle est lancée dans l'instance prête, comme une sonde `exec`. Elle est écrite ici, et
non choisie à l'envoi : personne ne peut lancer autre chose dans le service. Ajouter
ou changer `[load]` ne relance pas l'instance. Exemple complet :
[Recharger une base](guide-depuis-kubernetes.md#recharger-une-base).

`ruche load` demande le droit de modifier le service. L'audit garde qui, quand, la
commande, la taille et l'empreinte SHA-256 de l'envoi, jamais son contenu. Ruche
n'en garde aucune copie. Une interruption tue la commande.

## `porte` : l'entrée depuis l'extérieur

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

`[vers]` désigne un service **du même projet**, déjà envoyé, et un de ses `ports`.

| Champ de `[ecoute]` | Défaut | Rôle |
|---|---|---|
| `type` | `"https"` | `"https"` : site web sur 443. `"tls"` : autre protocole, sur un port dédié. |
| `hote` | obligatoire | nom exact, couvert par les `domaines` du namespace |
| `chemin` | `"/"` | `https` : début du chemin servi par cette `porte` |
| `http` | `"refuse"` | `https` : le port 80 reste fermé ; `"redirection"` renvoie vers HTTPS ; `"clair"` sert sans chiffrer, refusé tant que `hsts` est actif |
| `sources` | aucune | `tls` : adresses admises, `["203.0.113.0/24"]`. Obligatoire sauf si la `policy` en fixe. |
| `certificat_client` | `"facultatif"` | `tls` : `"requis"` exige un certificat du client |

Le certificat vient de Let's Encrypt : le nom doit pointer vers le serveur et le
port 443 être joignable d'Internet. Sans certificat, la `porte` ne répond pas.

Une `porte` `tls` reçoit un port entre 30010 et 30299, pris sur `ports_tcp`.
**Défaut connu** : le pare-feu de Ruche garde ces ports fermés ; ce type n'est
donc pas utilisable de l'extérieur aujourd'hui.

## `envol` : la sortie vers Internet

Sans `envol`, un service ne joint aucun nom extérieur.

```toml
api = "ruche/v1"
kind = "envol"
name = "api"
namespace = "maison"

[vers]
domaines = ["api.example.com", "*.example.net"]
ports = [443]
```

| Champ de `[vers]` | Défaut | Rôle |
|---|---|---|
| `domaines` | obligatoire | `api.example.com` ne couvre que ce nom ; `*.example.net` ses sous-domaines |
| `ports` | `[443]` | ports permis |

Une sortie de projet doit aussi être permise par un `envol` de son équipe : il en
faut donc deux, comme dans `examples/maison/3-envols`.

L'application sort par le proxy de Ruche, dont elle reçoit l'adresse dans
`HTTPS_PROXY`. Si elle ignore cette variable, elle ne sort pas : voir [Joindre Internet](guide-depuis-kubernetes.md#joindre-internet).

## `secret`

```toml
api = "ruche/v1"
kind = "secret"
name = "db-password"
namespace = "maison/site"
generer = 32
```

| Champ | Défaut | Rôle |
|---|---|---|
| `generer` | | longueur d'une valeur tirée au hasard, 4096 au plus. Réappliquer le fichier ne la change pas. |
| `valeur` | | valeur en clair. Déconseillé : elle reste dans votre fichier. |
| `usage` | `"service"` | `"debug"` : réservé aux sessions de débogage |
| `remplace` | | avec `usage = "debug"` : le secret du service que celui-ci remplace |

Écrivez `generer` ou `valeur`, pas les deux. Pour imposer une valeur existante
sans l'écrire dans un fichier, voir
[Reprendre un secret](guide-depuis-kubernetes.md#reprendre-un-secret).

## `policy` : les règles du serveur

Dans `plateforme` seulement.

```toml
api = "ruche/v1"
kind = "policy"
name = "serveur"
namespace = "plateforme"
tls_min = "1.2"
hsts = true
limite_par_ip = 100
```

| Champ | Défaut | Rôle |
|---|---|---|
| `tls_min` | `"1.2"` | ou `"1.3"` |
| `hsts` | `true` | dit aux navigateurs de n'utiliser que HTTPS |
| `limite_par_ip` | `100` | requêtes par seconde et par adresse ; `0` retire la limite |
| `sources_tcp` | aucune | adresses admises par les `porte` `tls` qui n'ont pas de `sources` |
| `[debug]` | | `outils`, `outils_trace`, `depots` : [guide de débogage](guide-debogage.md) |

## `personne` et `droit`

Donnent accès à Ruche à un compte de la machine, ou à distance avec une clé. Exemples et suite :
[Donner accès à d'autres personnes](guide-demarrage.md#6-donner-accès-à-dautres-personnes) et
[Administrer sans SSH](guide-acces-distant.md).

| Objet | Champ | Rôle |
|---|---|---|
| `personne` | `uid` | numéro du compte Linux, unique, différent de 0. Dans `plateforme` seulement. Facultatif si `cles` est donné. |
| | `cles` | clés publiques affichées par `ruche cle` sur ses postes, 8 au plus ; une clé n'appartient qu'à une personne. |
| `droit` | `personne` | nom de la `personne` |
| | `droits` | liste parmi `membre`, `admin`, `debug`, `debug-tracer` |

`admin` ne se donne que sur une équipe ou `plateforme`, et `membre` jamais sur `plateforme`.
