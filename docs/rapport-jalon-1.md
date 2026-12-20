# Jalon 1 : rapport du critère

**Critère** (spec §1) : avec n8n, PostgreSQL (volume persistant) et une
application web derrière TLS sur une seule VM, le surcoût de Ruche au repos
(VM entière moins les cgroups des services) est au moins 2 fois plus faible
que celui de k3s, pour la RAM et pour le CPU.

**État au 2026-12-20 : atteint sur un passage, à confirmer.** Le protocole
demande 5 passages par plateforme. Un seul a été fait de chaque côté, dans une
VM sans KVM. Détail, conditions et données brutes :
[`bench/results/2026-12-20/`](../bench/results/2026-12-20/summary.md).

| surcoût au repos | k3s | Ruche | rapport |
|---|---|---|---|
| RAM, VM nue (référence) | 362 Mio | 363 Mio | — |
| RAM, plateforme seule | 1072 Mio | 363 Mio | 2,95× |
| RAM, avec les 3 services | 1077 Mio | 445 Mio | **2,42×** |
| CPU, plateforme seule | 1052 m | 9 m | 119× |
| CPU, avec les 3 services | 1160 m | 21 m | **55×** |
| déploiement des 3 services | 62 min | ≈ 6 min | |
| redémarrage complet jusqu'aux sondes vertes | > 40 min (pas revenu) | 69 s | |

## Lecture

- Le surcoût mesuré comprend le système de la VM (≈ 363 Mio). Ruche seul,
  sans service, n'ajoute rien de mesurable : son démon occupe 8 Mio de RSS.
- Avec services, le surcoût de Ruche monte de 82 Mio. Ce n'est pas le démon
  (toujours ≈ 8 Mio) : c'est la mémoire du noyau laissée par le tirage et la
  décompression des images (slab, dentries), qu'un `MemAvailable` ne compte
  qu'en partie comme récupérable (hypothèse : à confirmer en relevant `/proc/meminfo` pendant les prochains passages). k3s paie a priori le même coût pour containerd.
- Le CPU est gonflé des deux côtés par l'émulation sans KVM. L'écart est
  surtout dû à k3s, qui tourne en continu (API, contrôleurs, sondes).
- Sans KVM, k3s sature les 2 vCPU : ses sondes échouent et ses composants
  redémarrent en boucle. Les chiffres de k3s sont donc pessimistes pour lui,
  ce qui justifie de refaire les 5 passages sur une VM avec KVM.

## Vérifications fonctionnelles (VM neuve, guide suivi pas à pas)

- `ruche check`, `init`, `unlock`, `apply -f examples/maison` : n8n relié à
  PostgreSQL, site web prêt.
- PostgreSQL tué : le jeton d'isolement passe de 1 à 2, une nouvelle instance
  reprend le même volume chiffré, n8n redémarre puis répond prêt (sonde de
  base de données `/healthz/readiness` à 200).
- Bugs trouvés en route et corrigés : couches en double, propriétaire d'un
  volume neuf, `HOME`, sortie rouvrable malgré Landlock, état illisible après
  ajout d'un champ, et un zombie par instance terminée.

## Reste à faire pour clore le critère

Lancer les 5 passages sur une VM avec KVM (2 vCPU, 4 Go, Debian 13) :
`bench/qemu.sh ruche --runs 5`, `bench/qemu.sh k3s --runs 5`, puis
`cargo run -p measure -- summarize bench/results/<date>`.
