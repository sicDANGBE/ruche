# `ruche update` : mettre à jour une machine, puis tout le cluster

Date : 2026-12-27. Statut : **validée par romeo le 2026-12-27 ; étape 1 codée, étape 2 en cours**.
Complète le plan de mise à jour de [deux versions ensemble](2026-12-27-ruche-versions-melangees-design.md) (4.7).

## 1. La demande

romeo, le 2026-12-27 : `ruche update` met la machine à jour seul. Une fois le maître à jour, il
ordonne aux autres de se mettre à jour. À celles qui ne peuvent pas télécharger le programme, il
l'envoie, signé. Le playbook Ansible ne sert plus à installer ni à mettre à jour.

## 2. Ce qu'on voit

```
dsm01$ sudo ruche update
Ruche 0.4.0 → 0.5.0   notes : https://github.com/sicDANGBE/ruche/releases/tag/v0.5.0
✓ téléchargé, signature de romeo vérifiée
✓ Ruche 0.5.0 installé, démarré, déverrouillé
Les autres suivront dans 10 minutes, une par une : ionos, puis pc.
  les garder dans leur version : sudo ruche update --suspendre

dsm01$ ruche node
NOM    RÔLE    ÉTAT             VERSION
dsm01  maître  présent (ici)    0.5.0
ionos  témoin  présent (24 ms)  0.5.0
pc     second  éteint           0.4.0   suivra à son retour
```

## 3. Le danger, et ce qui protège

Une machine va en commander d'autres, en root. Une seule règle répond à presque tout : **chaque
machine vérifie elle-même la signature de romeo avant d'installer. L'ordre du maître dit seulement
quand.**

| Si l'attaquant tient… | Il peut | Il ne peut pas |
|---|---|---|
| le maître | faire passer les autres à une version plus récente, vraiment signée | leur installer autre chose, ni les faire revenir à une version trouée |
| le VPS témoin | rien : ses ordres de mise à jour sont ignorés | |
| le compte GitHub, ou un runner | publier un faux programme, que `ruche update` refuse | le signer |
| le réseau | couper le téléchargement | le remplacer |
| la clé de signature et sa phrase de passe | tout | |

Limite : la signature dit que romeo a approuvé ces fichiers, compilés par GitHub. Un runner piraté
avant la signature passerait. Recompiler chez soi et comparer fermerait ce trou, plus tard.

## 4. La signature

| | Où est la clé | Pour | Contre |
|---|---|---|---|
| **A** | **sur le PC de romeo, protégée par une phrase de passe** | un compte GitHub volé ne suffit pas | une commande de plus par version |
| B | dans les secrets de GitHub | rien à faire | qui tient le compte GitHub tient toutes les machines |
| C | pas de clé : identité GitHub (Sigstore) | rien à garder | même faiblesse que B, et beaucoup de code à vérifier |

**Conseillé : A.** Tout l'intérêt de la signature est de ne pas dépendre de GitHub.

- Clé Ed25519 faite par `ssh-keygen`, déjà présent sur le PC. Elle pourra vivre plus tard sur une
  clé USB de sécurité.
- **Deux clés publiques** sont inscrites dans Ruche : celle de tous les jours et une de secours,
  gardée ailleurs. Si la première est perdue ou volée, la seconde signe une version qui la remplace.
- On signe une petite fiche : numéro de version, empreinte SHA-256 de chaque fichier, versions d'où
  l'on peut venir. Un fichier d'une autre version ne peut donc pas être présenté à la place.

- **Où sont les clés publiques** : dans le dépôt, `packaging/cles-de-version.pub`. Le modifier ne
  suffit pas à faire accepter une clé : une machine ne connaît que celles du programme qu'elle a
  déjà. Une nouvelle clé n'arrive donc que par une version signée avec une ancienne, et
  `signer.sh` montre tout changement de clé avant de signer.
- **La clé privée reste hors de GitHub et de tout git**, même privé : sinon ce serait le choix B.

Publier devient : pousser l'étiquette, attendre la compilation, puis `scripts/signer.sh v0.5.0`. Tant
que la version n'est pas signée, c'est une préversion : ni `ruche update` ni la commande `curl` ne
la voient.

## 5. L'ordre donné par le maître

Rien n'est ajouté à l'état copié : le maître à jour garde la fiche signée, et la propose par le lien
du cluster aux machines plus anciennes. Si le maître change en route, le nouveau continue s'il est
lui-même à jour ; sinon tout attend.

1. Le maître tourne depuis 10 minutes dans la nouvelle version, sain.
2. Il choisit **une** machine : d'abord le témoin, puis les autres. Jamais une étape qui ferait
   perdre la majorité.
3. La machine vérifie la signature, que la version est plus récente que la sienne, qu'elle peut y
   passer directement et qu'elle a la place.
4. Elle télécharge le programme depuis GitHub. **Si elle n'y arrive pas, le maître le lui envoie.**
   L'empreinte est contrôlée dans les deux cas.
5. Elle garde l'ancien programme, installe le nouveau et redémarre.
6. Elle a 5 minutes pour revenir saine : reliée, copie identique, services prêts comme avant. Le
   maître passe alors à la suivante.

**Le maître d'abord.** C'est la demande de romeo, et elle remplace « le maître en dernier » de la
conception précédente. Ce que cela coûte : la nouvelle version est essayée en premier sur dsm01, la
machine qui porte les services. `ruche update` lancé d'abord sur une autre machine reste possible ;
elle ne commande alors personne.

### Par où passe le programme

romeo proposait un port d'administration. Celui de la PR 26 (30000) n'écoute que sur le réseau de la
maison : le VPS ne le verrait pas. **Conseillé : le lien du cluster.** Il est déjà chiffré, chaque
machine y est reconnue par sa clé, et il marche sans ouvrir de port. L'envoi est limité à un à la
fois, pour ne pas gêner les sites.

## 6. Si une machine échoue

- **Tout s'arrête** : aucune autre machine ne reçoit l'ordre.
- **Elle revient seule à l'ancien programme** s'il ne répond pas au bout de 5 minutes. C'est
  systemd qui surveille, pas le Ruche en panne. L'état reste lisible par l'ancienne version, car
  aucune nouveauté n'est acceptée tant que toutes les machines ne sont pas passées.
- `ruche node` et `ruche status` disent laquelle et pourquoi. La même version ne lui est plus
  proposée avant `sudo ruche update --reprendre`.
- Chaque ordre, réussite, échec et retour est inscrit dans l'audit.

## 7. Sans les parts de la clé

Une mise à jour commandée n'a personne pour donner 2 parts. L'étape 3 dépend donc de la PR 33, où
Ruche garde sa clé pendant un redémarrage. Une machine verrouillée, ou au noyau trop ancien pour
cela, n'est **pas** mise à jour : `ruche node` dit d'y lancer `ruche update`.

## 8. Les étapes

1. **`ruche update` sur une machine.** Même protection que la commande `curl` d'aujourd'hui :
   HTTPS et empreinte SHA-256. Aucune machine n'en commande une autre.
2. **La signature** : clés de romeo, `scripts/signer.sh`, contrôle dans `ruche update`. Ensuite, une
   version non signée est refusée.
3. **Le maître ordonne** : sections 5 à 7. Après la PR 33 et l'étape 2. Essais : trois machines, une
   sans Internet, une version qui ne démarre pas, un faux programme, un ordre du témoin, un maître
   perdu en route.

Une machine doit déjà avoir la version de l'étape 3 pour obéir : celle-là s'installe à la main partout.

## 9. Validé par romeo

1. La clé de signature sur son PC, avec une clé de secours (A).
2. Les autres machines suivent toutes seules, 10 minutes après le maître, sauf `--suspendre`.
3. Le programme passe par le lien du cluster, et non par le port 30000.
4. Tout s'arrête au premier échec, et la machine en échec revient seule à l'ancienne version.
