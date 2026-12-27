# Relier plusieurs machines

Exemple de bout en bout : **dsm01**, à la maison, sera le maître ; **pc**, à la maison aussi ;
**ionos**, un serveur loué, le seul exposé sur Internet.

> **Ce que fait cette version** : les machines se relient, se reconnaissent et se surveillent.
> Chacune garde encore ses propres services et réglages. La copie de l'état, la reprise du
> maître et le choix de la machine d'un service arrivent dans les versions suivantes.

## Avant de commencer

- Ruche installé et démarré sur chaque machine : [guide d'installation](guide-installation.md).
- Les machines qui **rejoignent** n'ont encore aucun service. dsm01 peut avoir les siens : rien
  n'y est touché.
- Pour chaque paire de machines, **une seule** doit pouvoir joindre l'autre sur le port 443.
  Ici, ionos est joignable de partout, et dsm01 et pc se voient dans la maison : **aucun port à
  ouvrir sur la box**. Chez l'hébergeur, ouvrez 443/tcp vers ionos dans le panneau.

## Relier, à la main

Chaque machine a une **carte** : sa clé publique et ses adresses. On donne à chacune la carte de
l'autre.

```console
dsm01$ sudo ruche node carte
ruche1.9sX…Qk

ionos$ sudo ruche join ruche1.9sX…Qk
  sudo ruche node add <nom> ruche1.bT4…zA      ← la commande à lancer sur dsm01

dsm01$ sudo ruche node add ionos ruche1.bT4…zA --temoin
```

De même pour pc, sans `--temoin`. Le lien se fait ensuite seul, en une minute au plus :

```console
dsm01$ ruche node
NOM    RÔLE    ÉTAT             VERSION
dsm01  maître  présent (ici)    0.2.0
pc     second  présent (2 ms)   0.2.0
ionos  témoin  présent (24 ms)  0.2.0
```

`--temoin` est à mettre pour un serveur loué : il votera et gardera ses services, mais ne pourra
ni ouvrir les secrets des autres ni leur donner d'ordres.

### Copier les cartes sans se faire piéger

Une carte n'est **pas secrète** : la voler ne donne aucun accès, il faudrait la clé privée, qui ne
quitte jamais sa machine. Mais si quelqu'un la **remplaçait** par la sienne en chemin, c'est sa
machine que vous inscririez. Copiez-la donc d'un terminal SSH à l'autre, et comparez les
empreintes que les deux commandes affichent.

## Relier depuis un dépôt git ou Ansible

Tout se fait sans question posée, sans secret, et se relance sans effet.

**Avec Ansible**, dans l'[inventaire](../deploy/ansible/inventaire.exemple.yml), mettez le nom de la
machine maître dans `ruche_maitre`, et `ruche_temoin: true` sous le serveur loué, puis :

```sh
ansible-playbook installer.yml     # si Ruche n'est pas encore installé
ansible-playbook relier.yml
```

Chaque machine prend le début de son nom d'inventaire (`pc.example.org` devient `pc`) ; pour un
inventaire en adresses IP, ou pour choisir, ajoutez `ruche_nom: pc` sous elle.

Les cartes sont lues par SSH, qui vérifie déjà chaque serveur.

**Avec un fichier dans un dépôt**, `machines.toml` :

```toml
[machines.dsm01]
carte = "ruche1.9sX…Qk"

[machines.ionos]
carte = "ruche1.bT4…zA"
temoin = true
```

```sh
sudo ruche node apply -f machines.toml     # sur dsm01
sudo ruche join ruche1.9sX…Qk              # sur chaque autre machine, une fois
```

- Une erreur dans le fichier : rien ne change.
- Une machine **retirée** du fichier, ou dont la **clé a changé**, est seulement signalée. Ajoutez
  `--retirer` pour l'exclure ou la remplacer (Ansible : `-e ruche_retirer=true`).
- **Qui peut modifier ce fichier peut faire entrer une machine dans le cluster.** Protégez la
  branche et faites relire les changements.

## Adresses

Ruche devine les adresses de la carte : les noms de vos portes, puis les adresses des cartes
réseau. Pour les choisir, une fois pour toutes :

```sh
sudo ruche node carte --adresse maison.example.org --adresse 192.168.50.20
```

Sur la machine maître, cela corrige aussi l'adresse que les autres ont apprise. Sur une autre,
redonnez ensuite sa nouvelle carte au maître : `ruche node add <nom> <carte>`.

## Retirer une machine

```sh
sudo ruche node evict pc     # sur dsm01
```

Sa clé n'ouvre plus rien, aussitôt. Ses services et ses données restent sur elle. Si elle était
éteinte, lancez la même commande sur elle à son retour pour qu'elle oublie le cluster.

**Machine réinstallée** : sa clé a changé, `node add` la refuse d'abord (`R1505`). Vérifiez que
c'est bien elle, puis relancez avec `--remplacer`.

## Ce qui protège le lien

- TLS 1.3, où chaque côté prouve sa clé. Aucun réglage ne le désactive, il n'existe pas de mode en
  clair.
- Qui connaît l'adresse, le port et même toutes les cartes est refusé pendant la poignée de main.
- Quelqu'un placé entre deux machines ne lit rien et ne peut rien changer. Il voit seulement
  qu'elles se parlent, et combien.
- Limite : une machine piratée, ou l'hébergeur d'un serveur loué, peut lire ce que **cette**
  machine déchiffre. N'y placez que des services dont les secrets peuvent y vivre.

La clé d'une machine est dans `/var/lib/ruche/noeud.cle`, lisible par root seul. Ne la copiez pas :
deux machines avec la même clé se gênent, et Ruche le signale (`R1504`).

## Un port réservé, si besoin

Les liens passent par le 443, avec les sites. Pour les en séparer :

```sh
sudo ruche node port ionos 30001     # 443 pour revenir
```

Ouvrez alors 30001/tcp dans le pare-feu de la machine et chez l'hébergeur. Le 443 reste en secours.

## Rétablir le maître depuis une sauvegarde

Rien de plus à faire : son registre l'emporte sur celui des autres machines, même plus récent. Les
machines inscrites **depuis** la sauvegarde sont à inscrire à nouveau, et celles **exclues** depuis
à exclure à nouveau : vérifiez `ruche node`.

## En cas de problème

| `ruche node` montre | À vérifier |
|---|---|
| `attend d'être inscrite` | `ruche node add` n'a pas été lancé sur la machine maître, ou avec une autre carte |
| `absent` | la machine est éteinte, ou aucune des deux ne joint l'autre : port 443, adresses (`ruche node --json`) |
| `refusé : une autre machine utilise déjà l'identité` | le disque a été copié : arrêtez l'une des deux |
| `refusé : versions trop éloignées` | mettez Ruche à jour, une machine à la fois |

Le détail des essais de connexion est dans `ruche logs --niveau detail`.
