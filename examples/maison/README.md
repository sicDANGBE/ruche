# Services du propriétaire

n8n + PostgreSQL (volume chiffré) dans le projet `maison/automatisation`, une
application web dans `maison/site`, chacun exposé en HTTPS par une `porte`, et
les sorties de n8n limitées par une `envol`.

Les dossiers sont numérotés dans l'ordre où `ruche apply` les lit : namespaces,
secrets, sorties, services, puis entrées.

```sh
ruche apply -f examples/maison --dry-run   # vérifie sans rien envoyer
ruche apply -f examples/maison
```

Avant de l'appliquer pour de vrai, remplacez `example.org` par votre domaine
(dans `1-namespaces/10-maison.toml`, `4-services/n8n.toml` et `5-portes/`) et
faites pointer ces noms DNS vers la VM.
