# Étape 5 : les services se parlent d'une machine à l'autre

**But :** `postgres:5432` marche depuis un conteneur, quelle que soit la machine qui fait tourner
`postgres`, sans rien changer dans les services.

**Conception :** [§8 de la conception du cluster](../specs/2026-12-27-ruche-cluster-design.md).
Demandée par romeo le 2026-12-28, avant le placement automatique. Son rappel du même jour : le
réseau est dissocié du service ; une requête atteint toujours le service, et une seule de ses copies
quand il y en a plusieurs.

## Décisions

- Une **adresse de passage** par projet demandeur et par service, jamais par machine : elle ne change
  pas quand le service déménage, et la copie qui répond est choisie à chaque connexion. Des copies sur
  plusieurs machines n'ajouteront qu'une règle de choix.
- L'adresse est prise dans le /24 du projet, **par le haut** (`.254`, `.253`…) : celle d'une instance
  partie, que les conteneurs croient encore ailleurs, ne sert pas aussitôt à un passage.
- Ruche écoute sur cette adresse, sur les `ports` déclarés du service. Le pare-feu n'ouvre que
  pont + adresse + port. Pas d'UDP, aucun autre port.
- Le demandeur est vérifié deux fois : ici (une adresse du projet, ni l'hôte ni un passage), puis par
  la machine du service (celle qui demande héberge un service du projet demandeur ; le service lui est
  permis ; le port est déclaré ; il tourne là).
- Même chemin pour un service `export` d'une équipe demandé par un de ses projets, **même sur une
  seule machine** : le nom répondait déjà, mais les ponts des projets ne se joignent pas.
- Un passage retiré reste ouvert dix secondes : les réponses DNS vivent cinq secondes.
- Flux de lien 17. `places` : 1000 passages à la fois, en plus des 7000 visiteurs, sous les 8192 flux.
- Le lien ne perd pas une connexion inactive (base de données) : TCP y vérifie l'autre bout toutes les
  15 s, et la dit morte en 30 s.

## Tâches (un essai vu rouge, puis vert, un commit chacune)

1. `ruche-net` : `Ipam::passage`, `release` de ce que nomme un préfixe ; `link::add_local`,
   `link::del_local` ; adresse matérielle fixe des ponts ; `Match::Daddr` et
   `FirewallSpec::passages: Vec<(String, Ipv4Addr, u16)>`.
2. `crates/ruche/src/passages.rs` : `voulus(etat, place, projets) -> BTreeMap<Cle, Vec<u16>>`, pur ;
   `ruche_dns::zone_for` reçoit le demandeur dans `addrs`.
3. `cluster/passages.rs` : `Cluster::passer(...)` et `Cluster::passage_ici(...)` ; `Operator::adresses`.
   Refus essayés : projet étranger, port non déclaré, machine sans service du projet.
4. `Passages::regler` dans la boucle du nœud : adresses, écoutes, pare-feu, DNS.
5. Essai avec de vrais conteneurs, deux démons, dans les deux sens ; service exporté ; déménagement.
6. Guide, référence, notes de version.

## Laissé pour plus tard

`node` sur une `porte`, relais entre deux machines cachées qui ne se voient pas, changement de clé
d'une machine : rien n'en dépend ici.
