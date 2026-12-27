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

- [ ] 1. `ruche-api/src/mesures.rs` : `Releve`, `Machine`, `MesureService`, `Historique` ; `Operator::mesures`, `Operator::historique` ; route et droits.
- [ ] 2. `ruche/src/mesures.rs` : lecture de `/proc`, des cgroups, des veth, des volumes ; `Memoire` (un point par minute, 1440 au plus) ; nombre de relances sur 24 h compté par le réconciliateur.
- [ ] 3. `ruche-cli/src/monitor.rs` : débits, écran, tri, détail d'un service avec ses courbes, `--une-fois`, `--json`.
- [ ] 4. Alertes en cours (contrôles réguliers) dans l'en-tête ; autres machines d'après `/v1/noeuds`.
- [ ] 5. Vrais conteneurs, mesure au repos, guide, notes de version, PR.
