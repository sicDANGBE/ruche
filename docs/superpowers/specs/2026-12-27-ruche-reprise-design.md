# Ruche : survivre à un plantage et se mettre à jour sans couper les sites (conception)

- Date : 2026-12-27
- Statut : **validé par romeo le 2026-12-27**. Plan : `docs/superpowers/plans/2026-12-27-ruche-reprise.md`.
  Un essai jetable a prouvé le mécanisme (§3).
- Origine : point 2 de l'étude des leçons de Kubernetes, choisi par romeo le 2026-12-27.
- Complète la spec du 2026-12-19 (§8.2, points 1 et 9) et change le §5 de celle du cluster
  (« après chaque redémarrage » devient « après chaque redémarrage **de la machine** »).

## 1. Ce qu'on veut

1. Si le programme Ruche plante, il revient seul, **déverrouillé**, et les sites HTTPS aussi.
2. `ruche unlock` ne sert plus qu'après un redémarrage de la machine, ou un arrêt voulu.
3. Pendant une mise à jour, **aucun visiteur n'est refusé** : au pire il attend un instant.
   `ruche install` ne demande plus de parts quand Ruche est déjà déverrouillé.
4. La clé maître ne touche jamais le disque.

**Pas dans cette livraison** : déverrouiller seul après un redémarrage de la machine (TPM),
garder les transferts en cours pendant une mise à jour (§7), détecter un Ruche figé qui ne
plante pas.

## 2. Aujourd'hui

Les conteneurs survivent déjà à un plantage. La clé maître, elle, n'est que dans la mémoire du
programme : elle disparaît avec lui. Ruche redémarre au bout de 2 s, mais verrouillé, donc
sans pouvoir ouvrir les certificats : **les sites restent coupés jusqu'à `ruche unlock`**.

## 3. L'idée, et ce que l'essai a montré

systemd peut garder pour un programme des « descripteurs » : un port ouvert, une zone de
mémoire. Il les rend au programme quand il le relance. Ruche y dépose :

- **la clé maître**, dans une zone de mémoire secrète du noyau (`memfd_secret`), qui ne va
  jamais dans le fichier d'échange (swap) et que `read` ne sait pas lire ;
- **le port 443**, qui reste ouvert : les visiteurs qui arrivent pendant la relance patientent.

Essai du 2026-12-27 : le vrai Ruche, modifié, sous systemd 255 (Ubuntu 24.04, noyau 6.8), un
site avec certificat, une visite toutes les 0,1 s. La machine virtuelle tournait sans
accélération matérielle : les attentes sont plus longues que sur une vraie machine.

| Plantage brutal (`kill -9`) | Refusés ou en erreur | Attente la plus longue | Après |
|---|---|---|---|
| aujourd'hui | toutes les visites | sans fin | verrouillé, HTTPS mort |
| clé gardée | toutes pendant 2,7 s | 0,2 s | déverrouillé |
| clé et port gardés, relance après 2 s | la visite en cours (1) | 3,7 s | déverrouillé |
| **clé et port gardés, relance après 0,1 s** | la visite en cours (1) | **1,4 s** | déverrouillé |

| Autres cas | Résultat |
|---|---|
| Mise à jour (binaire remplacé, `systemctl restart`) | **0 visite refusée**, 4,3 s d'attente au pire, sans `unlock` ; un téléchargement en cours est coupé |
| Conteneur du site | le même avant et après, dans tous les cas |
| `systemctl daemon-reexec`, puis plantage | la réserve tient |
| `systemctl stop`, puis `start` | réserve vidée, Ruche verrouillé |
| 8 plantages de suite, limite par défaut de systemd | **systemd abandonne : Ruche arrêté, réserve vidée**. À régler (§5) |
| 12 plantages de suite, sans cette limite | Ruche revient à chaque fois, déverrouillé |
| Retour à l'ancien binaire sans remettre l'ancienne unité | **la clé passe dans les nouveaux conteneurs, et le 443 est bloqué**. À empêcher (§5) |
| Retour à l'ancien binaire avec son ancienne unité | réserve vidée, tout marche, `unlock` demandé comme avant |

Pas essayé : Debian 13 (dsm01), Ubuntu plus récent que 24.04 (PC), arm64, une vraie machine.

## 4. Le prix en sécurité

**Ce qui ne change pas.**
- Machine éteinte, volée ou redémarrée : la clé a disparu, il faut 2 parts.
- Un compte ordinaire ou un conteneur ne peut pas atteindre la réserve.
- Quelqu'un qui est **root** pendant que Ruche est déverrouillé peut déjà prendre la clé dans
  la mémoire du programme. Vérifié à l'essai. Il peut aussi la prendre dans la réserve, par un
  appel système réservé à root (ouvrir le fichier depuis `/proc` est refusé).

**Ce qui se dégrade.**

| Avant | Après |
|---|---|
| Un plantage efface la clé | La clé reste en mémoire tant que systemd relance Ruche |
| Un root qui remplace le binaire obtient un Ruche verrouillé, jusqu'au prochain `unlock` | Il obtient la clé tout de suite. Il pouvait déjà la lire autrement |
| Qui sait faire planter Ruche à distance le bloque, et n'a qu'un essai | Les sites reviennent, mais il peut recommencer |
| Mettre à jour demande 2 parts | Il suffit d'être root sur la machine |

**Ce qu'on ajoute en échange.**
- **Pas de clé dans un vidage mémoire.** Si l'administrateur active les vidages, un plantage
  écrit aujourd'hui la clé sur le disque (vérifié). Ruche les interdira pour son processus.
- **Tout est tracé** : chaque reprise écrit une ligne d'audit (heure, version). `ruche status`
  affiche « repris après un plantage », avec le nombre depuis le dernier démarrage voulu.
- **Verrouiller à la main** : `systemctl stop ruche` vide la réserve.

**Mon avis** : le prix est faible, parce que root pouvait déjà tout prendre. Le vrai changement
est de ne plus compter sur un plantage pour effacer la clé.

**Effet de bord** : le noyau interdit la mise en veille prolongée (hibernation) tant que la
réserve existe. La veille simple reste possible. Pour le PC, c'est plutôt un bien : hiberner
écrirait la mémoire, donc la clé, sur le disque.

## 5. Conception

### Dépôt et reprise

1. **Au `unlock`**, Ruche met la clé dans la zone secrète et la confie à systemd. Si le noyau ou
   systemd ne le permet pas, rien n'est déposé : tout marche comme aujourd'hui et `ruche status`
   dit « `unlock` nécessaire après un plantage ». Jamais de repli vers une mémoire moins sûre.
   Le noyau doit être un 6.5 ou plus récent (avant, `memfd_secret` est éteint par défaut).
2. **Au démarrage, avant tout autre geste**, Ruche prend les descripteurs reçus, les marque « à
   ne pas transmettre » et retire les variables de systemd de son environnement.
3. Il vérifie que la clé reçue **ouvre l'état** (`nskey/plateforme`). Sinon il la jette et reste
   verrouillé.
4. Il reprend le port, et **n'accepte les visiteurs qu'une fois ses routes connues**. Sans cela
   un visiteur pourrait recevoir une erreur 404 dans les premiers instants.

Ports gardés : 443, 80 s'il est ouvert, ports dédiés, et ceux du DNS et de la sortie des
projets, pour que les conteneurs ne voient pas la relance non plus. Un port dont l'adresse n'est
plus celle des réglages est rendu et rouvert.

### `ruche rekey`

La nouvelle clé est déposée **avant** l'écriture de l'état, l'ancienne retirée **après**. Un
plantage au milieu retrouve les deux, et l'état dit laquelle sert.

### Unité systemd

| Réglage | Pourquoi |
|---|---|
| `NotifyAccess=main`, `FileDescriptorStoreMax=512` | ouvre la réserve au seul programme principal |
| pas de `FileDescriptorStorePreserve` | un arrêt voulu doit vider la réserve |
| `RestartSec=500ms` | 2 s aujourd'hui |
| `StartLimitIntervalSec=0` | systemd n'abandonne jamais : sinon 5 plantages en 10 s arrêtent tout |
| `ExecStartPre=ruche __reprise` | **garde-fou** : un ancien binaire ne connaît pas cette commande, donc il ne démarre pas, au lieu de laisser fuir la clé dans les conteneurs |

En plus, Ruche ferme tout descripteur inconnu avant de lancer un conteneur : aucune fuite de ce
genre ne doit dépendre d'un seul verrou.

### Mise à jour

- `ruche install` demande au Ruche en marche si sa clé est en réserve. Oui : pas de parts. Non :
  2 parts, comme aujourd'hui. **La première mise à jour vers cette version les demande donc
  encore.**
- Après la relance, il vérifie que Ruche est déverrouillé. Sinon il le dit et propose `unlock`.
- Revenir en arrière se fait avec le `ruche install` de l'ancienne version, qui remet son unité.
- L'arrêt de Ruche a pris 2,5 s sur les 4,3 s d'attente. Il semble attendre un délai fixe de 2 s
  avant de fermer l'état : à corriger, l'attente passerait sous 2 s.

### Avec le cluster

- Rien ne change dans les échanges entre machines, et les machines ne se déverrouillent toujours
  pas l'une l'autre (décision 4 de la conception du cluster).
- La mise à jour des machines une par une n'a plus besoin de `unlock`, donc **plus besoin qu'une
  machine déverrouille l'autre pour cela**.
- Le VPS n'a jamais la clé maître. Il garde ses ports ; ses secrets lui sont renvoyés par une
  machine de confiance, comme prévu.

## 6. Autres voies

| Voie | Pour | Contre |
|---|---|---|
| **A. Réserve de systemd (conseillée)** | essayée, aucun processus ni mémoire en plus de façon notable, couvre plantage et mise à jour | pause d'environ une seconde ; transferts en cours coupés |
| B. Séparer l'entrée HTTPS dans un second programme | un plantage du reste ne se voit pas du tout | deux programmes à garder d'accord, plus de mémoire, contraire au but de légèreté ; et l'entrée, la partie la plus exposée, peut planter aussi |
| C. Clé scellée par la puce TPM | supprime aussi `unlock` après un redémarrage | un PC volé se déverrouille seul ; le PC de romeo n'a pas de puce utilisable ; ne garde pas le port |

A n'empêche ni B ni C plus tard.

## 7. Ce qui reste coupé

Un téléchargement, un envoi ou une connexion permanente (websocket) **en cours** est coupé par un
plantage ou une mise à jour, comme aujourd'hui. Pour un plantage, seule la voie B y changerait
quelque chose. Pour une mise à jour, l'ancien programme pourrait finir ses transferts pendant que
le nouveau démarre : c'est nettement plus complexe et pas essayé. Conseil : attendre d'en avoir
besoin.

## 8. Décisions

| # | Question | Proposé |
|---|---|---|
| 1 | Garder la clé en mémoire, hors de Ruche, tant que la machine est allumée | **oui**, d'office |
| 2 | Mettre à jour sans donner de parts | **oui**, si Ruche est déjà déverrouillé |
| 3 | Plantages à répétition | **toujours revenir déverrouillé** et le signaler. Se verrouiller laisserait un inconnu couper tous les sites en faisant planter Ruche quelques fois |
| 4 | Transferts en cours pendant une mise à jour | **coupés**, comme aujourd'hui |

## 9. Étapes et preuves

Une PR par étape, chacune utilisable seule.

| Étape | Livre | Preuve |
|---|---|---|
| **1. La clé** | dépôt, reprise, `rekey`, garde-fou, vidages interdits, audit, `status`, `install` sans parts | `kill -9` : déverrouillé sans aide ; `stop` : verrouillé ; plantage en plein `rekey` ; clé étrangère refusée ; ancien binaire : refuse de démarrer ; aucun descripteur dans un conteneur ; aucune clé dans un vidage ; root et compte ordinaire comme au §4 |
| **2. Les ports** | 443, 80, ports dédiés, DNS, sortie ; accueil après les routes ; arrêt plus court | visites en continu : aucune refusée pendant une mise à jour, au plus celles en cours pendant un plantage ; attente de moins de 2 s sur le runner de GitHub |

Les essais rejoignent `scripts/it-install.py`, qui tourne déjà sur une vraie machine systemd dans
la CI. Debian 13 est à essayer avant dsm01. Aucune nouvelle dépendance ; l'`unsafe` nécessaire
(recevoir un descripteur, `memfd_secret`) reste dans un seul petit crate, justifié ligne à ligne.

## 10. Sources

- systemd, [The File Descriptor Store](https://systemd.io/FILE_DESCRIPTOR_STORE) : gardée pendant
  un redémarrage, vidée à l'arrêt complet.
- Linux, [memfd_secret(2)](https://man7.org/linux/man-pages/man2/memfd_secret.2.html) : jamais en
  swap, hibernation interdite, active par défaut depuis Linux 6.5.
