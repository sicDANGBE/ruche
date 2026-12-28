# Réglages : l'objet `config`

Validé par romeo le 2026-12-27. Première étape du nouveau modèle des services ; les ensembles
(`apply --ensemble`) viennent ensuite, puis les deux sondes, les copies, les conteneurs et les tâches.

## Besoin

Donner à un service des fichiers et des variables qui ne sont pas des secrets, sans refaire
l'image : l'équivalent du ConfigMap, sans ses pièges connus (rien ne se relance quand il change,
un montage masque le dossier de l'image, on supprime un ConfigMap encore utilisé).

## Ce qu'on écrit

```toml
kind = "config"
name = "reglages"
namespace = "maison/site"
[fichiers]
"nginx.conf" = { depuis = "nginx.conf" }   # ou un texte
[valeurs]
LANGUE = "fr"
```

Dans un service du même namespace : `env_de = ["reglages"]` et `[configs] reglages = "/etc/nginx"`.

## Règles

| Sujet | Règle |
|---|---|
| Changement | l'empreinte de l'instance comprend le contenu : elle est remplacée, et l'ancienne revient avec ses anciens réglages si la sonde échoue |
| `config` absente | le service attend et le dit ; l'instance en place continue de servir |
| Variables | dernier de `env_de`, puis `[env]`, qui l'emporte |
| Même fichier donné deux fois | le service attend, erreur dite |
| Dossier de l'image | ses autres fichiers restent, avec son propriétaire et son mode |
| Lien symbolique dans l'image | refusé au démarrage : le masquer cacherait ce qu'il désigne |
| Dossier interdit | `/tmp`, `/run`, `/dev`, `/proc`, `/sys`, un volume, un `tmpfs` : masqué au démarrage |
| Droits dans le conteneur | fichier à root, 0644, racine en lecture seule |
| Taille | 256 Kio, en texte UTF-8 |
| Mot de passe | avertissement `W0201` : c'est un `secret` |
| Suppression | refusée (`R0825`) tant qu'un service s'en sert |
| Qui | mêmes droits que les services : `membre` du namespace |

## `depuis`

Lu par la ligne de commande, jamais par le serveur (`R0262` s'il lui parvient). Chemin relatif au
fichier TOML ; `..`, chemin absolu et lien qui sort du dossier sont refusés, car `apply` tourne
souvent en root sur des fichiers venus d'ailleurs. Le contenu remplace l'écriture sur la même
ligne : les numéros de ligne des erreurs restent justes. Dans un dossier envoyé en entier, un
fichier ainsi lu n'est pas pris pour un objet, même s'il finit par `.toml`.

## État

`config`, `configs` et `env_de` demandent le niveau 2 de l'état : un cluster les refuse tant
qu'une machine ne lit que le niveau 1. Un état qui ne s'en sert pas ne change pas, et aucune
instance n'est remplacée à la mise à jour.
