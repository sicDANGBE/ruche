# SDD ledger — plan: docs/superpowers/plans/2026-12-27-ruche-cluster.md
Exécution native. Étape 1 sur claude/project-thread-mgp49l (PR 24).
Ruling: exigence romeo 14:51 (entrée par toute machine) ajoutée en tâche 14 bis, étape 3 — relais TLS sans déchiffrer.
Task 1: tests écrits avec le code (pas de RED observé séparément) — vérifier par mutation.
Task 1: complete (38fc525, 9/9 ruche-lien, mutations signature et registre détectées)
Task 2: Ruling: l'ALPN des machines est lu dans la config TLS reçue, pas de dépendance ruche-proxy -> ruche-lien (dev seulement).
Task 2: Ruling: WebSocket coupé par Pingora 0.9.1 si le service répond en µs — contourné par patience.rs (3 tours d'attente à la première lecture, connexions d'upgrade non réutilisées) — coût si faux : à retirer avec un Pingora corrigé.
Task 2: complete (ruche-proxy 33/33 + Pebble 2/2 ; RED WebSocket vu avec TOURS=0 ; 2000 ouvertures sans échec)
Task 3: Ruling: Lien::revoir() à appeler au changement de registre, plus relecture chaque seconde ; Lien::demarrer prend la version ; Service::rejoindre + fn rejoindre() écrits ici pour la tâche 4 ; délais de rappel testés par fonction pure, coupure testée en vrai (horloge en pause impossible avec de vraies sockets).
Task 3: complete (ruche-lien 21 tests, série lien 12 fois sans échec)
Task 4: Ruling: codes R15xx au lieu de R13xx (R13xx déjà pris par services/load/journal).
Task 4: Ruling: l'invité garde state/ et master.check jusqu'à la tâche 7 (l'état n'est pas encore copié) ; déplacement vers avant-cluster-<date>/ reporté.
Task 4: Ruling: le fondateur pousse le registre par le lien (appel REGISTRE) jusqu'à la tâche 7.
Task 4: Ruling: `ruche node` sans colonne SERVICES ni ligne de majorité avant les étapes 2 et 3 ; phrase qui dit que chaque machine garde ses services.
Task 4: Ruling: failed_join : pas d'identité octet pour octet (l'audit trace le refus, la clé d'identité peut être créée si le jeton est lisible) ; fichiers et master.check comparés pour un jeton abîmé.
Task 4: Ruling: expiration 15 min et horloge : test unitaire sur Attendue::ouvre (horloge monotone de la machine qui invite) ; le certificat est vérifié sans date.
Ruling: romeo 15:11 (machines exposées/cachées, mTLS, MITM) -> spec §8.2, tâches 4 bis (étape 1) et 14 ter (étape 3).
Task 4: complete (776e7ce + 0860964, cluster 6/6 trois fois ; 776e7ce poussé avec un essai rouge, corrigé au commit suivant)
Task 4 bis: Ruling: clé de Pair vue dans l'appel = clé de celui qui invite ; une réponse perdue se redemande avec le même jeton pendant 15 min ; au-delà, l'attente a un registre que l'autre n'a pas -> sortie à prévoir en tâche 5 (quitter).
Task 4 bis: complete (cluster 10/10 six fois)
Task 4 bis (révisée): Ruling: le jeton secret est supprimé, remplacé par des cartes publiques (exigence romeo 15:25) — coût : 3 commandes au lieu de 2 ; l'authenticité de la carte repose sur SSH ou le dépôt.
Task 4 bis: Ruling: génération du registre = heure de création, pour qu'un cluster recréé par la même machine l'emporte — coût si l'horloge du fondateur recule entre les deux : l'ancienne machine doit faire `node evict` sur elle-même.
Task 5: Ruling: le 443 reste ouvert en secours quand un port est réservé (le plan disait « remplace »).
Task 5: Ruling: mesure faite par un essai Rust dans ruche-proxy (charge réelle de visiteurs), pas dans it-cluster.py : 767 visiteurs/s, 76 ms, pire 1,1 s.
Task 5: Ruling: `ruche install` ne cite pas le panneau de l'hébergeur ni 30001 ; c'est dans le guide.
Task 5: Ruling: liste des secrets reçus à l'exclusion : étape 3 (aucun secret n'est partagé avant).
Task 5: Ruling: port 30000 refusé (administration à distance, PR 26).
Task 5: complete (ef7e1e1, 2deb155 ; it-cluster vert, suite verte)
Final: relecture par un relecteur neuf (24fe0f6..2deb155) : C1, I1 à I7 -> tous corrigés, essais vus en échec puis verts, garde-fous vérifiés par mutation.
Final: Ruling: au plus 256 poignées de main par adresse (/64 en IPv6) et 4096 en tout ; large à cause du répartiteur — coût : derrière un répartiteur, plus de 256 poignées en même temps sont coupées.
Final: Ruling: limite de fichiers ouverts montée au maximum permis par le démon, pas par l'unité systemd.
Final: Ruling: fondateur rétabli d'une sauvegarde : il l'emporte toujours (nouvelle génération, une fois par minute au plus) — coût : une machine exclue après la sauvegarde redevient membre jusqu'à nouvelle exclusion (signalé au journal et dans le guide).
Final: Ruling: une machine de plus de 256 appels ou 32 Mio en attente n'est plus lue, puis coupée après 10 s ; 1024 flux au plus.
Final: minor (deferred): noeud.cle perdu : signalé au journal, `evict` et `--annuler` sur soi restent refusés.
Final: minor (deferred): registre illisible dans l'état = « seule », sans erreur.
Final: minor (deferred): `join --adresse` et `node add` retiennent l'adresse même si la demande est refusée.
Final: minor (deferred): une machine exclue pendant son absence ne l'apprend pas à son retour.

# Étape 2 (base 85d2874)
Task 6: Ruling: `epoque()` ajouté à Local ; attributions illisibles = arrêt (R0903) au lieu de repartir de rien (deux services au même uid) — coût : le démon ne lance plus ses conteneurs tant que local.redb est abîmé.
Task 6: Ruling: adresses retenues (`cluster/adresses`) passent aussi dans Local.
Task 6: Ruling: essai VM upgrade_keeps_running_instances non lancé ici (pas de QEMU ni KVM) ; à faire en fin d'étape si possible, sinon annoncé dans la PR.
Task 6: complete (local 3/3, fencing, -p ruche vert, it-cluster vert)
Task 7: Ruling: `Pairs` transporte des octets ; numéro et forme sont rangés dans raft.redb (clé `place`), pas passés à open.
Task 7: Ruling: un seul votant repart d'un mandat tiré de l'heure (rajeunir) et une copie qui contredit le maître se refait (perimee) : protège d'une sauvegarde rétablie — coût : si l'horloge recule ET le journal revient en arrière, seule la comparaison des entrées protège.
Task 7: Ruling: allow_log_reversion=true dans un cluster.
Task 7: Ruling: état d'avant le cluster gardé dans `state.avant`, repris à la sortie du cluster.
Task 7: complete (ruche-state cluster 15/15 trois fois) ; intégration au démon faite avec la tâche 9.
Task 8: Ruling: signatures exigées à partir du blob `cluster/signe`, pas du registre : la 0.3.0 écrit un registre puis des commandes nues, rejouées au démarrage.
Task 8: Ruling: une machine n'a qu'une écriture signée en cours (numéros dans l'ordre) — coût : débit d'écriture limité à une par aller-retour et par machine.
Task 8: Ruling: ordre rejoué à l'identique = même réponse redonnée (sert à réessayer sans doublon).
Task 8: complete (signe 7/7, cluster 18/18, filtres du témoin vérifiés par mutation)
Task 9: Ruling: registre et ordre se changent sur le maître du moment seulement (R1507 le nomme) ; refus en intérim depuis dsm01 — coût : une commande à relancer ailleurs.
Task 9: Ruling: une machine déjà reliée quand le maître est perdu passe devant sans attendre 5 min ; seule une machine qui revient attend.
Task 9: Ruling: copie de l'audit par machine avancée de la tâche 11 (sans elle une machine copiée ne démarrait plus) ; un traçage est refusé sans majorité, le reste est inscrit localement puis rattrapé.
Task 9: Ruling: les services ne tournent que sur la machine qui a créé le cluster jusqu'à l'étape 3.
Task 9: défauts trouvés par les essais : réponse d'adieu perdue ; machine réinscrite après une exclusion en son absence jamais recopiée ; deux exclusions de suite = majorité perdue pour toujours (voix retirée avant le registre).
Task 9: complete (ruche cluster 22/22, ruche-state cluster 22/22, it-cluster tout bon)
Versions: conception validée par romeo 17:46 UTC (matrice, plan, niveau, empreinte).
Task 9-11 + versions: complete (tests 735 ok, it-cluster ok, 0.3.0 -> neuf ok)
Ruling: node sauver évince les autres au lieu d'un acte signé suivi par elles — sûr par construction (clés inconnues) — coût : réinscrire une machine retrouvée ; deux anciennes rallumées ensemble continuent l'ancien cluster.
Ruling: au sauvetage hors fondateur, services à volumes laissés arrêtés — sinon base vide — coût : un `start` à la main.
Ruling: audit verify --node reporté à l'étape 3 (tâche 15).
Ruling: copie à refaire sortie des membres avant effacement — sa voix ne vaut plus — coût : quelques secondes à un seul votant.
Final 2: fixed C1 a_late_message_of_the_old_master_erases_nothing ; C2 a_witness_never_fills_an_empty_copy ; C3 absurd_messages/answers_are_refused ; C4 a_rescued_state_is_the_only_one_left ; M1 a_lone_voter_waits ; I2 a_witness_cannot_flood_the_audit_heads (RED→GREEN) ; I1 the_interim_master_replaces_a_lost_founder ; I3 a_stop_kept_in_backup_mode_yields ; M2 M3 M4 corrigés.
Final 2: Ruling: evict du fondateur absent = transfert des services au maître du moment, volumes à l'arrêt ; refusé s'il répond.
Final 2: Ruling: I4 retour 0.3.0 : promesse réduite dans le CHANGELOG, pas de double écriture.
Final 2: Ruling: une machine encore votante peut s'effacer si un maître de mandat plus récent la contredit : seul un maître rétabli d'une sauvegarde le fait.
Final 2: minor (deferred): service supprimé puis recréé pendant l'isolement peut revenir arrêté ; éviction inscrite OK à l'audit avant d'être faite.
Final 3 (CI): fixed registre périmé écrasant l'état après une élection (aligner_maitre) ; registre resté devant après un maître rétabli (Prise.devance) — a_restored_founder_is_obeyed{,_once_all_vote} 7/10 échecs → 20/20.
Final 3: Ruling: enable_leader_restore=false : une machine tuée net attend une élection au lieu de reprendre son mandat — évite de réécrire des numéros après une sauvegarde rétablie — coût : quelques dizaines de secondes sans maître (services intacts). Défaut non reproduit en essai.

# Étape 3
Ruling: `node` rangé par nom, absent = fondateur ; à l'apply un `node` absent garde la place, un nouveau service va au premier de l'ordre — une élection ne déplace rien.
Ruling: déménagement sans volume = blob place/<ns>/<svc> {de,vers} écrit avant le Put ; le maître de confiance l'efface quand la nouvelle est prête (appel ETATS) — coût : attend un maître de confiance.
Ruling: volumes : changement de machine refusé (R1527) sauf machine sortie du registre.
Ruling: Placement::Inconnu + META partielle : copie incomplète = ne rien arrêter ni lancer ; node sauver refusé (R1525).
Ruling: codes R1526 machine inconnue, R1527 volume, W0245 ; ceux du plan (R1520-1524) déjà pris → R1528+.
Ruling: NIVEAU 2.
Ruling: déménagement avec conteneurs non essayable ici (pas de KVM) — unitaires + e2e sans conteneurs.
Task 12: complete + colonne MACHINE de status (tâche 15, en partie).
Ruling (13): la demande ne nomme aucun secret, la machine déverrouillée calcule d'elle-même ce qui revient au demandeur — un autre secret ne peut pas être demandé ; audit `secret-remis` à chaque remise différente.
Ruling (14): compte ACME commun aux machines de confiance, propre à chaque témoin.
romeo 21:09Z: placement auto, copies, stateful prioritaires, pod n conteneurs : carte posée (après étape 3, conseillé). 14 bis : nom d'hôte → LISTE de machines, pour plusieurs copies.
Note: PR 26 met personne.cles et uid facultatif au niveau 1 (1.jsonl) ; si 0.4.0 sort avant sa fusion, prévenir ce fil.
Task 13: complete (rekey_locks_the_other_machines_until_the_new_shares).
Task 14: complete ; défaut trouvé par Pebble : un témoin verrouillé avant d'entrer dans le cluster n'obtenait jamais de certificat ; nouvelle porte : 3 s d'attente en cluster avant de demander (l'entrée doit la connaître).
Ruling (14 bis): `ailleurs` compte aussi les portes `tls` (le défi ACME de leur nom arrive par le 443).
Ruling (14 bis): ports des portes `tls` dans le blob `ports`, écrit par le maître à partir de ceux du fondateur ; quota refusé dit par la table.
Ruling (14 bis): nom sur deux machines : porte refusée (R1528) ; service qui déménage : avertissement W0246, sinon deux services au même nom ne pourraient jamais bouger.
Ruling (14 bis): un envol vers un nom servi par le cluster va droit au porche, aussi sur une machine seule (marche sans renvoi de la box) — change un détail pour une machine seule, à dire dans le CHANGELOG.
Ruling (14 bis): SNI d'un site, Host d'un autre site d'une autre machine : 421.
Ruling: RUCHE_TEST_AMONTS, entrée sans conteneurs pour les essais.
Défaut d'étape 2 corrigé : envoi du registre refusé réessayé sans pause (1 par ms).
FLUX 1024 -> 8192, dont 7000 visiteurs au plus.
Défaut trouvé par it-cluster : la carte d'une machine reliée devinait les noms de ses sites, `node apply` rejoué changeait donc ses adresses ; en cluster, seuls restent les noms déjà connus du registre.
Task 14 bis: complete (it-cluster vert, visiteurs 2/2, relais 10/10, workspace 791 ok).
VM : node 2/2, e2e_tls 1/1 sur 601d68c.
Fil Kubernetes (PR 40, objet config) : partage le niveau 2 ; le second à fusionner garde les NOUVEAUTES des deux et réécrit tests/niveaux/2.journal et 2.jsonl (essais write_the_reference_journal / write_the_reference_objects). ServiceSpec gagne configs, env_from, config_files.
Ruling (14 ter): seul `node entree X non` cache ; `oui` n'en cache aucune autre ; une fois un choix fait, une machine ajoutée est cachée.
Ruling (14 ter): le répartiteur déclaré DOIT envoyer PROXY v2 ; UNSPEC et UDP refusés ; LOCAL = lui-même. R1530 : répartiteur devant une machine cachée.
Ruling (14 ter): 100.64/10 n'est pas privé (partagé chez un opérateur).
Ruling (14 ter): CAA lu seulement en cluster et avec Let's Encrypt ; la machine du site le lit, le dit avec son état ; affiché par `ruche node`. accounturi suffit à dire « protégé ».
Ruling (14 ter): certificate_is_obtained_through_either_entrance non doublé : même chemin que certificates_are_obtained_where_the_site_is.
Task 14 ter: complete (relais 14/14, visiteurs, it-cluster vert avec cachée et répartiteur).
Task 15: complete (tests/exploiter.rs). Genres RELANCE 9, JOURNAL 10. R1529 debug/load ailleurs, R1531 l'autre machine n'a pas répondu ou refuse.
Ruling (15): logs d'un service qui déménage : la nouvelle machine. Refus d'un témoin inscrits au plus une fois par minute.
Ruling (15): plan de mise à jour exécuté par le maître : laissé au fil « Installer Ruche » (PR 38, `ruche update`).
Task 16, 17: complete (8055b9d.. ; rattacher 8/8, VM containers_and_data ok et rouge sans la clé confiée ; workspace 888 ok).
Ruling (17): c'est l'invitée qui envoie son inventaire en réponse à PLACE ; état gelé + drapeau local `rattachement` tant que le maître n'a pas tranché.
Ruling (17): une machine qui a déjà sa copie ne peut plus rien apporter (témoin piraté) : blobs cluster/demande et cluster/rattache.
Ruling (17): exclusion = état d'avant l'entrée ; volumes créés depuis illisibles sans le cluster. À dire dans le guide (fait).
Ruling (17): trace-ca non repris (recréé seul) ; ensembles non repris (à voir avec le fil Kubernetes : `--prendre`).
Relecture étape 4 : 14 constats, tous corrigés (rattacher 11/11, unitaires, it-cluster avec un PC qui a son service).
Ruling (17): porte du cluster, même orpheline, au même nom de site ou visant un service qui arrive : conflit ; certificat déjà gardé pour ce nom effacé, jamais remis.
Ruling (17): port `tls` pris : l'invitée garde les ports du cluster (blob `ports-evites`) et n'en redonne aucun ; remède = supprimer et redéclarer la porte chez elle.
Ruling (17): 20 demandes puis 1 par minute et par machine ; une fois rattachée, réponse « fait » sans rien écrire.
Ruling (17): copie vide au redémarrage et non votante : retour à l'état d'avant, puis nouvelle demande. Votante : elle attend le cluster (ses votes comptent).
Ruling: `server --sans-conteneurs` enregistre aussi ses ports, comme le vrai.
