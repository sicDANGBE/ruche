# Ruche : suivre un dépôt Git

Conception validée par romeo le 2026-12-28 (issue 48). Ce document fixe l'étape 1.
L'étape 2 (écarts, pause, image tirée avant l'arrêt) est décrite à la fin. L'étape 3
(nouvelles images proposées, attente du résultat) n'a pas de code ici.

## Pour l'utilisateur

```toml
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
ruche depot                      # dernier commit vu, dernier appliqué, ce qui bloque
ruche depot accepter maison      # montre le commit en attente, puis l'accepte
```

## Règles

- Toutes les minutes, le maître déverrouillé lit la branche. Les autres machines
  ne font rien ; la suivante reprend au dernier commit appliqué.
- Un commit passe seul s'il est signé par une clé de `signatures` **et** s'il
  descend du dernier appliqué. Sinon il attend `ruche depot accepter`.
- Seul le dernier commit de la branche compte : c'est lui qui fixe le contenu.
  Le premier commit d'un dépôt n'a pas de précédent, seule sa signature compte.
- L'envoi est un ensemble du même nom, avec les contrôles de `ruche apply
  --ensemble`. Un ensemble déjà envoyé à la main est donc repris tel quel.
- Le dépôt agit comme un robot `membre` des seuls `namespaces` nommés. Il ne
  touche ni aux namespaces, ni aux personnes, ni aux droits, ni aux dépôts.
- Un `secret` avec `valeur` est refusé (R1903) : elle resterait dans l'historique.
- Le commit appliqué est écrit dans le même `Command::Lot` que les objets : un
  changement de maître ne rejoue ni ne saute rien.
- Un commit refusé est réessayé après 1, 2, 4, 8, puis toutes les 15 min, ou dès qu'un autre arrive.
- Déclarer un `depot`, comme une personne ou un droit : administrateur de la
  plateforme, et à distance un code de moins de 5 minutes.

## Lire le dépôt

`ruche __depot` est un processus à part : demande en JSON sur l'entrée, réponse
en JSON sur la sortie. Lancé en root, il devient `nobody`, sans capacités, et
Landlock ne lui laisse que `/etc` à lire et son dossier de travail à écrire. Il
n'a ni la clé maître ni l'environnement de Ruche. Il est tué après 2 minutes.

`gix` lit le dépôt ; le HTTPS est celui de Ruche (rustls et autorités du
système), pour ne pas ajouter de licence. Les redirections ne sont pas suivies :
le jeton ne part que vers l'hôte déclaré.

Le secret `acces` contient `jeton` ou `utilisateur:jeton` (jeton de déploiement
de GitLab).

Les signatures sont celles de `ssh-keygen` (`gpg.format = ssh`), `ssh-ed25519` et
`sk-ssh-ed25519@openssh.com` (clé sur support physique).

## Limites

- Un lecteur piraté par un dépôt hostile pourrait mentir sur son contenu. Il ne
  pourrait ni lire un secret ni sortir de ses `namespaces`.
- 1 Mio pour tout le dossier, 1 000 fichiers.
- Un dépôt dit « appliqué » a été écrit ; la santé des services se lit dans
  `ruche status` (issue 47).

## Codes

R1900 dépôt mal déclaré ; R1901 lecture impossible ; R1902 aucun commit à
accepter, ou pas celui-là ; R1903 mot de passe en clair ; R1904 fichier illisible.

## Étape 2

- **Écarts.** Quand le dernier commit de la branche est en service, il est renvoyé dès que la
  révision de l'état change. S'il n'y a rien à remettre, rien n'est écrit. Un objet pris par un autre
  ensemble est repris, sauf si cet ensemble est un autre dépôt déclaré : ils se le reprendraient sans
  fin. Changé avec `--prendre`, un objet encore dans le dépôt lui reste.
- **Après un démarrage**, le dépôt est relu en entier une fois : son contenu n'est pas dans l'état.
- **Pause** : blob `depot/<nom>/pause`, contrôlé au moment d'écrire. Rien n'est appliqué ni corrigé ;
  la lecture continue. Aucun champ nouveau dans `depot` : le niveau de l'état ne change pas.
- **Image d'abord.** Le réconciliateur demande l'image au nœud avant de créer une instance, ou
  d'arrêter celle qui tient un volume. Le téléchargement se fait à côté : les autres services ne
  l'attendent pas. En échec, rien ne s'arrête, et il est réessayé après 1, 2, 4 s… jusqu'à 5 min.
- **`ruche image empreinte`** demande au registre ce que désigne une étiquette, sans tirer l'image.
- L'option `ecarts = "signaler"` de la conception n'est pas faite : la pause couvre ce besoin.
