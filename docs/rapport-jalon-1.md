# Jalon 1 : rapport du critère

**Critère** (spec §1) : avec n8n, PostgreSQL (volume persistant) et une
application web derrière TLS sur une seule VM, le surcoût de Ruche au repos
(VM entière moins les cgroups des services) est au moins 2 fois plus faible
que celui de k3s, pour la RAM et pour le CPU.

**État au 2026-12-20 : atteint.** 5 passages par plateforme, chacun dans une
VM neuve avec KVM (2 vCPU, 4 Go). Médianes ci-dessous ; détail et conditions :
[`bench/results/kvm-2026-12-20/`](../bench/results/kvm-2026-12-20/summary.md).

| surcoût au repos (médiane de 5) | k3s | Ruche | rapport |
|---|---|---|---|
| RAM, VM nue (référence) | 387 Mio | 399 Mio | — |
| RAM, plateforme seule | 1058 Mio | 402 Mio | 2,64× |
| RAM, avec les 3 services | 997 Mio | 414 Mio | **2,41×** |
| CPU, plateforme seule | 87 m | 9 m | 9,4× |
| CPU, avec les 3 services | 87 m | 12 m | **7,4×** |
| redémarrage complet jusqu'aux sondes vertes | 26 s (écart 4 s) | 55 s (écart 43 s) | k3s 2× plus rapide |

Les écarts entre passages (max − min) restent sous 70 Mio et 20 m : les
rapports tiennent sur chaque passage, pas seulement en médiane.

## Lecture

- Le surcoût mesuré comprend le système de la VM (≈ 390–400 Mio). Ruche seul,
  sans service, n'ajoute presque rien au-dessus de la VM nue : son démon occupe
  ≈ 8 Mio de RSS. k3s ajoute ≈ 670 Mio.
- Le CPU de Ruche au repos est celui de la VM nue (9 m) ; k3s ajoute ≈ 80 m en
  continu (API, contrôleurs, sondes).
- **Point faible : le redémarrage.** Après un arrêt complet, Ruche met 55 s
  (39 à 83 s selon le passage) contre 26 s pour k3s. Le temps de Ruche comprend
  le déverrouillage (2 parts), puis le démarrage des trois conteneurs.
  Hypothèse, non vérifiée : n8n démarre avant que PostgreSQL accepte les
  connexions, s'arrête, et Ruche le relance avec un délai qui double
  (1, 2, 4, 8, 16 s…), d'où l'écart entre passages. À confirmer avec les
  journaux des passages, puis à corriger (dépendance de démarrage ou délai
  remis à zéro plus tôt).
- Premier passage, sans KVM (`bench/results/2026-12-20/`) : mêmes conclusions
  pour la RAM, mais CPU et temps gonflés par l'émulation ; k3s n'y revenait
  pas après un arrêt complet.

## Vérifications fonctionnelles (VM neuve, guide suivi pas à pas)

- `ruche check`, `init`, `unlock`, `apply -f examples/maison` : n8n relié à
  PostgreSQL, site web prêt.
- PostgreSQL tué : le jeton d'isolement passe de 1 à 2, une nouvelle instance
  reprend le même volume chiffré, n8n redémarre puis répond prêt (sonde de
  base de données `/healthz/readiness` à 200).
- Bugs trouvés en route et corrigés : couches en double, propriétaire d'un
  volume neuf, `HOME`, sortie rouvrable malgré Landlock, état illisible après
  ajout d'un champ, et un zombie par instance terminée.

## Reste à faire

- Expliquer et réduire le temps de redémarrage de Ruche (voir Lecture).
