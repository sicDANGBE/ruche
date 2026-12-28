//! Ordres signés. Raft suppose ses membres honnêtes ; un témoin loué peut ne
//! pas l'être. Chaque écriture porte donc la signature de la machine de
//! confiance qui l'a acceptée, vérifiée par chaque machine avant d'appliquer.

use ruche_lien::{Identite, Role};
use serde::{Deserialize, Serialize};

use crate::registre::Registre;
use crate::store::{Applied, Command, Store};

/// Blob présent dès que seuls les ordres signés comptent. Le registre seul ne
/// suffit pas : la version 0.3.0 l'écrivait sans rien signer.
const ACTIF: &str = "cluster/signe";
/// Dernier ordre appliqué de chaque machine.
pub(crate) const SUITE: &str = "cluster/suite/";

/// Raison de ne pas appliquer un ordre.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Refus {
    /// Ordre sans signature.
    #[error("ordre non signé")]
    NonSigne,
    /// Signataire absent du registre, ou témoin.
    #[error("ordre d'une machine qui n'a pas à en donner")]
    Signataire,
    /// La signature ne correspond pas.
    #[error("signature fausse")]
    Signature,
    /// Numéro déjà passé.
    #[error("ordre déjà passé")]
    Suite,
}

/// Dernier ordre d'une machine, et son résultat : le même ordre envoyé deux
/// fois ne s'applique qu'une fois et rend la même réponse.
#[derive(Debug, Serialize, Deserialize)]
struct Dernier {
    suite: u64,
    sig: Vec<u8>,
    resultat: Applied,
}

fn message(r: &Registre, par: u64, suite: u64, corps: &[u8]) -> Vec<u8> {
    let mut m = b"ruche-cmd-1".to_vec();
    // Le même ordre ne vaut pas dans un autre cluster de la même machine.
    if let Some(f) = r.numero(r.fondateur) {
        m.extend(f.cle.octets());
    }
    for n in [r.generation, par, suite] {
        m.extend(n.to_be_bytes());
    }
    m.extend(corps);
    m
}

/// Écritures qui n'admettent plus ensuite que des ordres signés.
pub(crate) fn activer(oui: bool) -> (String, Vec<u8>) {
    (ACTIF.into(), if oui { vec![1] } else { vec![] })
}

/// Vrai si seuls les ordres signés s'appliquent.
pub(crate) fn actif(s: &Store) -> bool {
    s.blob(ACTIF).is_some_and(|b| !b.is_empty())
}

fn dernier(s: &Store, par: u64) -> Option<Dernier> {
    postcard::from_bytes(s.blob(&format!("{SUITE}{par}"))?).ok()
}

/// Numéro du dernier ordre appliqué de la machine `par`.
pub(crate) fn derniere_suite(s: &Store, par: u64) -> u64 {
    dernier(s, par).map_or(0, |d| d.suite)
}

/// Signe `cmd` au nom de la machine `par`.
pub(crate) fn signer(
    s: &Store,
    moi: &Identite,
    par: u64,
    suite: u64,
    cmd: &Command,
) -> Result<Command, String> {
    let r = Registre::lire(s).ok_or("registre du cluster absent")?;
    let corps = postcard::to_stdvec(cmd).map_err(|e| e.to_string())?;
    let sig = moi.signer(&message(&r, par, suite, &corps));
    Ok(Command::Signee {
        par,
        suite,
        corps,
        sig,
    })
}

/// Faux si cette version ne connaît pas la commande signée : l'écarter
/// donnerait un autre état que celui des machines qui la connaissent.
pub(crate) fn lisible(c: &Command) -> bool {
    match c {
        Command::Signee { corps, .. } => postcard::from_bytes::<Command>(corps).is_ok(),
        _ => true,
    }
}

/// Résultat du contrôle d'un ordre.
pub(crate) enum Controle {
    /// À appliquer, puis à noter avec [`noter`].
    Neuf(Box<Command>),
    /// Déjà appliqué, avec ce résultat.
    Deja(Applied),
}

pub(crate) fn controler(
    s: &Store,
    par: u64,
    suite: u64,
    corps: &[u8],
    sig: &[u8],
) -> Result<Controle, Refus> {
    let r = Registre::lire(s).ok_or(Refus::Signataire)?;
    let m = r
        .numero(par)
        .filter(|m| m.role == Role::Confiance)
        .ok_or(Refus::Signataire)?;
    if !m.cle.verifier(&message(&r, par, suite, corps), sig) {
        return Err(Refus::Signature);
    }
    match dernier(s, par) {
        Some(d) if d.suite == suite && d.sig == sig => return Ok(Controle::Deja(d.resultat)),
        Some(d) if d.suite >= suite => return Err(Refus::Suite),
        _ => {}
    }
    match postcard::from_bytes(corps) {
        Ok(Command::Signee { .. }) | Err(_) => Err(Refus::Signature),
        Ok(c) => Ok(Controle::Neuf(Box::new(c))),
    }
}

/// Ce qui retient qu'un ordre a été appliqué.
pub(crate) fn noter(par: u64, suite: u64, sig: Vec<u8>, resultat: Applied) -> (String, Vec<u8>) {
    let d = Dernier {
        suite,
        sig,
        resultat,
    };
    (
        format!("{SUITE}{par}"),
        postcard::to_stdvec(&d).unwrap_or_default(),
    )
}
