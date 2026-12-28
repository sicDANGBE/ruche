# Déployer depuis un dépôt Git

Vos fichiers d'objets vivent dans un dépôt Git. Vous poussez un commit, Ruche l'applique. Toutes les
minutes, c'est Ruche qui lit le dépôt : il n'y a ni port à ouvrir, ni clé de Ruche à confier à
GitLab, ni programme à lancer chez eux.

- Un commit **signé par une clé déclarée** passe seul.
- Tout autre commit **attend votre accord**, donné par `ruche depot accepter`.
- Un commit passe **en entier, ou pas du tout**.

L'exemple utilise GitLab.com, gratuit pour un projet privé. GitHub, Forgejo ou votre propre GitLab
conviennent aussi : il faut une adresse en `https://`.

## 1. Le dépôt

Créez un projet privé, vide, puis clonez-le. Mettez-y vos fichiers, par exemple dans `ruche/` :

```text
ruche/
  peertube/service.toml
  peertube/porte.toml
  peertube/reglages.toml
  peertube/reglages/production.yaml      # pris par `depuis` dans reglages.toml
```

Seuls les fichiers `*.toml` sont des objets. **Jamais de mot de passe** : un `secret` avec `valeur`
est refusé (`R1903`), car il resterait dans l'historique. Écrivez `generer = 32`, ou donnez la valeur
sur la machine avec `ruche secret set`.

Un commit ne peut ni ajouter, ni changer, ni retirer la section `[sauvegarde]` d'un service : un
administrateur l'écrit avec `ruche apply`, et le dépôt garde la même.

Les objets `namespace`, `personne`, `droit` et `depot` restent hors du dépôt : ils disent qui peut
quoi, et se déclarent avec `ruche apply`.

## 2. Le jeton de lecture

Dans GitLab, **Settings > Repository > Deploy tokens** : créez un jeton avec le seul droit
`read_repository`. GitLab affiche un nom d'utilisateur et un mot de passe, une seule fois. Sur la
machine, donnez les deux, séparés par `:`

```sh
ruche secret set jeton-depot -n plateforme     # gitlab+deploy-token-123:gldt-…
```

Un jeton sans nom d'utilisateur, comme ceux de GitHub, s'écrit seul. Un dépôt public n'en a pas
besoin.

## 3. La clé qui signe

Sur votre poste, une clé SSH `ed25519`. Celle dont vous vous servez déjà convient :

```sh
git config --global gpg.format ssh
git config --global user.signingkey ~/.ssh/id_ed25519.pub
git config --global commit.gpgsign true
cat ~/.ssh/id_ed25519.pub                      # à copier dans `signatures`
```

Une clé de sécurité (`ssh-keygen -t ed25519-sk`) est plus sûre : chaque signature demande de la
toucher, donc un poste piraté ne signe pas seul.

GitLab ne signe pas pour vous. Un commit fait dans son éditeur, ou créé par lui en fusionnant une
demande, attendra votre accord. Pour garder votre signature, choisissez **Fast-forward merge** dans
**Settings > Merge requests**, sans regrouper les commits (*squash*).

## 4. Déclarer le dépôt

```toml
# depot.toml, gardé sur votre poste
api = "ruche/v1"
kind = "depot"
name = "maison"
namespace = "plateforme"
url = "https://gitlab.com/exemple/maison.git"
branche = "main"
dossier = "ruche"
acces = "jeton-depot"
namespaces = ["perso/videotheque"]
signatures = ["ssh-ed25519 AAAA…"]
```

```sh
ruche apply -f depot.toml
ruche depot
```

`namespaces` est la limite : quoi que contienne le dépôt, rien n'est écrit ailleurs. Ces namespaces
doivent déjà exister.

**Des services tournent déjà ?** Mettez leurs fichiers dans le dépôt, sans rien y changer : les
objets identiques sont repris, sans redémarrage. Si l'un diffère, le commit est refusé (`R0826`)
plutôt que de l'écraser. Pour choisir la version du dossier, une fois :
`ruche apply -f ruche --ensemble maison --prendre` (`maison` est le nom du dépôt déclaré).

## Au quotidien

Pour une nouvelle version, demandez l'empreinte de son image, puis recopiez les deux lignes dans le
fichier du service :

```sh
ruche image empreinte docker.io/chocobozzz/peertube:v9.0.1 -n perso/videotheque
```

```text
# docker.io/chocobozzz/peertube:v9.0.1
ref = "docker.io/chocobozzz/peertube@sha256:b3d31cda…"
```

```sh
git commit -am "PeerTube 7.3.1" && git push
ruche depot                          # dans la minute
```

```text
maison  ⏸ attend votre accord
  dépôt      https://gitlab.com/exemple/maison.git, branche main, dossier ruche
  en service 4be1d0c2a7f3 PeerTube 7.3.0
             le 2026-12-28 15:42:10, clé SHA256:BXVf…
  dernier vu 9c03e5d8b1aa PeerTube 7.3.1 (auteur écrit : Alice)
  raison     il n'est pas signé
  changerait ~ service/perso/videotheque/peertube
  accepter   ruche depot accepter maison
```

- **Appliqué** : le dernier commit est enregistré dans Ruche. Si la nouvelle version d'un service ne
  démarre pas, l'ancienne continue de servir, et `ruche status` dit pourquoi. Un service qui a un
  volume s'arrête le temps de passer à la nouvelle version, jamais le temps de la télécharger.
- **Attend votre accord** : `ruche depot accepter maison` montre le commit, puis demande. L'accord ne
  vaut que pour ce commit. À distance, il demande un code du téléphone de moins de 5 minutes.
- **Refusé** : rien n'a changé, et la raison s'affiche comme avec `ruche apply`. Corrigez par un
  nouveau commit. Ruche réessaie aussi le même après 1, 2, 4, 8 puis 15 minutes.
- **Dépôt non lu** : panne, jeton expiré, adresse changée. Les services continuent.

**Revenir en arrière** : `git revert`, puis `git push`. C'est un commit de plus, signé, donc il passe
seul. Une branche réécrite (`push --force`) attend toujours un accord, même signée : sinon, quelqu'un
qui tient le serveur Git pourrait remettre en service une ancienne version vulnérable.

**Supprimer** : un fichier retiré du dépôt laisse son objet en place, et `ruche depot` le montre « en
trop ». Avec `retirer = true` dans le `depot`, il est supprimé. Les données des volumes restent toujours sur le disque.

## Changer quelque chose à la main

Le dépôt fait foi. Un objet changé ou supprimé sur la machine est remis comme dans le dernier commit
en quelques secondes, et `ruche depot` montre ce qui l'a été. Ne sont pas des écarts : un service
arrêté par `ruche stop`, la machine où il tourne, et la valeur d'un secret donnée par
`ruche secret set`.

Pendant un incident, suspendez le suivi :

```sh
ruche depot pause maison
ruche apply -f correction.toml --prendre      # reste en place
ruche depot reprendre maison                  # le dépôt fait foi de nouveau
```

En pause, Ruche lit toujours le dépôt et montre ce qu'un nouveau commit changerait, sans l'appliquer.
Avant de reprendre, poussez votre correction : sinon, elle est défaite.

Les écarts sont corrigés quand le dernier commit de la branche est en service. Tant qu'un autre attend
votre accord, ou est refusé, rien n'est corrigé.

Chaque commit appliqué, chaque accord, chaque pause et chaque écart corrigé sont inscrits à l'audit : `ruche audit list`.

## Ce que cela protège

| Si quelqu'un… | alors |
|---|---|
| vole votre compte GitLab | il ne fait rien passer sans une clé de `signatures` |
| vole le jeton de lecture | il lit le dépôt, sans rien pouvoir y écrire |
| vole votre clé de signature et peut pousser | il change les projets de `namespaces`, rien d'autre ; retirez la clé du `depot` |

La lecture se fait dans un programme à part, sans droits, sans la clé maître et sans accès aux
données. Ruche ne suit pas les redirections : le jeton ne part que vers l'adresse déclarée.

## Limites

- `https://` seulement, et signatures SSH `ed25519` seulement : ni GPG, ni RSA.
- 1 Mio et 1 000 fichiers au plus ; un dépôt dont le contenu dépasse 256 Mio n'est pas lu.
- Dans un cluster, c'est le maître qui lit. Il faut que toutes les machines soient en 0.5.0 au moins,
  et le maître en 0.6.0 pour les écarts et la pause.
