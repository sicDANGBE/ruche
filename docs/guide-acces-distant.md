# Administrer Ruche depuis votre poste, sans SSH

`ruche --sur dsm01 status` : la commande part de votre poste et s'exécute sur dsm01, par un port
réservé (30000) qui n'existe que sur le réseau local.

**Gardez un accès de secours** (écran et clavier, console de l'hébergeur, ou SSH) : mettre à jour
le système, réparer un disque ou un Ruche qui ne démarre plus se fait toujours sur la machine.

## 1. Mise en place, une fois

Ruche doit être installé des deux côtés ; sur le poste, le binaire suffit. Pour une machine où Ruche
n'est pas encore installé, tout se fait [sans SSH](#installer-une-machine-sans-ssh).

**Sur votre poste**, créez votre clé. La phrase de passe la protège si le poste est volé :

```sh
ruche cle creer
```

Créez aussi une clé de secours, sur une clé USB à ranger ailleurs :

```sh
ruche --cle /media/usb/ruche.cle cle creer
```

Chaque commande affiche une ligne `ruche-cle1.…`. Elle n'a rien de secret.

**Sur la machine**, une dernière fois en SSH ou à l'écran, déclarez les deux :

```toml
# romeo.toml
api = "ruche/v1"
kind = "personne"
name = "romeo"
namespace = "plateforme"
uid = 1000                                     # facultatif : votre compte sur la machine
cles = ["ruche-cle1.…", "ruche-cle1.…"]        # poste, secours
```

```toml
# romeo-admin.toml
api = "ruche/v1"
kind = "droit"
name = "romeo-admin"
namespace = "plateforme"
personne = "romeo"
droits = ["admin"]
```

```sh
sudo ruche apply -f romeo.toml
sudo ruche apply -f romeo-admin.toml
sudo ruche mfa inviter romeo      # affiche une invitation, à garder pour la suite
sudo ruche node carte             # affiche la carte de la machine, `ruche1.…`
sudo ufw allow from 192.168.1.0/24 to any port 30000 proto tcp   # si ufw est actif ; votre réseau local
```

**De retour sur le poste** :

```sh
ruche cible add dsm01 ruche1.…    # la carte ; comparez l'empreinte avec celle affichée sur la machine
ruche --sur dsm01 status
ruche --sur dsm01 mfa enroler     # invitation, puis votre application d'authentification
```

### Installer une machine sans SSH

Une ligne à lancer sur la machine, à l'écran, dans la console de l'hébergeur ou dans son script de
premier démarrage. Elle n'affiche et ne demande rien de secret.

**Une machine de plus dans votre cluster.** Donnez-lui la carte de dsm01 (`ruche --sur dsm01 node carte`,
sur votre poste) :

```sh
curl -fsSL https://github.com/sicDANGBE/ruche/releases/latest/download/install.sh | sudo sh -s -- --allow-unencrypted-disk --rejoindre ruche1.…
```

Elle affiche sa propre carte. Depuis votre poste :

```sh
ruche --sur dsm01 node add ionos ruche1.… --temoin   # sans `--temoin` si elle est chez vous
ruche cible add ionos --par dsm01
ruche --sur ionos status
```

Un témoin est prêt ainsi. Une machine de confiance demande encore les parts de dsm01 :
`ruche --sur pc unlock`.

**Une première machine, seule, sur votre réseau local.** Donnez-lui votre clé publique (`ruche cle`) :

```sh
curl -fsSL https://github.com/sicDANGBE/ruche/releases/latest/download/install.sh | sudo sh -s -- --allow-unencrypted-disk --admin ruche-cle1.…
```

Elle affiche les deux commandes à lancer sur votre poste, `ruche cible add` puis `ruche --sur … init`.
La seconde crée la clé maître, montre ses 3 parts **sur votre poste seulement**, déverrouille Ruche,
vous déclare administrateur et inscrit votre téléphone. Jusque-là, la machine n'accepte que votre clé,
et pour cette seule action.

`--allow-unencrypted-disk` accepte un disque sans LUKS, le cas de presque tous les serveurs loués.

## 2. Au quotidien

```sh
ruche --sur dsm01 status
ruche --sur dsm01 logs -f
ruche --sur dsm01 apply -f site.toml
```

| Pour | Il faut |
|---|---|
| lire | votre clé ; sa phrase de passe est demandée toutes les 8 heures |
| modifier, lancer une copie, restaurer un service | en plus, un code du téléphone, valable 8 heures pour cette clé |
| personnes, droits, second facteur, machines, `rekey`, `update` | un code de moins de 5 minutes |
| `unlock` | votre clé et 2 parts, sans code : verrouillé, Ruche ne peut pas le vérifier |
| `ruche sauvegarde cle`, `ruche restaurer --machine` | être sur la machine : ils ouvrent ou remplacent tout, et sont refusés à distance |
| `ruche disque accepter` | être sur la machine : elle ouvre un de ses dossiers aux copies des autres |

Tant que Ruche est verrouillé, seuls `status` et `unlock` répondent à distance :

```sh
ruche --sur dsm01 unlock          # après un redémarrage
```

**Ne gardez pas 2 parts sur le poste** : avec la clé et sa phrase de passe, elles ouvriraient tout.

Dans un script, sans terminal, ouvrez la clé et donnez le code avant :

```sh
ruche cle ouvrir < phrase
ruche --sur dsm01 mfa code
```

### Mettre Ruche à jour

```sh
ruche --sur dsm01 update --verifier     # dit s'il y a une version plus récente
ruche --sur dsm01 update                # l'installe, et attend la fin
```

- La machine télécharge elle-même la version et vérifie sa signature : votre poste ne lui envoie aucun
  programme. Elle ne revient jamais à une version plus ancienne que la sienne.
- Il faut un code du téléphone de moins de 5 minutes, et un Ruche déverrouillé. Il le reste ensuite :
  pas de parts à redonner. Sur un noyau qui ne sait pas garder la clé, la commande refuse et rien ne change.
- Si le nouveau Ruche n'est pas aussi sain que l'ancien au bout de 5 minutes, la machine remet
  l'ancien toute seule. La commande dit pourquoi.
- Si une copie ou une restauration est en cours, la machine attend sa fin, une heure au plus. La commande le dit.
- Dans un cluster, visez le maître : les autres machines suivent 10 minutes après
  ([détails](guide-cluster.md#mettre-à-jour)).
- Mettez aussi à jour le programme de votre poste : `sudo ruche update` s'il y est installé.

### Plusieurs machines reliées

La clé et le téléphone déclarés sur une machine valent sur toutes celles du
[cluster](guide-cluster.md) : le port 30000 s'ouvre sur chacune, sur son réseau local. Ajoutez-la
seulement à votre poste (`ruche cible add pc ruche1.…`) et ouvrez le port dans son pare-feu. Une clé
retirée ou un téléphone réinitialisé l'est aussi partout, dès que l'autre machine est joignable.

Une machine qui [entre dans le cluster](guide-cluster.md) avec ses services n'y apporte pas ses
personnes : une clé déclarée seulement sur elle cesse d'y être admise. Déclarez-la d'abord sur le
maître.

Une machine en mode sauvegarde ne peut pas vérifier un nouveau code : à distance, on ne fait alors
qu'y lire. `ruche node sauver` se lance sur la machine même.

### Un serveur loué, à travers une machine de la maison

Le port 30000 n'existe pas sur Internet : on va donc à ionos **en passant par dsm01**, par le lien du
cluster. Rien à ouvrir, ni à déclarer sur ionos :

```sh
ruche cible add ionos --par dsm01     # `ionos` est son nom dans le cluster
ruche --sur ionos status
```

- dsm01 porte les octets, sans pouvoir les lire ni les changer : votre poste et ionos se vérifient
  l'un l'autre, comme en direct.
- La première commande retient la clé d'ionos que connaît dsm01, et l'affiche. Pour ne pas s'y fier,
  donnez la carte vous-même : `ruche cible add ionos ruche1.… --par dsm01`.
- Le code du téléphone ne va qu'à dsm01, qui l'atteste à ionos. Piraté, ionos ne peut pas se le faire
  donner ; Ruche refuse aussi de lui envoyer les parts de la clé maître. Dans un script, donnez le
  code avant : `ruche --sur dsm01 mfa code`.
- Ne joignez pas un témoin en direct si vous pouvez passer par une machine de confiance : en direct,
  rien ne vous protège s'il est piraté et se fait passer pour elle.
- La machine du milieu doit être de confiance. Un témoin piraté ne mène à aucune autre machine.

Mettez d'abord toutes les machines à jour : Ruche refuse la première clé (`R1523`) tant qu'une
machine reliée ne saurait pas la lire. Ensuite, aucune ne revient à une version plus ancienne.

### Depuis l'extérieur de chez vous

Fermé tant que vous ne le demandez pas. Pour administrer dsm01 sans être sur son réseau local :

```sh
ruche --sur dsm01 admin exterieur oui     # demande un code de moins de 5 minutes
ruche cible add dehors ruche1.… --adresse dsm01.example.org:443     # sa carte, son adresse publique
ruche --sur dehors status
```

- Rien de plus à ouvrir : c'est le 443 de vos sites. Il doit arriver à Ruche sans être déchiffré en
  chemin (pas de Cloudflare en mode proxy, ni de Traefik devant).
- Mêmes clés, même code du téléphone. Une clé inconnue est refusée pendant la poignée de main TLS.
- Ce que vous y perdez : l'invisibilité. Qui parle ce protocole au 443 sait qu'un Ruche y répond.
- `ruche --sur dsm01 admin exterieur non` referme, et coupe ce qui y passait. `ruche admin` dit où
  vous en êtes. Le réglage vaut pour cette machine seulement.
- Pour un serveur loué, passez encore par dsm01 : `ruche cible add ionos --par dehors --remplacer`.

### Un robot qui déploie (GitOps)

Le plus simple est que Ruche lise lui-même le dépôt, sans robot ni port ouvert :
[Déployer depuis un dépôt Git](guide-depot-git.md). Un robot sert si votre outil doit agir lui-même.

Un robot a sa propre clé, et ne donne pas de code du téléphone. En échange, il n'a que le droit
`membre`, dans les namespaces que vous nommez : il ne crée ni personne, ni droit, ni accès (`R1809`).
Il ne lance pas de copie, ne restaure rien, et ne change pas `[sauvegarde]` (`R1709`).

Créez sa clé sur votre poste, avec une phrase de passe tirée au hasard :

```sh
ruche --cle robot.cle cle creer
```

```toml
# robot.toml
api = "ruche/v1"
kind = "personne"
name = "robot-site"
namespace = "plateforme"
robot = true
cles = ["ruche-cle1.…"]
```

```toml
# robot-droit.toml
api = "ruche/v1"
kind = "droit"
name = "robot-site"
namespace = "maison/site"
personne = "robot-site"
droits = ["membre"]
```

Rangez le contenu de `robot.cle` et sa phrase dans les secrets de votre outil, jamais dans git, puis
effacez le fichier. Dans GitHub Actions, avec l'accès de l'extérieur ouvert et le binaire `ruche`
installé :

```yaml
- env:
    CLE: ${{ secrets.RUCHE_CLE }}
    PHRASE: ${{ secrets.RUCHE_PHRASE }}
  run: |
    umask 077
    export XDG_RUNTIME_DIR="$(mktemp -d)"
    printf '%s\n' "$CLE" > "$RUNNER_TEMP/robot.cle"
    printf '%s\n' "$PHRASE" | ruche --cle "$RUNNER_TEMP/robot.cle" cle ouvrir
    ruche cible add dsm01 ruche1.… --adresse dsm01.example.org:443
    ruche --cle "$RUNNER_TEMP/robot.cle" --sur dsm01 apply -f ruche/site.toml
```

Un exécuteur installé chez vous évite d'ouvrir l'accès de l'extérieur.

**Ce qu'un dépôt git piraté permet encore** : changer les services de ces namespaces, donc aussi leur
faire lire et envoyer les secrets qui s'y trouvent. Donnez à chaque robot un seul projet.

## 3. Clé perdue ou volée

| Cas | Que faire |
|---|---|
| poste perdu ou volé | retirez sa clé de `cles` avec la clé de secours : `ruche --cle /media/usb/ruche.cle --sur dsm01 apply -f romeo.toml`. Ses connexions sont coupées aussitôt |
| phrase de passe oubliée | pareil, puis `ruche cle creer` dans un autre fichier ou après avoir effacé l'ancien |
| téléphone perdu | sur la machine : `sudo ruche mfa reinitialiser romeo`, puis une nouvelle invitation |
| toutes les clés perdues | sur la machine, en root : déclarez une nouvelle clé |

## 4. Ce qui protège ce port

- **Il n'existe pas sur Internet**, sauf si vous ouvrez [l'accès de l'extérieur](#depuis-lextérieur-de-chez-vous). Ruche n'écoute que sur les adresses privées de la machine, et
  coupe sans un mot ce qui ne vient pas d'une adresse privée, ou vient d'un conteneur. Sans clé
  déclarée, il n'écoute nulle part.
- **Rien ne s'intercepte.** Votre poste connaît d'avance la clé de la machine, et elle la vôtre. Une
  autre machine à la même adresse est reconnue (`R1822`) avant que quoi que ce soit ne lui soit envoyé.
- **Une clé de machine n'administre rien**, et une clé de personne ne rejoint pas le cluster.
- **Tout est inscrit à l'audit**, refus compris, avec la personne, l'empreinte de la clé et l'adresse.
  Une clé inconnue n'arrive pas jusque-là : `ruche logs` la signale, une fois par minute au plus.

Ce que cela n'empêche pas : un poste infecté pendant que vous travaillez peut agir à votre place.

## 5. Réglages et pannes

Sur la machine, `systemctl cat ruche` montre les réglages. Ajoutez l'une de ces options à la fin de
la dernière ligne `ExecStart=`, dans le fichier nommé au-dessus d'elle ; `ruche install` la gardera :

- `--admin 30005` change de port (30010 à 30299 sont réservés aux portes `tls`) ;
- `--admin 192.168.1.20:30000` n'écoute que sur cette adresse : utile si votre réseau local passe
  par un pont que Ruche prend pour un réseau de conteneurs ;
- `--admin non` ferme tout.

Puis `sudo systemctl daemon-reload && sudo systemctl restart ruche`, et `sudo ruche unlock` si
`ruche status` le demande. Une adresse publique est refusée.

| Message | Cause probable |
|---|---|
| `R1821` ne répond pas | pas sur le même réseau, pare-feu de la machine, ou aucune clé déclarée |
| `R1822` ce n'est pas la bonne machine | adresse reprise par une autre, ou Ruche réinstallé : comparez les empreintes |
| `R1823` refuse cette clé | clé absente de `cles` ; `ruche cle` affiche la vôtre |
| `R1814`, `R1824` ne se fait pas à distance | lancez la commande sur la machine même ; ou Ruche y est plus ancien que sur votre poste |
| `R1809` un robot ne touche ni… | ce changement se fait avec votre propre clé |
| `R1815` mise à jour impossible ou échouée | le message dit pourquoi ; l'ancienne version tourne toujours |
| `R1813` administration fermée ici | la machine est réglée avec `--admin non` |
| `R1804` un témoin ne vérifie pas le code | passez par une machine de confiance : `--par` |
| `R1806` pas joignable d'ici | la machine du milieu n'est pas reliée à l'autre : `ruche --sur dsm01 node` |
| `R1800` code demandé | second facteur pas encore enregistré, ou commande sans terminal |
| l'adresse de la machine a changé | `ruche cible add dsm01 <carte> --adresse <nouvelle> --remplacer` ; une adresse fixe dans la box l'évite |
| `R1807` cette machine est neuve | elle attend `ruche --sur <machine> init` |
| `R1808` pendant `init` | la machine a déjà sa clé maître, ou un autre poste a relancé `init` : le message dit lequel, et si les parts affichées sont à détruire |

