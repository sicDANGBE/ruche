# Deux programmes, étape 1 : séparer

> Étapes à cocher, chacune avec ses essais. Conception :
> `docs/superpowers/specs/2026-12-27-ruche-deux-programmes-design.md`.

**But :** `ruche` peut tomber, être arrêté ou mis à jour sans qu'un visiteur le voie.

**Architecture :** un même moteur d'entrée (443, 80, ports dédiés, DNS, sorties) se règle sur une
`Vue` complète. Dans l'installation normale il tourne dans `ruche __entree`, sous le compte
`ruche-entree`, et reçoit la `Vue` par `/run/ruche/entree.sock`. Lancé à la main ou par le banc,
`ruche server` garde le moteur chez lui : même code, sans le socket.

## Contraintes

- L'entrée n'a jamais la clé maître, ni accès à `/var/lib/ruche`. Seule capacité :
  `CAP_NET_BIND_SERVICE`.
- La `Vue` part toujours en entier, précédée d'un numéro de format. Format inconnu : l'ancienne reste.
- Clés privées : en mémoire, ou dans une page `memfd_secret` confiée à systemd. Jamais sur le disque.
- Le port 443 et le port réservé aux machines sont tenus par l'entrée ; la clé de la machine reste
  chez `ruche`, qui fait la poignée de main.
- Entrée au repos sous 6 Mo.

## Cas à ne pas rater

1. `ruche` revient **verrouillé** : il ne peut pas ouvrir les certificats. L'entrée garde les siens.
2. L'entrée redémarre alors que `ruche` est arrêté : elle sert avec la dernière `Vue`.
3. Le défi Let's Encrypt doit être visible des visiteurs **avant** d'être annoncé prêt.
4. Retour à une version sans entrée à part (ou playbook) : l'entrée s'efface et rend le 443.
5. Entrée piratée : ce qu'elle envoie est borné, et un descripteur piégé ne bloque pas `ruche`.

## Tâches

- [ ] **1. Lien entre machines.** `ruche-lien` : `Fil` (octets déjà lus, puis socket, sans jamais
  bloquer) ; `Lien::demarrer` reçoit `(TcpStream, Vec<u8>, SocketAddr)` et fait la poignée de main,
  bornée par adresse et en tout. `ruche-proxy` : `EntreeNoeuds { alpn, tx }`.
  Essais : `tests/machines.rs`, `tests/lien.rs`.
- [ ] **2. `Vue`.** `crates/ruche/src/entree/vue.rs` : `Vue`, `FORMAT`, `octets()`, `lire()`,
  `completer()`. Tables, zones et réseaux sérialisables. Essai : une `Vue` témoin encodée ne change
  pas sans changer `FORMAT`.
- [ ] **3. Réserve.** `ruche-reprise` : `confier(nom, octets)`, `confies(debut)`. Essai avec le faux
  systemd.
- [ ] **4. Moteur.** `entree/moteur.rs` : se règle sur la dernière `Vue`, réessaie un port occupé.
  `CertStore` annonce ses changements et attend qu'ils soient servis (cas 3).
- [ ] **5. Échange.** `entree/canal.rs` : les deux bouts du socket, descripteurs joints, journal.
- [ ] **6. Programme.** `ruche __entree`, `packaging/ruche-entree.service`. Essais : cas 1, 2, 4, 5.
- [ ] **7. Installation.** `ruche install` crée le compte et les deux services, `uninstall` les
  retire, pare-feu ouvert aux deux comptes, playbook accordé.
- [ ] **8. Preuves.** `scripts/it-install.py` dans une VM : `ruche` tué puis arrêté une minute,
  aucune visite ratée ni ralentie ; un long téléchargement se termine ; un service joint un autre par
  son nom ; clé maître absente de la mémoire de l'entrée ; mémoire de l'entrée sous 6 Mo.
- [ ] **9.** CHANGELOG, guides, PR.
