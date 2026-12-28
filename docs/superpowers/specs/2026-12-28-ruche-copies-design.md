# Ruche : copies, historique, retour

Étape 4 de la conception validée « Ruche : pods, copies, sondes et réglages ».

## Copies

```toml
kind = "service"
copies = 2          # 1 par défaut, 20 au plus
```

- Au-dessus de 1, refusé pour un service à volume (R0217) : deux bases sur les
  mêmes fichiers les abîment. `copies = 0` est refusé : `ruche stop`.
- Toutes sur la machine du service. Les répartir entre machines vient après,
  avec le placement (fil du cluster).
- Changer `copies` ne remplace rien : Ruche en ajoute ou en retire. Une copie en
  trop quitte d'abord le proxy et le DNS.
- La mémoire promise (`W0244`) compte chaque copie.

### Mise à jour

Une copie à la fois : la nouvelle est prête, puis une ancienne est retirée. Il y
a donc au plus une instance de plus que demandé, et jamais une prête de moins.

La version n'est la « dernière bonne » qu'une fois toutes ses copies prêtes. Si
la deuxième copie échoue, on revient donc à l'ancienne partout. Une relance
(`ruche restart`) suit le même chemin.

### Pannes

- Une copie qui tombe est refaite ; les autres servent.
- Si toutes ne répondent plus depuis `relance_apres`, la cause est ailleurs :
  Ruche en relance une, et attend qu'elle ait fini de démarrer avant la
  suivante. Celles qui attendent sont toujours sondées, et reviennent seules.
- Le proxy HTTPS essaie une autre copie quand la première refuse la connexion
  (celui des portes `tls` le faisait déjà). Si la copie meurt après avoir pris
  la requête, sans avoir rien répondu, une lecture (`GET`, `HEAD`, `OPTIONS`)
  est donnée une fois, et une seule, à une autre copie : la requête elle-même a
  pu tuer la première. Un envoi n'est jamais rejoué : il a pu avoir un effet.

## Historique

```sh
ruche historique blog -n maison/site
ruche revenir blog -n maison/site              # la version précédente
ruche revenir blog -n maison/site --version 7
```

- Les 5 dernières versions de chaque service, avec numéro, date, auteur et
  image. Une déclaration identique n'en crée pas.
- `revenir` repasse par tous les contrôles d'un `ruche apply`, avec les droits
  de celui qui le lance, et crée une nouvelle version : rien n'est perdu.
- Un service dans un ensemble : `revenir` est refusé (R0826) sauf `--prendre`,
  sinon le prochain envoi du dossier le déferait sans prévenir.
- Ce qui n'est pas gardé : la valeur des secrets et le contenu des `config`.
  Revenir remet la déclaration du service, avec leurs valeurs du moment.
- Supprimer le service efface son historique.

Dans l'état : un blob `historique/<ns>/<nom>`, écrit juste après l'objet, ou
avec lui dans un ensemble. Une version plus ancienne de Ruche le garde sans le
lire : l'historique ne demande donc aucun nouveau niveau, et n'empêche pas de
revenir à une version plus ancienne de Ruche. Si cette seconde écriture se perd,
la version manquante est retrouvée au changement suivant, sans date ni auteur.
