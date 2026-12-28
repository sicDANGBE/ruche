# Banc Ruche / k3s

Ce banc mesure, avec le même protocole pour les deux plateformes, ce que
coûte la plateforme elle-même au repos : RAM et CPU de la VM moins ceux des
conteneurs de services. Le critère du jalon 1 (spec §1) demande à Ruche un
surcoût au moins **2 fois** plus faible que k3s, pour la RAM et pour le CPU.

## Ce qui est mesuré

Chaque passage se fait dans une **VM neuve** (2 vCPU, 4 Go, sans swap), créée
depuis une image cloud et `cloud-init.yaml`, puis détruite.

0. **VM nue** (référence, hors critère) : la même mesure avant toute
   installation, pour voir ce que pèse le système seul.
1. **Plateforme seule** : installation, démarrage, attente que la plateforme
   soit prête, stabilisation (`--settle`, 300 s par défaut), puis mesure
   (`--window`, 600 s par défaut), un échantillon toutes les 5 s.
2. **Avec services** : PostgreSQL (volume persistant), n8n (relié à
   PostgreSQL) et une page web nginx non privilégiée derrière TLS, à partir des
   **mêmes images**, épinglées par empreinte dans `services/images.lock`.
   Stabilisation, puis mesure comme en 1.
3. **Démarrage** : arrêt complet de la plateforme et de ses conteneurs, puis
   temps entre la commande de démarrage et le moment où les trois services
   répondent à leur sonde et où la route TLS sert la page.

Pour chaque échantillon, `measure sample` lit :

- RAM : `MemTotal − MemAvailable` de `/proc/meminfo` pour la VM entière, et
  `memory.current` de chaque cgroup de service ;
- CPU : `usage_usec` de `cpu.stat` de la racine des cgroups et de chaque
  cgroup de service, en delta sur la fenêtre, ramené en millicœurs.

Surcoût = total − services. `measure summarize` calcule la médiane de chaque
passage, puis la médiane et l'écart (min–max) entre passages, et écrit
`summary.md` avec le verdict.

## Lancer le banc

Depuis la machine hôte (Linux, QEMU, `cargo` avec la cible
`x86_64-unknown-linux-musl`) :

```sh
bench/qemu.sh ruche --runs 5
bench/qemu.sh k3s --runs 5
cargo run -q -p measure -- summarize bench/results/$(date +%Y-%m-%d)
```

Pour aller plus vite sur un hôte costaud, `bench/parallel.sh <vm>` lance
chaque passage dans sa propre VM, au plus `<vm>` à la fois (2 vCPU et 4 Go
chacune ; gardez 2 cœurs et 4 Go libres pour l'hôte), puis fusionne les
résultats dans le même dossier :

```sh
bench/parallel.sh 5          # 5 passages ruche + 5 passages k3s, 5 VM à la fois
cargo run -q -p measure -- summarize bench/results/$(date +%Y-%m-%d)
```

Une seule plateforme se relance sans toucher aux autres
(`bench/parallel.sh 3 k3s`), et `--merge` refait seulement la fusion. Un
passage k3s avec ses services occupe environ 4,2 Go de RAM sur l'hôte : prévoyez
de la marge, 5 VM k3s ont saturé un hôte de 30 Go.

La durée d'un passage vient surtout des attentes fixes du protocole
(stabilisation de 5 min puis fenêtre de 10 min, pour chacune des trois
phases) : un hôte plus rapide ne les raccourcit pas, le parallélisme si.

Variables utiles :

- `RUCHE_BENCH_IMAGE` : image cloud qcow2 (Debian 13 « genericcloud »
  recommandée ; par défaut `<dossier de travail>/noble.img`) ;
- `RUCHE_BENCH_DIR` : dossier de travail (par défaut `~/.cache/ruche-bench`) ;
- `RUCHE_BENCH_OUT` : dossier des résultats (par défaut `bench/results/<date du lancement>`) ;
- `RUCHE_BENCH_CA` : autorité de certification à installer dans la VM quand
  le réseau passe par un proxy qui intercepte TLS.

`qemu.sh` compile `ruche` et `measure` en statique, démarre la VM, y copie
`bench/`, le binaire et les deux unités de `packaging/`, lance `run.sh` dans la VM et
rapatrie les CSV dans `bench/results/<date>/` :

- `<plateforme>-platform-<n>.csv`, `<plateforme>-services-<n>.csv` :
  échantillons bruts ;
- `<plateforme>-startup.csv` : temps de démarrage, un passage par ligne ;
- `<plateforme>-run-<n>.log` : journal du passage ; `<plateforme>-journal-<n>.log` : journal de la plateforme ;
- `notes.md` (facultatif) : conditions du passage, reprises en tête de `summary.md`.

`run.sh` se lance aussi seul, dans une VM préparée à la main :
`sh bench/run.sh ruche --run 1 --out /root/results`.

## Détails par plateforme

**k3s** (`k3s/platform.sh`) : version publiée épinglée (binaire, images
« airgap » et script d'installation vérifiés par empreinte), configuration par
défaut (Traefik, CoreDNS, metrics-server, local-path). Le certificat de la
route web est autosigné : ACME n'est pas compté côté k3s. Les cgroups des
services sont ceux des pods du namespace `bench`.

**Ruche** (`ruche/platform.sh`, `ruche/objects/`) : `ruche init` (les parts
Shamir restent dans la VM), service systemd fourni, `ruche apply` des objets.
Le certificat vient d'un vrai échange ACME TLS-ALPN-01 avec Pebble (autorité
de test de Let's Encrypt), qui tourne dans la VM pendant le déploiement et est
arrêté avant la mesure. Les cgroups des services sont ceux des instances sous
`/sys/fs/cgroup/ruche`.

Les sondes de PostgreSQL et n8n ont `start_period = "10m"` : chez Ruche, une
sonde qui échoue après ce délai redémarre l'instance, alors que les manifestes
k3s n'ont qu'une `readinessProbe`. Sans ce délai, une initialisation lente
(initdb sans KVM) serait interrompue.

## Écarts au protocole de la spec

- Le passage de référence publié ici tourne sous QEMU **sans KVM** (émulation
  TCG) : les temps et le CPU sont gonflés pour les deux plateformes de la même
  façon, le rapport reste comparable mais les valeurs absolues ne le sont pas.
- Image Ubuntu 24.04 au lieu de Debian 13, et disque de la VM non chiffré
  (seuls les volumes Ruche le sont, par fscrypt).
- La colonne « k3s allégé » (`--disable traefik,metrics-server`) n'est pas
  encore produite : sans Traefik, k3s n'a plus de route TLS et les services ne
  sont plus les mêmes.
- Les écarts de chaque résultat publié sont rappelés en tête de son
  `summary.md`.
