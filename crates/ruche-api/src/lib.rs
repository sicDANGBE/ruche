//! API de Ruche : HTTP/1.1 + JSON sur socket Unix, chemins versionnés `/v1/…`.
//!
//! L'appelant est identifié par `SO_PEERCRED` (uid, gid). Toute écriture,
//! suppression ou refus est inscrit au journal d'audit.
#![forbid(unsafe_code)]

mod audit;
mod client;
mod debug;
mod mfa;
mod server;

pub use audit::{FileTrail, Trail, TrailError};
pub use client::{ApiClient, ClientError};
pub use debug::{Debugger, NoDebugger, Running, TraceKeys};
pub use mfa::{Clock, Mfa, MfaRefusal};
pub use server::{ApiContext, Locked, Resolver, Sealer, Validator, serve};
