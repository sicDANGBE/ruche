# Administrer Ruche depuis votre poste, sans SSH

`ruche --sur dsm01 status` : la commande part de votre poste et s'exécute sur dsm01, par un port
réservé (30000) qui n'existe que sur le réseau local.

**Gardez un accès de secours** (écran et clavier, console de l'hébergeur, ou SSH) : mettre à jour
le système, réparer un disque ou un Ruche qui ne démarre plus se fait toujours sur la machine. Mettre
à jour Ruche aussi, pour l'instant.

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
| modifier | en plus, un code du téléphone, valable 8 heures pour cette clé |
| personnes, droits, second facteur, machines, `rekey` | un code de moins de 5 minutes |
| `unlock` | votre clé et 2 parts, sans code : verrouillé, Ruche ne peut pas le vérifier |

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

### Plusieurs machines reliées

La clé et le téléphone déclarés sur une machine valent sur toutes celles du
[cluster](guide-cluster.md) : le port 30000 s'ouvre sur chacune, sur son réseau local. Ajoutez-la
seulement à votre poste (`ruche cible add pc ruche1.…`) et ouvrez le port dans son pare-feu. Une clé
retirée ou un téléphone réinitialisé l'est aussi partout, dès que l'autre machine est joignable.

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

## 3. Clé perdue ou volée

| Cas | Que faire |
|---|---|
| poste perdu ou volé | retirez sa clé de `cles` avec la clé de secours : `ruche --cle /media/usb/ruche.cle --sur dsm01 apply -f romeo.toml`. Ses connexions sont coupées aussitôt |
| phrase de passe oubliée | pareil, puis `ruche cle creer` dans un autre fichier ou après avoir effacé l'ancien |
| téléphone perdu | sur la machine : `sudo ruche mfa reinitialiser romeo`, puis une nouvelle invitation |
| toutes les clés perdues | sur la machine, en root : déclarez une nouvelle clé |

## 4. Ce qui protège ce port

- **Il n'existe pas sur Internet.** Ruche n'écoute que sur les adresses privées de la machine, et
  coupe sans un mot ce qui ne vient pas d'une adresse privée, ou vient d'un conteneur. Sans clé
  déclarée, il n'écoute nulle part.
- **Rien ne s'intercepte.** Votre poste connaît d'avance la clé de la machine, et elle la vôtre. Une
  autre machine à la même adresse est reconnue (`R1822`) avant que quoi que ce soit ne lui soit envoyé.
- **Une clé de machine n'administre rien**, et une clé de personne ne rejoint pas le cluster.
- **Tout est inscrit à l'audit**, refus compris, avec la personne, l'empreinte de la clé et l'adresse.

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
| `R1804` un témoin ne vérifie pas le code | passez par une machine de confiance : `--par` |
| `R1806` pas joignable d'ici | la machine du milieu n'est pas reliée à l'autre : `ruche --sur dsm01 node` |
| `R1800` code demandé | second facteur pas encore enregistré, ou commande sans terminal |
| l'adresse de la machine a changé | `ruche cible add dsm01 <carte> --adresse <nouvelle> --remplacer` ; une adresse fixe dans la box l'évite |
| `R1807` cette machine est neuve | elle attend `ruche --sur <machine> init` |
| `R1808` pendant `init` | la machine a déjà sa clé maître, ou un autre poste a relancé `init` : le message dit lequel, et si les parts affichées sont à détruire |

Pas encore possible : mettre Ruche à jour à distance, et administrer depuis l'extérieur du réseau local.
