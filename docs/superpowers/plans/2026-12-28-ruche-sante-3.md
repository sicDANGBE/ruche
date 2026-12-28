# Ruche, santé : plan d'implémentation (étape 3, `ruche monitor`)

**Objectif :** voir ce que la machine et chaque service consomment, en direct et sur 24 h.

**Architecture :** le démon ne calcule rien pour l'écran : `GET /v1/mesures` rend des compteurs bruts et leur heure, et la commande en tire les débits entre deux lectures. Sans écran ouvert, il ne coûte donc que son point par minute, gardé 24 h en mémoire. L'écran est écrit sans bibliothèque de plus.

**Spec :** `2026-12-27-ruche-sante-design.md`, §4. Validée par romeo le 2026-12-27.

## Contraintes

- Droits de `status` : chacun ne voit que ses namespaces ; machine, alertes et autres machines : administrateur.
- Coût au repos : 1 Mio et 0,1 % d'un cœur au plus, mesuré.
- Aucune nouvelle dépendance. Texte venu d'ailleurs nettoyé avant affichage.
- Un disque mort ne fige pas l'API : lectures à part, 2 s au plus.
- Un tube reçoit un seul relevé, sans couleur ni séquence de terminal.

## Points d'attention pour la revue

1. Instance remplacée entre deux lectures : pas de débit négatif ni de pic.
2. Terminal rendu propre après `q`, Ctrl-C ou une erreur.
3. Terminal étroit ou court : lignes coupées, jamais repliées.
4. Service arrêté ou jamais lancé : un trou dans la courbe, pas un zéro.
5. Démon relancé pendant l'affichage : l'écran le dit et reprend.

## Tâches

- [x] 1. `ruche-api/src/mesures.rs` : `Releve`, `Machine`, `MesureService`, `Historique` ; `Operator::mesures`, `Operator::historique` ; route et droits.
- [x] 2. `ruche/src/mesures.rs` : lecture de `/proc`, des cgroups, des veth, des volumes ; `Memoire` (un point par minute, 1440 au plus) ; nombre de relances sur 24 h compté par le réconciliateur.
- [x] 3. `ruche-cli/src/monitor.rs` : débits, écran, tri, détail d'un service avec ses courbes, `--une-fois`, `--json`.
- [x] 4. Alertes en cours (contrôles réguliers) dans l'en-tête ; autres machines d'après `/v1/noeuds`.
- [x] 5. Vrais conteneurs, mesure au repos, guide, notes de version, PR.

## Écarts et mesures

- Une instance adoptée après une relance de Ruche laisse un blanc d'une minute, au lieu d'un faux pic.
- Coût : la machine se lit en 27 µs, une fois par minute ; 23 Kio de mémoire par service pour 24 h.
  Le CPU au repos n'a pas pu être comparé proprement : la VM d'essai est émulée.
- Ajouté : `R1650` (systemd figé, essayé en plantant celui de la VM) et `R1651` (contrôleur absent).
  `doctor` restait bloqué dans le premier cas, à cause d'une question à firewalld sans limite de temps.
- Non essayé en vrai : la colonne DISQUE (la VM n'a pas de quotas) et plusieurs machines.
