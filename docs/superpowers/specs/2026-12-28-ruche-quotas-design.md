# Ruche : quotas par équipe

Validé par romeo le 2026-12-28. Plan : `docs/superpowers/plans/2026-12-28-ruche-quotas.md`.

## Besoin

L'admin fixe une enveloppe par équipe ; le chef de projet en fait ce qu'il veut, sans pouvoir en
sortir. Une équipe ne doit pas priver ses voisines de processeur, de mémoire ou de disque.

Hors du but : remplacer une VM entre clients qui ne se font pas confiance. Le noyau reste commun.

## Ce qu'on écrit

```toml
kind = "namespace"
name = "boutique"
namespace = "plateforme"
registres = ["ghcr.io"]
domaines = ["boutique.example"]
ports_tcp = 2

[quota]
cpu = "4"                # cœurs, sur chaque machine
memory = "8Gi"           # total de tous les services
disque = "100Gi"         # total des volumes
debit_disque = "50Mi"    # par seconde, sur chaque machine
projets = 10
```

Chaque ligne est facultative. Une équipe sans `[quota]` marche comme avant, et `ruche doctor` le
signale dès qu'une autre en a un.

| | Admin de la plateforme | Chef de projet (`admin` de son équipe) | Membre |
|---|---|---|---|
| Quota de l'équipe | le fixe | le lit | le lit |
| Projets de l'équipe | oui | en crée, et peut donner un quota à chacun | non |
| Services, copies, volumes | oui | libre dans l'enveloppe | libre dans l'enveloppe |

Les droits actuels suffisent : écrire une équipe demande un droit sur `plateforme`. La somme des
quotas des projets peut dépasser celui de l'équipe ; le total de l'équipe s'applique toujours.
Un projet ne porte que `cpu`, `memory` et `disque`, chacun au plus égal à celui de l'équipe.

## Règles

| Ressource | Compté | Au-delà |
|---|---|---|
| Mémoire | somme des `memory` déclarées, copies, conteneurs ajoutés et tâches compris ; services arrêtés exclus | envoi refusé |
| Disque | somme des `size`, et volumes laissés par des services supprimés ; `size` obligatoire | envoi refusé |
| Processeur | l'équipe partage ses cœurs, imposé par le noyau ; part entre équipes selon les quotas | ses services ralentissent |
| Débit du disque | lectures et écritures plafonnées, imposé par le noyau | ses services attendent |
| Projets et ports `tls` | sur toute l'équipe | envoi refusé |

- **Quota posé trop bas, ou baissé :** accepté avec un avertissement. Rien ne s'arrête ; seul ce qui
  augmente un total déjà dépassé est refusé.
- **Volume existant sans `size` :** marche toujours, montré comme non compté ; `size` exigé au
  prochain envoi du service.
- **Mise à jour d'un service :** l'ancienne et la nouvelle instance ensemble, dépassement permis ;
  une à la fois par équipe si la place manque.
- **Service arrêté :** mémoire libérée, pas son disque. `ruche start` revérifie.
- **`ruche revenir` :** mêmes contrôles qu'un envoi.
- **Deux envois au même instant :** le second est recompté après le premier.
- **Cluster :** mémoire et disque sur tout le cluster, processeur et débit sur chaque machine. Une
  copie de secours lancée par Ruche ne compte pas.
- **Mise à jour de Ruche :** aucun service ne redémarre. Une instance entre sous la limite de
  processeur et de débit à son prochain remplacement : la mémoire déjà comptée ne suit pas un
  processus déplacé d'un cgroup à l'autre.

`ruche quota` montre l'accordé, le promis et l'utilisé, par projet. `ruche status` prévient dès 90 %.

## Défauts corrigés en même temps

1. Un volume reste après son service, et rien ne permet de l'effacer : `ruche volume`.
2. Le nombre de fichiers n'est pas limité : un fichier par tranche de 16 Kio de `size`.
3. `ports_tcp` se compte par projet, donc se multiplie par leur nombre.
4. Une équipe crée des projets sans fin, sur les 255 réseaux de la machine.

## Voies considérées

| Voie | Verdict |
|---|---|
| Totaux à l'envoi pour la mémoire et le disque, noyau pour le processeur et le débit | **retenue** : ce qui se partage se partage, ce qui manque aux autres se compte |
| Tout refuser à l'envoi, processeur compris | des services qui dorment consommeraient tout le quota |
| Tout laisser au noyau, mémoire comprise | il tuerait un service au hasard dans l'équipe |
| Priorités de disque (`io.weight`) au lieu d'un plafond | encore 254 ms d'attente au pire, contre 42 ms |

## Mesures

VM Ubuntu 24.04 (noyau 6.8, 4 cœurs, sans KVM), ext4 dans un fichier sur `/dev/loop`, scripts Python
hors de Ruche, un passage par ligne.

| Situation | Mesure | Sans | Avec |
|---|---|---|---|
| Un voisin lance 8 services gourmands, l'équipe un seul | part du processeur | 10 % | 41 % |
| Un voisin écrit sans arrêt, plafond de 20 Mio/s | 99e centile d'un `fsync` | 441 ms | 39 ms |

Voisin absent : 23 ms.

## Limites

- Noyau partagé, pannes et mises à jour communes : entre clients qui ne se connaissent pas, une VM
  chacun.
- Pas de limite de débit réseau par équipe ; les 4 096 connexions du proxy sont communes.
- Copies de sauvegarde montrées, pas comptées. Sessions de débogage hors quota (4 par machine).
- Disque préparé sans quotas : total contrôlé à l'envoi, mais un volume peut dépasser sa taille.
- Débit sur LVM ou disque dédié : à essayer à l'étape 3.
