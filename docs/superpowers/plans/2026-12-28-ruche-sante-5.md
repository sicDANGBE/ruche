# Santé de Ruche, étape 5 : être prévenu sans regarder

**But :** recevoir sur son téléphone ce qui apparaît et ce qui est réglé.
Conception : `docs/superpowers/specs/2026-12-27-ruche-sante-design.md`, §7. Posée sur l'étape 4.

## Contraintes

- HTTPS seulement. L'adresse contient souvent un jeton : elle n'est jamais affichée, ni mise à
  l'audit, au journal ou dans une ligne de commande ; seul son nom d'hôte l'est.
- Elle est dans `alerte.json`, lisible par root seul, et en mémoire : une alerte part aussi quand Ruche
  est verrouillé ou que son disque ne répond plus.
- Le message porte la machine, le code et le titre. Ni détail, ni extrait de journal.
- Un problème n'est annoncé que vu deux fois de suite, à une minute ; un avertissement doit durer
  4 minutes. Une relance ne réveille personne.
- Le réglage reste sur la machine : rien de plus dans l'état du cluster.

## Tâches

- [x] 1. `ruche-api/src/alerte.rs` : `Alertes`, `/v1/alerte` (`GET`, `PUT`, `DELETE`, `POST /essai`), administrateur, audit.
- [x] 2. `sante/alerte.rs` : réglage, message par destinataire (ntfy, Discord, Slack, JSON), envoi, reprise après un échec.
- [x] 3. `sante/ronde.rs` : le tour voit aussi Ruche, services, certificats et machines quand une alerte est réglée.
- [x] 4. `ruche alerte [set|essai|retirer]`.
- [x] 5. Vrai serveur HTTPS, guide, notes de version.

## Écarts et mesures

- La conception comparait deux bilans ; deux suivis tournent en fait côte à côte : celui du journal
  n'a pas changé, celui des alertes voit plus de choses et attend une confirmation.
- L'essai à trois machines (`scripts/it-cluster.py`) reçoit les messages sur un vrai serveur HTTPS :
  adresse refusée, machine absente, téléphone injoignable puis revenu, verrou, déverrouillage.
- Non essayé : les vrais ntfy, Discord et Slack (leurs formats viennent de leurs documentations).
- Chaque machine a son réglage. Deux machines qui en voient une troisième partir le disent toutes deux.
