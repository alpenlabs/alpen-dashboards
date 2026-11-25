//! Canonical Bitcoin scanning shared by startup, catch-up and live observation.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use bitcoin::{
    blockdata::constants::genesis_block, hashes::Hash, Block, BlockHash, Network, OutPoint,
    Transaction,
};
use status_config::{BitcoinConfig, BitcoinObserverConfig};
use strata_asm_proto_bridge_v1_txs::deposit_request::DRT_OUTPUT_INDEX;
use strata_btc_types::{BlockHashExt, L1BlockIdBitcoinExt};
use strata_identifiers::L1BlockCommitment;
use strata_tasks::ShutdownGuard;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::{
    deposits::{parse_deposit_spent_request, DepositParser, DepositSpend},
    observations::{ObservedDeposit, ObservedDepositSpend, TransactionInclusion},
    params::BitcoinParams,
    rpc::{BitcoinRpcClient, BitcoinRpcError, BitcoinRpcInitError, BitcoinSource},
};
use crate::db::{
    error::{BitcoinObserverConsistencyError, DbError},
    traits::BitcoinObserverDb,
    types::BitcoinObserverDbMetadata,
};

#[derive(Debug, thiserror::Error)]
pub enum BitcoinObserverError {
    #[error(transparent)]
    RpcInit(#[from] BitcoinRpcInitError),
    #[error(transparent)]
    Rpc(#[from] BitcoinRpcError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("Bitcoin RPC node is on a different network than the parameter file")]
    NetworkMismatch,
    #[error(
        "Bitcoin reorganization exceeds the available undo history; an explicit rescan is required"
    )]
    DeepReorg,
    #[error("Bitcoin chain changed during scanning; retry reconciliation")]
    ChainChanged,
    #[error("Bitcoin scan height or transaction position overflow")]
    Overflow,
    #[error("stored deposit no longer validates under its historical parameters")]
    InvalidStoredRequest,
    #[error("deposit request {0} is not yet available on the canonical chain")]
    RequestUnavailable(OutPoint),
}

impl From<BitcoinObserverConsistencyError> for BitcoinObserverError {
    fn from(error: BitcoinObserverConsistencyError) -> Self {
        Self::Db(error.into())
    }
}

impl BitcoinObserverError {
    fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Rpc(_) | Self::DeepReorg | Self::ChainChanged | Self::RequestUnavailable(_)
        )
    }
}

/// Persisted observation progress and the result of the latest poll.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitcoinObserverStatus {
    pub tip: Option<L1BlockCommitment>,
    pub revision: u64,
    pub caught_up: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    CaughtUp,
    MoreWork,
}

/// Follows the canonical Bitcoin chain and persists deposit observations.
pub(crate) struct BitcoinObserver<D, R> {
    db: Arc<D>,
    rpc: Arc<R>,
    config: BitcoinObserverConfig,
    params: BitcoinParams,
    max_tx_confirmations: u64,
    status: watch::Sender<BitcoinObserverStatus>,
}

impl<D: BitcoinObserverDb, R: BitcoinSource> BitcoinObserver<D, R> {
    pub(crate) fn new(
        db: Arc<D>,
        rpc: Arc<R>,
        config: BitcoinObserverConfig,
        params: BitcoinParams,
        max_tx_confirmations: u64,
        status: watch::Sender<BitcoinObserverStatus>,
    ) -> Self {
        Self {
            db,
            rpc,
            config,
            params,
            max_tx_confirmations,
            status,
        }
    }

    pub(crate) fn config(&self) -> &BitcoinObserverConfig {
        &self.config
    }

    /// Reconciles stored observations and publishes progress, including failures.
    pub(crate) async fn poll(&self) -> Result<ScanOutcome, BitcoinObserverError> {
        let result = self.reconcile().await;
        if let Err(error) = &result {
            self.publish_status(false, Some(error.to_string()))?;
        }
        result
    }

    async fn reconcile(&self) -> Result<ScanOutcome, BitcoinObserverError> {
        let info = self.rpc.chain_info().await?;
        let metadata = self.verify_network(&info.chain).await?;
        self.initialize(&metadata, info.blocks).await?;
        self.rollback_to_canonical_ancestor(info.blocks).await?;
        let tip = self.scan_batch(info.blocks).await?;

        // The node may have advanced or reorganized while the batch was being scanned.
        let current = self.rpc.chain_info().await?;
        let caught_up = tip.is_some_and(|tip| {
            u64::from(tip.height) == current.blocks
                && tip.blkid == current.bestblockhash.to_l1_block_id()
        });
        self.publish_status(caught_up, None)?;
        Ok(if caught_up {
            ScanOutcome::CaughtUp
        } else {
            ScanOutcome::MoreWork
        })
    }

    async fn verify_network(
        &self,
        chain: &str,
    ) -> Result<BitcoinObserverDbMetadata, BitcoinObserverError> {
        if chain != bitcoin_chain_name(self.params.network()) {
            return Err(BitcoinObserverError::NetworkMismatch);
        }
        let genesis_hash = self.rpc.block_hash(0).await?;
        if genesis_hash != genesis_block(self.params.network()).block_hash() {
            return Err(BitcoinObserverError::NetworkMismatch);
        }
        Ok(BitcoinObserverDbMetadata {
            genesis_hash,
            params_hash: self.params.params_hash(),
        })
    }

    async fn initialize(
        &self,
        metadata: &BitcoinObserverDbMetadata,
        chain_tip: u64,
    ) -> Result<(), BitcoinObserverError> {
        let stored_state = self.db.get_observer_state()?;
        let anchor = match stored_state {
            Some(state) => state.last_processed_block,
            None => {
                let start_height = initial_scan_height(
                    chain_tip,
                    &self.params,
                    &self.config,
                    self.max_tx_confirmations,
                )?;
                // If protocol genesis is still ahead, anchor at the current Bitcoin tip.
                let anchor_height = start_height.saturating_sub(1).min(chain_tip);
                if start_height == 0 {
                    None
                } else {
                    let height =
                        u32::try_from(anchor_height).map_err(|_| BitcoinObserverError::Overflow)?;
                    let hash = self.rpc.block_hash(anchor_height).await?.to_l1_block_id();
                    Some(L1BlockCommitment::new(height, hash))
                }
            }
        };
        self.db.initialize(metadata, anchor)?;
        self.publish_status(false, None)
    }

    async fn rollback_to_canonical_ancestor(
        &self,
        chain_tip: u64,
    ) -> Result<(), BitcoinObserverError> {
        // Find a canonical ancestor before mutating anything: deep reorgs leave storage intact.
        let history = self
            .db
            .rollback_history(self.config.reorg_safe_depth().get())?;
        let mut ancestor = None;
        for (depth, candidate) in history.iter().enumerate() {
            let canonical = match candidate {
                Some(block) if u64::from(block.height) <= chain_tip => {
                    self.rpc
                        .block_hash(u64::from(block.height))
                        .await?
                        .to_l1_block_id()
                        == block.blkid
                }
                Some(_) => false,
                None => true,
            };
            if canonical {
                ancestor = Some(depth);
                break;
            }
        }
        let depth = ancestor.ok_or(BitcoinObserverError::DeepReorg)?;
        for block in history.iter().take(depth).flatten() {
            self.db.rollback_tip(*block)?;
            self.publish_status(false, None)?;
        }

        Ok(())
    }

    async fn scan_batch(
        &self,
        chain_tip: u64,
    ) -> Result<Option<L1BlockCommitment>, BitcoinObserverError> {
        let mut tip = self
            .db
            .get_observer_state()?
            .ok_or(BitcoinObserverConsistencyError::ObserverStateMismatch)?
            .last_processed_block;
        for _ in 0..self.config.blocks_per_batch() {
            let height = match tip {
                Some(block) => u64::from(block.height)
                    .checked_add(1)
                    .ok_or(BitcoinObserverError::Overflow)?,
                None => 0,
            };
            if height > chain_tip {
                break;
            }
            let block = self.rpc.block(height).await?;
            let parent_hash =
                tip.map_or(BlockHash::all_zeros(), |block| block.blkid.to_block_hash());
            if block.header.prev_blockhash != parent_hash {
                return Err(BitcoinObserverError::ChainChanged);
            }
            let commitment = L1BlockCommitment::new(
                u32::try_from(height).map_err(|_| BitcoinObserverError::Overflow)?,
                block.block_hash().to_l1_block_id(),
            );
            let rows = self.recognize_block(commitment, &block).await?;
            // Recovery may involve several RPC calls. Recheck the scanned branch before committing.
            if self.rpc.block_hash(height).await?.to_l1_block_id() != commitment.blkid {
                return Err(BitcoinObserverError::ChainChanged);
            }
            self.db
                .apply_block(tip, commitment, &rows, self.config.reorg_safe_depth())?;
            tip = Some(commitment);
            self.publish_status(false, None)?;
        }

        Ok(tip)
    }

    async fn recognize_block(
        &self,
        block: L1BlockCommitment,
        data: &Block,
    ) -> Result<Vec<ObservedDeposit>, BitcoinObserverError> {
        if u64::from(block.height) < self.params.genesis_height() {
            return Ok(Vec::new());
        }
        let mut changes = BTreeMap::new();
        let parser = self
            .params
            .deposit_params_at(u64::from(block.height))
            .cloned()
            .map(DepositParser::new);
        for (position, tx) in data.txdata.iter().enumerate() {
            let inclusion = TransactionInclusion {
                block,
                position: u32::try_from(position).map_err(|_| BitcoinObserverError::Overflow)?,
            };
            if let Some(parser) = &parser {
                Self::observe_request(tx, inclusion, parser, &mut changes);
            }
            self.recover_request_spent_by(tx, inclusion, &mut changes)
                .await?;
            self.record_spends(tx, inclusion, &mut changes)?;
        }
        Ok(changes.into_values().collect())
    }

    fn observe_request(
        tx: &Transaction,
        inclusion: TransactionInclusion,
        parser: &DepositParser,
        changes: &mut BTreeMap<OutPoint, ObservedDeposit>,
    ) {
        match parser.parse_deposit_request(tx) {
            Ok(Some(request)) => {
                changes.insert(
                    request.outpoint(),
                    ObservedDeposit {
                        request: tx.clone(),
                        inclusion,
                        spend: None,
                    },
                );
            }
            Ok(None) => {}
            Err(error) => {
                debug!(txid = %tx.compute_txid(), %error, "transaction is not a valid deposit request")
            }
        }
    }

    async fn recover_request_spent_by(
        &self,
        tx: &Transaction,
        inclusion: TransactionInclusion,
        changes: &mut BTreeMap<OutPoint, ObservedDeposit>,
    ) -> Result<(), BitcoinObserverError> {
        // A DT can spend a request older than the first-sync lookback.
        match parse_deposit_spent_request(tx, self.params.magic()) {
            Ok(Some(outpoint))
                if !changes.contains_key(&outpoint) && self.db.get_deposit(outpoint)?.is_none() =>
            {
                if let Some(row) = self.recover_request(outpoint, tx, inclusion).await? {
                    changes.insert(outpoint, row);
                }
            }
            Err(error) => {
                debug!(txid = %tx.compute_txid(), %error, "transaction is not a valid deposit candidate")
            }
            _ => {}
        }
        Ok(())
    }

    fn record_spends(
        &self,
        tx: &Transaction,
        inclusion: TransactionInclusion,
        changes: &mut BTreeMap<OutPoint, ObservedDeposit>,
    ) -> Result<(), BitcoinObserverError> {
        for input in &tx.input {
            if input.previous_output.vout != DRT_OUTPUT_INDEX as u32 {
                continue;
            }
            let mut observed = match changes.get(&input.previous_output) {
                Some(row) => row.clone(),
                None => match self.db.get_deposit(input.previous_output)? {
                    Some(row) => row,
                    None => continue,
                },
            };
            let deposit_params = self
                .params
                .deposit_params_at(u64::from(observed.inclusion.block.height))
                .ok_or(BitcoinObserverError::InvalidStoredRequest)?;
            let parser = DepositParser::new(deposit_params.clone());
            let request = parser
                .parse_deposit_request(&observed.request)
                .map_err(|_| BitcoinObserverError::InvalidStoredRequest)?
                .ok_or(BitcoinObserverError::InvalidStoredRequest)?;
            let spend = match parser.parse_deposit_request_spend(&request, tx) {
                Ok(Some(spend)) => spend,
                Ok(None) => return Err(BitcoinObserverError::InvalidStoredRequest),
                Err(error) => {
                    debug!(txid = %tx.compute_txid(), %error, "deposit request consumed by an unrecognized spend");
                    DepositSpend::Other {
                        txid: tx.compute_txid(),
                    }
                }
            };
            observed.spend = Some(ObservedDepositSpend { spend, inclusion });
            changes.insert(input.previous_output, observed);
        }
        Ok(())
    }

    async fn recover_request(
        &self,
        outpoint: OutPoint,
        deposit: &Transaction,
        inclusion: TransactionInclusion,
    ) -> Result<Option<ObservedDeposit>, BitcoinObserverError> {
        let recovered = self
            .rpc
            .transaction(outpoint.txid)
            .await?
            .ok_or(BitcoinObserverError::RequestUnavailable(outpoint))?;
        let request_block = recovered.inclusion.block;
        if request_block.height > inclusion.block.height
            || (request_block.height == inclusion.block.height
                && recovered.inclusion.position >= inclusion.position)
            || self
                .rpc
                .block_hash(u64::from(request_block.height))
                .await?
                .to_l1_block_id()
                != request_block.blkid
        {
            return Err(BitcoinObserverError::ChainChanged);
        }
        if u64::from(request_block.height) < self.params.genesis_height() {
            return Ok(None);
        }
        let Some(deposit_params) = self
            .params
            .deposit_params_at(u64::from(request_block.height))
        else {
            return Ok(None);
        };
        let parser = DepositParser::new(deposit_params.clone());
        let request = match parser.parse_deposit_request(&recovered.tx) {
            Ok(Some(request)) if request.outpoint() == outpoint => request,
            result => {
                debug!(%outpoint, ?result, "recovered transaction is not a valid deposit request");
                return Ok(None);
            }
        };
        match parser.parse_deposit_request_spend(&request, deposit) {
            Ok(Some(spend @ DepositSpend::Deposit { .. })) => Ok(Some(ObservedDeposit {
                request: recovered.tx,
                inclusion: recovered.inclusion,
                spend: Some(ObservedDepositSpend { spend, inclusion }),
            })),
            result => {
                debug!(%outpoint, ?result, "deposit candidate does not validate against its recovered request");
                Ok(None)
            }
        }
    }

    fn publish_status(
        &self,
        caught_up: bool,
        last_error: Option<String>,
    ) -> Result<(), BitcoinObserverError> {
        let state = self.db.get_observer_state()?;
        self.status.send_replace(BitcoinObserverStatus {
            tip: state.as_ref().and_then(|state| state.last_processed_block),
            revision: state.map_or(0, |state| state.revision),
            caught_up,
            last_error,
        });
        Ok(())
    }
}

/// Runs the Bitcoin deposit observer until shutdown.
pub async fn run_bitcoin_observer(
    db: Arc<impl BitcoinObserverDb>,
    bitcoin: BitcoinConfig,
    config: BitcoinObserverConfig,
    params: BitcoinParams,
    max_tx_confirmations: u64,
    status: watch::Sender<BitcoinObserverStatus>,
    shutdown: ShutdownGuard,
) -> Result<(), BitcoinObserverError> {
    let rpc = Arc::new(BitcoinRpcClient::new(bitcoin.client())?);
    let observer = BitcoinObserver::new(db, rpc, config, params, max_tx_confirmations, status);
    info!("Bitcoin deposit observer starting");
    loop {
        let more_work = tokio::select! {
            _ = shutdown.wait_for_shutdown() => break,
            result = observer.poll() => match result {
                Ok(ScanOutcome::MoreWork) => true,
                Ok(ScanOutcome::CaughtUp) => false,
                Err(error) if error.is_retryable() => {
                    warn!(%error, "Bitcoin observer will retry on the next poll");
                    false
                }
                Err(error) => return Err(error),
            }
        };
        if more_work {
            tokio::task::yield_now().await;
            continue;
        }
        tokio::select! {
            _ = shutdown.wait_for_shutdown() => break,
            _ = tokio::time::sleep(Duration::from_secs(observer.config().poll_interval_s())) => {},
        }
    }
    info!("Bitcoin deposit observer stopped");
    Ok(())
}

fn bitcoin_chain_name(network: Network) -> &'static str {
    match network {
        Network::Bitcoin => "main",
        Network::Testnet => "test",
        Network::Testnet4 => "testnet4",
        Network::Signet => "signet",
        Network::Regtest => "regtest",
    }
}

/// Starts at or before the oldest unspent request still visible under the recovery and failure cutoffs.
fn initial_scan_height(
    tip: u64,
    params: &BitcoinParams,
    config: &BitcoinObserverConfig,
    max_tx_confirmations: u64,
) -> Result<u64, BitcoinObserverError> {
    let lookback = u64::from(params.recovery_delay())
        .max(u64::from(config.reorg_safe_depth().get()))
        .checked_add(max_tx_confirmations)
        .ok_or(BitcoinObserverError::Overflow)?;
    // A lookback beyond genesis starts at genesis; it is not a height underflow.
    Ok(params.genesis_height().max(tip.saturating_sub(lookback)))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::NonZeroU32,
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    use axum::{extract::State, routing::post, Json, Router};
    use bitcoin::{blockdata::constants::genesis_block, consensus::serialize, Network, ScriptBuf};
    use bitcoind_async_client::error::ClientError;
    use serde_json::{json, Value};
    use status_config::BitcoinObserverConfig;
    use status_utils::test_utils::TestHttpServer;
    use strata_btc_types::BlockHashExt;
    use strata_identifiers::L1BlockCommitment;
    use tokio::sync::watch;

    use super::{
        initial_scan_height, BitcoinObserver, BitcoinObserverError, BitcoinObserverStatus,
        ScanOutcome,
    };
    use crate::{
        db::{
            bitcoin_observer::{db::BitcoinObserverDbSled, mock::MockBitcoinObserverDb},
            error::{BitcoinObserverConsistencyError, DbError},
            traits::BitcoinObserverDb,
        },
        l1::{
            deposits::{deposit_request_outpoint, DepositSpend},
            params::BitcoinParams,
            rpc::{BitcoinRpcClient, BitcoinRpcError, BitcoinSource},
            test_utils::{
                make_bitcoin_params, make_params_toml, BridgeOperatorsFixture, MockBitcoinSource,
                ObserverFixture, UserWalletFixture, TEST_DEPOSIT_AMOUNT, TEST_DEPOSIT_INDEX,
                TEST_MAGIC, TEST_WALLET_SEED,
            },
        },
        test_utils::{make_unique_db_path, TEST_MAX_CONFIRMATIONS},
    };

    // Recovery stays beyond the default six-block reorg window while keeping test chains short.
    const OBSERVER_RECOVERY_DELAY: u16 = 12;

    fn make_bridge_operators() -> BridgeOperatorsFixture {
        BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, OBSERVER_RECOVERY_DELAY)
    }

    /// Ages a request beyond the next first-sync scan without observing any blocks.
    async fn mine_past_first_sync_window(
        fixture: &ObserverFixture,
        request_block: L1BlockCommitment,
    ) {
        let tip = fixture.rpc.chain_info().await.expect("chain tip").blocks;
        let observer = &fixture.observer;
        let mut height = tip;
        while initial_scan_height(
            height,
            &observer.params,
            &observer.config,
            observer.max_tx_confirmations,
        )
        .expect("first-sync start")
            <= u64::from(request_block.height)
        {
            height = height.checked_add(1).expect("test chain height");
        }
        fixture.rpc.append_empty(height - tip);
    }

    async fn bitcoin_rpc_response(
        State(source): State<Arc<MockBitcoinSource>>,
        Json(request): Json<Value>,
    ) -> Json<Value> {
        let result = match request["method"].as_str().expect("RPC method") {
            "getblockchaininfo" => {
                let info = source.chain_info().await.expect("mock chain info");
                json!({"blocks": info.blocks, "bestblockhash": info.bestblockhash, "chain": info.chain})
            }
            "getblockhash" => {
                let height = request["params"][0].as_u64().expect("block height");
                json!(source.block_hash(height).await.expect("mock block hash"))
            }
            "getblock" => {
                let hash = request["params"][0]
                    .as_str()
                    .expect("block hash")
                    .parse()
                    .expect("valid block hash");
                let block = source.block_by_hash(hash).expect("requested block");
                json!(hex::encode(serialize(&block)))
            }
            _ => {
                return Json(
                    json!({"id":request["id"], "error":{"code":-32601,"message":"unknown method"}}),
                )
            }
        };
        Json(json!({"id":request["id"], "result":result, "error":null}))
    }

    #[tokio::test]
    async fn observer_spends_only_the_matching_request() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let first_request = user_wallet.make_request(bridge.params(), 0);
        let second_request = user_wallet.make_request(bridge.params(), 1);
        let first_deposit = bridge.make_deposit(&first_request, TEST_DEPOSIT_INDEX);
        let first_outpoint = first_deposit.input[0].previous_output;
        let second_outpoint = deposit_request_outpoint(second_request.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));

        // Both requests arrive together. Spending the first must leave the second unspent.
        fixture
            .rpc
            .append(vec![first_request.clone(), second_request.clone()]);
        fixture.poll().await.expect("observe both requests");
        let second_before = fixture.observed(second_outpoint).expect("second request");
        fixture.rpc.append(vec![first_deposit.clone()]);
        fixture.poll().await.expect("observe first deposit");

        assert_eq!(fixture.observed_all().len(), 2);
        let first = fixture.observed(first_outpoint).expect("first request");
        assert_eq!(first.request, first_request);
        assert_eq!(
            first.spend.expect("first deposit").spend,
            DepositSpend::Deposit {
                txid: first_deposit.compute_txid(),
                deposit_idx: TEST_DEPOSIT_INDEX,
            }
        );
        assert_eq!(fixture.observed(second_outpoint), Some(second_before));
    }

    #[tokio::test]
    async fn observer_rollback_preserves_unrelated_requests_and_spends() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let first_request = user_wallet.make_request(bridge.params(), 0);
        let second_request = user_wallet.make_request(bridge.params(), 1);
        let third_request = user_wallet.make_request(bridge.params(), 2);
        let first_deposit = bridge.make_deposit(&first_request, TEST_DEPOSIT_INDEX);
        let second_deposit = bridge.make_deposit(&second_request, TEST_DEPOSIT_INDEX + 1);
        let first_outpoint = first_deposit.input[0].previous_output;
        let second_outpoint = second_deposit.input[0].previous_output;
        let third_outpoint = deposit_request_outpoint(third_request.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));

        // The first deposit is below the fork; the second is above it; the third stays unspent.
        fixture
            .rpc
            .append(vec![first_request, second_request, third_request]);
        let ancestor = fixture.rpc.append(vec![first_deposit]);
        fixture.poll().await.expect("observe common ancestor");
        let first_before = fixture.observed(first_outpoint);
        let second_before = fixture.observed(second_outpoint);
        let third_before = fixture.observed(third_outpoint);
        fixture.rpc.append(vec![second_deposit.clone()]);
        fixture.poll().await.expect("observe second deposit");
        assert_eq!(
            fixture
                .observed(second_outpoint)
                .expect("second request")
                .spend
                .expect("second deposit")
                .spend,
            DepositSpend::Deposit {
                txid: second_deposit.compute_txid(),
                deposit_idx: TEST_DEPOSIT_INDEX + 1
            }
        );

        // Replace only the second deposit block, retaining all three request identities.
        fixture.rpc.fork_after(ancestor.height as usize);
        let replacement = fixture.rpc.append(Vec::new());
        fixture.poll().await.expect("reconcile replacement block");
        assert_eq!(fixture.tip(), replacement);
        assert_eq!(fixture.observed_all().len(), 3);
        assert_eq!(fixture.observed(first_outpoint), first_before);
        assert_eq!(fixture.observed(second_outpoint), second_before);
        assert_eq!(fixture.observed(third_outpoint), third_before);
    }

    #[tokio::test]
    async fn observer_resumes_after_reopening_the_database() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let deposit_tx = bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
        let outpoint = deposit_tx.input[0].previous_output;
        let rpc = Arc::new(MockBitcoinSource::new());
        let first = rpc.append(vec![request_tx.clone()]);
        let second = rpc.append(vec![deposit_tx.clone()]);
        let config = toml::from_str::<BitcoinObserverConfig>("")
            .expect("observer config")
            .with_blocks_per_batch(NonZeroU32::new(1).expect("nonzero batch"));
        let path = make_unique_db_path("bitcoin_observer_restart");

        // Persist only the request, then drop the observer wiring and close Sled.
        {
            let fixture = ObserverFixture::with_db(
                BitcoinObserverDbSled::open(&path).expect("open DB"),
                Arc::clone(&rpc),
                config.clone(),
                make_bitcoin_params(&[(&bridge, 1)]),
            );
            assert_eq!(
                fixture.poll().await.expect("first batch"),
                ScanOutcome::MoreWork
            );
            assert_eq!(fixture.tip(), first);
            assert!(fixture
                .observed(outpoint)
                .expect("saved request")
                .spend
                .is_none());
        }

        // Reopen the same path with a fresh status watch and continue from the saved block.
        {
            let fixture = ObserverFixture::with_db(
                BitcoinObserverDbSled::open(&path).expect("reopen DB"),
                Arc::clone(&rpc),
                config,
                make_bitcoin_params(&[(&bridge, 1)]),
            );
            assert_eq!(*fixture.status.borrow(), BitcoinObserverStatus::default());
            assert_eq!(
                fixture
                    .observed(outpoint)
                    .expect("restored request")
                    .request,
                request_tx
            );
            assert_eq!(
                fixture.poll().await.expect("resume at deposit block"),
                ScanOutcome::CaughtUp
            );
            assert_eq!(fixture.tip(), second);
            assert_eq!(
                fixture
                    .observed(outpoint)
                    .expect("request")
                    .spend
                    .expect("deposit")
                    .spend,
                DepositSpend::Deposit {
                    txid: deposit_tx.compute_txid(),
                    deposit_idx: TEST_DEPOSIT_INDEX
                }
            );
            assert_eq!(
                *fixture.status.borrow(),
                BitcoinObserverStatus {
                    tip: Some(second),
                    revision: 2,
                    caught_up: true,
                    last_error: None,
                }
            );
            assert_eq!(rpc.fetched_blocks(), vec![1, 2]);
        }
        fs::remove_dir_all(path).expect("remove observer DB");
    }

    #[tokio::test]
    async fn observer_rejects_changed_schedule_after_reopening_the_database() {
        let bridge = make_bridge_operators();
        let replacement = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            OBSERVER_RECOVERY_DELAY,
            &[4],
        );
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let rpc = Arc::new(MockBitcoinSource::new());
        let block = rpc.append(vec![request_tx.clone()]);
        let config: BitcoinObserverConfig = toml::from_str("").expect("observer config");
        let path = make_unique_db_path("bitcoin_observer_changed_schedule");

        // Persist observations bound to the production hash of the original TOML parameters.
        let saved_state;
        let saved_row;
        {
            let fixture = ObserverFixture::with_db(
                BitcoinObserverDbSled::open(&path).expect("open DB"),
                Arc::clone(&rpc),
                config.clone(),
                make_bitcoin_params(&[(&bridge, 1)]),
            );
            fixture.poll().await.expect("original schedule");
            saved_state = fixture.db.get_observer_state().expect("saved state");
            saved_row = fixture.observed(outpoint);
        }

        // Adding a future rotation changes the hash even though the observed block is unchanged.
        {
            let fixture = ObserverFixture::with_db(
                BitcoinObserverDbSled::open(&path).expect("reopen DB"),
                rpc,
                config,
                make_bitcoin_params(&[(&bridge, 1), (&replacement, 3)]),
            );
            assert!(matches!(
                fixture.poll().await,
                Err(BitcoinObserverError::Db(
                    DbError::BitcoinObserverConsistency(
                        BitcoinObserverConsistencyError::ParamsMismatch
                    )
                ))
            ));
            assert_eq!(fixture.tip(), block);
            assert_eq!(
                fixture.db.get_observer_state().expect("unchanged state"),
                saved_state
            );
            assert_eq!(fixture.observed(outpoint), saved_row);
        }
        fs::remove_dir_all(path).expect("remove observer DB");
    }

    #[tokio::test]
    async fn observer_stores_request_before_any_bridge_index_exists() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        let block = fixture.rpc.append(vec![request_tx.clone()]);
        assert_eq!(
            fixture.poll().await.expect("first scan"),
            ScanOutcome::CaughtUp
        );

        // A mined request has a stable outpoint and inclusion record, with no invented bridge index.
        let row = fixture
            .observed(request_outpoint)
            .expect("request discovered");
        assert_eq!(row.outpoint(), request_outpoint);
        assert_eq!(row.inclusion.block, block);
        assert_eq!(row.inclusion.position, 0);
        assert!(row.spend.is_none());
        assert_eq!(fixture.tip(), block);
    }

    #[tokio::test]
    async fn observer_links_deposit_spend_to_the_same_request() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        fixture.rpc.append(vec![request_tx.clone()]);
        fixture.poll().await.expect("request scan");
        let deposit = bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
        let block = fixture.rpc.append(vec![deposit.clone()]);
        fixture.poll().await.expect("deposit scan");

        let row = fixture
            .observed(request_outpoint)
            .expect("same request row");
        let spend = row.spend.expect("deposit spend");
        assert_eq!(
            spend.spend,
            DepositSpend::Deposit {
                txid: deposit.compute_txid(),
                deposit_idx: TEST_DEPOSIT_INDEX
            }
        );
        assert_eq!(spend.inclusion.block, block);
        assert_eq!(row.request, request_tx);
    }

    #[tokio::test]
    async fn observer_links_request_and_spend_in_the_same_block() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        fixture.rpc.append(vec![
            request_tx.clone(),
            bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX),
        ]);
        fixture.poll().await.expect("same-block scan");
        let row = fixture.observed(request_outpoint).expect("request");
        assert_eq!(row.inclusion.position, 0);
        assert_eq!(row.spend.expect("same-block spend").inclusion.position, 1);
    }

    #[tokio::test]
    async fn observer_resumes_from_persisted_state_in_bounded_batches() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let config = toml::from_str::<BitcoinObserverConfig>("")
            .expect("observer config")
            .with_blocks_per_batch(NonZeroU32::new(1).expect("nonzero batch"));
        let fixture = ObserverFixture::with_config(make_bitcoin_params(&[(&bridge, 1)]), config);
        fixture.rpc.append(vec![request_tx.clone()]);
        let last = fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        assert_eq!(
            fixture.poll().await.expect("first batch has more work"),
            ScanOutcome::MoreWork
        );
        assert!(fixture
            .observed(request_outpoint)
            .expect("request")
            .spend
            .is_none());

        // A new reconciliation reads progress from storage; it does not replay block 1.
        assert_eq!(
            fixture.poll().await.expect("next catch-up batch"),
            ScanOutcome::CaughtUp
        );
        assert_eq!(fixture.tip(), last);
        assert_eq!(fixture.rpc.fetched_blocks(), vec![1, 2]);
        assert_eq!(
            fixture.poll().await.expect("idempotent caught-up poll"),
            ScanOutcome::CaughtUp
        );
        assert_eq!(fixture.rpc.fetched_blocks(), vec![1, 2]);
    }

    #[tokio::test]
    async fn observer_reorg_replaces_a_deposit_spend_with_a_reclaim() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        let request_block = fixture.rpc.append(vec![request_tx.clone()]);
        // Both competing spends occur at the first height that permits recovery.
        let mut ancestor = request_block;
        for _ in 1..bridge.params().recovery_delay() {
            ancestor = fixture.rpc.append(Vec::new());
        }
        fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        fixture.poll().await.expect("original branch");

        // The competing branch consumes the same request via its recovery path.
        fixture.rpc.fork_after(ancestor.height as usize);
        let reclaim = user_wallet.make_reclaim(&request_tx, bridge.params(), None);
        let replacement = fixture.rpc.append(vec![reclaim.clone()]);
        assert_eq!(
            replacement.height - request_block.height,
            u32::from(bridge.params().recovery_delay()),
        );
        fixture.poll().await.expect("reconcile replacement branch");
        let spend = fixture
            .observed(request_outpoint)
            .expect("retained request")
            .spend
            .expect("replacement spend");
        assert_eq!(
            spend.spend,
            DepositSpend::Reclaim {
                txid: reclaim.compute_txid()
            }
        );
        assert_eq!(spend.inclusion.block, replacement);
        assert_eq!(fixture.tip(), replacement);
    }

    #[tokio::test]
    async fn observer_reorg_removes_orphaned_requests() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        fixture.rpc.append(vec![request_tx.clone()]);
        fixture.poll().await.expect("original request");
        fixture.rpc.fork_after(0);
        let replacement = fixture.rpc.append(Vec::new());
        fixture.poll().await.expect("replacement block");
        assert!(fixture.observed(request_outpoint).is_none());
        assert_eq!(fixture.tip(), replacement);
    }

    #[tokio::test]
    async fn observer_deep_reorg_returns_error_without_partial_rollback() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let config = toml::from_str::<BitcoinObserverConfig>("")
            .expect("observer config")
            .with_reorg_safe_depth(NonZeroU32::new(2).expect("nonzero depth"));
        let fixture = ObserverFixture::with_config(make_bitcoin_params(&[(&bridge, 1)]), config);
        fixture.rpc.append(vec![request_tx.clone()]);
        fixture.rpc.append_empty(3);
        fixture.poll().await.expect("original branch");
        let original_tip = fixture.tip();
        let original_row = fixture.observed(request_outpoint);

        fixture.rpc.fork_after(0);
        fixture
            .rpc
            .append(vec![user_wallet.make_request(bridge.params(), 1)]);
        fixture.rpc.append_empty(3);
        assert!(matches!(
            fixture.poll().await,
            Err(BitcoinObserverError::DeepReorg)
        ));
        assert_eq!(fixture.tip(), original_tip);
        assert_eq!(fixture.observed(request_outpoint), original_row);
    }

    #[tokio::test]
    async fn observer_rpc_failure_keeps_the_last_successfully_persisted_block() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        let first = fixture.rpc.append(vec![request_tx.clone()]);
        fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        fixture.rpc.fail_block_once(2);
        assert!(matches!(
            fixture.poll().await,
            Err(BitcoinObserverError::Rpc(_))
        ));
        assert_eq!(fixture.tip(), first);
        assert!(fixture
            .observed(request_outpoint)
            .expect("saved request")
            .spend
            .is_none());

        fixture.rpc.assert_faults_consumed();
        fixture.poll().await.expect("retry from block 2");
        assert!(fixture
            .observed(request_outpoint)
            .expect("saved request")
            .spend
            .is_some());
    }

    #[tokio::test]
    async fn observer_uses_the_requests_original_covenant_after_operator_rotation() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let replacement_bridge = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            OBSERVER_RECOVERY_DELAY,
            &[4],
        );
        let fixture = ObserverFixture::new(make_bitcoin_params(&[
            (&bridge, 1),
            (&replacement_bridge, 2),
        ]));
        let replacement_request = user_wallet.make_request(replacement_bridge.params(), 1);
        let old_deposit = bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
        let new_deposit =
            replacement_bridge.make_deposit(&replacement_request, TEST_DEPOSIT_INDEX + 1);
        let replacement_outpoint = new_deposit.input[0].previous_output;

        // Requests straddle activation at height 2. Both are spent after the rotation.
        let old_block = fixture.rpc.append(vec![request_tx.clone()]);
        let new_block = fixture.rpc.append(vec![replacement_request.clone()]);
        fixture
            .rpc
            .append(vec![old_deposit.clone(), new_deposit.clone()]);
        fixture
            .poll()
            .await
            .expect("spends under their original covenants");

        assert_eq!(fixture.observed_all().len(), 2);
        let old = fixture.observed(request_outpoint).expect("old request");
        assert_eq!(old.request, request_tx);
        assert_eq!(old.inclusion.block, old_block);
        assert_eq!(
            old.spend.expect("old deposit").spend,
            DepositSpend::Deposit {
                txid: old_deposit.compute_txid(),
                deposit_idx: TEST_DEPOSIT_INDEX,
            }
        );
        let new = fixture.observed(replacement_outpoint).expect("new request");
        assert_eq!(new.request, replacement_request);
        assert_eq!(new.inclusion.block, new_block);
        assert_eq!(
            new.spend.expect("new deposit").spend,
            DepositSpend::Deposit {
                txid: new_deposit.compute_txid(),
                deposit_idx: TEST_DEPOSIT_INDEX + 1,
            }
        );
    }

    #[tokio::test]
    async fn observer_discovers_deposits_through_the_bitcoin_rpc_client() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        // Serve the mock chain over HTTP so observation exercises the real RPC adapter.
        let rpc = Arc::new(MockBitcoinSource::new());
        let db = Arc::new(MockBitcoinObserverDb::default());
        let expected = rpc.append(vec![request_tx.clone()]);
        let server = TestHttpServer::new(
            Router::new()
                .route("/", post(bitcoin_rpc_response))
                .with_state(Arc::clone(&rpc)),
        )
        .await;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let cookie =
            std::env::temp_dir().join(format!("observer_rpc_{}_{unique}", std::process::id()));
        fs::write(&cookie, "test:password").expect("RPC cookie");
        let config = toml::from_str(&format!(
            "url = {:?}\nauth = {{ kind = \"cookie\", path = {:?} }}",
            server.url(),
            cookie
        ))
        .expect("RPC configuration");
        let client = BitcoinRpcClient::new(&config).expect("RPC client");
        fs::remove_file(cookie).expect("remove RPC cookie");
        let (status, _) = watch::channel(BitcoinObserverStatus::default());
        let observer = BitcoinObserver::new(
            Arc::clone(&db),
            Arc::new(client),
            toml::from_str("").expect("observer config"),
            make_bitcoin_params(&[(&bridge, 1)]),
            TEST_MAX_CONFIRMATIONS,
            status,
        );
        assert_eq!(
            observer.poll().await.expect("HTTP-backed observation"),
            ScanOutcome::CaughtUp,
        );
        assert_eq!(
            db.get_deposit(request_outpoint)
                .expect("stored observation")
                .expect("discovered request")
                .inclusion
                .block,
            expected
        );
        assert_eq!(
            db.get_observer_state()
                .expect("observer state")
                .expect("initialized state")
                .last_processed_block,
            Some(expected)
        );
    }

    #[tokio::test]
    async fn observer_records_an_unrecognized_spend_instead_of_leaving_a_request_unspent() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        fixture.rpc.append(vec![request_tx.clone()]);
        let mut other = bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
        other.output[0].script_pubkey = ScriptBuf::from_bytes(vec![0x6a]);
        bridge.sign_key_spend(&request_tx, &mut other, None);
        fixture.rpc.append(vec![other.clone()]);
        fixture
            .poll()
            .await
            .expect("scan malformed deposit candidate");
        assert_eq!(
            fixture
                .observed(request_outpoint)
                .expect("request")
                .spend
                .expect("consumed output")
                .spend,
            DepositSpend::Other {
                txid: other.compute_txid()
            }
        );
    }

    #[tokio::test]
    async fn observer_rejects_a_different_network_before_initializing_storage() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let document = make_params_toml(&[(&bridge, 1)])
            .replace("network = \"regtest\"", "network = \"signet\"");
        let params = BitcoinParams::from_toml(&document).expect("Signet parameters");
        let fixture = ObserverFixture::new(params);
        fixture.rpc.append(vec![request_tx.clone()]);
        assert!(matches!(
            fixture.poll().await,
            Err(BitcoinObserverError::NetworkMismatch)
        ));
        assert!(fixture
            .db
            .get_observer_state()
            .expect("observer state")
            .is_none());
    }

    #[test]
    fn initial_scan_covers_recovery_and_failure_visibility_windows() {
        let bridge = make_bridge_operators();
        let config: BitcoinObserverConfig = toml::from_str("").expect("observer config");
        let params = make_bitcoin_params(&[(&bridge, 1)]);
        assert_eq!(
            initial_scan_height(100, &params, &config, 6).expect("lookback"),
            82
        );

        let bridge = BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, 20);
        let params = make_bitcoin_params(&[(&bridge, 1)]);
        assert_eq!(
            initial_scan_height(100, &params, &config, 6).expect("recovery window"),
            74
        );
        assert_eq!(
            initial_scan_height(5, &params, &config, 6).expect("genesis bound"),
            1
        );
        assert!(matches!(
            initial_scan_height(100, &params, &config, u64::MAX),
            Err(BitcoinObserverError::Overflow)
        ));
    }

    #[tokio::test]
    async fn observer_recovers_a_pre_start_request_under_its_original_covenant() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let replacement_bridge = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            OBSERVER_RECOVERY_DELAY,
            &[9],
        );
        let fixture = ObserverFixture::new(make_bitcoin_params(&[
            (&bridge, 1),
            (&replacement_bridge, 2),
        ]));
        let request_block = fixture.rpc.append(vec![request_tx.clone()]);
        mine_past_first_sync_window(&fixture, request_block).await;
        let deposit_block = fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);

        fixture.poll().await.expect("recover old request");
        let row = fixture
            .observed(request_outpoint)
            .expect("recovered request and deposit");
        assert_eq!(row.inclusion.block, request_block);
        assert_eq!(row.spend.expect("deposit").inclusion.block, deposit_block);
        assert!(!fixture.rpc.fetched_blocks().contains(&1));
        assert!(fixture.status.borrow().caught_up);

        // The recovered row belongs to the DT block's atomic write and undo record.
        fixture.rpc.fork_after((deposit_block.height - 1) as usize);
        fixture.rpc.append(Vec::new());
        fixture.poll().await.expect("replace DT block");
        assert!(fixture.observed(request_outpoint).is_none());
    }

    #[tokio::test]
    async fn observer_retries_missing_request_recovery_without_advancing() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        // The DRT predates the scan, so the observer must recover it when it sees the DT.
        let request_block = fixture.rpc.append(vec![request_tx.clone()]);
        mine_past_first_sync_window(&fixture, request_block).await;
        let deposit_block = fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        fixture
            .rpc
            .override_transaction_once(request_tx.compute_txid(), Ok(None));

        let error = fixture.poll().await.expect_err("request unavailable");
        assert!(error.is_retryable());
        assert!(
            matches!(error, BitcoinObserverError::RequestUnavailable(outpoint) if outpoint == request_outpoint)
        );
        assert_eq!(fixture.tip().height, deposit_block.height - 1);
        assert!(fixture.observed(request_outpoint).is_none());
        assert!(!fixture.status.borrow().caught_up);
        assert!(fixture.status.borrow().last_error.is_some());

        // The failed lookup must leave the DT block available for the next poll.
        fixture.rpc.assert_faults_consumed();
        fixture.poll().await.expect("request lookup recovers");
        assert_eq!(fixture.tip(), deposit_block);
        assert!(fixture
            .observed(request_outpoint)
            .expect("request")
            .spend
            .is_some());
        assert!(fixture.status.borrow().caught_up);
        assert!(fixture.status.borrow().last_error.is_none());
    }

    #[tokio::test]
    async fn observer_retries_failed_request_recovery_without_advancing() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        // The DRT predates the scan, so the observer must recover it when it sees the DT.
        let request_block = fixture.rpc.append(vec![request_tx.clone()]);
        mine_past_first_sync_window(&fixture, request_block).await;
        let deposit_block = fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        fixture.rpc.override_transaction_once(
            request_tx.compute_txid(),
            Err(BitcoinRpcError::Client(ClientError::Server(
                -28,
                "warming up".into(),
            ))),
        );

        let error = fixture.poll().await.expect_err("request unavailable");
        assert!(error.is_retryable());
        assert!(matches!(
            error,
            BitcoinObserverError::Rpc(BitcoinRpcError::Client(ClientError::Server(-28, _)))
        ));
        assert_eq!(fixture.tip().height, deposit_block.height - 1);
        assert!(fixture.observed(request_outpoint).is_none());
        assert!(!fixture.status.borrow().caught_up);
        assert!(fixture.status.borrow().last_error.is_some());

        // The failed lookup must leave the DT block available for the next poll.
        fixture.rpc.assert_faults_consumed();
        fixture.poll().await.expect("request lookup recovers");
        assert_eq!(fixture.tip(), deposit_block);
        assert!(fixture
            .observed(request_outpoint)
            .expect("request")
            .spend
            .is_some());
        assert!(fixture.status.borrow().caught_up);
        assert!(fixture.status.borrow().last_error.is_none());
    }

    #[tokio::test]
    async fn observer_retries_recovery_from_a_noncanonical_request_block() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let request_outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));
        let request_block = fixture.rpc.append(vec![request_tx.clone()]);
        mine_past_first_sync_window(&fixture, request_block).await;
        let deposit_block = fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        let mut recovered = fixture
            .rpc
            .transaction(request_tx.compute_txid())
            .await
            .expect("lookup")
            .expect("mined request");
        recovered.inclusion.block = L1BlockCommitment::new(
            1,
            genesis_block(Network::Regtest)
                .block_hash()
                .to_l1_block_id(),
        );
        fixture
            .rpc
            .override_transaction_once(request_tx.compute_txid(), Ok(Some(recovered)));
        assert!(matches!(
            fixture.poll().await,
            Err(BitcoinObserverError::ChainChanged)
        ));
        assert_eq!(fixture.tip().height, deposit_block.height - 1);
        assert!(fixture.observed(request_outpoint).is_none());
        fixture.rpc.assert_faults_consumed();
        fixture.poll().await.expect("canonical request retry");
        assert_eq!(fixture.tip(), deposit_block);
    }

    #[tokio::test]
    async fn observer_skips_invalid_recovered_requests_without_losing_other_rows() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let other_bridge = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            OBSERVER_RECOVERY_DELAY,
            &[4],
        );
        let invalid_request = user_wallet.make_request(other_bridge.params(), 0);
        let invalid_deposit = other_bridge.make_deposit(&invalid_request, TEST_DEPOSIT_INDEX);
        let invalid_outpoint = invalid_deposit.input[0].previous_output;
        let valid_request = user_wallet.make_request(bridge.params(), 1);
        let valid_outpoint = deposit_request_outpoint(valid_request.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));

        // The invalid candidate spends an old request outside the first-sync scan.
        let request_block = fixture.rpc.append(vec![invalid_request]);
        mine_past_first_sync_window(&fixture, request_block).await;
        let valid_block = fixture.rpc.append(vec![valid_request.clone()]);
        let deposit_block = fixture.rpc.append(vec![invalid_deposit]);
        fixture
            .poll()
            .await
            .expect("skip invalid candidate and keep scanning");

        assert_eq!(fixture.tip(), deposit_block);
        assert!(fixture.observed(invalid_outpoint).is_none());
        assert!(!fixture.rpc.fetched_blocks().contains(&1));
        assert_eq!(fixture.observed_all().len(), 1);
        let valid = fixture
            .observed(valid_outpoint)
            .expect("unrelated valid request");
        assert_eq!(valid.request, valid_request);
        assert_eq!(valid.inclusion.block, valid_block);
        assert!(valid.spend.is_none());
    }

    #[tokio::test]
    async fn observer_skips_invalid_recovered_deposits_without_losing_other_rows() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let invalid_request = user_wallet.make_request(bridge.params(), 0);
        let mut invalid_deposit = bridge.make_deposit(&invalid_request, TEST_DEPOSIT_INDEX);
        invalid_deposit.output[1].script_pubkey = ScriptBuf::new();
        bridge.sign_key_spend(&invalid_request, &mut invalid_deposit, None);
        let invalid_outpoint = invalid_deposit.input[0].previous_output;
        let valid_request = user_wallet.make_request(bridge.params(), 1);
        let valid_outpoint = deposit_request_outpoint(valid_request.compute_txid());
        let fixture = ObserverFixture::new(make_bitcoin_params(&[(&bridge, 1)]));

        // The invalid candidate spends an old request outside the first-sync scan.
        let request_block = fixture.rpc.append(vec![invalid_request]);
        mine_past_first_sync_window(&fixture, request_block).await;
        let valid_block = fixture.rpc.append(vec![valid_request.clone()]);
        let deposit_block = fixture.rpc.append(vec![invalid_deposit]);
        fixture
            .poll()
            .await
            .expect("skip invalid candidate and keep scanning");

        assert_eq!(fixture.tip(), deposit_block);
        assert!(fixture.observed(invalid_outpoint).is_none());
        assert!(!fixture.rpc.fetched_blocks().contains(&1));
        assert_eq!(fixture.observed_all().len(), 1);
        let valid = fixture
            .observed(valid_outpoint)
            .expect("unrelated valid request");
        assert_eq!(valid.request, valid_request);
        assert_eq!(valid.inclusion.block, valid_block);
        assert!(valid.spend.is_none());
    }

    #[tokio::test]
    async fn observer_publishes_catchup_and_failed_poll_progress() {
        let bridge = make_bridge_operators();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let config = toml::from_str::<BitcoinObserverConfig>("")
            .expect("observer config")
            .with_blocks_per_batch(NonZeroU32::new(1).expect("nonzero batch"));
        let fixture = ObserverFixture::with_config(make_bitcoin_params(&[(&bridge, 1)]), config);
        let first = fixture.rpc.append(vec![request_tx.clone()]);
        let second = fixture
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        fixture.poll().await.expect("first batch");
        assert_eq!(
            *fixture.status.borrow(),
            BitcoinObserverStatus {
                tip: Some(first),
                revision: 1,
                caught_up: false,
                last_error: None
            }
        );

        // The node tip stays unchanged while the next batch catches up.
        fixture.poll().await.expect("second batch");
        assert_eq!(
            *fixture.status.borrow(),
            BitcoinObserverStatus {
                tip: Some(second),
                revision: 2,
                caught_up: true,
                last_error: None
            }
        );
        let third = fixture.rpc.append(Vec::new());
        fixture.rpc.fail_block_once(u64::from(third.height));
        fixture.poll().await.expect_err("block fetch failed");
        fixture.rpc.assert_faults_consumed();
        let status = fixture.status.borrow().clone();
        assert_eq!(status.tip, Some(second));
        assert_eq!(status.revision, 2);
        assert!(!status.caught_up);
        assert!(status.last_error.is_some());
    }
}
