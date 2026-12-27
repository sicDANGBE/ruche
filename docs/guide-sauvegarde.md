# Sauvegarder

**Ruche ne fait encore aucune copie.** Ce guide commence par la clé qui les protégera ; il
grandira avec la commande de sauvegarde.

## La clé des copies

Tout est chiffré avant d'arriver sur le disque de sauvegarde. Qui trouve ce disque n'y voit
que des tailles et des dates.

- Chaque machine a sa clé, créée au hasard. Il n'y a rien de plus à garder : **2 des 3 parts
  de la clé maître l'ouvrent**.
- **Perdre 2 parts, c'est perdre les copies**, comme le reste. Personne ne peut les rouvrir.
- Une copie de cette clé, chiffrée par la clé maître, est posée à côté des copies, dans le
  fichier `ruche.cle`. Sans parts, elle ne sert à rien. Avec 2 parts, elle suffit même si le
  serveur a brûlé.
- Une machine témoin n'a pas de clé de copie et n'en ouvre aucune. Une machine de confiance
  déverrouillée connaît la clé maître : elle peut ouvrir celles de toutes les machines.

## Lire les copies sans Ruche

Les copies sont au format de [restic](https://restic.net), un programme très répandu. Il lui
faut un mot de passe, que Ruche donne contre 2 parts :

```sh
sudo ruche sauvegarde cle
```

Tout a brûlé sauf le disque ? Sur n'importe quelle machine Linux, avec le programme `ruche`,
sans l'installer, et le dossier du dépôt :

```sh
sudo ./ruche sauvegarde cle --depuis /mnt/usb/ruche
```

Ensuite, dans un terminal root (`sudo -s`) :

```sh
read -rs RESTIC_PASSWORD
```

Collez le mot de passe et validez : rien ne s'affiche, et il n'entre pas dans l'historique du
terminal. Puis :

```sh
export RESTIC_PASSWORD
restic -r /mnt/usb/ruche snapshots
unset RESTIC_PASSWORD
```

Disque monté en lecture seule : ajoutez `--no-lock` à la commande `restic`.

Ce mot de passe ouvre à lui seul toutes les copies de la machine, et il ne change pas. Ne le
gardez pas : 2 parts le redonnent. La commande est réservée aux administrateurs de la
plateforme, et chaque demande est inscrite dans l'audit, sans le mot de passe.

## Après un `ruche rekey`

Les nouvelles parts ouvrent aussi les anciennes copies : la clé des copies reste la même,
seule sa protection change. `ruche.cle` doit être réécrit sur chaque disque. **Tant qu'un
disque débranché n'a pas été réécrit, il s'ouvre avec les parts d'avant** : gardez-les jusque-là.

### Des parts ont été volées

`ruche rekey` ne suffit pas pour les copies. Le voleur a pu copier l'ancien `ruche.cle` avant :
avec 2 anciennes parts, il en tire le mot de passe, qui n'a pas changé. S'il a pu lire un
disque de sauvegarde :

- il faut **un dépôt neuf, avec une clé neuve**, et effacer l'ancien une fois le neuf vérifié ;
- un dossier vide ne suffit pas : Ruche garde la même clé de copie pour la machine, et ne sait
  pas encore la renouveler. En attendant, mettez les disques de sauvegarde hors de sa portée ;
- ce qu'il a déjà recopié reste lisible pour lui : changez aussi les secrets et les mots de
  passe que ces copies contiennent.

## Messages

| Code | Ce qui se passe | Que faire |
|---|---|---|
| `R1401` | les parts ne vont pas | 2 parts différentes ; pour un disque débranché lors du dernier `ruche rekey`, celles d'avant |
| `R1714` | aucun disque de sauvegarde déclaré | déclarer un objet [`disque`](reference-objets.md#disque) |
| `R1715` | `ruche.cle` absent ou abîmé | vérifier le dossier, ou prendre un autre disque |
| `R1716` | `ruche.cle` écrit par un Ruche plus récent | prendre la dernière version du programme |
| `R1717` | la machine est témoin | lancer la commande sur la machine copiée |
| `R1718` | la clé n'a pas pu être lue ou créée | relancer, puis essayer `--depuis` |
