# Passer de Kubernetes à Ruche

Comment recréer un service Kubernetes avec Ruche et y remettre ses données. Le
détail de chaque champ est dans la [référence des objets](reference-objets.md).

## Correspondances

| Kubernetes | Ruche |
|---|---|
| Namespace | `namespace` : une équipe (`maison`), puis un projet (`maison/site`) |
| Deployment, StatefulSet, Service | `service`, joignable par son nom. `replicas` s'écrit `copies`, sans volume seulement |
| plusieurs conteneurs par pod, « sidecar » | `[containers.<nom>]` du service ; voir [Plusieurs conteneurs](#plusieurs-conteneurs) |
| Ingress, IngressRoute | `porte`, une par nom et par chemin |
| Certificat, cert-manager | automatique avec la `porte` |
| NetworkPolicy de sortie | `envol` : tout est fermé par défaut |
| Secret | `secret`, remis en fichier par `[secrets]` |
| ConfigMap | `config`, remise en fichiers par `[configs]` ou en variables par `env_de` ; voir [Les réglages](#les-réglages) |
| PersistentVolumeClaim | `[volumes.<nom>]` du service |
| `emptyDir` | `tmpfs`, en mémoire ; pour un gros cache, un volume |
| `command`, `args` | `command`, `args`, avec le même sens |
| `resources.limits` | `[resources]`. Pas de `requests`. |
| `livenessProbe`, `readinessProbe`, `startupProbe` | `[probe]`, `http`, `tcp` ou `exec`, et `[demarrage]` si démarrer se vérifie autrement ; voir [Les sondes](#les-sondes) |
| `securityContext`, `runAsUser` | l'image : `ruche harden --user <uid>` |
| Role, RoleBinding | `personne` et `droit` |
| `kubectl api-resources`, `kubectl explain` | `ruche explain`, qui comprend aussi les noms de Kubernetes : `ruche explain pod` |
| `kubectl logs`, `rollout restart`, `exec` | `ruche logs`, `ruche restart`, `ruche debug` |
| `kubectl rollout history`, `rollout undo` | `ruche historique`, `ruche revenir` |
| `kubectl scale --replicas=0`, puis `1` | `ruche stop`, puis `ruche start` |
| CronJob, Job | `tache`, voir [Les tâches planifiées](#les-tâches-planifiées) |
| `kubectl create job --from=cronjob/…` | `ruche tache lancer` |
| `kubectl exec -i … < sauvegarde` | `ruche load`, voir [Recharger une base](#recharger-une-base) |

Noms : entre services d'un même projet, `postgres` suffit, comme avant. Remplacez
`postgres.base.svc.cluster.local` par `postgres`. Les projets ne se voient pas
entre eux : mettez une application et sa base dans le même.

## Les sondes

`[probe]` tient lieu de `readinessProbe` et de `livenessProbe` à la fois :

- Après `failures` échecs, l'instance ne reçoit plus de visiteurs, mais n'est pas relancée.
  Dès qu'elle répond, ils reviennent.
- Toujours en échec après `relance_apres`, 5 minutes si rien n'est écrit, elle est relancée.

Dans Kubernetes, une `livenessProbe` qui interroge aussi la base relance toutes les
applications dès que la base s'arrête. Ici, une base coupée deux minutes ne relance rien.

`[demarrage]` est la `startupProbe`, essayée chaque seconde pendant `max` au plus :

```toml
[demarrage]
exec = ["/app/migrations-faites"]
max = "10m"
```

## Plusieurs conteneurs

Un cache ou un envoi de journaux qui ne sert qu'à une application se place à côté d'elle,
dans le même fichier :

```toml
[containers.cache]
image = "docker.io/library/redis@sha256:…"
cpu = "200m"
memory = "64Mi"
probe_tcp = 6379
args = ["redis-server", "--bind", "127.0.0.1", "--save", ""]
```

- L'application le joint par `localhost:6379`. Chacun garde son image, ses limites, ses
  variables et ses secrets.
- Il démarre avant l'application, qui attend que `probe_tcp` réponde, et s'arrête après elle.
- S'il tombe, il est relancé seul, et `ruche status` le dit.
- Il ne voit un volume du service que par `[containers.cache.volumes]`, avec
  `data = "/data"`.

Faites-le écouter sur `127.0.0.1` : sinon, les autres services du projet peuvent aussi le
joindre. Une application et sa base restent deux services : on met à jour l'une sans
arrêter l'autre.

## Les tâches planifiées

```toml
api = "ruche/v1"
kind = "tache"
name = "nettoyage"
namespace = "maison/site"
command = ["/app/nettoyer"]

[horaire]
heure = "03:00"              # ou toutes_les = "15m"
jours = ["lundi", "jeudi"]   # tous les jours si absent
fuseau = "Europe/Paris"
rattrapage = "2h"            # part au retour, si la machine était éteinte
duree_max = "30m"            # arrêtée au-delà ; 1 h si absent

[image]
ref = "docker.io/moi/app@sha256:…"

[resources]
cpu = "500m"
memory = "256Mi"
```

Secrets, réglages et volumes s'écrivent comme dans un `service`.

- `ruche status` montre le prochain passage et le dernier résultat, `ruche tache nettoyage -n
  maison/site` les 10 derniers, `ruche logs` ce qu'elle a écrit.
- Elle ne tourne jamais deux fois en même temps : si la précédente n'a pas fini, ce passage est
  sauté, et c'est écrit.
- Elle ne démarre qu'une fois le DNS de son projet prêt, 60 s d'attente au plus : elle peut joindre
  ses services par leur nom dès sa première ligne.
- Un échec n'est pas relancé tout de suite : elle repart à son heure, ou par `ruche tache lancer`.
- Le jour du changement d'heure, elle part une fois, ni zéro ni deux.
- `ruche stop` la suspend, `ruche start` la reprend.

Un Job lancé une seule fois n'a pas d'équivalent : une `tache` a toujours un horaire. Lancez-la par
`ruche tache lancer`, puis retirez-la avec `ruche delete tache`.

## Ce que Ruche ne sait pas reprendre

| Besoin | Que faire |
|---|---|
| registre privé (`imagePullSecrets`) | [copie dans un registre local](#image-privée-ou-modifiée) |
| conteneur d'initialisation, qui finit avant le principal | le faire dans l'image, ou à la main une fois |
| plusieurs instances sur plusieurs machines | `copies` les met toutes sur la même machine |
| volume partagé par plusieurs services | non |
| dossier de l'hôte, GPU, USB, conteneur privilégié, réseau de l'hôte | non |
| UDP | non |
| port exposé autre que 443 et 80 | pas aujourd'hui : [défaut connu](reference-objets.md#porte) des `porte` `tls` |
| Helm, opérateurs, CRD | recréer à la main les services qu'ils produisaient |
| joindre une machine du réseau local, envoyer des mails en SMTP | non : [Joindre Internet](#joindre-internet) |

Un service qui dépend d'une ligne « non » doit rester ailleurs, par exemple dans
Docker sur le même serveur, sur un autre port.

## Les réglages

Un `config` remplace un ConfigMap. Gardez vos fichiers tels quels, à côté du fichier
TOML :

```toml
api = "ruche/v1"
kind = "config"
name = "reglages"
namespace = "maison/site"

[fichiers]
"nginx.conf" = { depuis = "nginx.conf" }

[valeurs]
LANGUE = "fr"
```

Dans le service :

```toml
env_de = ["reglages"]        # LANGUE devient une variable

[configs]
reglages = "/etc/nginx"      # /etc/nginx/nginx.conf
```

Ce qui change par rapport à un ConfigMap :

- Les fichiers **s'ajoutent** au dossier de l'image. Dans Kubernetes, ils masquaient tout
  son contenu, sauf avec `subPath`.
- Une modification relance l'application avec ses nouveaux réglages. Si sa sonde échoue,
  l'ancienne instance reprend avec les anciens. Dans Kubernetes, rien ne se relançait.
- Une `config` utilisée par un service ne se supprime pas (`R0825`).
- Pas de fichier binaire, et 256 Kio au plus.

Un fichier qui contient un mot de passe est un `secret`, pas une `config`.

## L'ordre à suivre

Un projet à la fois, du plus simple au plus important.

1. Sauvegardez les données et la valeur des secrets (voir plus bas).
2. Écrivez les fichiers dans un dossier, en partant de `examples/maison`.
3. Trouvez l'empreinte de chaque image. L'étiquette seule est refusée :

   ```sh
   docker buildx imagetools inspect docker.io/library/postgres:16-alpine   # ligne « Digest »
   skopeo inspect --format '{{.Digest}}' docker://docker.io/library/postgres:16-alpine
   ```

4. Vérifiez l'écriture : `ruche apply -f mon-projet --dry-run`.
5. Envoyez les namespaces, puis contrôlez les images :

   ```sh
   ruche apply -f mon-projet/1-namespaces --ensemble mon-projet
   ruche image check docker.io/library/postgres@sha256:… -n maison/site
   ruche harden docker.io/library/postgres@sha256:… -t postgres -n maison/site
   ```

   `harden` ne sert que si `check` refuse. Il affiche la référence `local/…` à écrire
   dans le service.
6. Envoyez le tout, d'un coup : `ruche apply -f mon-projet --ensemble mon-projet`, puis
   `ruche status`. Avec `--retirer`, c'est `kubectl apply --prune`, en tout ou rien :
   [envoyer tout un dossier](guide-demarrage.md#envoyer-tout-un-dossier).
7. Rechargez les données, puis testez le site avant de passer au suivant.

Une application qui s'arrête sur « Read-only file system » écrit hors de ses
volumes : ajoutez le dossier à `tmpfs`, ou un volume s'il faut le garder.

## Joindre Internet

Un conteneur n'a pas de route vers l'extérieur : il passe par le proxy de sortie de
Ruche, qui ne laisse passer que les noms permis. Il faut un `envol` pour le projet
**et** un pour son équipe.

Ruche donne l'adresse du proxy à chaque service dans `HTTPS_PROXY`. `NO_PROXY` contient
les services du projet, qui se joignent directement. Si vous écrivez l'une de ces
variables dans `[env]`, votre valeur est gardée.

- Seul le HTTPS (ou un autre protocole passant par `CONNECT`) sort. Une adresse
  en `http://` ne sort pas.
- Une application qui ignore `HTTPS_PROXY` ne sort pas. Node.js, par exemple, ne le
  suit pas de lui-même dans toutes ses versions.
- Les adresses privées sont toujours refusées : un service ne joint ni votre
  réseau local, ni un programme installé sur le serveur.
- Les variables sont fixées au démarrage. Après une mise à jour de Ruche, ou pour
  joindre en HTTPS un service ajouté depuis au projet : `ruche restart <service>`.

## Reprendre un secret

Donnez sa valeur à Ruche, sans fichier : la commande crée le secret.

```sh
ruche secret set pg-password -n maison/site      # collez la valeur, puis Entrée
```

Faites-le **avant** de lancer la base : PostgreSQL et MariaDB fixent leur mot de passe
au premier démarrage. Si un fichier avec `generer` existe aussi, l'appliquer ne change
pas cette valeur.

## Recharger une base

L'export et la réimportation marchent d'une version et d'une image à l'autre :
c'est la voie à préférer. Avant de retirer Kubernetes :

```sh
kubectl exec -n ancien deploy/postgres -- pg_dump -U postgres --no-owner mabase > mabase.sql
```

Corrigez l'image, qui démarre en root et contient une clé d'exemple de Debian, sans
danger :

```sh
ruche harden docker.io/library/postgres@sha256:… -t postgres -n maison/site \
  --user 999 --exception 'P10:/etc/ssl/private/ssl-cert-snakeoil.key'
```

Écrivez le service. Cet exemple a été essayé avec `postgres:18-bookworm` :

```toml
api = "ruche/v1"
kind = "service"
name = "postgres"
namespace = "maison/site"
ports = [5432]
args = ["postgres", "-c", "shared_buffers=192MB",
        "-c", "log_min_error_statement=panic", "-c", "log_error_verbosity=terse"]

[image]
ref = "local/postgres@sha256:…"               # affichée par ruche harden
exceptions = ["P10:/etc/ssl/private/ssl-cert-snakeoil.key"]

[resources]
cpu = "2"
memory = "512Mi"

[probe]
exec = ["pg_isready", "-U", "postgres", "-h", "127.0.0.1"]
timeout = "10s"
start_period = "5m"

[env]
POSTGRES_PASSWORD_FILE = "/run/secrets/pg-password"

[secrets]
pg-password = "/run/secrets/pg-password"

[volumes.data]
path = "/var/lib/postgresql"                  # 17 et avant : /var/lib/postgresql/data

[load]
command = ["psql", "-U", "postgres", "-q", "-o", "/dev/null", "-v", "ON_ERROR_STOP=1"]
```

- `-h 127.0.0.1` dans la sonde : pendant sa première initialisation, PostgreSQL
  répond sur son fichier socket, mais n'est pas prêt.
- Les deux réglages `log_…` : sans eux, **PostgreSQL recopie dans son journal
  l'instruction en erreur**, donc parfois un mot de passe ou une ligne de vos données.
  Avec eux, il n'en reste que le message, qui peut citer la valeur refusée.

Lancez **la base seule**, puis envoyez la sauvegarde :

```sh
ruche apply -f mon-projet/4-services/postgres.toml
ruche status                                       # attendre qu'elle soit prête
(echo 'CREATE DATABASE mabase;'; echo '\c mabase'; cat mabase.sql) | ruche load postgres -n maison/site
```

Un export complet (`pg_dumpall`) crée lui-même les bases et les rôles. Retirez-en le
rôle `postgres` : il existe déjà, et l'export lui rendrait son ancien mot de passe.

```sh
grep -vE '^(CREATE|ALTER) ROLE postgres( |;)' postgres-all.sql | ruche load postgres -n maison/site
```

En cas d'erreur, `psql` s'arrête, `ruche load` affiche la raison et rend un code
d'échec, mais ce qui précède est déjà dans la base. Le plus simple est alors de repartir
d'un volume vide. Lancez l'application une fois l'envoi réussi.

## Recharger des fichiers

Les volumes sont dans `/var/lib/ruche/volumes/<equipe>_<projet>_<service>/<volume>`,
lisibles par root quand Ruche est déverrouillé. Lancez le service une fois pour que
Ruche crée le volume, puis :

```sh
ruche apply -f mon-projet/4-services/app.toml
ruche delete service app -n maison/site            # le volume reste (voir `ruche volume`)
V=/var/lib/ruche/volumes/maison_site_app/data
cp -r /sauvegarde/app/. "$V"/
chown -R --reference="$V" "$V"
ruche apply -f mon-projet/4-services/app.toml
```

- Attendez que `ruche status` ne montre plus le service avant de copier.
- Le `chown` est indispensable : chaque projet a ses propres numéros d'utilisateur.
- La `porte` du service n'a pas besoin d'être renvoyée.

## Retrouver les données d'un k3s arrêté

k3s garde les volumes « local-path » dans `/var/lib/rancher/k3s/storage/`, un dossier par
volume, nommé `pvc-…_<namespace>_<nom>`. Ils y restent tant que
`k3s-uninstall.sh` n'a pas été lancé.

- **Fichiers** : copiez le dossier comme ci-dessus.
- **Base**, de préférence : relancez k3s le temps d'un export (`systemctl start k3s`,
  `pg_dump`, `systemctl stop k3s`, `k3s-killall.sh`). Ruche tient le port 443 : le
  Traefik de k3s ne démarrera peut-être pas, l'export n'en a pas besoin.
- **Base**, par copie du dossier : avec la même version majeure et la même famille
  d'image (Alpine ou Debian). Laissez la base neuve démarrer une fois, supprimez son
  service, puis remplacez ses fichiers. PostgreSQL garde son ancien mot de passe :

  ```sh
  ls "$V"                                      # avec l'exemple : pgdata
  rm -rf "$V/pgdata"
  cp -r /sauvegarde/pgdata "$V/pgdata"         # le dossier qui contient PG_VERSION
  chown -R --reference="$V" "$V" && chmod 700 "$V/pgdata"
  ```

## Image privée ou modifiée

Ruche ne s'identifie auprès d'aucun registre. Pour une image privée, ou pour
ajouter un fichier de configuration, installez un petit
registre qui n'écoute que sur le serveur. Il n'a pas de mot de passe : tout
compte du serveur peut y lire et y écrire.

```sh
apt install docker-registry buildah skopeo
cat > /etc/docker/registry/config.yml <<'FIN'
version: 0.1
storage:
  filesystem:
    rootdirectory: /var/lib/docker-registry
http:
  addr: 127.0.0.1:5000
FIN
systemctl restart docker-registry
```

Dites à Ruche où il est : `ruche_miroirs: ["images.interne=http://127.0.0.1:5000"]` dans
l'inventaire Ansible, puis relancez le playbook et `ruche unlock`. Ajoutez
`"images.interne"` aux `registres` du namespace.

**Image privée** : copiez-la avec votre compte.

```sh
skopeo login ghcr.io
skopeo copy --dest-tls-verify=false docker://ghcr.io/moi/app:1.2 docker://localhost:5000/app
skopeo inspect --tls-verify=false --format '{{.Digest}}' docker://localhost:5000/app
```

**Fichier en plus** : un `Containerfile` de quelques lignes.

```dockerfile
FROM docker.io/nginxinc/nginx-unprivileged@sha256:…
COPY site.conf /etc/nginx/conf.d/default.conf
```

```sh
buildah bud -t localhost:5000/site .
buildah push --tls-verify=false --digestfile empreinte localhost:5000/site
cat empreinte
```

Dans le service : `ref = "images.interne/site@sha256:…"`. N'y copiez jamais un secret :
le contrôle `durci` le refuserait, et il resterait dans l'image.
