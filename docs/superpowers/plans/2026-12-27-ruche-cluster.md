# Ruche, plusieurs machines : plan d'implémentation (étapes 1 à 4)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Objectif :** relier dsm01, le PC et le VPS, choisir où tourne chaque service, et garder un maître quand dsm01 tombe.

**Architecture :** un nouveau crate, `ruche-lien`, porte l'identité des machines et leurs échanges chiffrés sur le port 443. `ruche-state` branche openraft dessus et n'applique que des commandes signées par une machine de confiance. Chaque machine garde à part un petit état local, qui lui permet de faire tourner ses services sans majorité.

**Pile :** celle des jalons 1 et 2, **sans nouvelle dépendance externe** (rustls, tokio-rustls, rcgen, ring, openraft, redb et postcard sont déjà dans l'arbre).

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-cluster-design.md`.

**Portée :** les étapes 1 à 4 de la spec, une PR par étape. Les étapes 5 à 7 (trafic entre machines, déplacer et remplacer, recette) auront leur propre plan, écrit après l'essai des étapes 1 à 4 sur les vraies machines.

## Contraintes globales

- Contraintes des jalons 1 et 2 : un binaire statique musl x86_64 et aarch64, `clippy -D warnings`, `cargo deny`, licences permissives, `#![forbid(unsafe_code)]` hors `ruche-runtime` et `ruche-net`, erreurs avec code et aide, un commit par tâche, sortie des tests montrée.
- **Une machine seule se comporte comme avant** : même démarrage immédiat, aucun port en plus, aucune instance remplacée à la mise à jour. L'état de dsm01 s'ouvre tel quel.
- Nouvelles variantes de `Command` et `Applied` **à la fin** ; nouveaux champs d'objets en `#[serde(default)]` ; `Snapshot` inchangé, le reste va dans les blobs `cluster/…`.
- Codes d'erreur `R15xx`. Jamais de clé maître, de valeur de secret ni de jeton dans un journal ou l'audit.
- Protocole `ruche-noeud/1`, TLS 1.3 seulement, certificat présenté des deux côtés, clé publique comparée au registre.
- Délais : battement 1 s ; délai openraft `15 000 à 16 000 ms`, soit 30 s environ avant reprise (l'essai montre 1,5 à 2 fois le délai) ; témoin 60 s ; retour du maître choisi après 5 min ; absent après 45 s ; rappel 1, 2, 4… 60 s ; écriture sans majorité refusée après 5 s.
- Au repos : 1 Mio et 0,1 % d'un cœur au plus par machine reliée.
- Tests root : `#[ignore]`, par `scripts/it-vm.sh` (« VM »). Tests à trois machines : `scripts/it-cluster.py` (tâche 5), « 3M » dans les tâches.

## Points d'attention pour la revue

1. **Une écriture part, la majorité tombe avant la réponse** : ne pas dire « refusé » alors qu'elle peut aboutir. Message « résultat inconnu, relancez la même commande », sans effet en double. Test en tâche 10.
2. **Horloges décalées** entre machines (PC sorti de veille) : ni l'arrivée ni la présence ne doivent s'y fier ; tout délai est mesuré par une seule machine. Test en tâche 4.
3. **Même compte Unix, deux personnes** : uid 1000 sur le PC et sur dsm01. Test en tâche 12.
4. **`ruche rekey` pendant que le PC est éteint** : à son retour il a l'ancienne clé en mémoire ou sur ses parts. Il doit se verrouiller et le dire. Test en tâche 13.
5. **Disque copié et deux machines avec la même identité** : la seconde est refusée et le journal le dit, au lieu de se disputer le lien. Test en tâche 3.

## Vérifié avant d'écrire (2026-12-27, essai jetable, openraft 0.10.2)

- `RaftNetworkV2::pre_vote` et `transfer_leader` ont des versions par défaut qui **ne font rien** : sans elles, le transfert attend un délai complet. À écrire toutes les deux.
- `enable_elect = false` et `enable_leader_restore = Some(false)` donnent exactement le témoin ; `trigger().elect(true)` lui fait prendre le relais, puis `transfer_leader`.
- Un maître isolé **se croit toujours maître** et son écriture attend sans fin : c'est à Ruche de regarder `last_quorum_acked` et de borner l'attente.
- Juste après une élection, les écritures sont refusées environ 0,1 s : réessayer.
- Un maître qui redémarre vite reprend son rôle en quelques millisecondes (`enable_leader_restore`).

## Structure des fichiers

```
crates/
  ruche-lien/      src/{lib,identite,tls,trame,lien,appel}.rs        (nouveau)
  ruche-state/     raft.rs (réseau, options), signe.rs, registre.rs, local.rs (nouveaux)
  ruche-proxy/     certs.rs, https.rs (choix par ALPN)
  ruche-config/    objects.rs, validate.rs (champ `node`)
  ruche-reconcile/ fencing.rs (jetons locaux)
  ruche-api/       src/noeud.rs (nouveau), server.rs, services.rs
  ruche-cli/       src/noeud.rs (nouveau), lib.rs, status.rs, aide.rs
  ruche/           src/cluster/{mod,rejoindre,veille,remise,rattacher}.rs (nouveaux) ;
                   alloc.rs, daemon.rs, driver.rs, edge.rs, keyring.rs, node.rs, people.rs, trail.rs
scripts/it-cluster.py                                                (nouveau)
docs/guide-cluster.md                                                (nouveau)
```

---

# Étape 1 : relier

### Tâche 1 : identité d'une machine

**Fichiers :** créer `ruche-lien/{Cargo.toml,src/lib.rs,src/identite.rs,src/tls.rs}` ; test `ruche-lien/tests/tls.rs`.

**Interfaces, produit :**
- `struct Identite` ; `Identite::ouvrir(dossier: &Path) -> Result<Identite, LienError>` crée `noeud.cle` (Ed25519, PKCS#8, 0600) au premier appel ; `cle(&self) -> ClePublique` ; `signer(&self, &[u8]) -> Vec<u8>`.
- `struct ClePublique([u8; 32])` : texte base64 sans bourrage, `empreinte()` en 16 hexadécimaux ; `verifier(&self, msg, sig) -> bool`.
- `enum Role { Confiance, Temoin }` ; `struct Machine { id: u64, nom: Name, cle: ClePublique, role: Role, adresses: Vec<String> }`.
- `trait Annuaire: Send + Sync { fn par_cle(&self, &ClePublique) -> Option<Machine>; fn toutes(&self) -> Vec<Machine>; }`.
- `tls::serveur(&Identite, Arc<dyn Annuaire>) -> Arc<ServerConfig>`, `tls::client(&Identite, attendue: ClePublique) -> Arc<ClientConfig>`, `const ALPN: &[u8] = b"ruche-noeud/1"`.

- [x] **Étape 1 : tests qui échouent** — `identity_is_stable_and_0600` ; `known_peers_connect` ; `unknown_client_key_is_refused` et `wrong_server_key_is_refused` (échec avant tout octet applicatif) ; `removed_key_is_refused_next_time` ; `tls12_is_refused` ; `expired_dates_do_not_matter` (certificat auto-signé aux dates passées, clé connue : accepté).
- [x] **Étape 2 :** `cargo test -p ruche-lien` → échec de compilation.
- [x] **Étape 3 :** certificat auto-signé par `rcgen` à chaque démarrage ; vérificateurs maison qui comparent la clé du certificat au registre et **vérifient la signature de la poignée de main** (`verify_tls13_signature` du fournisseur `ring`, jamais une réussite d'office).
- [x] **Étape 4 :** tests verts, `scripts/gate.sh`. Commit `add node identity pinned by public key`.

### Tâche 2 : le port 443 reçoit aussi les machines

**Fichiers :** `ruche-proxy/src/{https,certs,lib}.rs` ; test `ruche-proxy/tests/ingress.rs`.

**Interfaces :**
- Consomme : `tls::serveur`, `ALPN`.
- Produit : `struct EntreeNoeuds { tls: Arc<ServerConfig>, tx: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)> }` ; `run_ingress(cfg, table, certs, noeuds: watch::Receiver<Option<EntreeNoeuds>>, shutdown)`.

- [x] **Étape 1 : tests qui échouent** — `node_alpn_goes_to_the_link` ; `browser_is_never_asked_for_a_certificate` ; `acme_challenge_still_works` ; `node_alpn_refused_when_alone` (canal à `None` : même réponse qu'aujourd'hui) ; `node_stream_skips_rate_limit` (limite à 1/s, 20 connexions de machine).
- [x] **Défaut trouvé et contourné le 2026-12-27** (`ruche-proxy/src/patience.rs`) : `websocket_survives_an_instant_answer`. Si le service accepte un WebSocket en quelques microsecondes, avant que Pingora 0.9.1 ait traité le corps vide de la demande, la liaison est coupée (`proxy_h1.rs`, `proxy_handle_upstream` : `request_done && was_upgraded()`). Mesuré : 8 coupures sur 60 sans attente, 0 sur 60 avec 1 ms ou plus.
- [x] **Étapes 2 et 3 :** remplacer `TlsAcceptor` par `tokio_rustls::LazyConfigAcceptor` : lire l'annonce du client, prendre la configuration des machines si l'ALPN **contient** `ruche-noeud/1`, sinon celle des sites. Le délai de 10 s couvre lecture et poignée de main.
- [x] **Étape 4 :** tests verts, y compris `acme.rs` et `ingress.rs` entiers. Commit `route node connections on 443 by ALPN`.

### Tâche 3 : le lien

**Fichiers :** créer `ruche-lien/src/{trame,lien,appel}.rs` ; test `ruche-lien/tests/lien.rs`.

**Interfaces, produit :**
- `Lien::demarrer(moi: Identite, annuaire: Arc<dyn Annuaire>, entrees: mpsc::Receiver<…>, service: Arc<dyn Service>) -> Arc<Lien>`.
- `Lien::appeler(&self, id: u64, genre: u8, corps: Vec<u8>, delai: Duration) -> Result<Vec<u8>, LienError>` ; `Lien::flux(&self, id: u64, ouverture: Vec<u8>) -> Result<Flux, LienError>` (`Flux: AsyncRead + AsyncWrite`).
- `trait Service { fn appel(&self, de: Machine, genre: u8, corps: Vec<u8>) -> BoxFuture<Result<Vec<u8>, String>>; fn flux(&self, de: Machine, ouverture: Vec<u8>, f: Flux) -> BoxFuture<()>; }`.
- `Lien::presences(&self) -> watch::Receiver<BTreeMap<u64, Presence>>`, `Presence { vu: Option<Instant>, aller_retour: Option<Duration>, version: String }`.

- [x] **Étape 1 : tests qui échouent** — `calls_cross_in_both_directions_on_one_connection` ; `slow_call_does_not_block_others` ; `stream_opens_toward_a_peer_that_cannot_be_dialed` (A n'a pas d'adresse pour B : B rappelle) ; `local_address_is_tried_first` ; `redials_after_cut` (délais 1, 2, 4 s avec horloge tokio en pause) ; `removed_machine_is_cut_at_once` ; `same_identity_twice_is_refused` (la première connexion vivante reste, `R1504` journalisé) ; `frame_over_8_mib_is_refused`.
- [x] **Étapes 2 et 3 :** trame = longueur sur 4 octets, numéro d'appel, genre, corps postcard ; 8 Mio au plus. Si les deux se sont appelées en même temps, garder la connexion ouverte par le plus petit `id`. Rappel d'un flux : jeton de 32 octets, valable 10 s, une fois.
- [x] **Étape 4 :** `SO_PRIORITY` 6 sur la connexion de contrôle. Tests verts. Commit `add the node link with calls, streams and dial-back`.

### Tâche 4 : inviter et rejoindre

**Remplacée par la tâche 4 bis** : plus aucun jeton. Le registre et le lien restent.

**Fichiers :** créer `ruche-state/src/registre.rs`, `ruche/src/cluster/{mod,rejoindre}.rs`, `ruche-api/src/noeud.rs`, `ruche-cli/src/noeud.rs` ; `ruche-cli/src/{lib,aide}.rs`, `ruche/src/daemon.rs` ; tests `ruche/tests/cluster.rs`.

**Interfaces, produit :**
- Blobs `cluster/registre` (JSON : `Registre { nom, fondateur: u64, generation: u64, ordre: Vec<u64>, machines: Vec<Machine> }`) ; `Registre` implémente `Annuaire`.
- `POST /v1/noeuds/invitations { nom, role, adresses } -> { jeton }` ; `POST /v1/rejoindre { jeton }`.
- Jeton `ruche1.` + base64url(postcard { adresses, clé publique, secret de 32 octets }) ; seul le hachage BLAKE3 du secret est gardé, en mémoire.
- CLI : `ruche node invite <nom> [--temoin] [--adresse hôte:port]…`, `ruche join [jeton]`.

- [x] **Étape 1 : tests qui échouent** — `invite_then_join_registers_both` ; `token_works_once` (`R1501`) ; `token_expires_after_15_minutes` (`R1501`, mesuré par la machine qui invite) ; `clock_skew_does_not_matter` (horloge de l'invité décalée de 2 ans) ; `altered_token_is_refused` ; `join_refused_when_services_exist` (`R1503`, « à venir » jusqu'à la tâche 17) ; `failed_join_changes_nothing` (dossier de données identique octet pour octet) ; `taken_name_is_refused` ; `join_prompt_hides_the_token` ; `invite_default_addresses` (noms des portes, puis adresses locales, avec `:443`).
- [x] **Étapes 2 et 3 :** pendant l'invitation, un client dont la clé est inconnue n'est admis que pour un seul appel, `Rejoindre { secret, cle, version }`, sur une configuration TLS à part. Les anciens dossiers `state/` et `master.check` de l'invité passent dans `avant-cluster-<date>/`.
- [x] **Étape 4 :** audit `node-invite` et `node-join` sans jeton. Tests verts. Commit `add node invite and join`.

### Tâche 4 bis : des cartes publiques à la place du jeton

Remplace l'invitation de la tâche 4, à la demande de romeo le 2026-12-27 (spec §4.3) : un jeton volé doit être inutilisable, et l'arrivée automatisable.

**Fichiers :** `ruche/src/cluster/{mod,carte}.rs`, `ruche-state/src/registre.rs`, `ruche-api/src/noeud.rs`, `ruche-cli/src/{lib,noeud}.rs`, `deploy/ansible/relier.yml` ; `ruche-lien` perd `rejoindre` et l'ouverture aux inconnues ; tests `ruche/tests/cluster.rs`, `it-cluster.py`.

**Interfaces, produit :** `Carte { cle, adresses }`, texte `ruche1.` + base64url(postcard + 4 octets de contrôle) ; `POST /v1/noeuds/carte`, `POST /v1/noeuds { machines, complete, retirer, adresses }`, `POST` et `DELETE /v1/rejoindre` ; `Registre::provisoire` (génération 0) en attendant celui de la marraine ; CLI `node carte`, `node add`, `node apply -f`, `join <carte>`, `join --annuler`.

- [x] **Tests :** `cards_link_machines_in_any_order` ; `either_side_may_be_hidden` ; `bad_cards_change_nothing` ; `stolen_cards_open_nothing` ; `a_changed_key_is_never_accepted_silently` ; `machines_file_declares_the_cluster` ; `nothing_is_readable_on_the_wire` ; `man_in_the_middle_is_refused` ; `join_refused_when_services_exist`. Commit `replace invitation tokens with public machine cards`.

### Tâche 5 : voir, exclure, changer de port, et le banc à trois machines

**Fichiers :** créer `scripts/it-cluster.py` ; `ruche-api/src/noeud.rs`, `ruche-cli/src/noeud.rs`, `.github/workflows/ci.yml`, `ruche/src/install/host.rs` ; tests `ruche/tests/cluster.rs`, `ruche-cli` rendu.

**Interfaces, produit :**
- `GET /v1/noeuds`, `DELETE /v1/noeuds/<nom>`, `PUT /v1/noeuds/<nom>/port` ; CLI `ruche node`, `node evict`, `node port`.
- `it-cluster.py` : trois démons dans trois espaces réseau d'une même machine, `maison` (dsm01 et pc) derrière un NAT nftables, `vps` avec une adresse publique ; fonctions `couper(a, b)`, `retablir()`, `tuer(m)`, `demarrer(m)`, `ruche(m, *args)`.

- [x] **Étape 1 : tests qui échouent** — rendu exact du tableau de la spec §2 ; `evict_cuts_the_link_and_lists_received_secrets` ; `cannot_evict_yourself` (`R1505`) ; 3M : `three_machines_join_with_two_commands_each`, `box_cut_then_back`, `reserved_port_replaces_443`.
- [x] **Étapes 2 et 3 :** avec un port réservé, une écoute de plus et sa règle nftables dans `open_ports`. `ruche install` cite la règle à ajouter si un pare-feu est actif, et le 443 du panneau de l'hébergeur sur une adresse publique.
- [x] **Étape 4 :** refaire la mesure du §3.2 dans `it-cluster.py --mesure` et reporter les chiffres dans la spec. **Si rouvrir le lien dépasse 5 s au pire sous 800 visiteurs/s, prévenir romeo : sa règle demande alors un port réservé.**
- [x] **Étape 5 :** `docs/guide-cluster.md`, partie « relier ». Commit `add node list, evict and port`. **Pull request de l'étape 1.**

---

# Étape 2 : élire

### Tâche 6 : l'état local de chaque machine

**Fichiers :** créer `ruche-state/src/local.rs` ; `ruche/src/{alloc,driver,node}.rs`, `ruche-reconcile/src/fencing.rs` ; tests `ruche-state/tests/local.rs`, `ruche/tests/node.rs`.

**Interfaces, produit :** `Local::ouvrir(dossier: &Path, depuis: &Store) -> Result<Local, StateError>` (`local.redb`) ; `lire(&self, cle: &str) -> Option<Vec<u8>>` ; `ecrire(&self, cle: &str, valeur: &[u8]) -> io::Result<()>` ; `epoque_suivante(&self, v: &VolumeKey) -> io::Result<u64>`.

- [x] **Étape 1 : tests qui échouent** — `first_open_copies_alloc_and_fences` (depuis `node/1/alloc` et `Store::fence`) ; `second_open_does_not_copy_again` ; `epoch_never_goes_back` ; `write_survives_power_cut` (réouverture sans fermeture) ; VM : `upgrade_keeps_running_instances` avec `RUCHE_J1` = v0.2.0 (mêmes identifiants, mêmes adresses).
- [x] **Étapes 2 à 4 :** `Alloc`, `StateFencer` et les ports des portes `tls` passent par `Local`. Tests verts. Commit `keep node allocations and fences in a local store`.

### Tâche 7 : copier et voter

**Fichiers :** `ruche-state/src/{raft,lib}.rs`, `ruche/src/{daemon,cluster/mod}.rs` ; tests `ruche-state/tests/{raft,cluster}.rs`.

**Interfaces :**
- Produit : `trait Pairs: Clone + Send + Sync { fn appeler(&self, id: u64, r: RaftAppel) -> BoxFuture<Result<RaftReponse, PairError>>; }` ; `enum RaftAppel { Ajout, Vote, PreVote, Transfert, Instantane }` avec leurs contenus ; `StateNode::open(dir, id, Options, pairs)` ; `StateNode::recevoir(&self, de: &Machine, RaftAppel) -> RaftReponse` ; `StateNode::membres(&self, votants: BTreeSet<u64>, copies: BTreeSet<u64>)`.
- `Options` gagne `forme: Forme`, `enum Forme { Seule, Cluster { temoin: bool } }`. `Seule` garde 250/300/600 ms ; `Cluster` met 1 000/15 000/16 000 ms, `enable_pre_vote = Some(true)`, et `enable_elect` et `enable_leader_restore` à faux pour un témoin.

- [x] **Étape 1 : tests qui échouent**, réseau en mémoire, délais divisés par 5 — les cinq cas de l'essai : `second_takes_over`, `returning_master_catches_up`, `isolated_master_loses_its_pending_write`, `no_election_while_witness_sees_master`, `quick_restart_keeps_master` ; plus `two_machines_do_not_vote` (la seconde éteinte, la première écrit encore), `third_machine_makes_three_voters`, `large_state_goes_by_snapshot` (20 Mio, par `Lien::flux`), `single_machine_starts_as_before` (chef en moins d'1 s).
- [x] **Étapes 2 et 3 :** retirer `NoNetwork`. `open` n'attend d'être chef que pour `Seule`. L'instantané passe par un flux, pas par un appel.
- [x] **Étape 4 :** passer de `Seule` à `Cluster` sans perdre le journal : rouvrir le même fichier avec d'autres réglages. Tests verts. Commit `replicate state between machines`.

### Tâche 8 : n'appliquer que des ordres signés

**Fichiers :** créer `ruche-state/src/signe.rs` ; `ruche-state/src/{raft,store}.rs` ; tests `ruche-state/tests/signe.rs`.

**Interfaces, produit :** `Command::Signee { par: u64, suite: u64, corps: Vec<u8>, sig: Vec<u8> }` (`corps` = commande en postcard) ; `Applied::Refusee(String)` ; message signé = `"ruche-cmd-1" ‖ nom du cluster ‖ génération ‖ par ‖ suite ‖ corps` ; `trait Signataire { fn signer(&self, &Command) -> Command; }`.

Règle d'application, la même partout : sans blob `cluster/registre`, une commande nue s'applique ; avec, seule une `Signee` d'une machine de confiance du registre, avec `suite` plus grande que la dernière de cette machine (blob `cluster/suite/<id>`), s'applique.

- [x] **Étape 1 : tests qui échouent** — `unsigned_refused_once_clustered` ; `witness_signature_refused` ; `replay_refused` ; `altered_body_refused` ; `other_cluster_refused` ; `evicted_machine_refused` ; `every_machine_refuses_the_same` (même révision et même contenu sur trois copies) ; `witness_leader_cannot_change_members` et `snapshot_from_witness_refused` (dans `recevoir`) ; `old_log_still_opens`.
- [x] **Étapes 2 et 3 :** `recevoir` écarte d'un chef témoin tout lot qui contient une entrée de membres ou une commande nue, et tout instantané. Le témoin garde 10 000 entrées de journal (`max_in_snapshot_log_to_keep`) pour pouvoir transmettre sans instantané.
- [x] **Étape 4 :** tests verts. Commit `apply only commands signed by a trusted machine`.

### Tâche 9 : maître choisi, reprise, retour

**Fichiers :** créer `ruche/src/cluster/veille.rs` ; `ruche-api/src/noeud.rs`, `ruche-cli/src/noeud.rs` ; tests `ruche/tests/cluster.rs`.

**Interfaces, produit :** `fn decider(v: &Vue) -> Option<Geste>`, pure, avec `Vue { moi, chef, chef_depuis, ordre, presents_depuis, a_jour, sans_chef_depuis, role }` et `enum Geste { Ceder(u64), Relayer }` ; `PUT /v1/noeuds/ordre` ; CLI `ruche node ordre <nom>…` et `ruche node role <nom> confiance|temoin`.

- [x] **Étape 1 : tests qui échouent** — table de `decider` : dsm01 revenu depuis 4 min 59 → rien, 5 min et à jour → `Ceder(dsm01)`, 5 min mais en retard → rien ; témoin chef avec une machine de confiance à jour → `Ceder` aussitôt ; témoin sans chef depuis 60 s et une autre machine joignable → `Relayer`, aucune joignable → rien. Puis `new_order_moves_master_at_once` ; `witness_first_in_order_refused` (`R1506`) ; `last_trusted_machine_cannot_become_witness` ; 3M : `master_killed_second_leads_within_45_s`, `master_returns_after_5_minutes` (délai réduit par `RUCHE_TEST_RETOUR`), `witness_alone_up_to_date_hands_over`.
- [x] **Étapes 2 à 4 :** une boucle d'1 s lit les métriques et applique le geste. Tests verts. Commit `follow the chosen master order`.

### Tâche 10 : écrire de partout, et le mode sauvegarde

**Fichiers :** `ruche-state/src/raft.rs`, `ruche/src/cluster/{mod,veille}.rs`, `ruche-api/src/server.rs`, `ruche-cli/src/{status,noeud}.rs` ; tests `ruche-api/tests/api.rs`, `ruche/tests/cluster.rs`.

**Interfaces, produit :** `StateNode::write` transmet au chef par le lien, attend que la réponse soit appliquée ici, réessaie 2 s après une élection ; `StateError::{SansMajorite, ResultatInconnu, Temoin}` ; `enum Etat { Normal, Sauvegarde { depuis: Duration, absents: Vec<Name> } }` publié en `watch`.

- [x] **Étape 1 : tests qui échouent** — `write_from_second_is_readable_there` ; `write_during_election_succeeds` ; `isolated_write_refused_within_5_s` (`R1510`, 503) ; `cut_after_send_says_unknown` (`R1511`, puis la même commande relancée ne crée rien en double) ; `witness_refuses_apply` (`R1512`, cite dsm01) ; `backup_mode_allows_logs_status_unlock_restart` ; `local_stop_is_sent_on_return` ; rendu « en sauvegarde depuis 12 min : ne joint ni pc ni ionos » ; 3M : chaque ligne du tableau §4.6 de la spec, avec un service qui répond sans interruption sur les machines restées allumées.
- [x] **Étapes 2 à 4 :** un chef est en sauvegarde quand `last_quorum_acked` date de plus de 30 s ; une autre machine, quand elle ne joint personne depuis 45 s. `stop` et `start` isolés vont dans `Local`. Tests verts. Commit `add forwarded writes and backup mode`.

### Tâche 11 : audit de chaque machine, et repartir seul

**Fichiers :** `ruche/src/trail.rs`, `ruche-api/src/audit.rs`, `ruche-state/src/store.rs`, `ruche/src/cluster/mod.rs`, `ruche-cli/src/noeud.rs` ; tests `ruche-api/tests/api.rs`, `ruche/tests/cluster.rs`.

**Interfaces, produit :** blob `cluster/audit/<id>` = (numéro, hachage) ; `ruche audit verify [--node <nom>]` ; `ruche node sauver`.

- [x] **Étape 1 : tests qui échouent** — `each_machine_keeps_its_chain` ; `rewritten_witness_audit_is_detected` ; `tracing_refused_without_majority` ; `old_audit_still_verifies` ; `rescue_needs_two_shares` ; `rescue_shows_age_and_asks_to_type_the_name` ; `rescue_keeps_all_objects` ; `returning_machine_sees_higher_generation_and_steps_aside` ; `rescue_refused_while_majority_exists` (`R1513`).
- [x] **Étapes 2 et 3 :** `node sauver` écrit un `raft.redb` neuf à partir du contenu courant, avec un seul votant et `generation + 1` ; l'acte est signé par une clé Ed25519 dérivée de la clé maître (`ruche_secrets::derive_key`, étiquette `cluster/sauver`), dont la clé publique est au registre. Il n'est pas demandé à openraft de forcer une majorité.
- [x] **Étape 4 :** guide, partie « maître et pannes ». Commit `audit per machine and rescue a lost cluster`. **Pull request de l'étape 2.**

**Écarts de l'étape 2, à la livraison.** `ruche audit verify --node <nom>` passe à la tâche 15 : il
faut lire le journal de l'autre machine. `node sauver` retire les autres machines du registre au
lieu de leur faire suivre un acte signé : leur clé n'ouvre plus rien, donc rien de leur part ne peut
défaire le sauvetage ; en échange, une machine retrouvée est à inscrire à nouveau. Les codes sont
R1520 à R1525. Essai avec des services qui tournent pendant les pannes : tâche 18.

---

# Étape 3 : placer

### Tâche 12 : `node` sur un service

**Fichiers :** `ruche-config/src/{objects,validate}.rs`, `ruche-api/src/{server,services}.rs`, `ruche/src/{node,driver,routes,people}.rs`, `ruche-reconcile/src/reconciler.rs` ; tests associés.

**Interfaces, produit :** `ServiceSpec.node: Option<Name>` et `PersonneSpec.node: Option<Name>`, `#[serde(default)]` ; `fn place(&ServiceSpec, &Registre) -> u64` (absent = fondateur). À l'`apply` dans un cluster, un `node` absent est rempli : celui de l'objet déjà en place, sinon le premier de l'ordre.

- [ ] **Étape 1 : tests qui échouent** — `unknown_node_lists_known_names` (`R1520`) ; `node_refused_when_alone` ; `node_not_in_config_hash` (valeur figée de `main`) ; `election_moves_nothing` ; `stateful_service_cannot_change_node` (`R1521`) ; `stateless_service_starts_there_before_stopping_here` ; `same_uid_on_two_machines_is_two_people` ; `each_machine_runs_only_its_services` ; `porte_follows_its_service` ; `evict_keeps_objects_and_marks_them_absent`.
- [ ] **Étapes 2 à 4 :** `node::services` et la table des routes filtrent sur la machine courante. Le basculement sans volume : l'ancienne place attend de voir « prête » dans l'état publié par la nouvelle. Tests verts. Commit `place services on a chosen machine`.

### Tâche 13 : secrets et volumes, en mémoire

**Fichiers :** créer `ruche/src/cluster/remise.rs` ; `ruche/src/{keyring,driver}.rs` ; tests `ruche/tests/cluster.rs`.

**Interfaces, produit :** appel `Remise { namespaces, versions } -> Lot { valeurs, volumes, certificats }` (`Zeroize`, `Debug` masqué) ; `trait Coffre { fn valeur(&self, ns, nom) -> …; async fn cle_volume(&self, ns) -> …; }`, tenu par `Keyring` s'il est déverrouillé, sinon par le dernier `Lot`.

- [x] **Étape 1 : tests qui échouent** — `witness_gets_only_its_secrets` (demande d'un autre secret refusée et auditée) ; `nothing_readable_on_witness_disk` (`grep` des valeurs et des clés dans tout son dossier) ; `restarted_witness_starts_without_shares` ; `restarted_witness_waits_when_no_unlocked_machine` (raison dans `status`) ; `locked_second_runs_its_services` ; `changed_secret_reaches_the_witness` ; `unlock_works_alone_in_backup_mode` ; `rekey_locks_the_other_trusted_machine` (`R1522`, demande les nouvelles parts, puis efface ses traces de l'ancienne clé) ; `witness_never_asks_shares` ; 3M : PostgreSQL sur `vps`, coupé puis tué : relancé, données intactes.
- [x] **Étapes 2 à 4 :** l'autorisation se lit dans l'état : un secret est remis si un service placé sur le demandeur le référence. Un maître élu mais verrouillé l'affiche dans `status`. Tests verts. Commit `hand out secrets in memory only`.

### Tâche 14 : certificats

**Fichiers :** `ruche/src/{edge,cluster/remise}.rs` ; tests `ruche/tests/e2e_tls.rs`.

**Interfaces, produit :** appel `Depot { hote, chaine, cle }`, accepté seulement si une porte placée sur le demandeur porte cet hôte.

- [x] **Étape 1 : tests qui échouent** — `each_machine_asks_only_for_its_hosts` ; `witness_certificate_survives_its_restart` ; `deposit_for_foreign_host_refused` ; `certificate_kept_in_memory_until_someone_is_unlocked` ; `acme_account_not_sent_to_witness` (compte propre à chaque machine).
- [x] **Étapes 2 à 4 :** Tests verts. Commit `obtain certificates where the door is`.

### Tâche 14 bis : entrer par n'importe quelle machine

Ajoutée le 2026-12-27 à la demande de romeo (spec §8.1).

**Fichiers :** `ruche-proxy/src/{https,tcp,table,egress}.rs`, `ruche/src/{edge,routes}.rs` ; tests `ruche-proxy/tests/{trafic,egress}.rs`, `ruche/tests/cluster.rs`, `it-cluster.py`.

**Interfaces, produit :** `RouteTable.ailleurs: BTreeMap<String, u64>` (nom d'hôte → machine) ; `trait Relais { fn ouvrir(&self, machine: u64, tete: Tete) -> BoxFuture<io::Result<Flux>>; }`, `Tete { visiteur: SocketAddr, port: u16 }` ; `serve_https` prend aussi les connexions qui arrivent par le lien, avec leur adresse de visiteur.

- [x] **Étape 1 : tests qui échouent**, chacun entrant par une autre machine que celle du service — `websocket_crosses`, `large_upload_crosses`, `tls12_crosses` ; `visitor_address_crosses` et `visitor_address_cannot_be_forged` ; `rate_limit_counts_the_visitor_not_the_relay` ; `relay_holds_no_certificate` ; `certificate_is_obtained_through_the_relay` (Pebble) ; `relayed_once_only` ; `dead_machine_closes_quickly_and_spares_other_sites` ; `redirect_is_answered_at_the_entrance` ; `restricted_sources_refused_through_witness` ; `container_reaches_a_site_of_another_machine` et le même sans `envol` : refusé ; `one_host_on_two_machines_is_refused` (`R1524`) ; 3M : **chaque site demandé par chacune des trois entrées**, avant et pendant une coupure de la box.
- [x] **Étapes 2 et 3 :** lire le nom avec `LazyConfigAcceptor` en gardant les octets lus, pour les rejouer au relais. Aucun déchiffrement à l'entrée.
- [x] **Étape 4 :** Tests verts. Guide : enregistrement CAA. Commit `route a request from any machine`.

### Tâche 14 ter : machines d'entrée

Ajoutée le 2026-12-27 à la demande de romeo (spec §8.2).

**Fichiers :** créer `ruche-proxy/src/visiteur.rs` ; `ruche-proxy/src/https.rs`, `ruche-state/src/registre.rs`, `ruche/src/{edge,cluster/mod}.rs`, `ruche-api/src/noeud.rs`, `ruche-cli/src/noeud.rs` ; tests `ruche-proxy/tests/entree.rs`, `ruche/tests/cluster.rs`, `it-cluster.py`.

**Interfaces, produit :** `Machine.entree: Option<Entree { repartiteurs: Vec<IpAddr> }>` ; `PUT /v1/noeuds/<nom>/entree` ; CLI `ruche node entree <nom> oui|non [--repartiteur ip]…` ; `ruche node` montre la colonne `ENTRÉE` et la ligne CAA de chaque nom.

- [x] **Étape 1 : tests qui échouent** — `hidden_machine_ignores_internet_visitors` et `hidden_machine_serves_private_addresses` ; `proxy_header_read_from_declared_balancer_only` ; `forged_proxy_header_is_refused` ; `truncated_proxy_header_does_not_block` ; `two_entrances_reach_the_same_hidden_service` ; `certificate_is_obtained_through_either_entrance` (Pebble) ; `missing_caa_is_reported` ; `single_machine_is_an_entrance` (rien ne change pour une machine seule).
- [x] **Étapes 2 et 3 :** protocole PROXY v2 lu avant la poignée de main TLS, 1 s et 536 octets au plus. Une mise à jour d'un cluster existant garde toutes ses machines en entrée jusqu'au premier `node entree`.
- [x] **Étape 4 :** guide : exposer une machine, répartiteur en TCP, CAA. Tests verts. Commit `choose which machines face the internet`.

### Tâche 15 : piloter à distance

**Fichiers :** `ruche/src/{operate,cluster/mod}.rs`, `ruche-api/src/{services,server,load}.rs`, `ruche-cli/src/{status,logs}.rs` ; tests `ruche/tests/cluster.rs`, `ruche-cli`.

**Interfaces, produit :** appels `Etats`, `Relancer`, flux `Journal { service, suivre, lignes }` ; `status` gagne la colonne `MACHINE` seulement en cluster.

- [x] **Étape 1 : tests qui échouent** — `status_shows_all_machines` ; `absent_machine_shows_last_known_state_with_age` ; `logs_follow_crosses_the_link` ; `restart_stop_start_reach_the_right_machine` ; `witness_status_is_local_only` ; `witness_cannot_order_others` (appel `Relancer` venant du témoin refusé et audité) ; `debug_and_load_on_another_machine_say_where_to_run` (`R1523`) ; `status_unchanged_when_alone`.
- [x] **Étapes 2 à 4 :** Tests verts, `ruche completion` propose les machines. Guide, partie « placer ». Commit `operate services on any machine`. **Pull request de l'étape 3.**

---

# Étape 4 : rattacher

**Écarts de l'étape 3, à la livraison.**

- `node entree <nom> non` cache cette machine seule ; une machine ajoutée ensuite est cachée. Un
  répartiteur déclaré **doit** envoyer l'en-tête PROXY version 2.
- Codes : R1526 à R1531, W0245 et W0246, au lieu de ceux du plan, déjà pris.
- `ruche audit verify --node` : le journal est envoyé en entier, et vérifié par la machine qui demande.
- Le plan de mise à jour exécuté par le maître est fait avec `ruche update` (autre conception).
- Relecture finale : huit défauts corrigés. Relire l'état pendant qu'on le lit pouvait figer Ruche ;
  tout essai qui le fait échoue maintenant. Un témoin a un nombre borné de dépôts, de traces d'audit
  et de visiteurs annoncés.
- Placement automatique et copies d'un service : demandés depuis par romeo, conception à part.

**Écarts de l'étape 4.**

- Pas de fichier `rattachement.json` ni de `rejoindre.rs` : un drapeau dans l'état local de
  l'invitée, qui refuse alors tout changement ; tout est dans `cluster/rattacher.rs`.
- C'est l'invitée qui appelle le maître, au moment où il lui propose sa copie. Le registre est déjà
  écrit : la machine est inscrite, et reste seule tant que ses services ne sont pas pris.
- Refus : `R1503` si l'invitée est verrouillée (et non `R1502`), `R1532` pour les conflits, `R1533`
  pour un changement pendant le passage.
- Conflits ajoutés : même secret, port d'une porte `tls`, envol d'un namespace commun, et service qui
  se sert d'un secret du cluster sans l'apporter (une machine louée l'obtiendrait ainsi).
- `postgres_data_readable_after_reboot` : essayé avec un fichier dans un volume chiffré, système de
  fichiers démonté puis remonté, et non avec PostgreSQL.

### Tâche 16 : inventaire et conflits

**Fichiers :** créer `ruche/src/cluster/rattacher.rs` ; `ruche/src/routes.rs` ; tests `ruche/tests/rattacher.rs`.

**Interfaces, produit :** `struct Inventaire { objets: Vec<Object>, volumes: Vec<NamespacePath>, arretes: Vec<…>, certificats: Vec<String> }` ; `fn conflits(&Store, &Inventaire) -> Vec<Conflit>`, `Conflit { quoi: String, remede: String }`.

- [x] **Étape 1 : tests qui échouent** — un test par conflit de la spec §6 (même service, même hôte, namespace réglé autrement, porte contraire au socle) avec son remède exact ; `all_conflicts_are_listed_at_once` ; `same_namespace_different_services_is_fine` ; `skipped_objects_are_listed` (personnes, droits, second facteur, socle).
- [x] **Étapes 2 à 4 :** Tests verts. Commit `detect conflicts before adopting a machine`.

### Tâche 17 : rejoindre avec ses services

**Fichiers :** `ruche/src/cluster/{rattacher,rejoindre}.rs`, `ruche/src/{keyring,driver}.rs` ; tests `ruche/tests/rattacher.rs`.

**Interfaces, produit :** blobs `cluster/volume/<id>/<namespace>` = clé de volume d'origine, scellée ; `Coffre::cle_volume` la rend avant toute clé dérivée. Fichier `rattachement.json` sur l'invité : `prepare` puis `valide`.

- [x] **Étape 1 : tests qui échouent** — `join_needs_unlock_when_services_exist` (`R1502`, sur les deux machines) ; VM : `containers_keep_running` (mêmes identifiants et heures de démarrage), `postgres_data_readable_after_reboot`, `new_volume_in_old_namespace_works` ; `stopped_service_stays_stopped` ; `power_cut_at_each_step` (arrêt net après chaque écriture : la machine est seule ou rattachée, jamais entre les deux) ; `old_state_kept_and_path_shown` ; `conflict_changes_nothing_on_either_side`.
- [x] **Étapes 2 et 3 :** ordre : l'invité écrit `prepare` ; le cluster écrit objets, secrets rescellés, clés de volume et registre en **une seule** commande ; l'invité écrit `valide`, puis change de dossier d'état. Au redémarrage avec `prepare` seul, il demande au cluster s'il est au registre, et ne décide rien tant qu'il n'a pas la réponse.
- [x] **Étape 4 :** Tests verts. Commit `adopt a machine with running services`.

### Tâche 18 : essai sur les vraies machines

**Fichiers :** `docs/{guide-cluster,guide-installation,reference-objets}.md`, `bench/README.md`, `docs/rapport-cluster.md`.

- [ ] **Étape 1 :** suite complète en VM et `it-cluster.py` entier, sur x86_64 et ARM dans la CI.
- [ ] **Étape 2 :** mesure au repos à une et trois machines ; écrire les chiffres, seuil dépassé ou non.
- [ ] **Étape 3 :** guide relu en suivant chaque commande telle qu'écrite. Il donne l'ordre conseillé : sauvegarde de dsm01, mise à jour des trois machines, VPS, puis PC, et comment revenir en arrière.
- [ ] **Étape 4 :** **Pull request de l'étape 4.** romeo relie ses machines avec le guide ; le rapport note ce qu'il a vu. Écrire ensuite le plan des étapes 5 à 7.

---

## Couverture de la spec

| Spec | Tâches |
|---|---|
| §2 commandes et affichage | 4, 5, 9, 12, 15 |
| §3.2 port 443, mesure, port réservé | 2, 5 |
| §4.1 rôles, ordres signés, reprise, deux magasins | 6, 7, 8, 9 |
| §4.2 lien, §4.3 invitation | 1, 3, 4 |
| §4.4 placement | 12 |
| §4.5 sauvegarde, §4.6 pannes | 10 |
| §5 secrets, exclusion | 5, 13, 14 |
| §6 rattacher | 16, 17 |
| §7 `node sauver` | 11 |
| §8.1 entrée par n'importe quelle machine | 14 bis |
| §8.2 machine cachée, rien en clair ; entrées, répartiteur, CAA | 4 bis ; 14 ter |
| §8.2 relais entre machines cachées, changement de clé | plan suivant |
| §7 `move`, `node replace` ; §8 entre services, `node` sur une porte | plan suivant |
| §10 contraintes, audit, versions | 3 (version annoncée), 5, 11, 18 |

## Écarts par rapport à la spec

| Spec | Plan | Raison |
|---|---|---|
| Trois VM pour les essais (§12) | trois espaces réseau sur une machine, puis les vraies machines | sans KVM ici, trois VM rendraient chaque essai trop lent pour être lancé à chaque commit |
| `R1503` : `join` refusé s'il y a des services | seulement jusqu'à l'étape 4 | livraison par étapes |
