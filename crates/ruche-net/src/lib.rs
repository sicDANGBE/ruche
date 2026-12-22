//! Réseau de Ruche : un pont par projet, adresses, pare-feu nf_tables
//! (encodeur netlink maison, sans libnftnl) et plage de ports du cluster.
#![deny(unsafe_code)]

pub mod capture;
mod error;
mod ipam;
pub mod link;
pub mod netlink;
pub mod nft;
mod ports;

pub use error::NetError;
pub use ipam::{Ipam, ProjectNet};
pub use ports::{PortRange, reserved_ports_sysctl};
