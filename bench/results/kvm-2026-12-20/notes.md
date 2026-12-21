# Conditions

- 2026-12-20, poste de romeo (x86_64, 20 cœurs, 30 Go), QEMU avec **KVM**.
- 5 passages par plateforme, chacun dans une VM neuve (2 vCPU, 4 Go, image
  Ubuntu 24.04 « cloud », disque non chiffré), lancés par `bench/parallel.sh` :
  5 VM à la fois pour Ruche, 3 à la fois pour k3s.
- Une première série k3s à 5 VM en parallèle a été abandonnée : l'hôte a manqué
  de mémoire (≈ 4,2 Go par VM k3s avec ses services) et le noyau a tué une VM.
  Ses résultats ne sont pas comptés.
- Seul ce résumé est versionné ici ; les CSV et journaux bruts sont restés sur
  le poste (`bench/results/kvm-2026-12-20/` de romeo).
- Temps de redémarrage de Ruche relevés dans les journaux des passages
  (arrêt complet → sondes vertes, arrondi) : 39, 56, 60, 61 et 83 s.
