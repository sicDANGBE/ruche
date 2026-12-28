# Services du propriétaire

n8n + PostgreSQL (volume chiffré) dans le projet `maison/automatisation`, une
application web dans `maison/site`, chacun exposé en HTTPS par une `porte`, et
les sorties de n8n limitées par une `envol`.

Les dossiers sont numérotés dans l'ordre où `ruche apply` seul les lit : namespaces,
secrets, sorties, services, puis entrées. Avec `--ensemble`, tout part d'un coup et
l'ordre ne compte pas.

```sh
ruche apply -f examples/maison --dry-run   # vérifie sans rien envoyer
ruche apply -f examples/maison/1-namespaces --ensemble maison
ruche harden docker.io/library/postgres@sha256:e7642ac3e515e24afb33f63eb6a21f3326e4c0ae6110129f5ef206ee48502c93 \
  -t postgres -n maison/automatisation
ruche apply -f examples/maison --ensemble maison
```

Le namespace est au niveau `durci`. Les images de n8n et du site y passent telles
quelles ; celle de PostgreSQL démarre en root et doit être corrigée. La référence
obtenue est celle de `4-services/postgres.toml` sur une machine x86-64 ; sur une
machine ARM, recopiez-y la vôtre.

Avant de l'appliquer pour de vrai, remplacez `example.org` par votre domaine
(dans `1-namespaces/10-maison.toml`, `4-services/n8n.toml` et `5-portes/`) et
faites pointer ces noms DNS vers la VM.
