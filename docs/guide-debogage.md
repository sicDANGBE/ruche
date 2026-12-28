# Déboguer un service avec Ruche

`ruche debug` ouvre un terminal d'outils **à côté** d'un service en marche. Rien
n'est installé dans l'application, rien n'y est modifié, et tout disparaît à la
fin. Ce terminal ne lit jamais l'environnement ni les secrets de l'application.

| Besoin | Commande | Droit |
|---|---|---|
| Regarder, tester le réseau | `ruche debug web -n maison/site` | `debug` |
| Variables et processus | `ruche debug env web …`, `ruche debug ps web …` | `debug` |
| Voir passer le trafic | `ruche debug web … --capture -o web.pcap` | `debug` |
| `strace`, `gdb` sur une copie | `ruche debug web … --copie` | `debug` |
| `strace`, `gdb` sur l'instance réelle | `ruche debug web … --tracer` | `debug-tracer`, second facteur |

Essayez dans cet ordre : une copie suffit presque toujours, et elle ne montre
aucun vrai secret.

## 1. Préparer (une fois)

Ruche ne publie pas d'image d'outils. Le dépôt fournit deux recettes,
`outils/debug` et `outils/debug-trace` (avec `strace` et `gdb`). Construisez-les,
poussez-les dans votre registre, puis nommez-les dans la policy :

```toml
api = "ruche/v1"
kind = "policy"
name = "socle"
namespace = "plateforme"

[debug]
outils = "ghcr.io/moi/debug@sha256:<empreinte>"
outils_trace = "ghcr.io/moi/debug-trace@sha256:<empreinte>"
depots = ["dl-cdn.alpinelinux.org"]      # facultatif, voir plus bas
```

Les droits `debug` et `debug-tracer` s'accordent à une personne, dans un
namespace : voir [Donner accès à d'autres personnes](guide-demarrage.md#6-donner-accès-à-dautres-personnes).

## 2. Le terminal d'outils

```sh
ruche debug web -n maison/site
```

- Vous êtes sur le réseau de l'instance : `curl localhost:8080` lui parle.
- Ses fichiers et ses volumes sont dans `/cible`, en lecture seule, sans ses
  secrets. Vous n'y lisez que ce que l'application laisse lisible à tous les
  comptes : un mot de passe rangé dans un fichier ouvert à tous se verrait.
- Vous êtes aussi derrière sa porte : une page d'administration que
  l'application ne protège que par « réservé à `localhost` » vous répondra.
- Limites : 0,25 CPU, 128 Mio, 30 minutes (`--ttl 2h`, 4 h au plus), quatre
  sessions à la fois sur le nœud.
- `--env NOM=valeur` apporte vos variables. `--secret nom` monte un secret créé
  avec `usage = "debug"` dans `/run/secrets` ; un secret de l'application est
  refusé.
- `--net jumeau` donne une autre adresse du même projet, avec les mêmes règles.
  Avec `--sortie-paquets`, cette session seule peut joindre en HTTPS les dépôts
  listés dans `depots`, pour `apk add`.

Sans ouvrir de terminal :

- `ruche debug env web -n maison/site` montre les variables ; les secrets y sont
  un nom, une révision et une date, jamais une valeur.
- `ruche debug ps web -n maison/site` montre les processus, sans leurs arguments.
- `ruche debug signal web QUIT -n maison/site` demande un état à un programme qui
  sait le donner (JVM, Go). Ruche refuse si le programme en mourrait.

## 3. Capturer le trafic

```sh
ruche debug web -n maison/site --capture -o web.pcap
ruche debug web -n maison/site --capture | wireshark -k -i -
```

Seuls les en-têtes IP, TCP et UDP sont enregistrés : adresses, ports, tailles,
retransmissions. Le contenu est coupé avant d'être écrit, parce qu'il peut
contenir des mots de passe.

## 4. Tracer une copie

```sh
ruche debug web -n maison/site --copie
strace -f -p 2          # le programme du service porte le numéro 2
```

La copie démarre avec la même image et la même configuration, mais des volumes
vides, une autre adresse, et **vos secrets de débogage à la place des vrais** :

```toml
api = "ruche/v1"
kind = "secret"
name = "pg-password-debug"
namespace = "maison/site"
usage = "debug"
remplace = "pg-password"
valeur = "…"
```

S'il en manque un, Ruche refuse et écrit les objets à créer. Il refuse aussi si
le service a un mot de passe écrit en clair dans `[env]` : la copie vous le
montrerait. Rangez-le dans un objet `secret`. Aucun visiteur
n'arrive sur la copie. Elle marche aussi quand le service est arrêté ou ne
démarre plus ; s'il s'arrête aussitôt, la clôture donne son code et ses
dernières lignes de journal.

## 5. Tracer l'instance réelle

Quand le défaut n'apparaît qu'en production. Il faut trois accords :

1. le service l'autorise, par `trace = "autorise"` en tête de son fichier. Une
   instance neuve remplace alors l'ancienne : à prévoir avant l'incident ;
2. la personne a le droit `debug-tracer` (jamais implicite, même pour root) ;
3. elle donne un code de son application d'authentification.

```sh
ruche debug web -n maison/site --tracer
```

Ruche délivre une clé, valable quinze minutes, pour une instance, une personne et
une session. La session finit avec elle.

**Ce que vous devez savoir avant :**

- `strace` et `gdb` peuvent montrer les secrets de l'application. Ruche les note
  comme exposés (voir plus bas).
- Un programme arrêté par `gdb` ne répond plus à sa sonde : après quelques
  échecs, Ruche ne lui envoie plus de visiteurs, et la remplace au bout de 5 minutes, ce
  qui ferme la session. Pour plus de temps, écrivez `relance_apres` dans `[probe]`.
- `gdb` s'attache et montre les registres et les fils, mais ne lit pas la mémoire
  et n'y pose pas de point d'arrêt : ce droit ouvrirait aussi les volumes de
  production en écriture. Pour un vrai `gdb`, prenez une copie.
- La saisie se fait ligne par ligne, sans complétion ni flèches. Chaque ligne, et
  chaque programme que le terminal lance, est écrit dans l'audit **avant** de
  partir. Ce qui s'affiche n'y est jamais.
- Un mot de passe tapé dans une ligne finit donc dans l'audit : ne le tapez pas,
  apportez-le avec `--secret`.

**Limites de la trace.** Un programme peut changer ses arguments entre leur
inscription et son lancement. Et `gdb` peut faire agir l'application elle-même :
la ligne tapée est inscrite, pas ce que l'application fait ensuite.

### Après un traçage

```sh
ruche secret rotate --service web -n maison/site   # liste, ne change rien
ruche secret rotate jeton -n maison/site           # généré par Ruche : nouvelle valeur
ruche secret set cle-api -n maison/site            # sinon : lit la valeur au clavier
```

`ruche status` rappelle ces secrets tant qu'ils n'ont pas changé. Une nouvelle
valeur remplace les instances du service. Attention : le mot de passe d'une base
déjà créée ne change pas avec le secret, changez-le aussi dans la base.

## 6. Voir et couper les sessions

```sh
ruche debug sessions
ruche debug revoke web -n maison/site
```

`revoke` (administrateur du namespace) ferme aussitôt les sessions du service et
annule les clés pas encore utilisées. Retirer le droit d'une personne, ou la
personne, ferme aussi ses sessions.

## 7. Qui a fait quoi

```sh
ruche audit list --service web -n maison/site --depuis 24h
ruche audit verify
```

| Action | Ce qu'elle dit |
|---|---|
| `debug-ouverture`, `debug-fermeture` | terminal d'outils ou copie : image, durée, raison de la fin |
| `debug-capture`, `debug-capture-fin` | capture réseau |
| `debug-cle` | clé délivrée ou refusée ; seule son empreinte est écrite |
| `trace-ouverture`, `trace-fin` | traçage : personne, uid, qui a donné le droit, secrets exposés |
| `trace-ligne`, `trace-programme` | chaque ligne tapée, chaque programme lancé |
| `debug-revocation` | sessions coupées, clés annulées |
| `refus-omis` | refus au-delà de 20 par minute pour un compte : leur nombre |

Chaque entrée contient l'empreinte de la précédente. Une entrée modifiée ou
effacée se voit avec `ruche audit verify`. Si l'audit ne peut plus écrire, le
traçage s'arrête.

## 8. Copier les traces hors de la machine (facultatif)

Sur une seule machine, root peut toujours effacer un fichier : `verify` le
montre, mais ne le rend pas. Pour une trace que personne ne peut effacer,
ajoutez au namespace un stockage S3 dont le seau a le **verrouillage d'objets**
(Object Lock) :

```toml
api = "ruche/v1"
kind = "namespace"
name = "maison"
namespace = "plateforme"
registres = ["docker.io"]

[trace]
url = "https://s3.eu-west-3.amazonaws.com/mon-seau/ruche"
region = "eu-west-3"
identifiant = "AKIA…"
secret = "s3-trace"          # secret du même namespace : la clé d'accès
retention_jours = 365
```

- Vaut pour le namespace et ses projets. Sans cette section, tout fonctionne ;
  l'ouverture d'un traçage et `ruche check` (`W0008`) disent seulement que la
  trace est effaçable localement.
- Avec elle, chaque entrée de traçage part **avant** l'action, en mode
  conformité. Destination injoignable : la session ne s'ouvre pas, ou se ferme
  (`R1210`). Le reste de Ruche n'en dépend pas.
- Donnez à la clé d'accès le seul droit d'écrire (`s3:PutObject` et
  `s3:PutObjectRetention`).
- Si le stockage n'applique pas le verrou, l'ouverture le dit.
- L'adresse doit être publique et en HTTPS. Chaque programme lancé attend un
  aller-retour vers le stockage.

## 9. Refus courants

| Code | Raison | Que faire |
|---|---|---|
| `R1001` | droit absent | un administrateur applique un objet `droit` |
| `R1002` | pas d'image d'outils | section `[debug]` de la policy, ou `--outils` |
| `R1006` | quatre sessions déjà ouvertes | `ruche debug sessions` |
| `R1010` | secret de débogage manquant, ou secret en clair dans `[env]`, pour une copie | créer les objets affichés |
| `R1011` | mémoire insuffisante pour une copie | libérer de la mémoire |
| `R1021` | traçage non autorisé par le service ou l'instance | `trace = "autorise"` puis `ruche apply` |
| `R1022` | instance déjà tracée | attendre, ou `ruche debug revoke` |
| `R1023` | clé expirée ou déjà utilisée | relancer `--tracer` |
| `R1025` | trop de connexions ouvertes à l'API par ce compte | en fermer, ou réessayer |
| `R1030` | secret non généré par Ruche | `ruche secret set` |
| `R1113` | code du second facteur refusé | attendre le code suivant, vérifier l'heure |
| `R1210` | copie des traces impossible | section `[trace]`, secret, réseau |

`strace` et `gdb` ne s'attachent pas si le noyau l'interdit
(`kernel.yama.ptrace_scope = 3`) : `ruche check` le signale par `W0007`.
