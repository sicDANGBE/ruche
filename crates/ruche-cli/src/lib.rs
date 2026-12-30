//! Ligne de commande de Ruche : définition des commandes et commandes clientes.
#![forbid(unsafe_code)]

mod admin;
mod aide;
mod alerte;
mod cible;
mod cle;
mod complete;
mod debug;
mod depot;
mod disque;
mod ecoute;
mod ensemble;
mod explain;
mod historique;
mod image;
mod install;
mod journal;
mod load;
mod logs;
mod maj;
mod master;
mod mfa;
mod monitor;
mod noeud;
mod plan;
mod quota;
mod rendu;
mod restaurer;
mod sauvegarde;
mod secret;
mod serveur;
mod status;
mod tache;
mod volume;

pub use ecoute::{EcouteAdmin, PORT_ADMIN, privee};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Parser, Subcommand};
use clap_complete::ArgValueCandidates as Noms;
use ruche_api::ApiClient;
use ruche_config::{Kind, Severity, SourceMap};
pub(crate) use ruche_core::utc;
use ruche_journal::Level;
use serde_json::{Value, json};

pub use admin::AdminAction;
pub use aide::parse;
pub use cible::CibleAction;
pub use cle::CleAction;
pub use complete::{Shell, complete_from_env};
pub use complete::{files as completion_files, refresh as refresh_completion};
pub use debug::{DebugAction, DebugArgs, DebugCommand, printable};
pub use depot::DepotAction;
pub use install::{InstallArgs, Taille, UninstallArgs, UpdateArgs};
pub use master::{line as saisir, read_shares, send as send_shares, show as show_shares};
pub use mfa::refused;
pub use mfa::{lire_prive, read_hidden as demander_cache};
pub use noeud::{regler_maj, rejoindre};
pub use rendu::{Couleur, jour};
pub use sauvegarde::montrer as montrer_cle_copies;
pub use serveur::{montrer as montrer_serveur, suivre as suivre_serveur};

/// Socket de l'API locale par défaut.
pub const DEFAULT_SOCKET: &str = "/run/ruche/api.sock";

/// Ruche : orchestrateur de conteneurs léger et sûr.
#[derive(Debug, Parser)]
#[command(name = "ruche", version, about)]
pub struct Cli {
    /// Socket de l'API locale.
    #[arg(long, global = true, env = "RUCHE_SOCKET", default_value = DEFAULT_SOCKET)]
    pub socket: PathBuf,
    /// Machine distante, retenue par `ruche cible add`, au lieu de celle-ci.
    #[arg(long, global = true, value_name = "MACHINE", add = Noms::new(complete::cibles))]
    pub sur: Option<String>,
    /// Fichier de votre clé, pour `--sur` et `ruche cle` ; sans elle :
    /// `~/.config/ruche/cle.json`.
    #[arg(long, global = true, value_name = "FICHIER", value_hint = clap::ValueHint::FilePath)]
    pub cle: Option<PathBuf>,
    /// Commande.
    #[command(subcommand)]
    pub command: Commande,
}

/// Commandes.
#[derive(Debug, Subcommand)]
pub enum Commande {
    /// Installe Ruche sur cette machine et le démarre, ou le met à jour.
    ///
    /// Contrôle la machine, réserve un espace disque, crée les unités systemd,
    /// affiche les 3 parts de la clé maître, puis démarre Ruche déverrouillé.
    /// Rien n'est modifié si un contrôle échoue.
    ///
    /// Sur une machine où Ruche tourne déjà, remplace le binaire et garde les
    /// données et les réglages ; seules les options données changent. Les 2
    /// parts sont demandées avant la coupure, et les conteneurs continuent.
    #[command(after_help = "Exemples :
  sudo ./ruche install                     installe, ou met à jour
  sudo ./ruche install --verifier          contrôle seul, ne modifie rien
  sudo ruche install --taille 40G          agrandit l'espace de Ruche, sans l'arrêter
  sudo ruche install --disque /dev/vg0/ruche   données sur un volume LVM ou un disque vierge")]
    Install(InstallArgs),
    /// Met Ruche à jour sur cette machine, depuis la dernière version publiée.
    ///
    /// Télécharge le programme, compare son empreinte, puis fait comme `ruche
    /// install` : les données, les réglages et les conteneurs restent. Les
    /// sites sont coupés quelques secondes.
    ///
    /// Dans un cluster, commencez par le maître : 10 minutes après, il fait
    /// suivre les autres, une par une, et s'arrête si l'une échoue. `ruche node`
    /// montre l'avancement.
    #[command(after_help = "Exemples :
  sudo ruche update                        passe à la dernière version
  ruche update --verifier                  dit s'il y en a une plus récente
  sudo ruche update 0.4.1                  passe à cette version
  ruche --sur dsm01 update                 met à jour dsm01 depuis votre poste
  sudo ruche update --suspendre            garde les autres machines où elles en sont
  sudo ruche update --reprendre            les fait suivre à nouveau")]
    Update(UpdateArgs),
    /// Arrête Ruche et ses conteneurs, et le retire de cette machine.
    ///
    /// Les données (volumes, secrets, état) restent : `ruche install` les
    /// reprend. `--effacer-donnees` les supprime, sans retour.
    Uninstall(UninstallArgs),
    /// Vérifie que cette machine convient à Ruche (noyau, cgroups v2, user namespaces, disque chiffré).
    Check {
        /// Dossier de données à vérifier.
        #[arg(long, default_value = "/var/lib/ruche")]
        data: PathBuf,
        /// Accepte un disque non chiffré (avertissement au lieu d'erreur).
        #[arg(long)]
        allow_unencrypted_disk: bool,
    },
    /// Crée un cluster à un membre et sa clé maître (affiche 3 parts, 2 suffisent).
    Init {
        /// Dossier de données (/var/lib/ruche par défaut).
        #[arg(long)]
        data: Option<PathBuf>,
        /// Avec `--sur` : votre nom sur la machine neuve (celui de votre compte
        /// par défaut).
        #[arg(long, value_name = "NOM")]
        personne: Option<String>,
    },
    /// Démarre le démon.
    Server {
        /// Dossier de données.
        #[arg(long, default_value = "/var/lib/ruche")]
        data: PathBuf,
        /// Sans conteneurs, réseau ni proxy : état, secrets et API seulement (tests).
        #[arg(long, hide = true)]
        sans_conteneurs: bool,
        /// Miroir de registre, `registre=https://adresse` (HTTP seulement vers la boucle locale). Répétable.
        #[arg(long = "miroir", value_name = "REGISTRE=URL")]
        miroirs: Vec<String>,
        /// cgroup parent des conteneurs (hors de celui du service, pour survivre à un redémarrage).
        #[arg(long, default_value = "/sys/fs/cgroup/ruche", hide = true)]
        cgroup: PathBuf,
        /// Adresse HTTPS du proxy d'entrée.
        #[arg(long, default_value = "0.0.0.0:443")]
        https: std::net::SocketAddr,
        /// Adresse HTTP (ouverte seulement si une porte l'autorise).
        #[arg(long, default_value = "0.0.0.0:80")]
        http: std::net::SocketAddr,
        /// Annuaire ACME (Let's Encrypt par défaut).
        #[arg(long, default_value = "https://acme-v02.api.letsencrypt.org/directory")]
        acme_annuaire: String,
        /// Contact ACME, par exemple `mailto:ops@example.org`.
        #[arg(long)]
        acme_contact: Option<String>,
        /// Autorités supplémentaires (PEM) pour joindre l'annuaire ACME (serveur de test).
        #[arg(long)]
        acme_racine: Option<PathBuf>,
        /// Administration à distance : port, ouvert sur les adresses privées
        /// de la machine dès qu'une personne a une clé ; `adresse:port` pour
        /// une seule adresse ; `non` pour ne jamais l'ouvrir.
        #[arg(long, value_name = "PORT", default_value = "30000")]
        admin: EcouteAdmin,
    },
    /// Déverrouille Ruche avec 2 parts sur 3 (saisie masquée, ou tube).
    Unlock,
    /// Change la clé maître : 3 parts neuves, les anciennes n'ouvrent plus rien.
    ///
    /// Demande 2 parts actuelles, affiche les 3 nouvelles, puis en redemande 2
    /// pour vérifier qu'elles sont bien rangées. Avant cette vérification, rien
    /// ne change. Les services continuent de tourner, les secrets et les
    /// volumes gardent leur contenu.
    ///
    /// Une copie du disque faite avant le changement s'ouvre toujours avec les
    /// anciennes parts : voir docs/guide-demarrage.md.
    Rekey,
    /// Montre où en sont les copies des services, ou les lance.
    ///
    /// « Copie locale » : sur un disque de cette machine. « Copie ailleurs » : sur
    /// celui d'une autre. La date est celle de la dernière copie écrite. Dessous, celle de
    /// la prochaine : l'horaire s'écrit dans le `disque` ou dans `[sauvegarde]`. « Essai » :
    /// la dernière fois que la copie d'une base a été rechargée à part, et comparée.
    #[command(after_help = "Exemples :
  sudo ruche sauvegarde                             où en est chaque service
  sudo ruche sauvegarde lister base -n maison/site  les copies d'un service
  sudo ruche sauvegarde lancer                      copie tout, maintenant
  sudo ruche sauvegarde essayer base -n maison/site vérifie que la copie se recharge
  sudo ruche sauvegarde essayer -n maison/site      relance tout le projet à part

Pour remettre un service comme il était : `ruche restaurer`.")]
    Sauvegarde {
        /// Action ; sans elle, le tableau des copies.
        #[command(subcommand)]
        action: Option<SauvegardeAction>,
        /// Sortie JSON du tableau.
        #[arg(long)]
        json: bool,
    },
    /// Remet un service comme il était à sa dernière copie, ou à une autre.
    ///
    /// La copie est relue et vérifiée dans un volume neuf, à côté de l'ancien, pendant
    /// que le service continue. Une base est rechargée à part, sans réseau, puis
    /// comparée à la copie. Ensuite seulement, la commande montre la date, la taille et
    /// ce qui sera perdu, et demande l'accord. Avant lui, Ctrl-C ne change rien.
    ///
    /// Le service s'arrête le temps d'échanger les volumes. S'il ne repart pas,
    /// l'ancien volume revient tout seul. Sinon il est gardé 7 jours.
    ///
    /// Avec `--machine`, remonte un serveur perdu, sur un Ruche installé et encore sans
    /// service : état, secrets, certificats, images, puis chaque service et ses volumes.
    /// Il faut 2 parts de la clé maître de l'ancien serveur, et il doit être éteint pour
    /// de bon. Coupée, la même commande reprend où elle en était. Dans un cluster qui
    /// marche encore, seuls les volumes perdus reviennent.
    #[command(after_help = "Exemples :
  sudo ruche restaurer base -n maison/site                  la dernière copie
  sudo ruche restaurer base -n maison/site --copie 1f3a9c2e  une plus ancienne
  sudo ruche restaurer base -n maison/site --depuis usb     d'un disque précis
  sudo ruche restaurer base -n maison/site --avant 2026-12-20  comme il était ce jour-là
  sudo ruche restaurer base -n maison/site --annuler        revient au volume d'avant
  sudo ruche restaurer video -n maison/site --renoncer      n'attend plus le reste des fichiers
  sudo ruche restaurer --machine --depuis /mnt/coffre       remonte un serveur entier
  sudo ruche restaurer --machine --depuis https://s3.example.org/copies/ruche --region eu-west-3
                                                            depuis un stockage S3
  sudo ruche restaurer --machine --depuis nfs://nas.maison/volume1/copies
                                                            depuis un serveur NFS
  sudo ruche restaurer --machine --abandonner               y renonce, avant ses services

Les numéros de copie : `ruche sauvegarde lister`. Voir docs/guide-sauvegarde.md.")]
    Restaurer {
        /// Service.
        #[arg(required_unless_present = "machine", requires = "namespace", add = Noms::new(complete::services))]
        service: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Remonte le serveur entier.
        #[arg(long, conflicts_with_all = ["service", "namespace", "annuler", "renoncer"])]
        machine: bool,
        /// Numéro d'une copie, ou son début ; sans lui, la dernière. Avec `--machine` :
        /// une copie de l'état, et les services reviennent à la même époque.
        #[arg(long, value_name = "NUMÉRO")]
        copie: Option<String>,
        /// Disque à lire, par son nom ; sans lui, celui de la machine, puis les autres.
        /// Avec `--machine` : le dossier où il est monté, l'adresse d'un stockage S3,
        /// `https://hôte/seau/préfixe`, ou un serveur NFS, `nfs://serveur/export`.
        #[arg(long, value_name = "DISQUE", add = Noms::new(complete::disques))]
        depuis: Option<String>,
        /// Avec un stockage S3 : sa région.
        #[arg(long, requires_all = ["machine", "depuis"])]
        region: Option<String>,
        /// Avec un stockage S3 : il est sur votre réseau. Permet aussi `http://`.
        #[arg(long, requires_all = ["machine", "depuis"])]
        reseau_local: bool,
        /// Avec un stockage S3 : fichier où est sa clé d'accès, `identifiant:clé`. Sans
        /// lui, elle est demandée, sans s'afficher. Elle remplace celle de la copie.
        #[arg(long, value_name = "FICHIER", requires = "machine")]
        cle_s3: Option<PathBuf>,
        /// Rien de plus récent que cette date, à l'heure d'ici. Sur le disque d'une autre
        /// machine : tout ce qui y était arrivé avant, même effacé depuis moins de 30
        /// jours ; c'est le recours après un piratage.
        #[arg(long, value_name = "DATE", value_parser = rendu::lire_date, conflicts_with = "machine")]
        avant: Option<u64>,
        /// Remet le volume d'avant la dernière restauration, ou arrête celle qui
        /// attend l'accord.
        #[arg(long, conflicts_with_all = ["copie", "depuis", "avant"])]
        annuler: bool,
        /// N'attend plus les fichiers qui arrivent encore après `demarrer_apres` : le
        /// service reste comme il est, et ses copies reprennent.
        #[arg(long, conflicts_with_all = ["copie", "depuis", "avant", "annuler"])]
        renoncer: bool,
        /// Avec `--machine` : toutes les machines de l'ancien cluster sont perdues,
        /// celle-ci repart seule.
        #[arg(long, requires = "machine")]
        cluster_perdu: bool,
        /// Avec `--machine` : laisse une restauration commencée, tant qu'aucun service n'a
        /// repris ici. L'ancien serveur retrouve le droit de copier sur ses disques.
        #[arg(long, requires = "machine", conflicts_with_all = ["copie", "depuis", "cluster_perdu"])]
        abandonner: bool,
        /// Dossier de données de Ruche.
        #[arg(long, default_value = "/var/lib/ruche", hide = true)]
        data: PathBuf,
    },
    /// Montre les disques et leur latence mesurée.
    ///
    /// « Écriture » : le temps d'écrire 4 Kio et que le disque le confirme, ce
    /// qui compte pour une base. Médiane et pire des 24 dernières heures.
    /// Mesure toutes les 5 minutes dès qu'un disque est déclaré, toutes les
    /// heures par le réseau (S3, NFS), sinon à
    /// chaque consultation.
    #[command(after_help = "Exemples :
  sudo ruche disque                    tous les disques
  sudo ruche disque --json             pour un script
  sudo ruche disque mesurer coffre     mesure tout de suite
  sudo ruche disque rendre /mnt/disque2/machine-2-1 --vers /mnt/usb/perdu
                                       les copies d'une autre machine, perdue")]
    Disque {
        /// Action ; sans elle, la liste des disques.
        #[command(subcommand)]
        action: Option<DisqueAction>,
        /// Sortie JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Envoie des fichiers d'objets (un fichier ou un dossier de *.toml).
    #[command(after_help = "Exemples :
  ruche apply -f objets/ --dry-run   vérifie les fichiers, n'envoie rien
  ruche apply -f objets/web.toml
  ruche apply -f objets/ --ensemble maison --dry-run   montre ce qui changerait
  ruche apply -f objets/ --ensemble maison             tout, ou rien")]
    Apply {
        /// Fichier ou dossier.
        #[arg(short = 'f', long = "file", value_name = "FICHIER", value_hint = clap::ValueHint::AnyPath)]
        file: PathBuf,
        /// Valide localement sans rien envoyer. Avec `--ensemble`, demande à
        /// Ruche ce qui serait créé, changé ou retiré, sans rien changer.
        #[arg(long)]
        dry_run: bool,
        /// Envoie tout le dossier d'un coup, sous ce nom : à la moindre erreur,
        /// rien ne change.
        #[arg(long, value_name = "NOM")]
        ensemble: Option<String>,
        /// Supprime les objets de l'ensemble absents du dossier. Sans elle, ils
        /// sont seulement signalés. Les données des volumes restent.
        #[arg(long, requires = "ensemble")]
        retirer: bool,
        /// Prend les objets d'un autre ensemble. Sans `--ensemble`, les sort du
        /// leur.
        #[arg(long)]
        prendre: bool,
    },
    /// Liste des objets, ou affiche le contenu d'un seul.
    #[command(after_help = "Exemples :
  ruche get service                        tous les services
  ruche get service web -n maison/site     le contenu d'un service
  ruche get porte -n maison/site --json    pour un script")]
    Get {
        /// Type d'objet.
        #[arg(value_name = "TYPE", value_parser = kinds())]
        kind: String,
        /// Nom : affiche cet objet en détail.
        #[arg(value_name = "NOM", requires = "namespace", add = Noms::new(complete::objects))]
        name: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Supprime un objet.
    Delete {
        /// Type d'objet.
        #[arg(value_name = "TYPE", value_parser = kinds())]
        kind: String,
        /// Nom.
        #[arg(value_name = "NOM", add = Noms::new(complete::objects))]
        name: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// État de Ruche et de chaque service, avec ce qui bloque.
    Status {
        /// Namespace, projets compris.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Prévient votre téléphone quand quelque chose ne va pas.
    ///
    /// Ruche se contrôle toutes les 5 minutes : disque, câble, mémoire, services,
    /// certificats, verrou, machines absentes. Il envoie ce qui apparaît et ce
    /// qui est réglé à une adresse HTTPS : ntfy, Discord, Slack, ou tout outil
    /// qui reçoit du JSON (n8n). Le message ne porte que la machine, le code et
    /// le titre du problème. Sans action : ce qui est réglé.
    #[command(after_help = "Exemples :
  sudo ruche alerte set                      demande l'adresse, sans l'afficher
  sudo ruche alerte set --sans W1660         sauf les machines absentes, si l'une s'éteint le soir
  sudo ruche alerte essai                    envoie un message tout de suite
  sudo ruche alerte retirer")]
    Alerte {
        /// Que faire.
        #[command(subcommand)]
        action: Option<AlerteAction>,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Ce que consomment la machine et chaque service, en direct.
    ///
    /// Se rafraîchit toutes les 2 secondes. Avec un nom de service : ses
    /// courbes des dernières 24 h, que Ruche garde en mémoire et perd quand il
    /// redémarre. 100 % de CPU, c'est un cœur entier. Dans un tube : un seul
    /// relevé.
    #[command(after_help = "Exemples :
  ruche monitor                              tout, en continu
  ruche monitor postgres -n maison/site      un service et ses 24 h
  ruche monitor --une-fois                   un relevé, puis finit
  ruche monitor --json | jq '.services[] | select(.memoire > 1e9) | .nom'

Touches : q quitter, c trier par CPU, m par mémoire, n par nom, flèches et
Entrée pour ouvrir un service, Échap pour revenir.")]
    Monitor {
        /// Service.
        #[arg(requires = "namespace", add = Noms::new(complete::services))]
        service: Option<String>,
        /// Namespace, projets compris.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Un seul relevé.
        #[arg(long)]
        une_fois: bool,
        /// Un seul relevé, en JSON.
        #[arg(long)]
        json: bool,
    },
    /// Montre les tâches planifiées, ou en lance une.
    ///
    /// Sans nom : chaque tâche, son prochain passage et son dernier résultat.
    /// Avec un nom : ses 10 derniers résultats.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Exemples :
  ruche tache                                  toutes les tâches
  ruche tache nettoyage -n maison/site         ses 10 derniers résultats
  ruche tache lancer nettoyage -n maison/site  sans attendre son heure
  ruche logs nettoyage -n maison/site          ce qu'elle a écrit
  ruche stop nettoyage -n maison/site          la suspendre, jusqu'à `ruche start`"
    )]
    Tache {
        /// Action ; sans elle, l'état des tâches.
        #[command(subcommand)]
        action: Option<TacheAction>,
        /// Tâche.
        #[arg(requires = "namespace", add = Noms::new(complete::taches))]
        nom: Option<String>,
        /// Namespace, projets compris sans nom de tâche.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Volumes, ceux que d'anciens services ont laissés compris.
    ///
    /// Supprimer un service garde ses données : elles comptent dans le disque de
    /// l'équipe jusqu'à `ruche volume delete`.
    #[command(args_conflicts_with_subcommands = true)]
    Volume {
        /// Que faire ; sans rien, les liste.
        #[command(subcommand)]
        action: Option<VolumeAction>,
        /// Namespace, projets compris.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cherche ce qui ne va pas sur cette machine, et dit quoi faire.
    ///
    /// Examine le disque jusqu'au matériel, Ruche, les services, le réseau, les
    /// certificats et les autres machines. Ne modifie rien, et marche aussi
    /// quand Ruche est arrêté, verrouillé ou ne répond plus. Code de sortie :
    /// 0 rien à signaler, 1 avertissement, 2 problème, 3 rien n'a pu être vu.
    #[command(after_help = "Exemples :
  sudo ruche doctor                      tout examiner
  sudo ruche doctor disque               un seul thème
  sudo ruche doctor --detail             avec chaque contrôle réussi
  sudo ruche doctor --cluster            avec les autres machines reliées
  sudo ruche doctor --rapport sante.txt  à joindre à une demande d'aide")]
    Doctor(DoctorArgs),
    /// Essaie le disque pour de vrai, au lieu de seulement l'examiner.
    Test {
        /// Ce qu'il faut essayer.
        #[command(subcommand)]
        action: TestAction,
    },
    /// Journal de Ruche, ou d'un service.
    ///
    /// Sans nom de service : ce que fait Ruche lui-même, classé par niveau et
    /// lisible même si le démon est arrêté (en root). Avec un nom : ce qu'écrit
    /// ce service, sur sa sortie standard et ses erreurs.
    #[command(after_help = "Exemples :
  ruche logs                                 ce que fait Ruche
  ruche logs -f --niveau detail              tout, en continu (Ctrl-C pour finir)
  ruche logs --niveau erreur                 seulement les erreurs
  ruche logs --depuis 2h                     ce qui s'est passé depuis 2 heures
  ruche logs --couleur toujours | less -R    page par page, en couleur
  ruche logs web -n maison/site              les 100 dernières lignes
  ruche logs web -n maison/site -f           suit le journal
  ruche logs web -n maison/site -p           l'instance d'avant : pourquoi s'est-elle arrêtée ?
  ruche logs web -n maison/site -l 5000 | grep erreur

Niveaux : `avertissement` montre aussi les erreurs, `info` (par défaut) montre
en plus ce que fait Ruche, `detail` chaque appel à l'API et chaque étape. Un
service écrit dans son propre format : son journal n'a pas de niveaux.

Sur un terminal, les messages identiques qui se suivent sont regroupés. Dans un
tube ou un fichier, chaque message garde sa ligne, sans couleur.")]
    Logs(LogsArgs),
    /// Relance un service : une instance neuve remplace l'actuelle.
    ///
    /// Sans volume, l'ancienne instance sert jusqu'à ce que la nouvelle soit
    /// prête. Avec un volume, elle s'arrête d'abord : le service est coupé le
    /// temps du démarrage.
    Restart {
        /// Service.
        #[arg(add = Noms::new(complete::services))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// Arrête un service ou suspend une tâche, sans rien effacer.
    ///
    /// Sa déclaration, ses volumes et ses secrets restent en place. Il reste
    /// arrêté jusqu'à `ruche start`, même après un `ruche apply`, un
    /// redémarrage de Ruche ou du serveur. Pendant ce temps, sa `porte`
    /// répond « 503 » aux visiteurs.
    #[command(after_help = "Exemples :
  ruche stop peertube -n perso/videotheque
  ruche start peertube -n perso/videotheque")]
    Stop {
        /// Service ou tâche.
        #[arg(add = Noms::new(complete::programmes))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// Relance un service ou reprend une tâche arrêtés par `ruche stop`.
    ///
    /// Il repart avec sa dernière déclaration, même modifiée pendant l'arrêt. Une
    /// tâche attend son prochain passage, sans rattraper les autres.
    Start {
        /// Service ou tâche.
        #[arg(add = Noms::new(complete::programmes))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// Montre ce qu'une équipe a reçu, et ce qu'elle a déjà promis.
    ///
    /// Le quota se fixe dans `[quota]` de l'objet `namespace` :
    /// `ruche explain namespace.quota`.
    #[command(after_help = "Exemples :
  ruche quota                      toutes les équipes que vous pouvez lire
  ruche quota boutique             une équipe et ses projets
  ruche quota boutique/site        un projet, et le total de son équipe")]
    Quota {
        /// Équipe ou projet.
        #[arg(add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Résultat en JSON.
        #[arg(long)]
        json: bool,
    },
    /// Montre les 5 dernières versions d'un service.
    Historique {
        /// Service.
        #[arg(add = Noms::new(complete::services))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// Remet la version précédente d'un service.
    ///
    /// C'est une nouvelle déclaration : elle passe les mêmes contrôles que
    /// `ruche apply`, et la version quittée reste dans l'historique. Les
    /// secrets et les objets `config` gardent leur valeur du moment.
    #[command(after_help = "Exemples :
  ruche revenir blog -n maison/site                la version d'avant
  ruche revenir blog -n maison/site --version 7    celle-là, vue dans `ruche historique`

Pensez à corriger aussi le fichier : le prochain `ruche apply` remet ce qu'il contient.")]
    Revenir {
        /// Service.
        #[arg(add = Noms::new(complete::services))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Numéro donné par `ruche historique`.
        #[arg(long)]
        version: Option<u64>,
        /// Le sort de son ensemble, s'il est dans un.
        #[arg(long)]
        prendre: bool,
    },
    /// Envoie des données (une sauvegarde) à un service.
    ///
    /// Elles arrivent sur l'entrée de la commande que le service déclare dans
    /// `[load]`, lancée dans son instance avec les droits de l'application. Un
    /// envoi interrompu tue la commande : il ne passe jamais pour complet.
    #[command(after_help = "Exemples :
  ruche load postgres -n maison/site -f sauvegarde.sql
  zcat sauvegarde.sql.gz | ruche load postgres -n maison/site

Dans le fichier du service (l'ajouter ne relance pas l'instance) :
  [load]
  command = [\"psql\", \"-U\", \"postgres\", \"-v\", \"ON_ERROR_STOP=1\"]

Le code de sortie est celui de la commande. L'audit garde la taille et
l'empreinte de l'envoi, jamais son contenu.")]
    Load {
        /// Service.
        #[arg(add = Noms::new(complete::services))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Fichier à envoyer ; sans lui, l'entrée standard.
        #[arg(short = 'f', long = "file", value_name = "FICHIER", value_hint = clap::ValueHint::FilePath)]
        file: Option<PathBuf>,
    },
    /// Journal d'audit.
    Audit {
        /// Action.
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Ouvre un terminal d'outils à côté d'une instance, sans y toucher.
    Debug(DebugCommand),
    /// Valeur d'un secret.
    Secret {
        /// Action.
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Corrige une image pour qu'un namespace `durci` l'accepte.
    ///
    /// Une couche s'ajoute au-dessus de l'image d'origine : utilisateur non
    /// root, setuid et droits trop ouverts retirés, volumes déclarés. La même
    /// commande sur un autre nœud redonne la même référence. L'image reste sur
    /// ce nœud et ne sert qu'à ce namespace. La référence obtenue est seule
    /// sur la sortie standard.
    #[command(after_help = "Exemple :
  ruche harden docker.io/library/nginx@sha256:… -t web -n maison/site --tmpfs /var/cache/nginx

puis, dans le fichier du service :
  [image]
  ref = \"local/web@sha256:…\"")]
    Harden {
        /// Image d'origine, avec son empreinte.
        image: String,
        /// Nom de l'image obtenue.
        #[arg(short = 't', long = "nom", value_name = "NOM")]
        name: String,
        /// Namespace qui s'en servira.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Numéro d'utilisateur ; sinon celui de l'image, ou 65532 à la place de root.
        #[arg(long, value_name = "UID")]
        user: Option<u32>,
        /// Dossier que l'application écrit et qui peut disparaître (répétable).
        #[arg(long, value_name = "CHEMIN")]
        tmpfs: Vec<String>,
        /// Secret connu et sans danger, comme `P10:/chemin/exact` (répétable).
        #[arg(long, value_name = "REGLE:CHEMIN")]
        exception: Vec<String>,
    },
    /// Contrôle d'une image avant de s'en servir.
    Image {
        /// Action.
        #[command(subcommand)]
        action: ImageAction,
    },
    /// Second facteur (application d'authentification), exigé pour tracer.
    Mfa {
        /// Action.
        #[command(subcommand)]
        action: MfaAction,
    },
    /// Dépôts Git suivis : dernier commit, ce qui est en service, ce qui bloque.
    #[command(after_help = "Exemples :
  ruche depot                     où en est chaque dépôt
  ruche depot accepter maison     montre le commit qui attend, puis l'accepte

Un commit signé par une clé déclarée passe seul. Pour déclarer un dépôt :
`ruche explain depot`.")]
    Depot {
        /// Action ; sans elle, montre les dépôts.
        #[command(subcommand)]
        action: Option<DepotAction>,
    },
    /// Par où cette machine s'administre à distance.
    #[command(after_help = "Exemples :
  ruche admin                              dit si l'accès de l'extérieur est ouvert
  ruche --sur dsm01 admin exterieur oui    l'ouvre, par le 443
  ruche --sur dsm01 admin exterieur non    le ferme, et coupe ce qui y passait")]
    Admin {
        /// Action ; sans elle, montre le réglage.
        #[command(subcommand)]
        action: Option<AdminAction>,
    },
    /// Écrit, installe ou met à jour l'autocomplétion de votre shell.
    #[command(after_help = "Pour l'activer, puis ouvrir un nouveau terminal :
  sudo ruche completion bash --installer      pour tous les comptes (ou zsh, fish)
  source <(ruche completion bash)             pour ce terminal, ou dans ~/.bashrc

Mise à jour : rien à faire. Les commandes et les options proposées sont celles
du programme installé, et `ruche update` remet aussi le script à jour. Pour ne
mettre à jour que lui, puis ouvrir un nouveau terminal :
  sudo ruche completion --mettre-a-jour       bash, et zsh ou fish si installés
Une copie faite ailleurs, par exemple dans votre dossier personnel, reste à
refaire à la main.

Les noms de services, d'objets et de namespaces viennent du démon : ils sont
proposés si votre compte a le droit de les lire. Après `sudo ruche`, en bash et
zsh, ils sont demandés avec sudo, s'il n'a pas de mot de passe à redemander.")]
    Completion {
        /// Shell.
        #[arg(required_unless_present = "mettre_a_jour")]
        shell: Option<Shell>,
        /// L'installe pour tous les comptes au lieu de l'afficher (root).
        #[arg(long)]
        installer: bool,
        /// Remet à jour les scripts déjà installés sur la machine (root).
        #[arg(long, conflicts_with_all = ["shell", "installer"])]
        mettre_a_jour: bool,
    },
    /// Liste les types d'objets et explique chaque champ de leurs fichiers.
    ///
    /// L'aide est dans ce programme : elle décrit la version installée, sans
    /// Internet et sans le démon. Un nom d'objet de Kubernetes mène à son
    /// équivalent.
    #[command(aliases = ["api-resources", "resources"], after_help = "Exemples :
  ruche explain                          les types d'objets
  ruche explain service                  un type et ses champs
  ruche explain service --tout           avec le détail de chaque section
  ruche explain service.probe            une section
  ruche explain service.probe.interval   un champ
  ruche explain porte --exemple > porte.toml
  ruche explain pod                      l'équivalent d'un mot de Kubernetes

Pour lister les objets qui existent : `ruche get service`.")]
    Explain {
        /// Type d'objet, ou champ précédé de son type.
        #[arg(value_name = "TYPE[.CHAMP]", add = Noms::new(complete::explained))]
        sujet: Option<String>,
        /// Déplie toutes les sections (ou `--recursive`).
        #[arg(long, alias = "recursive", requires = "sujet")]
        tout: bool,
        /// Écrit seulement un exemple, à mettre dans un fichier.
        #[arg(long, requires = "sujet", conflicts_with = "tout")]
        exemple: bool,
    },
    /// Affiche l'aide d'une commande.
    Help {
        /// Commande, par exemple `logs` ou `audit list`.
        #[arg(value_name = "COMMANDE")]
        commande: Vec<String>,
    },
    /// Montre les machines du cluster, en inscrit ou en retire.
    Node {
        /// Action ; sans elle, la liste des machines.
        #[command(subcommand)]
        action: Option<NodeAction>,
        /// Liste en JSON.
        #[arg(long)]
        json: bool,
    },
    /// Montre votre clé d'administration à distance, la crée, l'ouvre ou la ferme.
    #[command(after_help = "Exemples :
  ruche cle creer                              une fois, sur votre poste
  ruche cle                                    sa partie publique, à déclarer
  ruche --cle /media/usb/ruche.cle cle creer   clé de secours, à ranger ailleurs")]
    Cle {
        /// Action ; sans elle, affiche la partie publique.
        #[command(subcommand)]
        action: Option<CleAction>,
    },
    /// Retient les machines à administrer à distance, sans SSH.
    #[command(after_help = "Exemples :
  ruche cible add dsm01 ruche1.…     la carte vient de `ruche node carte`, sur dsm01
  ruche --sur dsm01 status
  ruche --sur dsm01 apply -f site.toml")]
    Cible {
        /// Action ; sans elle, la liste.
        #[command(subcommand)]
        action: Option<CibleAction>,
    },
    /// Relie cette machine à un cluster, avec la carte de celle qui l'a créé.
    ///
    /// Cette machine n'accepte alors plus que celle de la carte. Celle-ci doit
    /// aussi l'inscrire : `ruche node add`. L'ordre ne compte pas, et relancer
    /// la commande ne change rien.
    Join {
        /// Carte donnée par `ruche node carte` sur l'autre machine.
        #[arg(required_unless_present = "annuler")]
        carte: Option<String>,
        /// Où les autres joindront cette machine-ci, `hôte:port` (443 par
        /// défaut) ; répétable. Sans elle : noms des portes et adresses de la
        /// machine.
        #[arg(long, value_name = "HÔTE:PORT")]
        adresse: Vec<String>,
        /// Renonce à une arrivée encore en attente.
        #[arg(long, conflicts_with_all = ["carte", "adresse"])]
        annuler: bool,
    },
}

impl Commande {
    /// Vrai si la commande n'a de sens que sur cette machine.
    fn locale(&self) -> bool {
        matches!(
            self,
            Commande::Install(_)
                | Commande::Doctor(_)
                | Commande::Test { .. }
                | Commande::Uninstall(_)
                | Commande::Check { .. }
                | Commande::Init { data: Some(_), .. }
                | Commande::Server { .. }
                | Commande::Completion { .. }
                | Commande::Cle { .. }
                | Commande::Cible { .. }
                | Commande::Audit {
                    action: AuditAction::Verify { file: Some(_), .. }
                }
                // Un serveur entier remplacé, 2 parts contre toutes les copies :
                // le démon les refuse aussi à distance.
                | Commande::Restaurer { machine: true, .. }
                | Commande::Disque {
                    action: Some(DisqueAction::Rendre { .. } | DisqueAction::MettreDeCote { .. }),
                    ..
                }
                | Commande::Sauvegarde {
                    action: Some(SauvegardeAction::Cle { .. }),
                    ..
                }
        )
    }

    /// Vrai si la commande n'appelle aucun démon.
    fn seule(&self) -> bool {
        self.locale()
            || matches!(
                self,
                Commande::Help { .. }
                    | Commande::Explain { .. }
                    | Commande::Apply { dry_run: true, .. }
            )
    }
}

fn kinds() -> PossibleValuesParser {
    PossibleValuesParser::new(Kind::ALL.map(Kind::as_str))
}

fn levels() -> impl TypedValueParser<Value = Level> {
    PossibleValuesParser::new(Level::ALL.map(Level::as_str))
        .map(|s| Level::parse(&s).expect("valeur vérifiée"))
}

/// Durée écoulée : `30s`, `15m`, `2h` ou `7j`.
fn age(s: &str) -> Result<Duration, String> {
    let days = s
        .strip_suffix(['j', 'd'])
        .and_then(|n| n.parse::<u64>().ok());
    days.and_then(|n| n.checked_mul(86_400).map(Duration::from_secs))
        .or_else(|| ruche_config::parse_duration(s))
        .ok_or_else(|| "attendu `30m`, `2h` ou `7j`".into())
}

/// Essais de `ruche test`.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum TestAction {
    /// Le disque rend-il bien ce qu'on lui a confié ?
    ///
    /// Écrit puis relit 64 Mio, mesure le temps d'une confirmation, relit les
    /// images et le journal d'audit. Moins d'une minute, sans toucher à vos
    /// services. Refusé si `ruche doctor` voit déjà le disque en panne.
    /// Ne dit rien du contenu de vos bases : elles ont leurs propres outils.
    #[command(after_help = "Exemples :
  sudo ruche test disque             essai court
  sudo ruche test disque --complet   relit aussi tout le disque, en laissant passer les services")]
    Disque {
        /// Relit tout le disque de Ruche, pour trouver les secteurs morts. Peut durer des heures ; Ctrl-C l'arrête sans risque.
        #[arg(long)]
        complet: bool,
        /// Essaie même un disque en panne ou presque plein : il peut s'arrêter pour de bon.
        #[arg(long)]
        quand_meme: bool,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
        /// Dossier de données de Ruche.
        #[arg(long, default_value = "/var/lib/ruche", hide = true)]
        data: PathBuf,
    },
    /// Services, sites et sorties se joignent-ils ?
    ///
    /// Relie deux conteneurs d'essai, ouvre chaque site par son nom comme un
    /// visiteur, et joint les registres et Let's Encrypt, sans demander de
    /// certificat. Une dizaine de secondes, sans toucher à vos services.
    #[command(after_help = "Exemples :
  sudo ruche test reseau
  sudo ruche test reseau --cluster         vos sites, essayés aussi depuis les autres machines
  sudo ruche test reseau --json | jq .constats")]
    Reseau {
        /// Demande aux autres machines du cluster de joindre vos sites, comme un visiteur.
        #[arg(long)]
        cluster: bool,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Arguments de `ruche doctor`.
#[derive(Debug, Clone, clap::Args)]
pub struct DoctorArgs {
    /// Un seul thème.
    #[arg(value_name = "THÈME", value_parser = [
        "disque", "demon", "systeme", "reseau", "services", "certificats", "machines",
    ])]
    pub theme: Option<String>,
    /// Examine aussi les autres machines du cluster.
    #[arg(long)]
    pub cluster: bool,
    /// Montre aussi chaque contrôle réussi.
    #[arg(long)]
    pub detail: bool,
    /// Sortie JSON.
    #[arg(long)]
    pub json: bool,
    /// Écrit le résultat dans un fichier neuf, sans nom de domaine ni adresse IP.
    #[arg(long, value_name = "FICHIER", conflicts_with = "json", value_hint = clap::ValueHint::FilePath)]
    pub rapport: Option<PathBuf>,
    /// Dossier de données de Ruche.
    #[arg(long, default_value = "/var/lib/ruche", hide = true)]
    pub data: PathBuf,
}

/// Arguments de `ruche logs`.
#[derive(Debug, clap::Args)]
pub struct LogsArgs {
    /// Service ou tâche ; sans lui, le journal de Ruche.
    #[arg(requires = "namespace", add = Noms::new(complete::programmes))]
    pub service: Option<String>,
    /// Namespace du service.
    #[arg(short = 'n', long, requires = "service", add = Noms::new(complete::namespaces))]
    pub namespace: Option<String>,
    /// Journal de Ruche : ce niveau et les plus graves.
    #[arg(
        long,
        alias = "level",
        value_name = "NIVEAU",
        value_parser = levels(),
        conflicts_with = "service"
    )]
    pub niveau: Option<Level>,
    /// Continue à afficher les nouvelles lignes, même si l'instance est remplacée (ou `--follow`).
    #[arg(short = 'f', long, alias = "follow")]
    pub suivre: bool,
    /// Nombre de dernières lignes : 100 sans autre demande, 10000 au plus (ou `--tail`).
    #[arg(short = 'l', long, alias = "tail", value_name = "N")]
    pub lignes: Option<u32>,
    /// Journal de Ruche : seulement ce qui date d'au plus cette durée, par
    /// exemple `30m`, `2h` ou `7j` (ou `--since`).
    #[arg(
        long,
        alias = "since",
        value_name = "DURÉE",
        value_parser = age,
        conflicts_with = "service"
    )]
    pub depuis: Option<Duration>,
    /// Mise en forme et couleurs : `toujours` les garde dans un tube, par
    /// exemple vers `less -R` (ou `--color`). La variable `NO_COLOR` retire les couleurs.
    #[arg(
        long,
        alias = "color",
        value_name = "QUAND",
        value_enum,
        default_value_t = Couleur::Auto,
        hide_possible_values = false
    )]
    pub couleur: Couleur,
    /// Journal de la dernière instance retirée, par exemple après un arrêt
    /// brutal. Montré d'office si aucune instance n'est présente (ou `--previous`).
    #[arg(
        short = 'p',
        long,
        alias = "previous",
        conflicts_with = "suivre",
        requires = "service"
    )]
    pub precedente: bool,
    /// Une seule instance (toutes celles présentes sinon).
    #[arg(long, requires = "service", add = Noms::new(complete::instances))]
    pub instance: Option<String>,
    /// Dossier de données de Ruche, où lire son journal si le démon est arrêté.
    #[arg(long, default_value = "/var/lib/ruche")]
    pub data: PathBuf,
}

/// Actions sur l'audit.
#[derive(Debug, Subcommand)]
pub enum AuditAction {
    /// Vérifie la chaîne de hachage et la fin du journal (par le démon).
    Verify {
        /// Vérifie ce fichier sans le démon : une fin effacée n'est alors pas vue.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Vérifie le journal d'une autre machine du cluster, d'ici.
        #[arg(long, conflicts_with = "file", add = Noms::new(complete::nodes))]
        node: Option<ruche_core::Name>,
    },
    /// Affiche les dernières entrées de vos namespaces.
    List {
        /// Namespace, projets compris.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Service.
        #[arg(long, add = Noms::new(complete::services))]
        service: Option<String>,
        /// Action (`apply`, `delete`, `debug-tracer`…).
        #[arg(long)]
        action: Option<String>,
        /// Durée écoulée au plus, par exemple `24h`.
        #[arg(long)]
        depuis: Option<String>,
    },
}

/// Actions sur les secrets.
#[derive(Debug, Subcommand)]
pub enum SecretAction {
    /// Donne une valeur à un secret, lue sur l'entrée standard.
    Set {
        /// Secret.
        #[arg(add = Noms::new(complete::secrets))]
        nom: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// Renouvelle un secret généré par Ruche.
    #[command(group = clap::ArgGroup::new("cible").required(true).args(["nom", "service"]))]
    Rotate {
        /// Secret.
        #[arg(add = Noms::new(complete::secrets))]
        nom: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Liste les secrets de ce service à changer après un traçage, sans
        /// rien changer.
        #[arg(long, add = Noms::new(complete::services))]
        service: Option<String>,
    },
}

/// Actions de `ruche alerte`.
#[derive(Debug, Subcommand)]
pub enum AlerteAction {
    /// Règle l'adresse à prévenir, lue sans l'afficher ou sur l'entrée standard.
    Set {
        /// Forme des messages ; sans elle, devinée d'après l'adresse.
        #[arg(long, value_name = "FORME", value_parser = ["ntfy", "discord", "slack", "json"])]
        forme: Option<String>,
        /// Code à taire ; à répéter pour plusieurs.
        #[arg(long, value_name = "CODE")]
        sans: Vec<String>,
    },
    /// Envoie un message d'essai.
    Essai,
    /// Oublie l'adresse : plus aucun message.
    Retirer,
}

/// Actions sur les images.
#[derive(Debug, Subcommand)]
pub enum ImageAction {
    /// Compare une image au profil Ruche, règle par règle.
    ///
    /// Le nœud tire l'image et la lit, sans la lancer. Le code de sortie est 1
    /// si le niveau `durci` la refuserait.
    #[command(after_help = "Exemples :
  ruche image check docker.io/library/nginx@sha256:… -n maison/site
  ruche image check docker.io/library/nginx@sha256:… --json    pour un script")]
    Check {
        /// Image, avec son empreinte.
        image: String,
        /// Namespace : ses registres permis s'appliquent. Sans lui, tout
        /// registre convient, mais il faut être administrateur de la plateforme.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Écrit la liste des paquets de l'image (SBOM, au format CycloneDX).
    ///
    /// Un outil comme Trivy ou Grype y cherche les failles connues, sans
    /// relire l'image. Ce que Ruche n'a pas su lire est cité dans
    /// `metadata.properties`.
    #[command(after_help = "Exemple :
  ruche image sbom docker.io/library/nginx@sha256:… -n maison/site > nginx.cdx.json
  trivy sbom nginx.cdx.json")]
    Sbom {
        /// Image, avec son empreinte.
        image: String,
        /// Namespace, comme pour `check`.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
    },
    /// Donne l'empreinte d'une image à partir de son étiquette.
    ///
    /// Ruche n'accepte qu'une empreinte : une étiquette peut changer de contenu
    /// sans prévenir. L'image n'est pas téléchargée. Les deux lignes affichées se
    /// recopient dans le fichier du service.
    #[command(after_help = "Exemple :
  ruche image empreinte docker.io/library/nginx:1.29 -n maison/site")]
    Empreinte {
        /// Image, avec son étiquette.
        image: String,
        /// Namespace, comme pour `check`.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
    },
}

/// Actions sur les disques.
#[derive(Debug, Subcommand)]
pub enum DisqueAction {
    /// Mesure un disque tout de suite (administrateur).
    #[command(after_help = "Exemple :
  sudo ruche disque mesurer coffre")]
    Mesurer {
        /// Disque.
        #[arg(value_name = "NOM", add = Noms::new(complete::disques))]
        nom: ruche_core::Name,
    },
    /// Confirme le dossier d'un disque, avant sa première copie ou après son
    /// remplacement.
    ///
    /// Ruche refuse d'écrire dans un dossier où il ne retrouve pas ses copies,
    /// ou qui est sur le disque du système : le disque n'y est sans doute pas
    /// monté. Vérifiez-le (`findmnt <dossier>`), puis confirmez.
    ///
    /// Lancée sur la machine qui a le disque, elle l'ouvre aux autres machines du cluster,
    /// dans ce dossier et avec cette part (`part_max`). S'ils changent, confirmez encore.
    #[command(after_help = "Exemple :
  sudo ruche disque accepter coffre")]
    Accepter {
        /// Disque.
        #[arg(value_name = "NOM")]
        nom: ruche_core::Name,
    },
    /// Rend le dépôt qu'une autre machine a rempli ici, tel qu'il était à une date.
    ///
    /// Pour quand cette autre machine est perdue, ou piratée. Se lance sur celle qui a le
    /// disque, même si Ruche n'y tourne pas. Rien ne change dans le dépôt : tout ce qui
    /// était arrivé avant la date est recopié dans un autre dossier, même ce qui a été
    /// effacé depuis moins de 30 jours. Le contenu reste chiffré.
    #[command(after_help = "Exemples :
  sudo ruche disque rendre /mnt/disque2/machine-2-1 --vers /mnt/usb/perdu
  sudo ruche disque rendre /mnt/disque2/machine-2-1 --vers /mnt/usb/perdu --avant 2026-12-20

Ensuite, sur le serveur neuf : `sudo ruche restaurer --machine --depuis /mnt/usb/perdu`.")]
    Rendre {
        /// Dossier du dépôt : `machine-<numéro>-<n>`, dans le dossier du disque.
        #[arg(value_name = "DÉPÔT", value_hint = clap::ValueHint::DirPath)]
        depot: PathBuf,
        /// Dossier d'arrivée, à créer au besoin. Le dépôt y garde son nom.
        #[arg(long, value_name = "DOSSIER", value_hint = clap::ValueHint::DirPath)]
        vers: PathBuf,
        /// Rien de ce qui est arrivé après cette date, à l'heure d'ici.
        #[arg(long, value_name = "DATE", value_parser = rendu::lire_date)]
        avant: Option<u64>,
    },
    /// Met de côté le dépôt d'une autre machine, pour qu'elle reparte dans un neuf.
    ///
    /// Pour après un piratage : cette autre machine a pu rendre son dépôt inutilisable. Se
    /// lance sur celle qui a le disque. Rien n'est effacé : le dossier change de nom, et
    /// `ruche disque rendre` le lit toujours.
    #[command(after_help = "Exemple :
  sudo ruche disque mettre-de-cote /mnt/disque2/machine-2-1

Ensuite, ici et sur l'autre machine : `sudo ruche disque accepter <nom du disque>`.")]
    MettreDeCote {
        /// Dossiers des dépôts : `machine-<numéro>-<n>`, dans le dossier du disque.
        #[arg(value_name = "DÉPÔT", required = true, value_hint = clap::ValueHint::DirPath)]
        depots: Vec<PathBuf>,
    },
}

/// Actions sur les sauvegardes.
#[derive(Debug, Subcommand)]
pub enum SauvegardeAction {
    /// Copie maintenant un service, un projet, ou tout.
    ///
    /// Sans service ni projet, l'état de Ruche est copié aussi : objets, secrets,
    /// certificats, identité de la machine, images `local/…`.
    ///
    /// Rend la main à la fin. Couper la commande n'arrête pas la copie. Une
    /// copie où il manque quelque chose est écrite, mais la commande échoue et
    /// dit quoi.
    #[command(after_help = "Exemples :
  sudo ruche sauvegarde lancer                          l'état de Ruche et tous les services
  sudo ruche sauvegarde lancer -n maison/site           ceux d'un projet
  sudo ruche sauvegarde lancer base -n maison/site      un seul")]
    Lancer {
        /// Service.
        #[arg(requires = "namespace", add = Noms::new(complete::services))]
        service: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: Option<String>,
    },
    /// Accepte que la copie d'un service ait rétréci de plus de moitié, ou soit abîmée.
    ///
    /// Tant que ce n'est pas fait, ses vieilles copies ne sont plus effacées : la bonne
    /// est peut-être l'une d'elles. Montre d'abord de quoi il s'agit, et demande de
    /// taper « accepter ».
    #[command(after_help = "Exemples :
  sudo ruche sauvegarde accepter base -n maison/site
  sudo ruche sauvegarde accepter machine -n ruche     l'état de Ruche")]
    Accepter {
        /// Service.
        #[arg(add = Noms::new(complete::services))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
    /// Essaie la dernière copie d'un service, ou de tout un projet, à part.
    ///
    /// Une base (un `export` dans `[sauvegarde]`, et un `[load]`) est relancée sans réseau,
    /// sur des volumes neufs, avec l'export de la copie, puis exportée à nouveau et comparée.
    /// Pour un service copié par ses fichiers, une part en est relue et comparée.
    ///
    /// Le service et ses volumes ne sont pas touchés, et tout est effacé à la fin. Ruche le
    /// fait seul une fois par semaine : `ruche sauvegarde` montre le dernier. Une copie ou
    /// une restauration qui commence l'arrête.
    ///
    /// Sans service, tout le projet est relancé à part avec ses dernières copies : ses
    /// services se joignent par leurs noms, et chacun doit devenir prêt. Ils reçoivent leurs
    /// vrais secrets, mais rien ne sort : ni courriel, ni paiement, ni appel. Il faut la place
    /// et la mémoire d'un projet de plus. Ruche ne le fait pas seul.
    #[command(after_help = "Exemples :
  sudo ruche sauvegarde essayer base -n maison/site
  sudo ruche sauvegarde essayer -n maison/site          tout le projet
  sudo ruche sauvegarde essayer base -n maison/site --depuis usb")]
    Essayer {
        /// Service ; sans lui, tout le projet.
        #[arg(add = Noms::new(complete::services))]
        service: Option<String>,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Copie de ce disque ; sinon, celui essayé il y a le plus longtemps.
        #[arg(long, value_name = "DISQUE", requires = "service")]
        depuis: Option<ruche_core::Name>,
    },
    /// Montre les copies d'un service, relues sur chacun de ses disques.
    #[command(after_help = "Exemple :
  sudo ruche sauvegarde lister base -n maison/site

Le numéro sert à `ruche restaurer --copie`.")]
    Lister {
        /// Service.
        #[arg(add = Noms::new(complete::services))]
        service: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Sortie JSON.
        #[arg(long)]
        json: bool,
    },
    /// Affiche le mot de passe des copies, contre 2 parts de la clé maître.
    ///
    /// Le programme `restic` ouvre alors les copies sans Ruche. Ce mot de passe
    /// ouvre à lui seul toutes les copies de la machine : ne le gardez pas,
    /// 2 parts le redonnent. `ruche rekey` ne le change pas.
    #[command(after_help = "Exemples :
  sudo ruche sauvegarde cle                          les copies de cette machine
  sudo ruche sauvegarde cle --machine pc             celles d'une autre machine du cluster
  sudo ruche sauvegarde cle --depuis /mnt/usb/ruche  tout a brûlé sauf ce disque
  sudo ruche sauvegarde cle --renouveler             des parts ont été volées

Vers un fichier ou un tube, la sortie standard ne reçoit que le mot de passe. Voir docs/guide-sauvegarde.md.")]
    Cle {
        /// Dossier d'un dépôt : lit sa clé dans son fichier `ruche.cle`, sans
        /// démon ni installation.
        #[arg(long, value_name = "DOSSIER", value_hint = clap::ValueHint::DirPath)]
        depuis: Option<PathBuf>,
        /// Autre machine du cluster : son nom, ou son numéro si elle en est sortie.
        #[arg(long, value_name = "NOM", conflicts_with = "depuis")]
        machine: Option<ruche_core::Name>,
        /// Crée une clé neuve : la prochaine copie repart dans un dépôt neuf,
        /// l'ancien reste lisible avec les parts de sa dernière copie.
        #[arg(long, conflicts_with_all = ["depuis", "machine"])]
        renouveler: bool,
    },
}

/// Actions sur le second facteur.
#[derive(Debug, Subcommand)]
pub enum MfaAction {
    /// Crée une invitation à usage unique, valable 24 h (administrateur).
    Inviter {
        /// Personne.
        #[arg(add = Noms::new(complete::people))]
        personne: String,
    },
    /// Enregistre votre application, avec le code d'invitation reçu.
    Enroler,
    /// Donne un code à une machine distante, par exemple avant un script.
    ///
    /// Il permet de modifier pendant 8 heures avec la même clé. Sans cette
    /// commande, le code est demandé quand il manque.
    Code,
    /// Oublie le second facteur d'une personne (administrateur).
    Reinitialiser {
        /// Personne.
        #[arg(add = Noms::new(complete::people))]
        personne: String,
    },
}

/// Actions sur les volumes.
#[derive(Debug, Subcommand)]
pub enum VolumeAction {
    /// Efface les données d'un volume laissé par un service, sans retour.
    ///
    /// Refusé tant qu'un service le déclare, même arrêté.
    Delete {
        /// Service et volume, `service/volume`.
        #[arg(value_name = "SERVICE/VOLUME", add = Noms::new(complete::volumes))]
        volume: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
        /// Machine, si le volume est resté sur plusieurs.
        #[arg(long)]
        machine: Option<String>,
        /// N'attend pas de confirmation.
        #[arg(long)]
        oui: bool,
    },
}

/// Actions sur les tâches planifiées.
#[derive(Debug, Subcommand)]
pub enum TacheAction {
    /// Lance une tâche tout de suite, sans changer son horaire.
    Lancer {
        /// Tâche.
        #[arg(add = Noms::new(complete::taches))]
        nom: String,
        /// Namespace.
        #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
        namespace: String,
    },
}

/// Actions sur les nœuds.
#[derive(Debug, Subcommand)]
pub enum NodeAction {
    /// Affiche la carte de cette machine, à donner aux autres.
    ///
    /// Elle ne contient aucun secret : clé publique et adresses. La voler ne
    /// sert à rien ; copiez-la quand même par SSH ou un dépôt relu, pour
    /// que personne ne la remplace.
    Carte {
        /// Où joindre cette machine, `hôte:port` (443 par défaut) ;
        /// répétable, et retenu.
        #[arg(long, value_name = "HÔTE:PORT")]
        adresse: Vec<String>,
    },
    /// Inscrit une machine par sa carte. La relancer ne change rien.
    Add {
        /// Son nom dans le cluster.
        nom: String,
        /// Sa carte, donnée par `ruche node carte` ou `ruche join`.
        carte: String,
        /// Elle vote et garde ses services, mais ne peut ni ouvrir les autres
        /// secrets ni donner d'ordres (serveur loué).
        #[arg(long)]
        temoin: bool,
        /// Remplace la machine de ce nom si sa clé a changé.
        #[arg(long)]
        remplacer: bool,
    },
    /// Inscrit les machines d'un fichier, par exemple tenu dans un dépôt git.
    ///
    /// Tout passe, ou rien ne change. Le relancer ne change rien.
    Apply {
        /// Fichier : une table `[machines.<nom>]` par machine, avec `carte`,
        /// `temoin = true` pour un témoin, `entree = false` pour une machine
        /// cachée d'Internet.
        #[arg(short, long, value_name = "FICHIER")]
        file: PathBuf,
        /// Retire les machines absentes du fichier, et remplace celles dont la
        /// clé a changé. Sans elle, elles sont seulement signalées.
        #[arg(long)]
        retirer: bool,
    },
    /// Retire une machine du cluster. Ses services et ses données restent
    /// sur elle. Nommer la machine où l'on est l'en fait sortir.
    Evict {
        /// Machine.
        #[arg(add = Noms::new(complete::nodes))]
        nom: String,
    },
    /// Choisit le maître, puis qui prend la suite s'il est perdu.
    ///
    /// Le changement est immédiat. Un témoin ne peut pas être le premier.
    Ordre {
        /// Toutes les machines, maître d'abord.
        #[arg(required = true, add = Noms::new(complete::nodes))]
        noms: Vec<String>,
    },
    /// Refait le cluster à partir de cette seule machine, si les autres sont
    /// perdues pour de bon.
    ///
    /// Montre d'abord ce qui sera perdu, puis demande le nom de la machine et 2
    /// parts de la clé maître.
    Sauver,
    /// Montre dans quel ordre mettre à jour les machines, sans rien lancer.
    ///
    /// Avec le binaire de la nouvelle version, avant de l'installer :
    /// `./ruche-x86_64 node plan`.
    Plan {
        /// Version voulue ; sinon, celle de ce programme.
        version: Option<String>,
    },
    /// Change ce qu'une machine a le droit de faire.
    Role {
        /// Machine.
        #[arg(add = Noms::new(complete::nodes))]
        nom: String,
        /// `confiance` : ouvre les secrets et donne des ordres ; `temoin` :
        /// vote et garde une copie chiffrée, rien d'autre.
        #[arg(value_parser = ["confiance", "temoin"])]
        role: String,
    },
    /// Laisse Ruche placer des services sur une machine, ou non.
    ///
    /// Ruche choisit la machine des services sans volume qui n'en nomment pas,
    /// et y démarre une copie de secours quand une autre ne répond plus. `non`
    /// convient à une machine souvent éteinte.
    Auto {
        /// Machine.
        #[arg(add = Noms::new(complete::nodes))]
        nom: String,
        /// `oui` ou `non`.
        #[arg(value_parser = ["oui", "non"])]
        auto: String,
    },
    /// Expose une machine sur Internet, ou la cache.
    ///
    /// Une machine exposée reçoit les visiteurs de tous les sites du cluster,
    /// et les passe encore chiffrés à celle qui a le site. Une machine cachée
    /// ne sert que son réseau privé et les autres machines.
    Entree {
        /// Machine.
        #[arg(add = Noms::new(complete::nodes))]
        nom: String,
        /// `oui` : exposée ; `non` : cachée.
        #[arg(value_parser = ["oui", "non"])]
        exposee: String,
        /// Adresse d'un répartiteur de charge devant elle ; répétable. Il doit
        /// laisser passer le TCP sans le déchiffrer, avec le protocole PROXY
        /// version 2.
        #[arg(long, value_name = "ADRESSE IP")]
        repartiteur: Vec<IpAddr>,
    },
    /// Fait passer les liens entre machines par un port réservé.
    ///
    /// Le 443, partagé avec les sites, reste en secours.
    Port {
        /// Machine qui reçoit les autres sur ce port.
        #[arg(add = Noms::new(complete::nodes))]
        nom: String,
        /// Port, par exemple 30001 ; 443 pour n'avoir plus de port réservé.
        port: u16,
    },
}

/// Exécute une commande qui ne demande pas le démon local en processus.
/// Renvoie `None` pour les commandes gérées par le binaire lui-même.
pub async fn run_client(cli: &Cli) -> Option<ExitCode> {
    let api = match &cli.sur {
        Some(nom) if !cli.command.seule() => {
            if matches!(cli.command, Commande::Unlock | Commande::Rekey)
                && let Err(e) = cible::garder_les_parts(nom, cli.cle.as_deref()).await
            {
                return Some(e.dire());
            }
            match cible::client(nom, cli.cle.as_deref(), false).await {
                Ok(api) => api,
                Err(e) => return Some(e.dire()),
            }
        }
        _ => ApiClient::new(&cli.socket),
    };
    Some(match &cli.command {
        Commande::Install(_)
        | Commande::Uninstall(_)
        | Commande::Check { .. }
        | Commande::Doctor(_)
        | Commande::Test { .. }
        | Commande::Server { .. }
        | Commande::Sauvegarde {
            action: Some(SauvegardeAction::Cle {
                depuis: Some(_), ..
            }),
            ..
        }
        | Commande::Disque {
            action: Some(DisqueAction::Rendre { .. } | DisqueAction::MettreDeCote { .. }),
            ..
        }
        | Commande::Restaurer { machine: true, .. } => return None,
        Commande::Init { .. } | Commande::Update(_) if cli.sur.is_none() => return None,
        Commande::Update(a) => maj::run(&api, cli.sur.as_deref().unwrap_or_default(), a).await,
        Commande::Init { personne, .. } => {
            let nom = cli.sur.as_deref().unwrap_or_default();
            master::init(&api, nom, personne.as_deref()).await
        }
        Commande::Sauvegarde { action: None, json } => sauvegarde::table(&api, *json).await,
        Commande::Sauvegarde {
            action:
                Some(SauvegardeAction::Lister {
                    service,
                    namespace,
                    json,
                }),
            ..
        } => sauvegarde::lister(&api, service, namespace, *json).await,
        Commande::Restaurer {
            service,
            namespace,
            copie,
            depuis,
            annuler,
            renoncer,
            avant,
            ..
        } => {
            let depuis = depuis.as_deref().map(str::parse::<ruche_core::Name>);
            let depuis = match depuis.transpose() {
                Ok(d) => d,
                Err(e) => return Some(fail(format!("--depuis : {e}"))),
            };
            let d = restaurer::Demande {
                service: service.as_deref().unwrap_or_default(),
                namespace: namespace.as_deref().unwrap_or_default(),
                copie: copie.as_deref(),
                depuis: depuis.as_ref(),
                annuler: *annuler,
                renoncer: *renoncer,
                avant: *avant,
            };
            restaurer::run(&api, &d).await
        }
        Commande::Sauvegarde {
            action: Some(SauvegardeAction::Lancer { service, namespace }),
            ..
        } => sauvegarde::lancer(&api, service.as_deref(), namespace.as_deref()).await,
        Commande::Sauvegarde {
            action: Some(SauvegardeAction::Accepter { service, namespace }),
            ..
        } => sauvegarde::accepter_petite(&api, service, namespace).await,
        Commande::Sauvegarde {
            action:
                Some(SauvegardeAction::Essayer {
                    service,
                    namespace,
                    depuis,
                }),
            ..
        } => match service {
            Some(s) => sauvegarde::essayer(&api, s, namespace, depuis.as_ref()).await,
            None => sauvegarde::essayer_projet(&api, namespace).await,
        },
        Commande::Disque { action: None, json } => disque::liste(&api, *json).await,
        Commande::Disque {
            action: Some(DisqueAction::Mesurer { nom }),
            json,
        } => disque::mesurer(&api, nom, *json).await,
        Commande::Disque {
            action: Some(DisqueAction::Accepter { nom }),
            ..
        } => sauvegarde::accepter(&api, nom).await,
        Commande::Sauvegarde {
            action: Some(SauvegardeAction::Cle {
                renouveler: true, ..
            }),
            ..
        } => sauvegarde::renouveler(&api).await,
        Commande::Sauvegarde {
            action: Some(SauvegardeAction::Cle { machine, .. }),
            ..
        } => sauvegarde::cle(&api, machine.as_ref()).await,
        Commande::Cle { action } => cle::run(cli.cle.as_deref(), action.as_ref()).await,
        Commande::Cible { action } => cible::run(cli.cle.as_deref(), action.as_ref()).await,
        Commande::Unlock => master::unlock(&api).await,
        Commande::Rekey => master::rekey(&api).await,
        Commande::Join { annuler: true, .. } => noeud::cancel(&api).await,
        Commande::Join { carte, adresse, .. } => {
            noeud::join(&api, carte.as_deref().unwrap_or_default(), adresse).await
        }
        Commande::Node {
            action: Some(NodeAction::Evict { nom }),
            ..
        } => noeud::evict(&api, nom).await,
        Commande::Node {
            action: Some(NodeAction::Ordre { noms }),
            ..
        } => noeud::order(&api, noms).await,
        Commande::Node {
            action: Some(NodeAction::Sauver),
            ..
        } => noeud::rescue(&api).await,
        Commande::Node {
            action: Some(NodeAction::Plan { version }),
            ..
        } => plan::afficher(&api, version.as_deref()).await,
        Commande::Node {
            action: Some(NodeAction::Role { nom, role }),
            ..
        } => noeud::role(&api, nom, role == "temoin").await,
        Commande::Node {
            action: Some(NodeAction::Auto { nom, auto }),
            ..
        } => noeud::auto(&api, nom, auto == "oui").await,
        Commande::Node {
            action:
                Some(NodeAction::Entree {
                    nom,
                    exposee,
                    repartiteur,
                }),
            ..
        } => noeud::entrance(&api, nom, exposee == "oui", repartiteur).await,
        Commande::Node {
            action: Some(NodeAction::Port { nom, port }),
            ..
        } => noeud::port(&api, nom, *port).await,
        Commande::Node {
            action: Some(NodeAction::Carte { adresse }),
            ..
        } => noeud::card(&api, adresse).await,
        Commande::Node {
            action:
                Some(NodeAction::Add {
                    nom,
                    carte,
                    temoin,
                    remplacer,
                }),
            ..
        } => noeud::add(&api, nom, carte, *temoin, *remplacer).await,
        Commande::Node {
            action: Some(NodeAction::Apply { file, retirer }),
            ..
        } => noeud::apply(&api, file, *retirer).await,
        Commande::Node { action: None, json } => noeud::list(&api, *json).await,
        Commande::Logs(a) => logs::run(&api, a).await,
        Commande::Restart { service, namespace } => status::restart(&api, service, namespace).await,
        Commande::Stop { service, namespace } => status::stop(&api, service, namespace).await,
        Commande::Start { service, namespace } => status::start(&api, service, namespace).await,
        Commande::Quota { namespace, json } => quota::run(&api, namespace.as_deref(), *json).await,
        Commande::Historique { service, namespace } => {
            historique::list(&api, service, namespace).await
        }
        Commande::Revenir {
            service,
            namespace,
            version,
            prendre,
        } => historique::back(&api, service, namespace, *version, *prendre).await,
        Commande::Load {
            service,
            namespace,
            file,
        } => load::run(&api, service, namespace, file.as_deref()).await,
        Commande::Completion {
            shell: Some(shell),
            installer,
            ..
        } => complete::script(*shell, *installer),
        Commande::Completion { shell: None, .. } => complete::update(),
        Commande::Explain {
            sujet,
            tout,
            exemple,
        } => explain::run(sujet.as_deref(), *tout, *exemple),
        Commande::Help { commande } => aide::print(commande),
        Commande::Apply {
            file,
            dry_run,
            ensemble: Some(nom),
            retirer,
            prendre,
        } => {
            let options = json!({ "essai": dry_run, "retirer": retirer, "prendre": prendre });
            ensemble::apply(&api, file, nom, options).await
        }
        Commande::Apply {
            file,
            dry_run,
            prendre,
            ..
        } => apply(&api, file, *dry_run, *prendre).await,
        Commande::Get {
            kind,
            name,
            namespace,
            json,
        } => status::get(&api, kind, name.as_deref(), namespace.as_deref(), *json).await,
        Commande::Delete {
            kind,
            name,
            namespace,
        } => delete(&api, kind, name, namespace).await,
        Commande::Status { namespace, json } => {
            status::status(&api, namespace.as_deref(), *json).await
        }
        Commande::Alerte { action, json } => alerte::run(&api, action.as_ref(), *json).await,
        Commande::Monitor {
            service,
            namespace,
            une_fois,
            json,
        } => {
            monitor::run(
                &api,
                service.as_deref(),
                namespace.as_deref(),
                *une_fois,
                *json,
            )
            .await
        }
        Commande::Tache {
            action: Some(TacheAction::Lancer { nom, namespace }),
            ..
        } => tache::launch(&api, nom, namespace).await,
        Commande::Tache {
            action: None,
            nom,
            namespace,
            json,
        } => tache::show(&api, nom.as_deref(), namespace.as_deref(), *json).await,
        Commande::Volume {
            action:
                Some(VolumeAction::Delete {
                    volume,
                    namespace,
                    machine,
                    oui,
                }),
            ..
        } => volume::delete(&api, volume, namespace, machine.as_deref(), *oui).await,
        Commande::Volume {
            action: None,
            namespace,
            json,
        } => volume::show(&api, namespace.as_deref(), *json).await,
        Commande::Debug(a) => debug::run(&api, a).await,
        Commande::Secret { action } => secret::run(&api, action).await,
        Commande::Harden {
            image,
            name,
            namespace,
            user,
            tmpfs,
            exception,
        } => {
            let body = serde_json::json!({
                "image": image, "name": name, "namespace": namespace,
                "user": user, "tmpfs": tmpfs, "exceptions": exception,
            });
            image::harden(&api, body).await
        }
        Commande::Image { action } => image::run(&api, action).await,
        Commande::Mfa { action } => mfa::run(&api, action).await,
        Commande::Depot { action } => depot::run(&api, action.as_ref()).await,
        Commande::Admin { action } => admin::run(&api, action.as_ref()).await,
        Commande::Audit {
            action: AuditAction::Verify { file: Some(f), .. },
        } => audit_verify_file(f),
        Commande::Audit {
            action: AuditAction::Verify { file: None, node },
        } => audit_verify(&api, node.as_ref()).await,
        Commande::Audit {
            action:
                AuditAction::List {
                    namespace,
                    service,
                    action,
                    depuis,
                },
        } => {
            let q = [
                ("namespace", namespace),
                ("service", service),
                ("action", action),
                ("depuis", depuis),
            ];
            audit_list(&api, &q).await
        }
    })
}

fn files(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    if path.is_dir() {
        let mut out = Vec::new();
        for e in std::fs::read_dir(path)? {
            let p = e?.path();
            if p.is_dir() {
                out.extend(files(&p)?);
            } else if p.extension().is_some_and(|x| x == "toml") {
                out.push(p);
            }
        }
        out.sort();
        Ok(out)
    } else {
        Ok(vec![path.to_owned()])
    }
}

fn print_diags(list: Option<&Value>) {
    for d in list.and_then(Value::as_array).into_iter().flatten() {
        if let Some(r) = d["rendu"].as_str() {
            // Peut citer un nom de fichier choisi par l'auteur d'une image.
            let lines: Vec<String> = r.lines().map(debug::printable).collect();
            eprintln!("{}", lines.join("\n"));
        }
    }
}

/// Attend `f`, et dit pourquoi si c'est long : le nœud tire et lit l'image.
pub(crate) async fn patient<T>(f: impl Future<Output = T>) -> T {
    let mut f = std::pin::pin!(f);
    tokio::select! {
        r = &mut f => return r,
        () = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
    }
    eprintln!("… Ruche lit l'image, cela peut prendre quelques minutes");
    f.await
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("erreur : {e}");
    ExitCode::FAILURE
}

/// Objets d'un fichier ou d'un dossier, avec ce que `depuis` y prend ailleurs.
/// Faux si l'un d'eux n'a pas pu être lu : l'erreur est affichée.
fn objects(path: &Path) -> Result<(Vec<(PathBuf, String)>, bool), ExitCode> {
    let list = files(path).map_err(|e| fail(format!("{} : {e}", path.display())))?;
    let mut ok = true;
    let (mut ready, mut used) = (Vec::new(), std::collections::BTreeSet::new());
    for f in list {
        let source = match std::fs::read_to_string(&f) {
            Ok(s) => s,
            Err(e) => {
                ok = false;
                eprintln!("erreur : {} : {e}", f.display());
                continue;
            }
        };
        let source = match ruche_config::inline_files(&f, &source) {
            Ok((s, files)) => {
                used.extend(files);
                s
            }
            Err(diags) => {
                ok = false;
                let map = SourceMap::new(&f, &source);
                for d in &diags {
                    eprintln!("{}", d.render(&map));
                }
                continue;
            }
        };
        ready.push((f, source));
    }
    // Un réglage pris par `depuis` peut finir par `.toml` : ce n'est pas un objet.
    ready.retain(|(f, _)| !f.canonicalize().is_ok_and(|f| used.contains(&f)));
    Ok((ready, ok))
}

/// Objet refusé par Ruche : diagnostics, ou code, erreur et aide.
fn print_refusal(name: &str, body: &[u8]) {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if v.get("diagnostics").is_some() {
        print_diags(v.get("diagnostics"));
        return;
    }
    let quoi = match v["code"].as_str() {
        Some(c) => format!("error[{c}]"),
        None => "erreur ".into(),
    };
    let dit = debug::printable(v["erreur"].as_str().unwrap_or("refusé"));
    eprintln!("{quoi}: {name} : {dit}");
    if let Some(h) = v["aide"].as_str() {
        eprintln!("   = aide : {}", debug::printable(h));
    }
}

async fn apply(api: &ApiClient, path: &Path, dry_run: bool, prendre: bool) -> ExitCode {
    let (ready, mut ok) = match objects(path) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let url = match prendre {
        true => "/v1/apply?prendre=1",
        false => "/v1/apply",
    };
    for (f, source) in ready {
        if dry_run {
            let map = SourceMap::new(&f, &source);
            match ruche_config::load(&f, &source) {
                Ok(l) => {
                    for w in &l.warnings {
                        eprintln!("{}", w.render(&map));
                    }
                    println!("✓ {} valide", l.object.key());
                }
                Err(diags) => {
                    ok = false;
                    for d in diags.iter().filter(|d| d.severity == Severity::Error) {
                        eprintln!("{}", d.render(&map));
                    }
                }
            }
            continue;
        }
        let name = f.display().to_string();
        let headers = [("x-ruche-file", name.as_str())];
        let sent = api.request("POST", url, Some(source.into_bytes()), &headers);
        match patient(sent).await {
            Ok((200, body)) => {
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                print_diags(v.get("avertissements"));
                println!(
                    "✓ {} (révision {})",
                    v["key"].as_str().unwrap_or("?"),
                    v["revision"]
                );
            }
            Ok((_, body)) => {
                ok = false;
                print_refusal(&name, &body);
            }
            Err(e) => return fail(e),
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn error_text(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    debug::printable(v["erreur"].as_str().unwrap_or("refusé"))
}

async fn delete(api: &ApiClient, kind: &str, name: &str, ns: &str) -> ExitCode {
    match api
        .request(
            "DELETE",
            &format!("/v1/objects/{kind}/{ns}/{name}"),
            None,
            &[],
        )
        .await
    {
        Ok((200, body)) => {
            println!("✓ {kind}/{ns}/{name} supprimé");
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            volume::restent(ns, name, &v["volumes"]);
            ExitCode::SUCCESS
        }
        Ok((_, body)) => mfa::refused(&serde_json::from_slice(&body).unwrap_or(Value::Null)),
        Err(e) => fail(e),
    }
}

async fn audit_list(api: &ApiClient, filters: &[(&str, &Option<String>)]) -> ExitCode {
    let q: Vec<String> = filters
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={v}")))
        .collect();
    let path = format!("/v1/audit?{}", q.join("&"));
    match api.request("GET", &path, None, &[]).await {
        Ok((200, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            println!(
                "{:<19}  {:<16} {:<16} {:<7} CIBLE",
                "DATE (UTC)", "QUI", "ACTION", "RÉSULTAT"
            );
            for e in v["entrees"].as_array().into_iter().flatten() {
                let t = |k: &str| e[k].as_str().unwrap_or("").to_owned();
                let details = e
                    .get("details")
                    .map(|d| format!("  {d}"))
                    .unwrap_or_default();
                println!(
                    "{}  {:<16} {:<16} {:<8} {}{details}",
                    utc(e["at_ms"].as_u64().unwrap_or(0)),
                    t("actor"),
                    t("action"),
                    t("outcome"),
                    t("target"),
                );
            }
            if v["tronque"].as_bool() == Some(true) {
                eprintln!("(1000 dernières entrées ; réduisez avec --depuis, -n ou --service)");
            }
            ExitCode::SUCCESS
        }
        Ok((_, body)) => fail(error_text(&body)),
        Err(e) => fail(e),
    }
}

async fn audit_verify(api: &ApiClient, node: Option<&ruche_core::Name>) -> ExitCode {
    let (chemin, de) = match node {
        Some(n) => (format!("/v1/audit/verify?noeud={n}"), format!(" de {n}")),
        None => ("/v1/audit/verify".to_owned(), String::new()),
    };
    match api.request("GET", &chemin, None, &[]).await {
        Ok((200, body)) => {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let n = v["entrees"].as_u64().unwrap_or(0);
            println!("✓ journal d'audit{de} intact : {}", entries(n));
            if let (Some(g), Some(m)) = (v.get("garantie"), node) {
                match g.as_u64() {
                    Some(g) if g < n => println!(
                        "  le cluster en répond jusqu'à la n° {g} ; pour la suite, {m} est seule à la connaître"
                    ),
                    Some(_) => {}
                    None => println!(
                        "⚠ le cluster ne connaît encore aucune entrée de {m} : une fin effacée ne se verrait pas"
                    ),
                }
            }
            if v["ruptures"].as_u64().unwrap_or(0) > 0 {
                println!(
                    "⚠ un journal précédent était altéré : voir `ruche audit list --action audit-rompu`"
                );
            }
            ExitCode::SUCCESS
        }
        Ok((_, body)) => mfa::refused(&serde_json::from_slice(&body).unwrap_or(Value::Null)),
        Err(e) => fail(e),
    }
}

fn entries(n: u64) -> String {
    format!("{n} {}", if n > 1 { "entrées" } else { "entrée" })
}

fn audit_verify_file(file: &Path) -> ExitCode {
    match ruche_audit::verify(file, None) {
        Ok(r) => {
            println!("✓ chaîne intacte : {}", entries(r.entries));
            println!(
                "  sans le démon, la fin du journal n'est pas garantie : lancez `ruche audit verify`"
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}
