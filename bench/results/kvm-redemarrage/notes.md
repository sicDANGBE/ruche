# Redémarrage complet de Ruche, avant et après 85a2dc5

2026-12-21, poste de romeo, KVM, `bench/qemu.sh ruche --runs 3 --settle 5 --window 5`
(protocole court : seule la colonne de démarrage compte). Arrêt complet puis
chronomètre jusqu'aux trois services prêts et à la route TLS.

| code | passage 1 | passage 2 | passage 3 |
|---|---|---|---|
| avant (534bd1e, MAC aléatoire) | 53,3 s | 33,5 s | 45,5 s |
| après (adb0905, MAC tirée de l'IP) | 16,8 s | 16,6 s | 16,3 s |

Référence k3s (5 passages, `kvm-2026-12-20`) : médiane 26 s, écart 4 s.
