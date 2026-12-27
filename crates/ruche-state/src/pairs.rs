//! Échanges Raft entre les machines du cluster.

use std::fmt;
use std::future::Future;
use std::io::Cursor;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use futures::future::BoxFuture;
use openraft::alias::{SnapshotMetaOf, SnapshotOf, VoteOf};
use openraft::errors::{RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, StreamAppendError, StreamAppendResult,
    TransferLeaderRequest, TransferLeaderResponse, VoteRequest, VoteResponse,
};
use openraft::{AnyError, BasicNode, OptionalSend, RaftNetworkFactory, RaftNetworkV2};
use serde::{Deserialize, Serialize};

use crate::noeud::mandat_tenable;
use crate::raft::{TypeConfig, dec, enc};
use crate::registre::Registre;
use crate::store::{Applied, Command, Store};

/// Forme de ces messages. En changer oblige à parler encore l'ancienne aux
/// machines qui n'ont que celle-là (`compatibilite.toml`).
pub const MESSAGES: u32 = 1;

/// Temps laissé à une copie complète.
const COPIE: Duration = Duration::from_secs(600);

/// Transporte les messages vers les autres machines.
pub trait Pairs: fmt::Debug + Send + Sync + 'static {
    /// Envoie `corps` à la machine `id` et rend ce que [`recevoir`] y a répondu.
    /// `corps` peut peser plusieurs dizaines de Mio.
    ///
    /// [`recevoir`]: crate::StateNode::recevoir
    fn appeler(
        &self,
        id: u64,
        corps: Vec<u8>,
        delai: Duration,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>>;
}

/// Demande d'une machine à une autre.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Appel {
    Ajout(AppendEntriesRequest<TypeConfig>),
    Vote(VoteRequest<TypeConfig>),
    PreVote(VoteRequest<TypeConfig>),
    Transfert(TransferLeaderRequest<TypeConfig>),
    Instantane {
        vote: VoteOf<TypeConfig>,
        meta: SnapshotMetaOf<TypeConfig>,
        donnees: Vec<u8>,
    },
    /// Ordre signé, à faire écrire par le maître.
    Ecrire(Command),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reponse {
    Ajout(StreamAppendResult<TypeConfig>),
    Vote(VoteResponse<TypeConfig>),
    Transfert(TransferLeaderResponse<TypeConfig>),
    Instantane(SnapshotResponse<TypeConfig>),
    /// Numéro de l'entrée, et résultat.
    Ecrite(u64, Applied),
}

/// Réseau du nœud d'état. Sans [`Pairs`], tout appel échoue : la machine est
/// seule, ou son lien n'est pas encore prêt.
#[derive(Debug, Clone)]
pub(crate) struct Reseau {
    pub(crate) pairs: Arc<RwLock<Option<Arc<dyn Pairs>>>>,
    /// Pour connaître le rôle de celle qui répond.
    pub(crate) store: Arc<RwLock<Store>>,
    /// Attente d'un message ordinaire.
    pub(crate) delai: Duration,
}

impl Reseau {
    pub(crate) async fn appeler(
        &self,
        id: u64,
        appel: &Appel,
        delai: Duration,
    ) -> Result<Reponse, String> {
        let pairs = self
            .pairs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or("pas de lien avec les autres machines")?;
        let corps = enc(appel).map_err(|e| e.to_string())?;
        // Un appel sans fin arrêterait les battements vers cette machine.
        let r = tokio::time::timeout(delai, pairs.appeler(id, corps, delai))
            .await
            .map_err(|_| "pas de réponse".to_string())??;
        dec(&r).map_err(|e| e.to_string())
    }
}

/// Réseau vers une machine.
#[derive(Debug)]
pub(crate) struct Vers {
    reseau: Reseau,
    id: u64,
}

impl RaftNetworkFactory<TypeConfig> for Reseau {
    type Network = Vers;

    async fn new_client(&mut self, id: u64, _node: &BasicNode) -> Vers {
        Vers {
            reseau: self.clone(),
            id,
        }
    }
}

fn injoignable(e: &str) -> Unreachable<TypeConfig> {
    Unreachable::new(&AnyError::error(e))
}

fn inattendue(r: &Reponse) -> Unreachable<TypeConfig> {
    injoignable(&format!("réponse inattendue : {r:?}"))
}

impl Vers {
    async fn demander(&self, a: Appel) -> Result<Reponse, RPCError<TypeConfig>> {
        let r = self.reseau.appeler(self.id, &a, self.reseau.delai).await;
        r.map_err(|e| injoignable(&e).into())
    }

    /// Refuse d'un témoin un mandat qu'aucune élection n'a pu donner.
    fn croire(
        &self,
        rendu: &VoteOf<TypeConfig>,
        envoye: &VoteOf<TypeConfig>,
    ) -> Result<(), Unreachable<TypeConfig>> {
        let r = Registre::lire(
            &self
                .reseau
                .store
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let temoin = r.is_some_and(|r| {
            r.numero(self.id)
                .is_none_or(|m| m.role == ruche_lien::Role::Temoin)
        });
        if temoin && !mandat_tenable(rendu.leader_id.term, envoye.leader_id.term) {
            return Err(injoignable("réponse impossible"));
        }
        Ok(())
    }
}

impl RaftNetworkV2<TypeConfig> for Vers {
    type SnapshotData = Cursor<Vec<u8>>;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        _: RPCOption,
    ) -> Result<AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        let (vote, avant) = (rpc.vote, rpc.prev_log_id);
        let envoyee = rpc.entries.last().map(|e| e.log_id).or(avant);
        match self.demander(Appel::Ajout(rpc)).await? {
            Reponse::Ajout(r) => {
                let possible = match &r {
                    Ok(recue) => *recue <= envoyee,
                    Err(StreamAppendError::Conflict(l)) => Some(*l) == avant,
                    Err(StreamAppendError::HigherVote(v)) => {
                        self.croire(v, &vote)?;
                        true
                    }
                };
                if !possible {
                    return Err(injoignable("réponse impossible").into());
                }
                Ok(r.map_err(Into::into))
            }
            r => Err(inattendue(&r).into()),
        }
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        _: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let vote = rpc.vote;
        match self.demander(Appel::Vote(rpc)).await? {
            Reponse::Vote(r) => {
                self.croire(&r.vote, &vote)?;
                Ok(r)
            }
            r => Err(inattendue(&r).into()),
        }
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        _: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let vote = rpc.vote;
        match self.demander(Appel::PreVote(rpc)).await? {
            Reponse::Vote(r) => {
                self.croire(&r.vote, &vote)?;
                Ok(r)
            }
            r => Err(inattendue(&r).into()),
        }
    }

    async fn transfer_leader(
        &mut self,
        rpc: TransferLeaderRequest<TypeConfig>,
        _: RPCOption,
    ) -> Result<TransferLeaderResponse<TypeConfig>, RPCError<TypeConfig>> {
        match self.demander(Appel::Transfert(rpc)).await? {
            Reponse::Transfert(r) => Ok(r),
            r => Err(inattendue(&r).into()),
        }
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfig>,
        snapshot: SnapshotOf<TypeConfig, Cursor<Vec<u8>>>,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        _: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        let a = Appel::Instantane {
            vote,
            meta: snapshot.meta,
            donnees: snapshot.snapshot.into_inner(),
        };
        tokio::select! {
            c = cancel => Err(StreamingError::Closed(c)),
            r = self.reseau.appeler(self.id, &a, COPIE) => match r {
                Ok(Reponse::Instantane(r)) => match self.croire(&r.vote, &vote) {
                    Ok(()) => Ok(r),
                    Err(e) => Err(StreamingError::Unreachable(e)),
                },
                Ok(r) => Err(StreamingError::Unreachable(inattendue(&r))),
                Err(e) => Err(StreamingError::Unreachable(injoignable(&e))),
            },
        }
    }
}
