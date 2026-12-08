//! Bitcoin deposit observation and canonical-chain reconciliation.

pub(crate) mod task;

use std::{collections::BTreeMap, sync::Arc};

use bitcoin::{blockdata::constants::genesis_block, Block, Network, OutPoint, Transaction};
use status_config::BitcoinObserverConfig;
use strata_asm_common::L1TxIndex;
use strata_asm_proto_bridge_txs::deposit_request::DRT_OUTPUT_INDEX;
use strata_btc_types::BlockHashExt;
use strata_identifiers::{L1BlockCommitment, L1Height};
use thiserror::Error;
use tracing::{debug, warn};

use super::{
    deposits::{DepositParser, DepositSpend},
    observations::{
        BlockDepositSpend, BlockObservations, ObservedDeposit, ObservedDepositRequest,
        TransactionInclusion,
    },
    params::BitcoinParams,
    rpc::{BitcoinChainInfo, BitcoinRpcError, BitcoinSource},
};
use crate::db::{
    error::DbError,
    traits::BitcoinObserverDb,
    types::{BitcoinObserverDbMetadata, BitcoinObserverState},
};

/// Failure to reconcile stored observations with Bitcoin.
#[derive(Debug, Error)]
pub(crate) enum BitcoinObserverError {
    #[error(transparent)]
    Rpc(#[from] BitcoinRpcError),

    #[error(transparent)]
    Db(#[from] DbError),

    #[error("Bitcoin node is on {node}, but the bridge parameters are for {params}")]
    NetworkMismatch { node: Network, params: Network },

    #[error("Bitcoin node's genesis block does not match the {network} genesis block")]
    GenesisMismatch { network: Network },

    #[error("stored observations belong to a different Bitcoin chain than the node")]
    StoredGenesisMismatch,

    #[error("stored Bitcoin observation parameters differ from the loaded parameters")]
    ParamsMismatch,

    #[error("Bitcoin observer state is missing after initialization")]
    MissingObserverState,

    #[error(
        "Bitcoin reorganization from tip {tip_height} exceeds rollback history at {stop_height}"
    )]
    DeepReorg {
        tip_height: L1Height,
        stop_height: L1Height,
    },

    #[error("Bitcoin chain changed during observation")]
    ChainChanged,

    #[error("Bitcoin observation height overflows after {height}")]
    HeightOverflow { height: L1Height },

    #[error(
        "Bitcoin transaction position {position} at height {height} exceeds the supported range"
    )]
    TransactionPositionOverflow { height: L1Height, position: usize },

    #[error("Bitcoin observation revision {revision} overflows when adding {increments}")]
    RevisionOverflow { revision: u64, increments: u64 },

    #[error("stored deposit request {outpoint} does not validate under its inclusion parameters")]
    InvalidStoredRequest { outpoint: OutPoint },

    #[error(
        "stored observations at height {height} have inconsistent block or parent commitments"
    )]
    InvalidStoredChain { height: L1Height },
}

impl BitcoinObserverError {
    /// Whether observation may be retried on a later poll.
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Rpc(_) | Self::DeepReorg { .. } | Self::ChainChanged
        )
    }
}

/// Stored progress and the result of the latest observation poll.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitcoinObserverStatus {
    /// Last block committed to observer storage.
    pub(crate) tip: Option<L1BlockCommitment>,
    /// Revision committed with the observed tip.
    pub(crate) revision: u64,
    /// Whether the stored tip matches the node tip checked by the latest poll.
    pub(crate) caught_up: bool,
}

/// Writer of Bitcoin deposit observations, processing a bounded batch per poll.
#[derive(Debug)]
pub(crate) struct BitcoinObserver<D: ?Sized, R> {
    db: Arc<D>,
    btc_client: Arc<R>,
    params: Arc<BitcoinParams>,
    config: BitcoinObserverConfig,
    deposit_max_tx_confirmations: u64,
    metadata_checked: bool,
    cleanup_tip: Option<L1BlockCommitment>,
    status: BitcoinObserverStatus,
}

impl<D: ?Sized, R> BitcoinObserver<D, R> {
    pub(crate) fn new(
        db: Arc<D>,
        btc_client: Arc<R>,
        params: Arc<BitcoinParams>,
        config: BitcoinObserverConfig,
        deposit_max_tx_confirmations: u64,
    ) -> Self {
        Self {
            db,
            btc_client,
            params,
            config,
            deposit_max_tx_confirmations,
            metadata_checked: false,
            cleanup_tip: None,
            status: BitcoinObserverStatus::default(),
        }
    }
}

impl<D: BitcoinObserverDb + ?Sized, R: BitcoinSource> BitcoinObserver<D, R> {
    pub(crate) fn status(&self) -> &BitcoinObserverStatus {
        &self.status
    }

    /// Reconciles at most one batch with the node's active chain.
    pub(crate) async fn poll(&mut self) -> Result<(), BitcoinObserverError> {
        self.status.caught_up = false;
        self.reconcile().await
    }

    async fn reconcile(&mut self) -> Result<(), BitcoinObserverError> {
        let chain = self.btc_client.get_chain_info().await?;
        if chain.network != self.params.network() {
            return Err(BitcoinObserverError::NetworkMismatch {
                node: chain.network,
                params: self.params.network(),
            });
        }
        if !self.metadata_checked {
            self.initialize(&chain).await?;
            self.metadata_checked = true;
        }
        // Always resume from storage, including after a process restart.
        let mut state = self
            .db
            .get_observer_state()?
            .ok_or(BitcoinObserverError::MissingObserverState)?;
        self.record_progress(&state);
        self.roll_back_orphaned_blocks(&mut state, &chain).await?;
        self.scan_batch(&mut state, &chain).await?;
        self.ensure_chain_tip(&chain).await?;
        self.prune(&state)?;
        let caught_up = state.last_processed_block == Some(chain.tip);
        // Avoid scanning the full deposit table on every historical batch or idle poll.
        // A failed cleanup is retried even if the tip does not advance.
        if caught_up
            && self.cleanup_tip != state.last_processed_block
            && self.retire_deposits(&mut state)?
        {
            self.cleanup_tip = state.last_processed_block;
        }
        self.status.caught_up = caught_up;
        Ok(())
    }

    async fn initialize(&mut self, chain: &BitcoinChainInfo) -> Result<(), BitcoinObserverError> {
        let genesis_hash = self.btc_client.get_block_hash(0).await?;
        if genesis_hash != genesis_block(self.params.network()).block_hash() {
            return Err(BitcoinObserverError::GenesisMismatch {
                network: self.params.network(),
            });
        }
        if let Some(state) = self.db.get_observer_state()? {
            if state.metadata.genesis_hash != genesis_hash {
                return Err(BitcoinObserverError::StoredGenesisMismatch);
            }
            if state.metadata.params_hash != self.params.params_hash() {
                return Err(BitcoinObserverError::ParamsMismatch);
            }
            return Ok(());
        }
        // A request can be spent long after its display window. Start from the
        // protocol genesis so a fresh observer can recognize every later spend.
        let first = self.params.genesis_height();
        let anchor_height = initial_anchor_height(
            first,
            chain.tip.height,
            self.config.reorg_safe_depth().get(),
        );
        let anchor = match anchor_height {
            Some(height) => Some(L1BlockCommitment::new(
                height,
                self.btc_client
                    .get_block_hash(height)
                    .await?
                    .to_l1_block_id(),
            )),
            None => None,
        };
        self.ensure_chain_tip(chain).await?;
        self.db.put_observer_state(&BitcoinObserverState {
            metadata: BitcoinObserverDbMetadata {
                genesis_hash,
                params_hash: self.params.params_hash(),
            },
            last_processed_block: anchor,
            revision: 0,
        })?;
        Ok(())
    }

    /// Fails with `ChainChanged` if the node's active chain no longer contains `chain.tip`.
    async fn ensure_chain_tip(&self, chain: &BitcoinChainInfo) -> Result<(), BitcoinObserverError> {
        if !self.is_canonical(chain.tip, chain).await? {
            return Err(BitcoinObserverError::ChainChanged);
        }
        Ok(())
    }

    async fn is_canonical(
        &self,
        block: L1BlockCommitment,
        chain: &BitcoinChainInfo,
    ) -> Result<bool, BitcoinObserverError> {
        Ok(block.height <= chain.tip.height
            && self
                .btc_client
                .get_block_hash(block.height)
                .await?
                .to_l1_block_id()
                == block.blkid)
    }

    async fn roll_back_orphaned_blocks(
        &mut self,
        state: &mut BitcoinObserverState,
        chain: &BitcoinChainInfo,
    ) -> Result<(), BitcoinObserverError> {
        let Some(stored_tip) = state.last_processed_block else {
            return Ok(());
        };
        let mut cursor = Some(stored_tip);
        let mut orphaned = Vec::new();
        while let Some(block) = cursor {
            if self.is_canonical(block, chain).await? {
                break;
            }
            if orphaned.len() >= self.config.reorg_safe_depth().get() as usize {
                return Err(BitcoinObserverError::DeepReorg {
                    tip_height: stored_tip.height,
                    stop_height: block.height,
                });
            }
            // A missing manifest means the fork is below retained history.
            let observations = self.db.get_block_observations(block.height)?.ok_or(
                BitcoinObserverError::DeepReorg {
                    tip_height: stored_tip.height,
                    stop_height: block.height,
                },
            )?;
            if observations.block != block || !valid_parent(block.height, observations.parent) {
                return Err(BitcoinObserverError::InvalidStoredChain {
                    height: block.height,
                });
            }
            cursor = observations.parent;
            orphaned.push(observations);
        }
        // The ancestor is found and the revision budget checked before the first rollback.
        state.revision.checked_add(orphaned.len() as u64).ok_or(
            BitcoinObserverError::RevisionOverflow {
                revision: state.revision,
                increments: orphaned.len() as u64,
            },
        )?;
        self.ensure_chain_tip(chain).await?;
        for block in orphaned {
            let next = next_state(state, block.parent)?;
            self.db.del_block_observations(block.block, &next)?;
            *state = next;
            self.record_progress(state);
        }
        Ok(())
    }

    async fn scan_batch(
        &mut self,
        state: &mut BitcoinObserverState,
        chain: &BitcoinChainInfo,
    ) -> Result<(), BitcoinObserverError> {
        for _ in 0..self.config.blocks_per_batch() {
            if state
                .last_processed_block
                .is_some_and(|tip| tip.height >= chain.tip.height)
            {
                break;
            }
            let height = match state.last_processed_block {
                Some(tip) => tip
                    .height
                    .checked_add(1)
                    .ok_or(BitcoinObserverError::HeightOverflow { height: tip.height })?,
                None => 0,
            };
            let block = self.btc_client.get_block_at(height).await?;
            if let Some(parent) = state.last_processed_block {
                if block.header.prev_blockhash.to_l1_block_id() != parent.blkid {
                    return Err(BitcoinObserverError::ChainChanged);
                }
            } else if block.block_hash() != state.metadata.genesis_hash {
                return Err(BitcoinObserverError::StoredGenesisMismatch);
            }
            let commitment = L1BlockCommitment::new(height, block.block_hash().to_l1_block_id());
            let next = next_state(state, Some(commitment))?;
            let observations =
                self.recognize_block(&block, commitment, state.last_processed_block)?;
            // The node may have reorganized while the block was read; check again before writing.
            if !self.is_canonical(commitment, chain).await? {
                return Err(BitcoinObserverError::ChainChanged);
            }
            self.db.put_block_observations(&observations, &next)?;
            *state = next;
            self.record_progress(state);
        }
        Ok(())
    }

    fn recognize_block(
        &self,
        block: &Block,
        commitment: L1BlockCommitment,
        parent: Option<L1BlockCommitment>,
    ) -> Result<BlockObservations, BitcoinObserverError> {
        let mut observations = BlockObservations {
            block: commitment,
            parent,
            requests: Vec::new(),
            spends: Vec::new(),
        };
        if commitment.height < self.params.genesis_height() {
            return Ok(observations);
        }
        let parser = self
            .params
            .deposit_params_at(commitment.height)
            .cloned()
            .map(DepositParser::new);
        let mut same_block_requests = BTreeMap::new();
        for (position, tx) in block.txdata.iter().enumerate() {
            let position = L1TxIndex::try_from(position).map_err(|_| {
                BitcoinObserverError::TransactionPositionOverflow {
                    height: commitment.height,
                    position,
                }
            })?;
            if let Some(parser) = &parser {
                let inclusion = TransactionInclusion {
                    block: commitment,
                    position,
                };
                if let Some(request) = recognize_deposit_request(parser, tx, inclusion) {
                    same_block_requests.insert(request.outpoint(), request.clone());
                    observations.requests.push(request);
                }
            }
            // Spends of tracked requests are linked even where no covenant is active.
            self.record_spends(tx, position, &mut observations, &same_block_requests)?;
        }
        Ok(observations)
    }

    fn record_spends(
        &self,
        tx: &Transaction,
        position: L1TxIndex,
        observations: &mut BlockObservations,
        same_block_requests: &BTreeMap<OutPoint, ObservedDepositRequest>,
    ) -> Result<(), BitcoinObserverError> {
        for input in &tx.input {
            let outpoint = input.previous_output;
            // Only a request's deposit output is tracked.
            if outpoint.vout != DRT_OUTPUT_INDEX as u32 {
                continue;
            }
            let request = match same_block_requests.get(&outpoint) {
                Some(request) => request.clone(),
                None => match self.db.get_deposit(outpoint)? {
                    Some(row) => row.request,
                    None => continue,
                },
            };
            // Classify the spend with the covenant from the request's inclusion height.
            let params = self
                .params
                .deposit_params_at(request.inclusion.block.height)
                .ok_or(BitcoinObserverError::InvalidStoredRequest { outpoint })?;
            let parser = DepositParser::new(params.clone());
            let validated = parser
                .parse_deposit_request(request.tx())
                .map_err(|_| BitcoinObserverError::InvalidStoredRequest { outpoint })?
                .ok_or(BitcoinObserverError::InvalidStoredRequest { outpoint })?;
            let spend = match parser.parse_deposit_request_spend(&validated, tx) {
                Ok(Some(spend)) => spend,
                // The input matched this row; no match here means the stored request
                // is inconsistent.
                Ok(None) => return Err(BitcoinObserverError::InvalidStoredRequest { outpoint }),
                Err(error) => {
                    // The full node validated the spend, even if it isn't a valid bridge DT.
                    debug!(%outpoint, %error, "deposit request consumed by an unrecognized spend");
                    DepositSpend::Other {
                        txid: tx.compute_txid(),
                    }
                }
            };
            observations.spends.push(BlockDepositSpend {
                request_outpoint: outpoint,
                spend,
                position,
            });
        }
        Ok(())
    }

    fn record_progress(&mut self, state: &BitcoinObserverState) {
        self.status.tip = state.last_processed_block;
        self.status.revision = state.revision;
    }

    fn prune(&self, state: &BitcoinObserverState) -> Result<(), BitcoinObserverError> {
        let Some(cutoff) = state
            .last_processed_block
            .and_then(|tip| tip.height.checked_sub(self.config.reorg_safe_depth().get()))
        else {
            return Ok(());
        };
        match self.db.prune_block_observations_to_height(cutoff) {
            Ok(()) => Ok(()),
            Err(error) if error.is_io() => {
                warn!(%error, cutoff, "failed to prune Bitcoin observations; will retry next poll");
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Retires spent deposits only after their rollback and display windows end.
    ///
    /// The observer is the store's only writer, so retiring between its own batches never
    /// races with a block that is spending or reverting the same row.
    fn retire_deposits(
        &mut self,
        state: &mut BitcoinObserverState,
    ) -> Result<bool, BitcoinObserverError> {
        let Some(tip) = state.last_processed_block else {
            return Ok(true);
        };
        let mut retired = Vec::new();
        for deposit in self.db.get_deposits()? {
            // Keep unspent requests, even after their display expires: they can be
            // spent much later and must remain recognizable across restarts.
            let Some(spend) = &deposit.spend else {
                continue;
            };
            if self.has_retained_manifest(&deposit)? {
                continue;
            }
            if matches!(spend.spend, DepositSpend::Deposit { .. }) {
                let confirmations =
                    u64::from(tip.height.saturating_sub(spend.inclusion.block.height)) + 1;
                let depth = u64::from(self.config.reorg_safe_depth().get());
                if confirmations < depth
                    || confirmations - depth < self.deposit_max_tx_confirmations
                {
                    continue;
                }
            }
            retired.push(deposit.outpoint());
        }
        if retired.is_empty() {
            return Ok(true);
        }

        let next = next_state(state, state.last_processed_block)?;
        match self.db.del_deposits(&retired, &next) {
            Ok(()) => {
                *state = next;
                self.record_progress(state);
                Ok(true)
            }
            Err(error) if error.is_io() => {
                warn!(%error, "failed to retire Bitcoin deposit rows; will retry next poll");
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Whether a stored manifest can still revert this row's request or spend.
    fn has_retained_manifest(
        &self,
        deposit: &ObservedDeposit,
    ) -> Result<bool, BitcoinObserverError> {
        let spend_height = deposit
            .spend
            .as_ref()
            .map(|spend| spend.inclusion.block.height);
        for height in std::iter::once(deposit.request.inclusion.block.height).chain(spend_height) {
            if self.db.get_block_observations(height)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Returns the observed request if `tx` is a valid deposit request under `parser`'s covenant.
fn recognize_deposit_request(
    parser: &DepositParser,
    tx: &Transaction,
    inclusion: TransactionInclusion,
) -> Option<ObservedDepositRequest> {
    match parser.parse_deposit_request(tx) {
        Ok(Some(request)) => {
            debug!(outpoint = %request.outpoint(), "observed deposit request");
            Some(ObservedDepositRequest::new(tx.clone(), inclusion))
        }
        Ok(None) => None,
        Err(error) => {
            debug!(txid = %tx.compute_txid(), %error, "ignoring invalid deposit request");
            None
        }
    }
}

/// Highest manifest-free anchor below `first` that is outside the rollback window.
fn initial_anchor_height(first: L1Height, tip: L1Height, depth: u32) -> Option<L1Height> {
    first
        .checked_sub(1)
        .zip(tip.checked_sub(depth))
        .map(|(desired, safe)| desired.min(safe))
}

fn valid_parent(height: L1Height, parent: Option<L1BlockCommitment>) -> bool {
    match parent {
        Some(parent) => parent.height.checked_add(1) == Some(height),
        None => height == 0,
    }
}

fn next_state(
    state: &BitcoinObserverState,
    tip: Option<L1BlockCommitment>,
) -> Result<BitcoinObserverState, BitcoinObserverError> {
    Ok(BitcoinObserverState {
        metadata: state.metadata.clone(),
        last_processed_block: tip,
        revision: state
            .revision
            .checked_add(1)
            .ok_or(BitcoinObserverError::RevisionOverflow {
                revision: state.revision,
                increments: 1,
            })?,
    })
}

#[cfg(test)]
mod tests;
