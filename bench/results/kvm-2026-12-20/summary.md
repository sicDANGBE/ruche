# Banc Ruche / k3s

Surcoût de la plateforme = VM entière − cgroups des services. Médiane des passages ; écart = max − min. Phase `vm` : VM nue avant installation (système seul), pour référence.

## RAM (Mio)

| phase | k3s | Ruche | écart k3s | écart Ruche |
|---|---|---|---|---|
| vm | 387 | 399 | 44 | 39 |
| platform | 1058 | 402 | 24 | 40 |
| services | 997 | 414 | 66 | 6 |

## CPU (millicœurs)

| phase | k3s | Ruche | écart k3s | écart Ruche |
|---|---|---|---|---|
| vm | 9 | 9 | 2 | 0 |
| platform | 87 | 9 | 3 | 1 |
| services | 87 | 12 | 19 | 1 |

## Démarrage (secondes)

| phase | k3s | Ruche | écart k3s | écart Ruche |
|---|---|---|---|---|
| startup | 26 | 55 | 4 | 43 |

## Critère : au moins 2× moins de RAM et de CPU que k3s

| phase | RAM k3s/Ruche | CPU k3s/Ruche | critère |
|---|---|---|---|
| platform | 2.64× | 9.37× | atteint |
| services | 2.41× | 7.44× | atteint |

**Critère atteint.**
