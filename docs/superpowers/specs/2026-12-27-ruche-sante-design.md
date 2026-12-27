# Ruche : surveiller et diagnostiquer (conception)

- Date : 2026-12-27
- Statut : **validée par romeo le 2026-12-27**, alertes comprises. Plan : `docs/superpowers/plans/2026-12-27-ruche-sante.md`
- Demande : « une commande de monitoring, une commande doctor en cas de soucis, une commande de
  test réseau, de santé disque, tout le nécessaire pour la santé du cluster »

Les sorties ci-dessous sont des maquettes : les chiffres sont inventés, les pannes sont celles
rencontrées sur dsm01 et le PC. *(proposé)* marque un choix que romeo n'a pas encore vu.

## 1. Les commandes

| Commande | Question à laquelle elle répond | Durée | Effet |
|---|---|---|---|
| `ruche doctor` | qu'est-ce qui ne va pas, et que taper pour le réparer ? | 10 s au plus | lit seulement |
| `ruche monitor` | que se passe-t-il en ce moment ? | en continu | lit seulement |
| `ruche test reseau` | le trafic passe-t-il vraiment, de bout en bout ? | 30 s environ | envoie du trafic d'essai |
| `ruche test disque` | le disque rend-il bien ce qu'on lui a confié ? | 1 min ; bien plus avec `--complet` | écrit et relit un fichier d'essai |

`ruche status` gagne une ligne quand quelque chose ne va pas : « 2 problèmes : `ruche doctor` ».
`ruche check` reste le contrôle d'une machine **avant** l'installation.

`doctor` constate, `test` provoque. `doctor` peut donc se lancer n'importe quand, y compris sur un
disque mourant ; `ruche test disque`, non.

## 2. `ruche doctor`

```console
dsm01$ sudo ruche doctor
Ruche 0.4.0 sur dsm01, examinée en 3 s

✗ DISQUE : le SSD USB sdb renvoie des erreurs                             R1601
    Il porte les données de Ruche (/srv/ssd/ruche.img).
    14 erreurs de lecture du noyau depuis 10:52, la dernière il y a 2 min.
    Conséquences : perso/postgres ne démarre pas (R0602), perso/peertube l'attend.
    À faire, dans cet ordre :
      1. arrêtez tout, services compris (données gardées) : sudo ruche uninstall
      2. copiez les données ailleurs : docs/guide-sante.md#disque-en-panne

⚠ DISQUE : le câble de sda perd des données en route                      W1602
    20 erreurs CRC, dont 6 depuis hier. Le disque lui-même se dit sain.
    À faire : machine éteinte, rebranchez ou changez le câble SATA.

✓ démon        en marche, déverrouillé, réponse en 4 ms
✓ réseau       pare-feu, DNS, sorties
✓ certificats  2 valides, le premier à renouveler dans 41 jours
✓ système      mémoire, horloge, noyau
? SMART de sdb non lu : l'adaptateur USB ne le transmet pas

1 problème, 1 avertissement, 1 point non examiné.
```

Règles :

- **La cause d'abord.** Un disque en panne fait échouer dix choses. Elles sont listées sous lui,
  pas comme dix problèmes.
- **Chaque problème finit par quoi faire** : une commande à copier, ou un geste. Un remède qui
  arrête des services ou risque des données le dit. `systemctl stop ruche` ne
  suffit pas ici : les conteneurs continueraient d'écrire.
- **Ce qui n'a pas été vu est dit** (`?`). Jamais « tout va bien » sur un contrôle qui n'a pas pu
  tourner : sans root, disque muet, Ruche arrêté.
- **Rien n'est réparé d'office** *(proposé)*. Pas de `--reparer` : couper Docker, un pare-feu ou un
  disque est une décision.
- Code de sortie : 0 rien, 1 avertissement, 2 problème, 3 contrôle impossible. `--json` pour les
  scripts, `--detail` pour voir chaque contrôle, `ruche doctor disque` pour un seul thème.
- `ruche doctor --rapport` écrit un fichier à joindre à une demande d'aide, **sans secret, et sans
  nom de domaine ni adresse IP** *(proposé)*.

### Quand Ruche est arrêté, verrouillé ou bloqué

`doctor` est exécuté par la commande elle-même, pas par le démon. Il lit la machine en direct (`/sys`,
`/proc`, journal du noyau, systemd, pare-feu, fichier du journal de Ruche), puis demande au démon
ce que lui seul sait, avec 5 s d'attente au plus.

| État de Ruche | Ce qui reste examiné |
|---|---|
| en marche | tout |
| verrouillé | tout, sauf l'essai des secrets ; dit quels services attendent `unlock` |
| arrêté ou planté | machine, disque, pare-feu, montage, dernières erreurs du journal |
| figé (ne répond plus) | pareil, et dit depuis quand il ne répond plus |

Lire un disque en panne peut figer un processus, même face à `kill -9`. Chaque lecture de disque
se fait donc dans un processus à part, abandonné après 5 s : `doctor` rend toujours la main.

## 3. Ce que `doctor` contrôle

En gras, les cas déjà vécus sur dsm01 ou le PC.

| Thème | Contrôles |
|---|---|
| disque | **erreurs d'entrée/sortie du noyau**, erreurs ext4 (`errors_count`), montage repassé en lecture seule, **CRC du câble** et usure (SMART), température ; **disque hôte plein sous le fichier de Ruche**, et le même avant qu'il n'arrive ; place dans Ruche ; **quotas absents** ; volumes presque pleins |
| démon | en marche, redémarrages en boucle, réponse de l'API, **verrouillé**, version du binaire différente de celle qui tourne, données montées au bon endroit |
| services | en attente et pourquoi, redémarrages répétés, tués par manque de mémoire, volumes au plafond |
| réseau | règles de Ruche présentes, **Docker avec `br_netfilter`**, **règles ufw** et firewalld, port 443 tenu par un autre programme, 10.88.0.0/16 pris ailleurs, DNS de la machine |
| certificats | expiration, **dernier refus de Let's Encrypt, avec sa raison** et l'heure du prochain essai, nom qui ne mène pas à cette machine |
| système | mémoire et pression, horloge non synchronisée (elle casse TLS), noyau et modules, restes de Kubernetes |
| cluster | machines absentes ou refusées, versions éloignées, latence ; et le `doctor` des autres machines (§6) |

Le contrôle du disque part du dossier de données et remonte jusqu'au matériel : fichier → système
de fichiers → LVM ou chiffrement → disque physique. C'est ainsi qu'il distingue les deux causes du
même message `R0602 … os error 5` : disque qui lâche, ou disque hôte plein sous un fichier à trous.

**CRC et SMART.**

- Le compteur CRC ne redescend jamais, même câble changé. Seule sa **hausse** compte : Ruche note sa
  valeur chaque jour. À la première lecture, il donne le total et dit qu'il ne sait pas encore s'il monte.
- Ces compteurs demandent `smartctl` (paquet `smartmontools`), qui connaît déjà les bizarreries de
  chaque modèle. Il est **facultatif** *(proposé)* : sans lui, la ligne est en `?` avec le nom du
  paquet. Les erreurs du noyau et d'ext4 sont lues sans rien installer.
- Certains adaptateurs USB et la plupart des VPS ne transmettent pas SMART.

## 4. `ruche monitor`

```console
dsm01$ ruche monitor
dsm01   maître   déverrouillé   1 avertissement : `ruche doctor`          18:42:07
  CPU 12 %  ▂▂▃▂▅▂▂▂     mémoire 5,1/7,7 Gio     disque Ruche 34/60 Gio     charge 0,8
pc      absent depuis 3 h
ionos   témoin   24 ms   CPU 3 %   mémoire 0,6/2,0 Gio

SERVICE          ÉTAT    CPU    MÉMOIRE          DISQUE        REÇU      ENVOYÉ    RELANCES
perso/peertube   prêt    8,1 %  1,2/2,0 Gio      12/40 Gio     1,2 Mo/s  4,8 Mo/s  0
perso/postgres   prêt    1,4 %  310/512 Mio      2,1/10 Gio    40 ko/s   95 ko/s   0
perso/redis      prêt    0,2 %  18/128 Mio       -             12 ko/s   9 ko/s    3 ⚠

q quitter   c trier par CPU   m par mémoire   ↵ détail d'un service
```

- Se rafraîchit toutes les 2 s. `--une-fois` et `--json` pour un script ; dans un tube, c'est
  `--une-fois` d'office.
- `ruche monitor postgres -n perso` : un seul service, avec ses courbes sur 24 h.
- **Historique de 24 h, un point par minute, en mémoire** *(proposé)* : assez pour répondre à « que
  s'est-il passé cette nuit ? ». Une dizaine de kio par mesure ; perdu au redémarrage de Ruche.
  Pas de base de mesures ni de tableau de bord web.
- Les droits sont ceux de `status` : chacun ne voit que ses namespaces ; la ligne de la machine est
  réservée à l'administrateur.
- Coût visé au repos : 1 Mio et 0,1 % d'un cœur au plus, mesuré avant fusion.

## 5. Les tests

### `ruche test reseau`

```console
dsm01$ sudo ruche test reseau
ENTRÉES
  ✓ video.example.org     nom → bonne adresse, 443 ouvert, certificat valide (vu depuis ionos)
  ✗ blog.example.org      le nom mène à une autre adresse que les autres sites   R1621
      À faire : corrigez l'enregistrement DNS chez votre registraire.
ENTRE SERVICES
  ✗ deux conteneurs d'essai ne se joignent pas                                   R1622
      Docker est actif et `br_netfilter` est chargé : il jette ce trafic.
      À faire : sudo iptables -I DOCKER-USER -s 10.88.0.0/16 -d 10.88.0.0/16 -j ACCEPT
SORTIES
  ✓ DNS 9 ms   ✓ registre docker.io 48 ms   ✓ Let's Encrypt 61 ms
MACHINES
  ✓ ionos 24 ms (21 à 38 sur 20 essais, aucune perte)
  ✗ pc ne répond pas, et n'a appelé personne depuis 3 h
```

- **Entre services** : Ruche crée deux espaces réseau vides sur un pont temporaire de sa plage et
  essaie une vraie connexion, dans les deux sens. Il ne devine donc pas si Docker, ufw ou autre chose
  bloque : il le constate, puis cherche le coupable. Aucun service n'est touché, tout est retiré ensuite.
- Le remède proposé dépend du Docker trouvé : la chaîne `DOCKER-USER` n'existe pas quand Docker 29
  est réglé sur nftables (il y faut `--bridge-accept-fwmark`).
- **Entrées** : une box ne laisse pas toujours une machine se joindre par sa propre adresse publique.
  Dans un cluster, l'essai est donc fait **par une autre machine**. Sur une machine seule, un échec est
  annoncé comme « à vérifier d'ailleurs », pas comme une panne. Aucun service tiers n'est interrogé.
- Aucun certificat n'est demandé pendant le test : Let's Encrypt limite les échecs.

### `ruche test disque`

```console
dsm01$ sudo ruche test disque
Disque de Ruche : /var/lib/ruche.img sur sda (SATA, SSD)
  ✓ écrire et relire 64 Mio : identiques
  ⚠ confirmer une écriture : 38 ms au 99e centile ; PostgreSQL sera lent (bon : moins de 10 ms)
  ✓ images : 41 couches relues, empreintes exactes
  ✓ journal d'audit : chaîne intacte
Tout relire (34 Gio, environ 6 min) : `ruche test disque --complet`
```

- Par défaut, moins d'une minute. `--complet` relit chaque octet, en priorité basse et interruptible,
  pour trouver les secteurs morts avant qu'une base n'en ait besoin.
- Il **refuse** de démarrer si `doctor` voit déjà des erreurs d'entrée/sortie : relire tout un disque
  mourant peut l'achever. Il renvoie à la sauvegarde. `--quand-meme` passe outre.
- Il refuse aussi d'écrire s'il reste moins de 1 Gio.
- Il ne prouve pas que le contenu des volumes est juste : Ruche n'en connaît pas l'empreinte. Une
  base se vérifie avec ses propres outils.

## 6. À l'échelle du cluster

- `ruche doctor --cluster` et `ruche test reseau --cluster` interrogent chaque machine par le lien chiffré de
  la PR 24. `monitor` les montre d'office.
- Une machine qui ne répond pas donne une ligne, jamais une attente de plus de 5 s.
- Le VPS témoin envoie sa santé, mais ne reçoit des autres que « va bien / avertissement / problème »,
  sans nom de service : il ne doit rien apprendre d'elles *(proposé)*.
- Le texte venu d'une autre machine est nettoyé avant affichage : une machine piratée ne peut pas
  glisser de commandes au terminal. Les remèdes affichés viennent du binaire local, d'après le
  code reçu, jamais de l'autre machine.

## 7. Être prévenu sans regarder

Le disque de dsm01 s'est dégradé sans que personne ne lance de commande. Le démon refait donc les
contrôles légers de `doctor` toutes les 5 minutes (le disque toutes les heures) et écrit dans
`ruche logs` ce qui **change** : apparition, disparition.

Proposé en plus, à la dernière étape : envoyer ces changements à une adresse HTTPS choisie par romeo
(ntfy, Discord, Slack, n8n).

```console
dsm01$ sudo ruche alerte set          # adresse lue sans l'afficher
dsm01$ sudo ruche alerte essai
```

- Le message porte la machine, le code et le titre du problème. Ni secret, ni extrait de journal.
- « Ruche est verrouillé » est justement une alerte utile : l'adresse ne peut donc pas être un secret
  de Ruche, illisible à ce moment-là. Elle est dans un fichier lisible par root seul.
- Une machine morte ne prévient personne : c'est une autre du cluster qui signale son absence.

## 8. Approches

| | A. Contrôles dans la commande et le démon (**proposé**) | B. Tout dans le démon | C. Outils existants (Prometheus, Netdata, smartd) |
|---|---|---|---|
| Ruche arrêté ou figé | marche | ne marche pas, au pire moment | en partie |
| À installer | rien (`smartctl` facultatif) | rien | plusieurs services et leurs réglages |
| Connaît Ruche (verrou, portes, quotas) | oui | oui | non |
| Coût au repos | presque nul | presque nul | souvent plus que Ruche lui-même |
| Courbes sur des mois | non | non | oui |

A garde la porte ouverte à C : `--json` partout, et une page au format Prometheus peut s'ajouter plus
tard si le besoin vient.

## 9. Construction

- Un module `sante` du binaire `ruche` : une fonction par contrôle, qui rend un constat (code, gravité, titre,
  détail, remède, conséquences) ou « non examiné, parce que ». La commande et le démon l'appellent
  tous deux. Il se sert des contrôles de `ruche install` (pare-feu, plage réseau), sans les
  recopier.
- Codes `R16xx` et `W16xx`. Chacun a sa section dans un nouveau `docs/guide-sante.md`.
- Accès à la machine derrière un trait, comme `HostProbe` : chaque panne est jouée en test avec les
  fichiers et messages d'une vraie. Sur une VM : disque en erreur (`dmsetup error`), disque hôte plein,
  Docker avec `br_netfilter`, ufw, démon figé.
- API : `GET /v1/sante` et `GET /v1/mesures`, lecture seule.
- Aucune nouvelle dépendance prévue.

| Étape | Contenu | Attend |
|---|---|---|
| 1 | `ruche doctor` sur une machine, ligne dans `status` | rien |
| 2 | `ruche test disque`, `ruche test reseau`, contrôles réguliers dans le journal | étape 1 |
| 3 | `ruche monitor` et historique de 24 h | étape 1 |
| 4 | les autres machines : `--cluster`, essai des sites depuis une autre machine | PR 24 fusionnée |
| 5 | alertes | étape 2, et 4 pour les machines absentes |

Une PR à fusionner par étape. « Intégrer l'aide des ressources à Ruche » modifie aussi `ruche-cli` :
l'étape 1 part après elle, ou se rebase dessus.

## 10. Hors de portée

Tableau de bord web, mesures sur des mois, réparation automatique, sauvegardes, surveillance de
l'intérieur des applications (requêtes lentes de PostgreSQL, par exemple).

## 11. Trouvé en préparant ce document

- Les portes `tls` à port dédié (30010 et suivants) ne sont pas joignables de l'extérieur : le pare-feu
  de Ruche n'ouvre jamais ces ports (`open_ports: vec![]`, `crates/ruche/src/node.rs`). `doctor` le
  verrait ; c'est à corriger à part.
- Le dernier refus de Let's Encrypt n'est aujourd'hui que dans le journal. L'étape 1 le garde en mémoire.
