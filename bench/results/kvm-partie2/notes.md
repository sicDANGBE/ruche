# Contrôle de la partie 2 du jalon 2

2026-12-26, poste de romeo, KVM, commit 975617d, lancé par romeo :
`bench/parallel.sh 3 --runs 3 ruche` (protocole complet, 3 VM à la fois, Ruche seul).
Le namespace du banc est en `compat`, avec les mêmes images qu'au jalon 1.
Médiane des 3 passages, écart max − min entre parenthèses. Les fichiers bruts sont
restés sur le poste.

| phase | RAM jalon 1 | RAM partie 2 | CPU jalon 1 | CPU partie 2 |
|---|---|---|---|---|
| VM nue | 399 Mio (39) | 396 Mio (18) | 9 m (0) | 9 m (1) |
| plateforme | 402 Mio (40) | 398 Mio (15) | 9 m (1) | 8 m (1) |
| avec services | 414 Mio (6) | 412 Mio (24) | 12 m (1) | 10 m (0) |

Redémarrage complet : 17 s (1), contre 16,6 s après le correctif du 2026-12-21.

Jalon 1 : 5 passages, `kvm-2026-12-20`. Les différences sont plus petites que l'écart
entre passages : elles montrent l'absence de hausse, pas un gain. k3s n'a pas été
remesuré.
