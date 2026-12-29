# Placement automatique : choisir la machine, reprendre celle qui se tait

**But :** un service sans données et sans `node` va seul sur la machine qui a le plus de place ; si sa
machine se tait, il repart ailleurs en 30 secondes, sans intervention.

**Conception :** [Ruche : placement automatique et copies](https://claude.ai/artifact/MTDwUY6j4DnExhZwzaaehY),
étapes C et D. Choix de romeo du 2026-12-28 : l'étape 5 d'abord ; un service sans affinité se place
seul ; avec affinité, une option l'autorise à aller ailleurs ; « le service DOIT être maintenu ».

## Décisions

- La déclaration garde ce que l'utilisateur a écrit : `node` n'est plus rempli pour un service sans
  données. La machine choisie est à côté, dans l'état : `choix/<namespace>/<service>`.
- Place d'un service sans données : `node` s'il est strict ; sinon le choix écrit ; sinon `node`, ou la
  machine qui a créé le cluster. Avec un volume, rien ne change : `node`, rempli à la première
  déclaration.
- Un service déjà placé y reste quand on le redéclare sans `node`.
- Choix et déclaration s'écrivent dans un même `Command::Lot`, sur la révision où le choix a été fait :
  deux `apply` simultanés donnent un seul choix. Un cluster qui a encore une machine en 0.4 ne place
  rien seul.
- Machines écartées : muettes ; `node auto <nom> non` ; témoins si le service lit un secret ; autre
  processeur que celle qui choisit ; sans la place (mémoire promise, part du système déduite).
- Parmi les autres : celle qui a déjà des services du même projet (avec données d'abord), puis la plus
  grande part de mémoire libre, puis de processeurs. Un projet reste donc ensemble s'il tient : deux
  services qui partagent un nom de site le doivent (R1528).
- **Copie de secours = un déménagement à l'envers.** `quitter(de = secours, vers = machine perdue)` :
  la machine de secours sert, l'autre reprendra dès qu'elle sera prête, et le code de l'étape 3 finit
  le trajet. Après 10 minutes de silence, le secours devient la place (`choix`), le trajet s'efface.
- Un secours manque de place partout : il part quand même là où il en manque le moins. Une limite n'est
  pas toujours atteinte, et un service arrêté ne sert à rien.
- `ailleurs = true` : retour sur sa machine quand elle est reliée depuis 10 minutes et a la place, par
  un déménagement ordinaire.
- Délais selon l'élection, comme les autres : 2 × (30 s) et 40 × (10 min).

## Tâches (un essai vu rouge, puis vert, un commit chacune)

1. `ruche-config` : `ServiceSpec::ailleurs` ; refusé sans `node` ou avec un volume ; niveau 2.
2. `ruche-state` : blob `choix/`, `Placement::de` et `Placement::machine(etat, registre, s)` partout où
   `registre.place(s.node)` était lu pour un service ; `Registre::sans_auto`.
3. `ruche-api/src/choix.rs` : `Offre`, `choisir`, pur ; `placer` écrit le choix ; `apply` en un `Lot`,
   refait s'il est périmé ; R1534 donne la raison pour chaque machine.
4. `ruche node auto <nom> oui|non`, et `auto` dans le fichier des machines.
5. `crates/ruche/src/cluster/secours.rs` : `decider`, pur, puis écrit par le maître, avec l'audit.
6. Essais à trois machines : placé seul ; deux `apply` à la fois ; machine coupée, secours, retour ;
   coupure longue ; `ailleurs`, retour. VM : de vrais conteneurs, machine coupée sous visites.
7. Guide, référence, notes de version.

## Laissé pour plus tard

Image de secours tirée d'avance (le secours tire l'image du registre à ce moment-là), arrêt prévu d'une
machine qui prévient avant de s'éteindre (aujourd'hui, une demi-minute comme une panne).

`copies` sur plusieurs machines (après la PR des copies), allègement d'une machine chargée (étape E),
carte graphique, copie des données entre machines.
