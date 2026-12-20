# Banc Ruche / k3s

Surcoût de la plateforme = VM entière − cgroups des services. Médiane des passages ; écart = max − min. Phase `vm` : VM nue avant installation (système seul), pour référence.

## Conditions

**Résultat provisoire : un passage par plateforme (le protocole en demande 5).**

- VM jetable de 2 vCPU et 4 Go sous QEMU **sans KVM** (émulation TCG), sur un
  hôte de 4 cœurs ; image Ubuntu 24.04, disque non chiffré. Les valeurs de CPU
  sont gonflées pour les deux plateformes ; k3s en souffre davantage.
- Protocole complet par ailleurs : 300 s de stabilisation, 600 s de mesure,
  un échantillon toutes les 5 s, mêmes images épinglées.
- k3s : déploiement des trois services en 62 min (Ruche : environ 6 min).
  Après l'arrêt complet, k3s n'est pas revenu à un état prêt en 40 min
  (CoreDNS, Traefik, metrics-server et n8n redémarrés en boucle par leurs
  sondes) : pas de temps de démarrage publié pour k3s.
- Phase `vm` de k3s : 224 m de CPU sur la VM nue, contre 4 m pour celle de
  Ruche ; probablement une tâche du système au premier démarrage, à confirmer
  par les passages suivants.

## RAM (Mio)

| phase | k3s | Ruche | écart k3s | écart Ruche |
|---|---|---|---|---|
| vm | 362 | 363 | 0 | 0 |
| platform | 1072 | 363 | 0 | 0 |
| services | 1077 | 445 | 0 | 0 |

## CPU (millicœurs)

| phase | k3s | Ruche | écart k3s | écart Ruche |
|---|---|---|---|---|
| vm | 224 | 4 | 0 | 0 |
| platform | 1052 | 9 | 0 | 0 |
| services | 1160 | 21 | 0 | 0 |

## Démarrage (secondes)

| phase | k3s | Ruche | écart k3s | écart Ruche |
|---|---|---|---|---|
| startup | — | 69 | — | 0 |

## Critère : au moins 2× moins de RAM et de CPU que k3s

| phase | RAM k3s/Ruche | CPU k3s/Ruche | critère |
|---|---|---|---|
| platform | 2.95× | 119.31× | atteint |
| services | 2.42× | 55.43× | atteint |

**Critère atteint.**
