# Ruche : plusieurs conteneurs par pod

Étape 5 de la conception validée « Ruche : pods, copies, sondes et réglages ».

```toml
[containers.cache]
image = "docker.io/library/redis@sha256:…"
cpu = "0.2"
memory = "64Mi"
probe_tcp = 6379                 # facultatif : prêt quand ce port répond
args = ["redis-server", "--save", ""]
tmpfs = ["/data"]

[containers.cache.env]
MODE = "cache"

[containers.cache.volumes]
data = "/data"                   # un volume du service, à ce chemin

[containers.cache.configs]
reglages = "/etc/redis"
```

- Seule exception aux deux niveaux de tableaux par fichier. 5 conteneurs ajoutés
  au plus.
- `command`, `args`, `tmpfs` et `configs` complètent ce que montrait la
  conception : sans eux, un envoi de journaux ne pourrait pas être réglé.
- Le conteneur principal reste celui du service. Ports, sondes, `porte`,
  `ruche exec`, `ruche debug` et `ruche load` ne parlent que de lui.

## Partagé, ou pas

Partagé : l'adresse (donc `localhost`), le nom d'hôte, la plage d'uid du
projet, et les volumes demandés.

Séparé : image, racine en lecture seule, processus, `cgroup`, droits, seccomp,
Landlock, secrets. Un conteneur ajouté ne voit ni les secrets ni les variables
du principal, et l'inverse.

Un port ne s'écoute qu'une fois dans un pod : `probe_tcp` est refusé s'il est
déjà dans `ports` ou chez un autre conteneur (R0218).

## Vie

1. Volumes et réseau du pod prêts, les conteneurs ajoutés partent ensemble.
2. Le principal part quand chacun répond sur `probe_tcp` (sans `probe_tcp` :
   dès qu'il tourne). Cette attente compte dans le délai de démarrage du
   service ; passé ce délai, retour à la version précédente, comme pour une
   sonde en échec. Elle ne retient pas les autres services.
3. Un conteneur ajouté qui s'arrête est relancé seul, de plus en plus tard
   (1 s à 5 min, comme une instance). Le principal continue ; sa propre sonde
   dit s'il en souffre. `ruche status` montre lequel est tombé.
4. À l'arrêt, le principal d'abord, puis les autres.
5. Si le principal s'arrête, tout le pod est remplacé.

Changer un conteneur ajouté, même sa mémoire, remplace le pod.

## Compté et contrôlé

- `W0244` additionne la mémoire de tous les conteneurs, pour chaque copie.
- Les registres permis et le niveau `durci` valent pour chaque image.
- `ruche logs` montre les conteneurs ajoutés sous `instance/nom`.
- Les secrets des conteneurs ajoutés comptent dans les contrôles de
  suppression et dans la remise à une machine témoin.
- Niveau d'état 2, comme `copies`.

## Dans le code

Un conteneur ajouté se traite comme un petit service : `ServiceSpec::container`
rend un `ServiceSpec` dérivé, donc réglages, secrets, montage et durcissement
passent par le même chemin que le principal. Il vit dans un dossier à part
(`annexes/`), avec un identifiant tiré de celui de l'instance : ce qui cherche
les instances d'un service ne le confond pas avec l'une d'elles.

## Limites

- Pas de `ruche exec` ni de `ruche debug` dans un conteneur ajouté.
- Le journal d'un conteneur ajouté part avec le pod.
- Un conteneur ajouté qui fige sans s'arrêter n'est pas relancé.
- Une session de débogage sur une copie de service n'a pas ses conteneurs
  ajoutés.
