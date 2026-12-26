# Jalon 2 : rapport

Deux parties : le débogage tracé (tâches 1 à 16), puis l'admission des images et
`ruche harden` (tâches 17 à 22). Plan :
[`2026-12-22-ruche-jalon-2.md`](superpowers/plans/2026-12-22-ruche-jalon-2.md).

**État au 2026-12-26 : codé et testé, sauf la mesure de contrôle sur une VM KVM.**

## Partie 1 : débogage

Livrée dans le PR 4. Guide : [`guide-debogage.md`](guide-debogage.md).

## Partie 2 : images

Guide : [`guide-images.md`](guide-images.md).

| Ce qui était demandé | Ce qui est fait |
|---|---|
| Profil P1 à P11 (spec §3) | `ruche image check`, une ligne par règle et la correction |
| Niveaux (§4) | `compat` et `durci`, exceptions au chemin exact, inscrites à l'audit |
| Liste des paquets (§8) | `ruche image sbom`, CycloneDX 1.5, faite au premier contrôle |
| Durcissement (§7.3) | `ruche harden`, une couche ajoutée, même empreinte partout |
| Reporté, comme prévu au plan | signature (`signe`, P6), scan de failles (P7), `--minimal` |

### Essai avec les vraies images

`examples/maison` en `durci`, dans une VM Ubuntu 24.04 sans KVM et **sans accès aux
registres**, le magasin d'images ayant été copié :

```
SERVICE                         ÉTAT        INSTANCES
maison/automatisation/n8n       prêt        n8n-e623eb70-44e1d81b-0 (prête)
maison/automatisation/postgres  prêt        postgres-e623eb70-13d73caf-0 (prête)
maison/site/officiel            prêt        officiel-52f08ac6-f5cd469d-0 (prête)
maison/site/web                 prêt        web-52f08ac6-874e3cda-0 (prête)
```

- `postgres` et `officiel` sont les images officielles de PostgreSQL et de nginx, qui
  démarrent en root, corrigées par `ruche harden`. PostgreSQL tourne sous
  l'utilisateur 70, propriétaire de ses données dans l'image, et nginx sous 65532,
  sans autre réglage que `--tmpfs /var/cache/nginx`.
- `ruche harden` lancé dans la VM a redonné, pour ces deux images, les empreintes
  obtenues sur une autre machine.
- n8n a été relancé deux fois par sa sonde pendant son premier démarrage : sans KVM,
  il occupe en continu son CPU et ne répond plus à temps, alors que PostgreSQL répond
  en 15 ms. Il est ensuite resté prêt. À confirmer sur une VM avec KVM.

### Défauts trouvés par cet essai, corrigés

- **Port 80** : un service non root ne pouvait pas écouter sous 1024. Chaque instance
  a son propre réseau : ces ports y sont maintenant libres, comme sous Docker.
- **`/var/tmp`** : toutes les images de distributions ont ce dossier ouvert à tous, donc
  P3 les refusait toutes. Il est traité comme `/tmp`.
- **Clés d'essai** : n8n contient 96 clés d'essai de la bibliothèque `ssh2`, et aurait
  demandé 96 exceptions. Les fichiers d'essai des bibliothèques publiées ne bloquent
  plus ; P11 les signale.
- **Cache de n8n** : 75 Mo, plus que les 64 Mio d'un `tmpfs` (réglables depuis). L'exemple lui donne un
  volume.

### Défauts trouvés par la relecture finale, corrigés

- **Contournement de P1** : le contrôle et l'exécution lisaient `/etc/passwd` chacun à
  leur façon ; une image pouvait passer pour non root et tourner en root. Ils partagent
  maintenant le même code.
- **Contrôle interminable** : un fichier fait exprès occupait le nœud une minute par
  mébioctet. Le temps est maintenant proportionnel à la taille.
- **Volume déjà rempli** : l'utilisateur 65532 ne pouvait pas lire les données d'un
  PostgreSQL existant. `ruche harden` prend le propriétaire des dossiers de données de
  l'image. Vérifié dans la VM : base créée par l'image officielle en `compat`, passage
  en `durci` avec l'image corrigée, base rouverte sans réinitialisation.
- **Noms de fichiers hostiles** : ils ne peuvent plus piloter le terminal ni se glisser
  dans une commande proposée.
- Baisser un namespace en `compat` avertit (`W0824`) et laisse l'avant et l'après dans
  l'audit ; les exceptions de `ruche harden` y sont aussi.

### Tests

- Suite complète sur l'hôte : 515 tests réussis, 0 échec.
- VM (root, cgroup v2, ext4 chiffré) : 49 tests réussis sur 49, dont la mise à jour en
  place depuis le jalon 1 et le parcours complet de l'admission :

```
test hardened_image_serves_page ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 23.88s
```

La mise à jour en place depuis le jalon 1 (`in_place_upgrade_keeps_processes`) garde
les services en marche, et leur namespace reste au niveau `compat`.

### RAM et CPU au repos

Le plan demande de rester à moins de 5 % au-dessus du jalon 1 : **c'est le cas.** Trois
passages complets sur le poste du propriétaire, avec KVM, Ruche seul
(`bench/results/kvm-partie2`) :

| phase | RAM jalon 1 | RAM partie 2 | CPU jalon 1 | CPU partie 2 |
|---|---|---|---|---|
| plateforme | 402 Mio | 398 Mio | 9 m | 8 m |
| avec services | 414 Mio | 412 Mio | 12 m | 10 m |

Ces petites baisses sont dans l'écart entre passages : Ruche ne consomme pas plus, sans
que l'on puisse parler de gain. Le redémarrage complet prend 17 s, comme avant.

## Limites

- Une image durcie reste sur le nœud qui l'a faite, jusqu'au registre intégré.
- Le magasin d'images n'est jamais nettoyé automatiquement (déjà vrai au jalon 1) : le
  nettoyage existe et garde les couches des images durcies, mais rien ne l'appelle.
- Ajouter un chemin à `tmpfs` sans `size` n'agit qu'au prochain remplacement de
  l'instance (`ruche restart`). Avec une taille, l'instance est remplacée tout de suite.
- La liste des paquets de n8n ne contient que ceux du système : ses modules Node
  n'ont pas de fichier de verrouillage. Elle est marquée incomplète.
- P10 reconnaît des formes connues de secrets, dans le premier mébioctet de chaque
  fichier.
- `ruche harden` ne lance pas l'image : il n'y a pas de relevé des écritures refusées.
