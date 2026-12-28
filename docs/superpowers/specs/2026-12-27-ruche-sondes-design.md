# Ruche : deux sondes, démarrage et état

Étape 3 de la conception validée « Ruche : pods, copies, sondes et réglages ».
But : quand une application ne répond plus, lui couper le trafic n'est pas la
relancer. Une base arrêtée deux minutes ne doit relancer aucun de ses clients.

```toml
[demarrage]                    # facultatif : sinon, la même sonde que [probe]
exec = ["/app/pret"]
max = "5m"

[probe]
http = "/healthz"
port = 8080
relance_apres = "5m"
```

| Moment | Ce que fait Ruche |
|---|---|
| au lancement, chaque seconde | `[demarrage]`. Réussie : le trafic arrive. Pas réussie au bout de `max` : retour à l'ancienne version. |
| en service, toutes les `interval` | `[probe]`. Après `failures` échecs, plus de trafic ; rien n'est relancé. |
| trafic coupé | `[probe]`. Réussie : le trafic revient, sans relance. Encore en échec après `relance_apres` : relance. |
| l'application s'arrête seule | relance aussitôt, comme avant. |

## Précisions

- Sans `[demarrage]`, la durée admise est celle d'avant : `start_period`, puis
  `failures` échecs espacés de `interval`. Un fichier existant ne perd rien.
  Avec `[demarrage]`, c'est `max`, et un `start_period` écrit en plus ne sert à
  rien : avertissement `W0204`.
- Pour garder la même sonde avec plus de temps, `start_period` suffit : une
  section `[demarrage]` sans `http`, `tcp` ni `exec` est refusée (R0202).
- `relance_apres = "0s"` redonne le comportement d'avant : relance dès la
  coupure.
- Une version qui s'arrête toute seule pendant tout ce délai est aussi un échec
  de démarrage : retour à l'ancienne. Avant, un service à volume restait alors
  arrêté, relancé sans fin.
- Au redémarrage de Ruche, on ne sait pas si une instance démarrait encore :
  elle est sondée par `[probe]`, coupée si elle échoue, et relancée après le
  plus long de `relance_apres` et du délai de démarrage. Un redémarrage de Ruche
  pendant une panne ne relance donc personne.
- Prix, accepté : une application figée est relancée après 5 min au lieu de
  30 s.
- Empreinte d'instance : `demarrage` et `relance_apres` n'y entrent que s'ils
  sont écrits, donc mettre Ruche à jour ne remplace rien.
- État : champs neufs au niveau 2, comme `config`.

## Preuve principale

Une dépendance coupée deux minutes : zéro relance, trafic revenu seul.
