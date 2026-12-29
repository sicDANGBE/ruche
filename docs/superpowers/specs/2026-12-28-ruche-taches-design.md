# Tâches planifiées : l'objet `tache`

Étape 6 du modèle des services, dont romeo a validé la conception le
2026-12-27. Équivalent des CronJob et Job de Kubernetes.

## Ce que l'on écrit

```toml
api = "ruche/v1"
kind = "tache"
name = "nettoyage"
namespace = "maison/site"
command = ["/app/nettoyer"]

[horaire]
heure = "03:00"              # ou toutes_les = "15m"
jours = ["lundi", "jeudi"]   # tous les jours si absent
fuseau = "Europe/Paris"      # obligatoire avec `heure`
rattrapage = "2h"
duree_max = "30m"

[image]
ref = "…"

[resources]
cpu = "500m"
memory = "256Mi"
```

Le reste s'écrit comme un `service`, sans port, sonde, copies ni conteneur
ajouté : une tâche ne reçoit personne, elle finit.

## Règles

- **Une seule machine la lance** : celle où elle est placée (`node`), comme un
  service.
- **Jamais deux à la fois.** Si la précédente tourne encore à l'heure dite, ce
  passage est sauté, et c'est écrit.
- **Un seul rattrapage.** Machine éteinte ou Ruche verrouillé à l'heure dite :
  au retour, la tâche part une fois si l'heure est passée depuis moins de
  `rattrapage`. Sinon le passage est écrit « manqué ». Sans `rattrapage`, une
  minute de retard est admise, le temps d'un redémarrage de Ruche.
- **Une fois par jour dit, changement d'heure compris.** Une heure qui n'existe
  pas (02:30 le jour où l'on avance) part une heure plus tard ; une heure qui
  existe deux fois part à la première.
- `toutes_les` compte depuis minuit UTC du 1er janvier 1970 : `15m` part à :00,
  :15, :30 et :45, quel que soit le moment de la déclaration.
- **`duree_max`** (1 h sans précision) : au-delà, la tâche est arrêtée et écrite
  « trop longue ». Une tâche bloquée n'empêche donc jamais les suivantes pour
  toujours.
- **Un échec ne se relance pas seul** : la tâche suivante part à son heure.
  `ruche tache lancer` la relance tout de suite.
- Une tâche déclarée ou dont l'horaire change ne rattrape rien d'antérieur.
- Une tâche et un service du même namespace ne portent pas le même nom :
  `ruche logs`, `stop` et `start` désignent l'un ou l'autre sans ambiguïté.

## Ce qui est gardé

Les 10 derniers résultats, le dernier passage traité et l'exécution en cours,
dans l'état **local** de la machine qui lance la tâche. Un témoin peut ainsi
écrire les siens, et une machine isolée continue. Les passages sautés ou manqués
de suite n'occupent qu'une ligne, avec leur nombre.

L'exécution est écrite avant le lancement : si Ruche redémarre, elle est
reprise, pas doublée. Si la machine s'est arrêtée, elle est écrite
« interrompue ».

## Fuseaux

La base des fuseaux est dans le binaire (`jiff-tzdb`, MIT). Deux machines
donnent donc la même heure au même fichier, même si l'une n'a pas `tzdata`.

## Type partagé

`ruche_config::Horaire` sert aussi à la sauvegarde (PR 32).

## Commandes

`ruche status` montre les tâches, leur prochain passage et le dernier résultat ;
avec `--json`, les 10. `ruche tache <nom>` les détaille, `ruche tache lancer
<nom>` la lance. `ruche stop` la suspend, `ruche start` la reprend sans
rattraper.

## Preuves

Essais avec une horloge simulée : arrêt à l'heure dite, changement d'heure dans
les deux sens, tâche trop longue, chevauchement, redémarrage de Ruche pendant
l'exécution. Puis avec de vrais conteneurs, dans la machine virtuelle.
