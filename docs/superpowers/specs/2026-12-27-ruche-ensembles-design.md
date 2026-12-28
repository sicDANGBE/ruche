# Ruche : ensembles

Suite de la conception validée « Ruche : pods, copies, sondes et réglages »
(étape 2), et du point 6 de l'étude Kubernetes : tout un dossier, ou rien.

## Ce que ça change pour l'utilisateur

```sh
ruche apply -f maison --ensemble maison --dry-run   # montre, ne change rien
ruche apply -f maison --ensemble maison             # tout, ou rien
ruche apply -f maison --ensemble maison --retirer   # et supprime ce qui n'y est plus
ruche apply -f maison --ensemble maison --prendre   # et prend ce qui est à un autre
```

- Une erreur dans le cinquième fichier ne change rien. Toutes les erreurs de
  tous les fichiers sont affichées d'un coup.
- `--dry-run` avec `--ensemble` interroge le vrai cluster et passe les mêmes
  contrôles que l'envoi : créé, changé, inchangé, retiré, en trop.
- Un objet de l'ensemble absent du dossier est signalé (« en trop »), et reste.
  Seul `--retirer` le supprime.
- Un dossier vide est refusé, avec ou sans `--retirer`. Pour tout supprimer,
  `ruche delete` objet par objet : c'est le geste rare, il doit coûter.
- Les données d'un volume ne sont jamais effacées, comme avec `ruche delete`.
- Un objet a au plus un ensemble. Le changer par `ruche apply` seul, ou depuis
  un autre ensemble, est refusé (R0826) sauf avec `--prendre`.
- `ruche apply` sans `--ensemble` et `ruche delete` marchent comme avant.

## Dans l'état

Une commande de plus, au niveau 2 (partagé avec `config` et l'étape 3 du
cluster tant que la 0.5 n'est pas sortie) :

```rust
Command::Lot {
    attendu: u64,              // révision sur laquelle tout a été contrôlé
    objets: Vec<Object>,       // créés ou remplacés
    retires: Vec<ObjectKey>,   // supprimés
    blobs: Vec<(String, Vec<u8>)>, // appartenance, trajets
}
```

Si la révision n'est plus `attendu`, rien n'est appliqué et la réponse est
`Applied::Perime { revision }` : l'API relit, recontrôle et renvoie. C'est ce
qui fait passer deux envois simultanés l'un après l'autre, sur une machine ou
sur deux. Sinon tout prend la même révision neuve (`Applied::Lot`).

L'appartenance est un blob par objet, `ensemble/<type>/<namespace>/<nom>`, qui
contient le nom de l'ensemble. Un objet ne peut donc pas en avoir deux.
Supprimer un objet, par n'importe quelle voie, efface son appartenance.

## Contrôles

`POST /v1/ensemble` : `{nom, fichiers: [{nom, texte}], retirer, prendre, essai}`.

Tout est contrôlé sur l'état **final** : une copie de l'état, avec les objets
déposés et les retraits faits. L'ordre des fichiers ne compte plus : une porte
peut précéder son service, un service son namespace.

1. Lire tous les fichiers ; refuser un objet écrit deux fois (R0828).
2. Droits : écrire chaque objet du dossier et chaque objet déjà dans
   l'ensemble. Sans cela, on pourrait s'approprier le nom d'un ensemble, ou
   apprendre ce qu'il contient. `--retirer` demande aussi le droit de supprimer.
3. Appartenance. Un objet déjà là, sans ensemble : repris sans rien dire s'il
   est identique, refusé sans `--prendre` s'il diffère.
4. Mêmes contrôles que `ruche apply`, objet par objet, sur l'état final ;
   placement calculé depuis l'état d'avant.
5. Retraits : le namespace retiré est vide dans l'état final, la `config`
   retirée ne sert plus. Avec une personne partent ses droits et son second
   facteur.

Un objet inchangé n'est pas réécrit : aucun service ne redémarre pour rien. Un
secret donné en clair (`valeur`) est toujours réécrit : Ruche ne compare pas
les valeurs. `generer` garde la valeur en place, comme avec `ruche apply`.

L'audit reçoit une entrée par objet changé ou retiré, avant l'écriture, comme
aujourd'hui.

## Limites

- 1 Mio pour tout le dossier, comme une requête aujourd'hui.
- Un `apply` seul, envoyé à une autre machine dans la même milliseconde qu'un
  ensemble qui prend le même objet, peut passer : le prochain envoi de
  l'ensemble le remet.
- `--dry-run` nomme les objets, pas le détail des champs changés.
