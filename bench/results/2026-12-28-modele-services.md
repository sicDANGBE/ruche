# Mesure au repos du 28 décembre 2026 : ensembles, sondes, copies, pods, tâches

Comparaison directe, pas un passage complet du banc : `main` (1596917) contre la branche
des tâches, binaires optimisés, même VM Ubuntu 24.04 **sans KVM**, un après l'autre, deux
passages. 5 services avec sonde HTTP ; 45 s d'attente, puis 90 s de mesure du démon seul.
Sans KVM, les millicœurs ne valent que pour comparer les deux colonnes.

| | `main` | branche |
|---|---|---|
| mémoire propre | 1396 et 1432 Ko | 1596 et 1604 Ko |
| mémoire, part des fichiers comprise (PSS) | 5,6 Mo | 6,4 Mo |
| processeur | 22,8 et 22,7 | 25,3 et 22,6 |
| taille du binaire | 13,3 Mo | 14,6 Mo |

10 tâches déclarées en plus : 6,5 Mo de PSS, 26,7 millicœurs, mesurés une fois.

Le processeur est dans la dispersion des passages. La marge du jalon 1 reste : k3s prend
671 Mio de plus que la VM nue, Ruche 3 (banc KVM du 20 décembre). À repasser en entier,
avec KVM, avant la version qui portera ces étapes.
