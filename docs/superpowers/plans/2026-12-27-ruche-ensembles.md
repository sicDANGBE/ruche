# Plan : ensembles

Conception : [2026-12-27-ruche-ensembles-design.md](../specs/2026-12-27-ruche-ensembles-design.md).
TDD, un commit par tâche.

1. **État** (`ruche-state`) : `Command::Lot`, `Applied::{Lot, Perime}`,
   appartenance, copie d'essai. Essais : tout ou rien sur révision périmée,
   appartenance effacée avec l'objet, niveau 2 exigé, journal de référence.
2. **Images** : `Images::admit` reçoit les namespaces déclarés, au lieu de les
   lire dans l'état.
3. **API** (`ruche-api/src/ensemble.rs`) : lecture, contrôles, plan, `essai`.
   Essais : une erreur dans le cinquième fichier ne change rien ; ordre des
   fichiers indifférent ; dossier vide ; doublon ; droits.
4. **API** : retraits (`retirer`), `prendre`, `apply` seul sur un objet d'un
   ensemble. Essais : deux envois simultanés ne se mélangent pas.
5. **Ligne de commande** : `--ensemble`, `--retirer`, `--prendre`.
6. **Guide**, référence, notes de version ; essai avec le vrai binaire.
