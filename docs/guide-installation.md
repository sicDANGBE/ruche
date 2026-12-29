# Installer, mettre à jour, retirer Ruche

Ruche est un seul binaire. Il s'installe lui-même : ni Ansible, ni paquet, ni
fichier de configuration à écrire.

## Installer

```sh
curl -fsSL https://github.com/sicDANGBE/ruche/releases/latest/download/install.sh | sudo sh
```

Le script télécharge le binaire, compare son empreinte SHA-256, puis lance
`ruche install`. Sans passer par lui :

```sh
curl -fLO https://github.com/sicDANGBE/ruche/releases/latest/download/ruche-x86_64   # ou ruche-aarch64
chmod +x ruche-x86_64 && sudo ./ruche-x86_64 install
```

`ruche install` contrôle la machine, puis fait tout ceci :

| | |
|---|---|
| `/usr/local/bin/ruche` | le binaire |
| `/var/lib/ruche.img`, monté sur `/var/lib/ruche` | toutes les données, dans un fichier de taille fixe : Ruche ne peut pas remplir le disque du système |
| `ruche.service`, `var-lib-ruche.mount` | les unités systemd, actives au démarrage |
| la clé maître | créée, ses 3 parts affichées une fois, Ruche déverrouillé |

Il ne touche ni au pare-feu, ni aux partitions existantes, ni à un Kubernetes en
place. Si un pare-feu est actif, il écrit les règles à ajouter.

Ensuite, déclarez un [disque de sauvegarde](guide-sauvegarde.md#1-le-premier-disque) : sans lui, un
disque en panne emporte vos données. Pour remplacer un serveur, perdu ou non, installez Ruche sur le
neuf sans rien déclarer, puis [restaurez l'ancien](guide-sauvegarde.md#5-déménager-sur-un-serveur-neuf).

### Options

Avec le script, elles se placent après `-s --` : `… | sudo sh -s -- --taille 40G`.

| Option | Rôle |
|---|---|
| `--verifier` | contrôle la machine et s'arrête là |
| `--taille 40G` | espace réservé ; sinon 20 Gio, ou moins sur un petit disque (5 Gio au moins, en laissant 20 % libres) |
| `--disque CHEMIN` | données dans un autre fichier, ou sur un disque ou un volume LVM **vierge**, conseillé en production |
| `--allow-unencrypted-disk` | accepte un disque sans LUKS, sans poser la question |
| `--https`, `--http` | adresses d'écoute, `0.0.0.0:443` et `0.0.0.0:80` sinon |
| `--acme-contact mailto:…` | adresse prévenue par Let's Encrypt |
| `--miroir registre=url` | miroir de registre, répétable |
| `--rejoindre CARTE` | relie la machine à un cluster, sans rien afficher de secret |
| `--admin CLÉ` | machine neuve : sa clé maître se crée ensuite depuis votre poste |

Sans terminal (cloud-init, script), tout est installé sauf la clé maître : ses parts
finiraient dans un journal, sur le disque qu'elles protègent. Terminez par
`sudo ruche install` dans un terminal, ou donnez dès le départ `--admin` ou `--rejoindre` :
[installer sans SSH](guide-acces-distant.md#installer-une-machine-sans-ssh).

## Mettre à jour

```sh
sudo ruche update
```

| Commande | Effet |
|---|---|
| `sudo ruche update` | passe à la dernière version publiée |
| `ruche --sur dsm01 update` | met à jour dsm01 [depuis votre poste](guide-acces-distant.md#mettre-ruche-à-jour) |
| `ruche update --verifier` | dit s'il y en a une plus récente, sans rien modifier |
| `sudo ruche update 0.4.1` | passe à cette version |

1. Elle télécharge le programme et vérifie qu'il est signé par une clé que Ruche connaît déjà.
2. Elle remplace le binaire et la complétion, et redémarre Ruche, qui revient déverrouillé.

La complétion suit pour bash, et pour zsh ou fish si vous l'y avez installée. Pour ne mettre à
jour qu'elle : `sudo ruche completion --mettre-a-jour`, puis ouvrez un nouveau terminal.

Si Ruche était verrouillé, ou plus ancien que cette possibilité, elle demande 2 parts de la clé
**avant** de toucher à quoi que ce soit, et les vérifie.

Les données, les réglages et les conteneurs restent. Les sites restent ouverts. Si
[l'entrée des visiteurs](#deux-services-sur-la-machine) a changé, elle redémarre aussi : les visiteurs
attendent un instant, et une réponse de plus d'une seconde peut être coupée. `ruche update` ne
revient jamais à une version plus ancienne.

Une copie ou une restauration en cours finit d'abord : la commande le dit et attend, une heure au plus. Coupée après cette heure, une restauration est à relancer.
Ensuite, elle la coupe : une copie prévue repart seule, les copies d'avant sont intactes.

- **Jusqu'à la 0.3.0, `ruche update` n'existe pas** : relancez la commande d'installation, elle
  fait la même mise à jour. Elle marche toujours.
- Plusieurs machines : lancez-la sur le maître, [les autres suivent](guide-cluster.md#mettre-à-jour).
- Si le disque de Ruche a disparu ou ne se lit plus, la commande s'arrête : elle ne
  repart jamais d'un disque vide à la place du vôtre.
- Depuis un script, si des parts sont nécessaires : envoyez-en 2 sur l'entrée de
  `ruche update`, une par ligne.
- `--rester-verrouille` fait oublier la clé. Les sites déjà servis restent ouverts, mais rien
  d'autre ne marche jusqu'à `ruche unlock`.
- Revenir à une version plus ancienne : `sudo systemctl stop ruche ruche-entree`, puis son
  `ruche install`, puis `sudo ruche unlock`. Sans l'arrêt, la 0.4.0 trouve le port 443 déjà pris, et
  la 0.3.0 fait planter systemd : il faut alors éteindre la machine. Remplacer le seul binaire ne suffit pas, Ruche refuserait de démarrer.
- **Pas de retour à la 0.4.0** ni avant dès que vous avez déclaré un `disque`, ou un service avec
  `[sauvegarde]`, `type` ou `ephemere` : elle ne sait pas lire cet état, même si vous les retirez
  ensuite. Les autres cas sont dans le [journal des versions](../CHANGELOG.md).
- **Retour à la 0.5.0** : même marche à suivre, tant que rien de ce que cite
  « À faire en mettant à jour », dans le [journal des versions](../CHANGELOG.md), n'a servi. Attendez que la mise à jour
  se dise réussie avant de vous en servir : dans les 5 premières minutes, un retour automatique trouverait un état que la 0.5 ne lit pas.
- Une installation faite par le playbook Ansible ou à la main se met à jour de la même façon.
- Le téléchargement ne passe pas par un proxy HTTP.

`ruche update` refuse donc un programme déposé par un compte GitHub piraté. **La première
installation**, par `curl`, compare seulement une empreinte prise au même endroit : elle
protège d'un téléchargement abîmé, pas d'un compte piraté.

## Deux services sur la machine

| Service | Rôle | S'il s'arrête |
|---|---|---|
| `ruche` | reçoit les ordres, garde la clé maître et les données, lance les conteneurs | les sites continuent, rien ne change et un conteneur qui tombe n'est pas relancé |
| `ruche-entree` | reçoit les visiteurs, sans root, sans la clé maître ni les données | il revient en moins d'une seconde avec ses derniers réglages ; seules les visites en cours sont perdues |

- Journal de l'entrée : `ruche logs`, avec celui de Ruche. Si `ruche` est arrêté :
  `sudo journalctl -u ruche-entree`.
- Couper les sites aussi : `sudo systemctl stop ruche ruche-entree`.
- Machines reliées : passer un visiteur d'une machine à l'autre demande `ruche` sur les deux. S'il est
  arrêté sur l'une, chacune sert encore ses propres sites à ceux qui arrivent chez elle.
- Un certificat ne se renouvelle que si `ruche` tourne et est déverrouillé.
- Le compte Linux `ruche-entree` n'a ni mot de passe ni dossier. `ruche uninstall` le retire.
- Une installation par le playbook Ansible, ou `ruche server` lancé à la main, garde un seul
  programme.

## Sur un PC ou chez un hébergeur

- **PC chez vous** : une box n'envoie le port 443 qu'à une seule machine. Si un autre
  serveur le reçoit déjà, les sites du PC n'auront pas de certificat Let's Encrypt.
- **PC éteint ou redémarré** : lancez `sudo ruche unlock` avec 2 parts à chaque démarrage.
- **Docker à côté** : les deux cohabitent. Mais si le module `br_netfilter` est chargé
  (`lsmod | grep br_netfilter`), Docker coupe les liaisons entre les services d'un même
  projet. Rétablissez-les par cette règle, à remettre après un redémarrage de la machine :

  ```sh
  sudo iptables -I DOCKER-USER -s 10.88.0.0/16 -d 10.88.0.0/16 -j ACCEPT
  ```

- **Podman** : son réseau par défaut est celui de Ruche, 10.88.0.0/16. `ruche install`
  refuse tant qu'il est en service.
- **VPS** : ouvrez aussi le port 443 dans le pare-feu de l'hébergeur, que Ruche ne voit pas.

## Donner plus de place

Pendant que Ruche tourne, sans arrêt ni `ruche unlock`. L'espace ne se réduit pas.

| Données sur | Commande |
|---|---|
| un fichier (défaut) | `sudo ruche install --taille 40G` |
| un volume LVM | `sudo lvextend -r -L +20G /dev/vg0/ruche` |
| un disque agrandi chez l'hébergeur | `sudo ruche install --taille 1G` (il prend tout le disque) |

## Changer de disque

Demande un arrêt des services. Pour changer de **serveur**, prenez plutôt
[une sauvegarde](guide-sauvegarde.md#5-déménager-sur-un-serveur-neuf).

1. `sudo ruche uninstall` : arrête tout, garde les données.
2. Copiez-les, en root :

   ```sh
   # vers un fichier sur un autre disque
   cp --sparse=never /var/lib/ruche.img /srv/ssd/ruche.img
   # ou vers un volume LVM ou un disque vierge, au moins aussi grand
   dd if=/var/lib/ruche.img of=/dev/vg0/ruche bs=4M conv=fsync status=progress
   ```

3. `mv /var/lib/ruche.img /var/lib/ruche.img.ancien`, à effacer une fois les services
   vérifiés.
4. Relancez la commande d'installation avec `--disque` et le nouveau chemin, puis
   `ruche unlock`. Sur un disque plus grand, `ruche install --taille 1G` prend
   ensuite toute la place.

## Limiter la taille des volumes

Un service ne dépasse pas le `size` de ses volumes : le noyau l'impose, avec les quotas
d'ext4. `ruche install` les active en préparant le disque : une nouvelle installation
n'a rien à faire.

Un disque installé avant cette version continue sans plafond, et `ruche status`
l'indique par « taille non imposée ». Mettre à jour n'arrête aucun service et n'y change
rien, car les quotas ne s'ajoutent que disque démonté. Pour les activer, les services
s'arrêtent un moment :

1. [sauvegardez vos données](guide-sauvegarde.md#3-copier) ;
2. `sudo ruche uninstall` : arrête tout, garde les données ;
3. relancez la commande d'installation, avec vos options, puis `sudo ruche unlock`.

`size` limite aussi le nombre de fichiers et de dossiers : un par tranche de 16 Kio, et jamais moins
de 1024. Un volume de 1 Gio en permet donc 65 536. Sans cela, des millions de fichiers vides
empêcheraient tous les autres services d'en créer. Le plafond se pose au prochain lancement de
chaque instance.

Un volume qui dépasse déjà son `size` ou ce nombre n'est ni vidé ni bloqué : il reste sans plafond et
`ruche status` le signale.

Le noyau doit avoir le module `quota_v2`. Debian l'a. Ubuntu l'a avec le paquet
`linux-generic`, mais pas avec le noyau allégé des images cloud : `ruche install` le dit
et n'active rien. **Une fois les quotas activés, gardez un noyau qui a ce module**, sinon
le disque ne se monte plus. Pour revenir en arrière, disque démonté :
`sudo tune2fs -O ^quota,^project /var/lib/ruche.img`.

## Retirer

```sh
sudo ruche uninstall                      # garde les données, `ruche install` les reprend
sudo ruche uninstall --effacer-donnees    # efface tout, sans retour ; pas les disques de sauvegarde
```

## Et avec Kubernetes ?

| | Ruche | k3s | kubeadm |
|---|---|---|---|
| Installer un nœud | une commande | une commande | un moteur de conteneurs et trois paquets, puis `kubeadm init`, puis une extension réseau |
| Mettre à jour | la même commande, réglages gardés | la même commande, en redonnant ses options, sinon elles sont perdues | `kubeadm upgrade`, puis kubelet, sur chaque nœud |
| Après un redémarrage de la machine | `ruche unlock` avec 2 parts | rien à faire | rien à faire |
| Plusieurs nœuds | pas encore | oui | oui |

Le déverrouillage est le prix d'un choix : la clé qui protège secrets et volumes n'est
jamais écrite sur la machine. Par défaut, Kubernetes garde ses secrets en clair dans
sa base.
