# Ruche en deux programmes : les ordres et les visiteurs

**Validée par romeo le 2026-12-27. Une PR par étape.**

Demande de romeo : « ce qui reçoit les ordres et ce qui sert les utilisateurs doit être dissocié,
[…] mais on doit rester léger et rapide ».

## 1. En bref

Oui, il faut séparer. Un seul fichier à installer, comme aujourd'hui, mais **deux programmes en
marche** :

- **`ruche`**, les ordres : commandes, réglages, clé maître, conteneurs, demande de certificats,
  lien entre machines.
- **`ruche-entree`**, les visiteurs : ports 443 et 80, ports dédiés, et le réseau dont les
  services ont besoin pour se parler (noms DNS, sorties vers Internet).

Si `ruche` tombe ou se met à jour, **les sites continuent sans pause ni coupure**, téléchargements
compris. Coût : **environ 4 Mo de mémoire en plus**, et aucune étape de plus sur le trajet d'une
visite.

## 2. Pourquoi changer d'avis

La conception précédente avait écarté cette voie : plus de mémoire, deux programmes à accorder.
Deux faits pèsent plus lourd :

1. **La mémoire coûte peu.** L'entrée seule, mesurée avec un site et 100 visites : 4 Mo. Ruche
   entier, aujourd'hui : 11 Mo.
2. **La sécurité y gagne beaucoup.** Aujourd'hui, le programme qui lit ce qu'envoie Internet
   tourne en root et tient la clé maître. Séparé, il n'a ni root, ni la clé maître, ni accès aux
   conteneurs autrement que par le réseau.

## 3. Ce qui se passe en cas de panne

| Événement | Aujourd'hui (0.3.0) | Avec les ports gardés | Avec deux programmes |
|---|---|---|---|
| `ruche` plante | sites coupés jusqu'à `ruche unlock` | visites en cours perdues, les autres attendent 1 à 2 s | **rien** pour les visiteurs |
| Mise à jour | sites coupés, puis 2 parts | attente de 1 à 3 s, longs téléchargements coupés | **rien**, sauf si l'entrée elle-même change |
| `ruche` reste en panne | sites coupés | sites coupés | sites servis ; plus aucun changement possible, un conteneur qui tombe n'est pas relancé |
| `ruche-entree` plante | sans objet | sans objet | relancée en 0,5 s environ avec ses dernières routes ; visites en cours perdues |
| Machine redémarrée | `ruche unlock` | `ruche unlock` | `ruche unlock` |
| Machine perdue | sites perdus | sites perdus | sites perdus : c'est le rôle du cluster |

Les deux premières colonnes sont essayées. La dernière est ce que la conception doit prouver.

## 4. Garder les ports reste utile

Ce travail n'est pas remplacé, il devient la base de l'entrée. `ruche-entree` peut planter et se
met aussi à jour : c'est là que « le port reste ouvert et les visiteurs patientent » servira.
Le code passe d'un programme à l'autre presque tel quel. Je conseille donc de publier les ports
gardés tout de suite, puis de séparer.

## 5. Qui a quoi

| | `ruche` (ordres) | `ruche-entree` (visiteurs) |
|---|---|---|
| Compte | root, nécessaire pour les conteneurs | compte dédié, sans droit particulier sauf ouvrir les ports |
| Clé maître | oui, gardée par systemd | **jamais** |
| Clés privées des certificats | oui, chiffrées dans l'état | celles des sites servis, en mémoire seulement |
| Secrets des services, audit, réglages | oui | non |
| Ports | aucun vers Internet (sauf l'administration à distance, si elle est activée) | 443, 80, ports dédiés, DNS et sortie des projets |

**Si l'entrée est piratée**, l'attaquant lit le trafic des sites servis et leurs certificats. Il
n'a ni la clé maître, ni les secrets, ni le pouvoir de lancer un conteneur. Aujourd'hui il aurait
tout.

On pourrait garder aussi les clés des certificats hors de l'entrée, en demandant à `ruche` de
signer chaque connexion. Je le déconseille : les sites dépendraient de nouveau de `ruche`.

## 6. Comment ils se parlent

- Par un fichier-socket local, réservé à ces deux comptes. Rien ne passe par le réseau.
- `ruche` envoie **toute** la table à chaque changement : routes, certificats, noms DNS, sorties
  permises. Pas de différences à rejouer, donc pas de décalage possible.
- L'entrée garde la dernière table reçue. Elle la confie aussi à systemd, en mémoire protégée comme
  la clé maître, pour la retrouver si elle plante **même quand `ruche` est arrêté**. Jamais sur le
  disque.
- La table porte un numéro de format. Une entrée qui ne le connaît pas garde l'ancienne table et le
  signale, au lieu d'en appliquer la moitié.
- Les autres machines du cluster arrivent aussi par le 443. L'entrée les reconnaît à leur annonce et
  passe la connexion à `ruche` sans la déchiffrer : la clé de la machine reste chez `ruche`.
- Si une instance ne répond pas, l'entrée essaie la suivante du même service. C'est utile quand
  `ruche` n'est pas là pour retirer l'instance tombée.
- `ruche status` et `ruche doctor` montrent les deux programmes.

## 7. Autres voies

| Voie | Pour | Contre |
|---|---|---|
| Rester à un programme, ports gardés | rien à ajouter | pause de 1 à 3 s, longs transferts coupés, et l'entrée tourne en root avec la clé maître |
| **Deux programmes, un seul fichier (conseillé)** | §1 | un échange interne à tenir compatible |
| Trois programmes ou plus (DNS à part…) | pannes plus isolées | plus de mémoire, sans gain visible pour les sites |
| Un proxy existant devant (Traefik, Caddy, nginx) | éprouvé | un second produit à installer, régler et mettre à jour ; ses réglages à traduire |

## 8. Décisions

| # | Question | Proposé |
|---|---|---|
| 1 | Où couper | **visiteurs, DNS et sorties d'un côté, tout le reste de l'autre**. Sans le DNS, un site ne retrouverait plus sa base de données pendant une panne |
| 2 | Livraison | **un seul fichier `ruche`, deux services systemd**. `ruche install` s'occupe des deux |
| 3 | Clés des certificats | **dans la mémoire de l'entrée**, jamais sur le disque en clair |
| 4 | Ports gardés | **publiés avant**, puis déplacés dans l'entrée |

## 9. Étapes et preuves

| Étape | Livre | Preuve |
|---|---|---|
| **1. Séparer** | deux services, table envoyée en entier, entrée sans root ni clé maître, réserve de la table, connexions du cluster transmises | `ruche` tué, puis arrêté une minute : aucune visite ratée ni ralentie, un long téléchargement se termine, un service joint sa base par son nom ; aucune trace de la clé maître dans la mémoire de l'entrée |
| **2. Tenir sans `ruche`** | instance suivante si l'une ne répond pas, `status` et `doctor` | une instance tuée pendant que `ruche` est arrêté : le site répond toujours |
| **3. Mettre à jour sans bruit** | l'entrée n'est relancée que si elle a changé | mise à jour pendant des visites : aucune attente si l'entrée n'a pas changé |

Limites de mémoire vérifiées par la CI : l'entrée au repos sous 6 Mo, et l'ensemble toujours au
moins deux fois sous k3s. Le temps ajouté à une visite doit rester nul à la mesure près.

**Étape 3, comment savoir si l'entrée a changé.** Une empreinte est calculée à la compilation : code
de l'entrée et des crates qu'elle utilise, bibliothèques externes, compilateur, unité systemd.
`ruche install` la demande au programme en marche et la compare à la sienne. Personne n'a de numéro
à augmenter : l'oublier aurait laissé tourner une entrée trouée après un correctif de sécurité. En
contrepartie, une bibliothèque qui change pour `ruche` seul relance aussi l'entrée.

## 10. Ce qui n'est pas réglé ici

Perdre la machine entière coupe toujours ses sites. La réponse est l'entrée sur plusieurs machines
et le placement des services, prévus dans le cluster. Cette séparation y aide : une machine pourra
ne porter que l'entrée.

## 11. Ce qui a été mesuré

- Entrée seule : programme d'essai du dépôt (`crates/ruche-proxy/examples/idle.rs`), un site, 100
  visites HTTPS, 3,9 Mo. DNS, sorties et échange avec `ruche` n'y sont pas : le chiffre final peut
  être un peu plus haut.
- Ruche entier : 11 Mo, dans une machine d'essai avec un site.
- Attentes de 1 à 3 s : machine d'essai lente, sans accélération matérielle. Elles comprennent la
  visite elle-même, 0,5 à 0,7 s sur cette machine.
