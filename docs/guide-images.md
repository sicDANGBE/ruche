# Images : contrôle et durcissement

Dans un namespace `durci`, Ruche lit une image avant de l'accepter et refuse
celle qui tourne en root, garde des programmes setuid ou contient un secret. La
commande `ruche harden` corrige presque tout sans reconstruire l'image.

## 1. Les niveaux

| Niveau | Effet à l'`apply` d'un service |
|---|---|
| `compat` | Aucun contrôle, aucun tirage. |
| `durci` | L'image est lue puis comparée au profil. Un manque bloquant la refuse. |

Le niveau `signe` viendra avec la signature des images.

- Un namespace d'équipe **neuf** est `durci` d'office. Un projet hérite du niveau
  de son équipe.
- Un namespace créé avec le jalon 1 **reste `compat`** : la mise à jour n'arrête et
  ne refuse rien. `ruche apply` le rappelle (`W0820`) tant que le fichier ne dit
  pas de niveau.
- Un projet ne peut pas être moins strict que son équipe (`R0821`).

```toml
# dans le fichier du namespace
[images]
niveau = "durci"
```

Quand un namespace en place passe à `durci`, ses services continuent de tourner.
Ruche cite ceux que ce niveau refuserait (`W0821`). Le contrôle n'a lieu qu'à
l'`apply` : un service déjà admis redémarre toujours, même registre en panne.

## 2. Contrôler une image

```sh
ruche image check docker.io/library/postgres@sha256:… -n maison
ruche image sbom  docker.io/library/postgres@sha256:… -n maison > postgres.cdx.json
trivy sbom postgres.cdx.json        # failles connues, avec un outil extérieur
```

| Règle | Demande | Bloque en `durci` | `ruche harden` la corrige |
|---|---|---|---|
| P1 | utilisateur non root | oui | oui |
| P2 | ni setuid, ni capacité de fichier | oui | oui |
| P3 | rien d'inscriptible par tous hors de `/tmp` et `/var/tmp` | oui | oui |
| P4 | une seule couche, dates fixes | non | non |
| P5 | liste des paquets | oui | Ruche la fait seul |
| P6 | signature | non, pas encore vérifiée | non |
| P7 | failles connues | non, à vérifier avec Trivy ou Grype | non |
| P8 | ni shell, ni gestionnaire de paquets | non | non |
| P9 | dossiers inscriptibles déclarés | oui | oui, d'après les `VOLUME` |
| P10 | aucun secret, dans aucune couche | oui | non |
| P11 | rien de sensible à portée du débogage | non | non |

La liste des paquets vient des bases apk et dpkg et des fichiers
`package-lock.json`, `poetry.lock`, `composer.lock` et `pom.xml`. Ce que Ruche ne
sait pas lire (RPM, modules Node sans verrou, archives Java) y est cité : la liste
est alors marquée incomplète.

## 3. Corriger une image

```sh
ruche harden docker.io/library/nginx@sha256:… -t nginx -n maison/site \
  --tmpfs /var/cache/nginx
```

La commande affiche ses corrections, puis une référence `local/nginx@sha256:…` à
mettre dans `[image] ref`. Elle ajoute une seule couche ; celles d'origine restent
partagées sur le disque.

- L'image reste **sur ce nœud** et ne sert qu'au **namespace donné** (`R0830` pour
  un autre). Sur un autre nœud, la même commande redonne la même référence. Si le
  magasin d'images est perdu, relancez-la (`R0831`). Elle est aussi dans les
  [copies de l'état de Ruche](reference-sauvegarde.md#létat-de-ruche), sauf ses couches d'origine.
- **Essayez l'image avant la mise en service** quand son utilisateur a changé :
  l'application n'a plus les droits de root. Sans `--user`, Ruche prend le
  propriétaire des dossiers de données de l'image (`postgres` pour PostgreSQL), ou
  65532 si l'image n'en a pas.
- Repasser un namespace de `durci` à `compat` est signalé (`W0824`) et inscrit à
  l'audit, comme les exceptions acceptées par `ruche harden`.
- `--tmpfs` déclare un dossier que l'application écrit et qui peut disparaître.
- **Un volume déjà rempli garde son propriétaire.** Si l'utilisateur affiché par la
  commande n'est pas celui-là, l'application ne lira plus ses données : relancez avec
  `--user` et le numéro du propriétaire.
- Un secret n'est jamais corrigé : il resterait lisible dans la couche du dessous.
  La commande échoue et ne produit rien.

## 4. Exceptions

Certaines images publiques contiennent des clés d'essai sans danger. L'exception
désigne la règle et le chemin exact, et s'inscrit à l'audit :

```toml
[image]
ref = "docker.io/…"
exceptions = ["P10:/usr/share/doc/exemple/clef.pem"]
```

`ruche harden` accepte la même forme avec `--exception`, pour `P10` seulement. Les
fichiers d'essai des bibliothèques publiées (`node_modules/…/test/…`,
`site-packages/…/tests/…`) ne bloquent pas : ils sont signalés par P11.

## 5. Limites

- P10 cherche des formes connues (clés privées, jetons AWS, GitHub, GitLab, Slack,
  npm, Docker, fichiers `.env`) dans le premier mébioctet de chaque fichier. Un
  secret sans forme reconnaissable passe.
- Au niveau `durci`, un registre injoignable fait refuser l'`apply` d'une image
  que le nœud n'a pas encore.
- Une image que plus rien n'utilise est effacée après **7 jours**, avec une ligne dans
  `ruche logs`. Restent toujours : l'image de chaque service déclaré, même arrêté, celle
  de sa version précédente, et les images faites par `ruche harden`, qu'aucun registre ne
  rendrait.
- `ruche harden` garde aussi les archives des couches d'origine, pour que l'image entre entière
  dans une [sauvegarde](reference-sauvegarde.md#létat-de-ruche) : comptez en plus la taille de l'image
  compressée.
