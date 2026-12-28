# Santé de Ruche, étape 4 : les autres machines

**But :** voir d'une seule machine ce qui ne va pas sur toutes, et essayer chaque site depuis une autre.
Conception : `docs/superpowers/specs/2026-12-27-ruche-sante-design.md`, §6. Posée sur l'étape 3 du
cluster (PR 42), dont elle reprend le lien.

## Contraintes

- Aucun champ de plus dans l'état du cluster : tout se demande par le lien, au moment voulu.
- Une machine absente ne fait pas attendre ; une machine lente a 25 s au plus.
- Un témoin ne reçoit des autres que « bien / avertissement / problème ». Il ne peut leur faire faire
  aucun essai.
- Le texte reçu est borné, nettoyé, et ses remèdes ne sont pas repris : l'écran renvoie à
  `sudo ruche doctor` sur la machine en cause.
- L'examen demandé par une autre machine tourne dans un processus à part, un seul à la fois.

## Tâches

- [x] 1. `ruche-api/src/noeud.rs` : `DemandeSante {Doctor, Mesure, Sites}`, `SanteRecue`, `Noeuds::sante`, `POST /v1/noeuds/sante` (administrateur).
- [x] 2. `cluster/sante.rs` : appel `SANTE` (12) par le lien, droits, délais.
- [x] 3. `sante/distant.rs` : `__sante distant`, `__sante sites`, lecture d'un bilan reçu.
- [x] 4. `ruche doctor --cluster` : cette machine, puis chaque autre ; `--json`, `--rapport`, code de sortie.
- [x] 5. `ruche test reseau --cluster` : `W1622` levé si une autre machine joint le site, `R1629` si une machine de dehors ne le joint pas non plus.
- [x] 6. `ruche monitor` : CPU, mémoire et soucis des autres machines.
- [x] 7. `scripts/it-cluster.py`, guide, notes de version.

## Écarts et essais

- Remèdes : l'écran renvoie à `sudo ruche doctor` sur la machine en cause, au lieu de les refaire ici.
  Ils dépendent de ce que seule cette machine voit.
- `test reseau --cluster` essaie d'ailleurs les sites de cette machine seulement ; les liaisons entre
  conteneurs des autres s'essaient sur place.
- Essayé par `scripts/it-cluster.py` : trois démons, box fermée, témoin dehors, machine perdue.
  Non essayé : de vrais certificats vus d'une autre machine, une version plus ancienne en face.
