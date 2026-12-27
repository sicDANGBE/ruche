# Administrer Ruche depuis votre poste, sans SSH

`ruche --sur dsm01 status` : la commande part de votre poste et s'exécute sur dsm01, par un port
réservé (30000) qui n'existe que sur le réseau local.

**Gardez un accès de secours** (écran et clavier, console de l'hébergeur, ou SSH) : mettre à jour
le système, réparer un disque ou un Ruche qui ne démarre plus se fait toujours sur la machine. Mettre
à jour Ruche aussi, pour l'instant.

## 1. Mise en place, une fois

Ruche doit être installé des deux côtés ; sur le poste, le binaire suffit.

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
  autre machine à la même adresse est reconnue (`R1622`) avant que quoi que ce soit ne lui soit envoyé.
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

Puis `sudo systemctl daemon-reload && sudo systemctl restart ruche`, et `sudo ruche unlock`. Une
adresse publique est refusée.

| Message | Cause probable |
|---|---|
| `R1621` ne répond pas | pas sur le même réseau, pare-feu de la machine, ou aucune clé déclarée |
| `R1622` ce n'est pas la bonne machine | adresse reprise par une autre, ou Ruche réinstallé : comparez les empreintes |
| `R1623` refuse cette clé | clé absente de `cles` ; `ruche cle` affiche la vôtre |
| `R1600` code demandé | second facteur pas encore enregistré, ou commande sans terminal |
| l'adresse de la machine a changé | `ruche cible add dsm01 <carte> --adresse <nouvelle> --remplacer` ; une adresse fixe dans la box l'évite |

Pas encore possible : administrer le VPS à travers le cluster, installer une machine sans SSH, mettre
Ruche à jour à distance, et administrer depuis l'extérieur du réseau local.
