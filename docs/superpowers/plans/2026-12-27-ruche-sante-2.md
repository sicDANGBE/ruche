# Ruche, santé : plan d'implémentation (étape 2, `ruche test` et contrôles réguliers)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Objectif :** `ruche test disque` et `ruche test reseau` provoquent ce que `doctor` ne fait que constater ; le démon refait les contrôles légers tout seul et écrit dans son journal ce qui change.

**Architecture :** deux fichiers de plus dans le module `sante`, qui rendent le même `Bilan` que `doctor` et passent par le même affichage. Les essais sont faits par la commande, en root, sans l'aide du démon. Les contrôles réguliers sont une boucle du démon autour de `sante::examiner`.

**Pile :** celle du dépôt. `rustls-native-certs`, déjà dans l'espace de travail, devient une dépendance de `ruche`.

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-sante-design.md`, §5 et §7. Validée par romeo le 2026-12-27.

## Contraintes globales

- Aucun service n'est touché ; tout ce qu'un essai crée est retiré, même après une interruption (nettoyé aussi au lancement suivant).
- `test disque` : moins d'une minute sans `--complet`. Refus si `doctor` voit `R1601`, `R1606` ou `R1607` (sauf `--quand-meme`), et s'il reste moins de 1 Gio.
- `test reseau` : 30 s environ ; aucun certificat demandé, aucun service tiers interrogé hors DNS de la machine, registres déclarés et Let's Encrypt.
- Un échec qui peut venir de la box est annoncé « à vérifier d'ailleurs », pas comme une panne.
- Codes : `R1621` nom qui mène ailleurs, `R1622` conteneurs qui ne se joignent pas, `R1623` donnée relue différente, `R1624` image abîmée, `R1625` audit rompu, `W1622` site à vérifier d'ailleurs, `W1623` disque lent, `W1624` sortie qui ne répond pas. Chacun dans `docs/guide-sante.md`.
- `doctor` et le démon ne se gênent pas : contrôles légers toutes les 5 min, SMART toutes les heures, dans un fil à part.

## Points d'attention pour la revue

1. **Ctrl-C pendant l'essai réseau** : pas de pont ni d'espace réseau oublié. Test tâche 3.
2. **Disque plein pendant l'essai** : le fichier d'essai est retiré et l'erreur dite. Test tâche 1.
3. **Panne qui clignote** : le journal ne se remplit pas. Test tâche 5.
4. **Cache du noyau** : relire sans l'écarter ne prouve rien sur le disque. Test tâche 1.
5. **Box sans retour vers elle-même** : pas de fausse alerte. Test tâche 4.

## Tâches

### Tâche 1 : écrire, relire, confirmer (`sante/essai_disque.rs`)

**Interfaces :** `pub fn ecriture(dossier: &Path, octets: u64) -> io::Result<Ecriture>` ; `struct Ecriture { identique: bool, fsync_99: Duration }`. Fichier `.ruche-essai-<pid>` ouvert puis délié aussitôt, contenu tiré d'un compteur haché par blake3, `fdatasync`, `posix_fadvise(DONTNEED)`, puis relecture. 200 confirmations de 8 Kio pour le 99e centile.

- [x] Tests : 8 Mio relus identiques et dossier vide après ; une erreur d'écriture (`/dev/full` par un lien) remonte et ne laisse rien ; centile d'une liste connue.
- [x] Code, tests verts, commit.

### Tâche 2 : images, audit, relecture complète, commande `ruche test disque`

**Interfaces :** `fn images(dir: &Path) -> (usize, Vec<String>)` relit `blobs/sha256/*` et compare au nom ; `ruche_audit::verify` pour la chaîne ; `fn tout_relire(source: &Path, avance: impl FnMut(u64, u64)) -> io::Result<Vec<u64>>` rend les positions illisibles, par blocs de 1 Mio puis 4 Kio autour d'une erreur, en priorité d'entrée/sortie basse. `Commande::Test { action: TestAction }`, `TestAction::Disque { complet, quand_meme, json }`.

- [x] Tests : une couche modifiée d'un octet est nommée ; refus avec `R1601` simulé, passage avec `--quand-meme` ; refus sous 1 Gio ; seuils de `W1623` (10 ms bon, au-delà averti).
- [x] Code, aide et complétion, guide, commit.

### Tâche 3 : deux conteneurs d'essai (`sante/essai_reseau.rs`)

**Interfaces :** `fn entre_services() -> Result<Vue, NetError>` ; pont `rt-essai`, sous-réseau `10.88.255.0/24` s'il est libre, deux espaces réseau vides, une connexion TCP dans chaque sens, bornée à 3 s. Un garde `Drop` et un signal retirent tout ; un reste du passage d'avant est retiré au début.

- [x] Test en root : les deux sens passent et rien ne reste ; avec `br_netfilter` et une règle qui jette, `R1622`.
- [x] En échec, chercher le coupable : ufw, Docker en iptables (règle `DOCKER-USER`), un refus par défaut d'iptables, sinon « un autre pare-feu ». Écarté : `--bridge-accept-fwmark`. Avec nftables, Docker ne refuse que ce qui va vers ses propres ponts, d'après sa documentation ; non essayé.
- [x] Code, commit.

### Tâche 4 : sites et sorties, commande `ruche test reseau`

**Interfaces :** `fn sites(hotes: &[String], m: &dyn Reseau) -> Vec<Constat>` avec `trait Reseau { fn adresses(&self, hote) ; fn tls(&self, adresse, hote) }`. Hôtes lus dans `/v1/sante`. Adresses comparées entre sites : la minorité est `R1621`. Sans réponse de sa propre adresse publique : `W1622`.

- [x] Tests : trois sites dont un ailleurs ; site joignable mais certificat d'un autre ; box sans retour ; DNS muet.
- [x] Sorties : DNS de la machine, registres des namespaces, annuaire Let's Encrypt en service ; durée affichée.
- [x] Code, aide, guide, commit.

### Tâche 5 : contrôles réguliers (`sante/ronde.rs`)

**Interfaces :** `struct Ronde { vus: BTreeMap<Cle, Constat> }`, `fn comparer(&mut self, b: Bilan) -> Vec<Changement>` ; `Changement::{Apparu, Parti}`. Un constat est dit parti après deux tours sans lui, et un même code n'est pas redit plus de trois fois par jour. Le compteur CRC de chaque disque est gardé dans `sante.json` du dossier de données : sa hausse sur 24 h donne `W1602`, même quand le journal du noyau a tourné.

- [x] Tests : apparition, disparition, clignotement, démarrage (ce qui est déjà là est dit une fois), hausse du compteur, disque changé (autre numéro de série).
- [x] Boucle dans `daemon.rs`, dans un fil à part ; verrouillé au démarrage n'est pas dit (déjà au journal).
- [x] Mesure au repos avant et après : processeur et mémoire. Commit.

### Tâche 6 : vraie machine

- [x] VM : disque en erreur (refus), relecture complète qui trouve le secteur abîmé, `br_netfilter` et règle Docker, Ctrl-C au milieu.
- [x] `scripts/it-install.py` : `ruche test disque` et `ruche test reseau` sur la machine saine. Série complète, notes de version, PR.

## Écarts

- Codes du réseau : `R1621`, `R1622`, `R1626`, `R1627`, `R1628`, `W1622`, `W1624` ; `R1623` à `R1625` servent au disque.
- Chaque tour des contrôles réguliers est un processus à part : une erreur de ce code n'arrête pas le démon, et sa mémoire est rendue.
- La relecture complète passe sur les parties du fichier jamais écrites sans toucher au disque : un secteur mort y reste caché jusqu'à la première écriture.
