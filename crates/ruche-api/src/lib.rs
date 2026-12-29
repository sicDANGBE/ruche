//! API de Ruche : HTTP/1.1 + JSON sur socket Unix, chemins versionnés `/v1/…`.
//!
//! L'appelant est identifié par `SO_PEERCRED` (uid, gid). Toute écriture,
//! suppression ou refus est inscrit au journal d'audit.
#![forbid(unsafe_code)]

mod acces;
mod alerte;
mod audit;
mod choix;
mod client;
mod debug;
mod depot;
mod disque;
mod ensemble;
mod historique;
mod images;
mod inspect;
mod journal;
mod load;
mod mesures;
mod mfa;
mod noeud;
mod passage;
mod placer;
mod premier;
mod quota;
mod rekey;
mod restaurer;
mod sauvegarde;
mod secret;
mod server;
mod serveur;
mod services;
mod session;
mod volume;

pub use acces::{Acces, serve_remote};
pub use alerte::{AlerteReglage, AlerteVue, Alertes};
pub use audit::{FileTrail, Kept, Trail, TrailError, Verifie, scope};
pub use choix::{Offre, choisir, interdite};
pub use client::{ApiClient, Brute, ClientError, Distant, SessionStream, Tuyau};
pub use debug::{Debugger, NoDebugger, Running, TraceKeys};
pub use depot::{LecteurGit, Suiveur};
pub use disque::{Disques, SansDisques};
pub use images::{Admitted, Harden, Hardened, Images, NoImages};
pub use inspect::SignalError;
pub use mesures::{Historique, MesureInstance, MesureMachine, MesureService, TROU};
pub use mfa::{Clock, Mfa, MfaRefusal, inviter_premier};
pub use noeud::{
    Arrivee, Bilan, CaaVu, CarteVue, Conflit, DemandeSante, EtatMachine, EtatRecu, Exclusion,
    Exposition, Inscription, Inscriptions, NoeudError, NoeudVu, Noeuds, Publiee, Rattachee,
    SansNoeuds, SanteRecue, Sauvegarde, Sauvetage, SiteAttendu, Version,
};
pub use placer::{machine, nom_partage};
pub use premier::{Neuve, servir_neuve};
pub use rekey::RekeyError;
pub use sauvegarde::{
    CleCopieError, MotDePasse, Porteur, Restauration, SansSauvegardes, Sauvegardes, sans_copie,
};
pub use server::{
    ApiContext, CopyPassword, EtatReprise, Locked, Refusals, Resolver, Sealer, Validator, serve,
};
pub use services::{
    Certificat, Journal, Lignes, LogFile, NoOperator, Operator, ServiceView, journal,
};
pub use session::{Live, Net, OpenError, SESSION_MEMORY, SessionSpec, Sessions, Tools};
pub use volume::{declare as volume_declare, inconnu as effacement_inconnu};
