//! Deposit visibility, snapshot consistency and monitoring tests.

use std::{
    collections::BTreeMap,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use bitcoin::{hashes::Hash, Block, BlockHash, OutPoint, Transaction, Txid};
use bitcoind_async_client::error::ClientError;
use status_config::{
    test_utils::{make_bitcoin_observer_config, make_bridge_config, LOCAL_ESPLORA_URL},
    BridgeMonitoringConfig,
};
use strata_identifiers::{L1BlockCommitment, L1Height};
use strata_tasks::TaskManager;
use tokio::{
    runtime::Handle,
    sync::watch,
    time::{sleep, Instant},
};

use super::{
    deposit_info, publish_deposits, run_deposit_status_task, DepositSpendEvidence,
    DepositStatusError,
};
use crate::{
    context::BridgeMonitoringContext,
    db::{
        error::DbResult,
        status::mock::MockBridgeStatusDb,
        traits::{BitcoinObserverDb, BridgeStatusDb},
        types::{BitcoinObserverState, BridgeDepositStatus},
        withdrawal_index::mock::MockWithdrawalIndexerDb,
        BitcoinObserverDbSled,
    },
    l1::{
        deposits::deposit_request_outpoint,
        observations::{BlockObservations, ObservedDeposit},
        observer::{BitcoinObserver, BitcoinObserverStatus},
        params::BitcoinParams,
        rpc::{BitcoinChainInfo, BitcoinRpcError, BitcoinSource, BitcoinTransactionSource},
        test_utils::{
            make_bitcoin_params, make_observer_bridge, BitcoinObserverFixture,
            FailingBitcoinObserverDb, MockBitcoinSource, TestUserWallet,
            OBSERVER_MAX_TX_CONFIRMATIONS, OBSERVER_RECOVERY_DELAY, TEST_DEPOSIT_INDEX,
            TEST_WALLET_SEED,
        },
    },
    test_utils::{make_unique_db_path, BridgeStatusFixture},
    types::{DepositInfo, DepositStatus},
};

const REORG_SAFE_DEPTH: u32 = 6;
const RETENTION: u64 = 6;
/// Blocks after a request that place it well before the observer's first sync.
const UNSCANNED_HISTORY: u32 = 100;

/// Bitcoin observer over a mock chain and a monitoring context reading the same storage and chain.
struct DepositStatusFixture {
    bitcoin_observer: BitcoinObserverFixture,
    btc_client: Arc<FailingTransactionSource>,
    bitcoin_observer_db: Arc<ReplayingBitcoinObserverDb>,
    bridge_monitoring: BridgeStatusFixture<FailingTransactionSource>,
    bitcoin_observer_status_tx: watch::Sender<BitcoinObserverStatus>,
    bitcoin_observer_status_rx: watch::Receiver<BitcoinObserverStatus>,
}

impl DepositStatusFixture {
    fn new() -> Self {
        Self::with_config(make_deposit_status_config())
    }

    fn with_config(config: BridgeMonitoringConfig) -> Self {
        let bridge = make_observer_bridge();
        let params = make_bitcoin_params(&[(&bridge, 1)]);
        let bitcoin_observer = BitcoinObserverFixture::new(
            bridge,
            TestUserWallet::new(TEST_WALLET_SEED),
            params,
            make_bitcoin_observer_config(),
        );
        let btc_client = Arc::new(FailingTransactionSource {
            inner: bitcoin_observer.bitcoin_source.clone(),
            fail_next_lookup: AtomicBool::new(false),
        });
        let bitcoin_observer_db = Arc::new(ReplayingBitcoinObserverDb {
            inner: Arc::clone(&bitcoin_observer.db),
            state_during_read: Mutex::new(None),
        });
        let bridge_monitoring = BridgeStatusFixture::from_context(make_context(
            config,
            make_bitcoin_params(&[(&bitcoin_observer.bridge, 1)]),
            Arc::clone(&btc_client),
            Arc::clone(&bitcoin_observer_db),
            MockBridgeStatusDb::default(),
        ));
        let (bitcoin_observer_status_tx, bitcoin_observer_status_rx) =
            watch::channel(BitcoinObserverStatus::default());
        Self {
            bitcoin_observer,
            btc_client,
            bitcoin_observer_db,
            bridge_monitoring,
            bitcoin_observer_status_tx,
            bitcoin_observer_status_rx,
        }
    }

    /// Rebuilds monitoring from its persisted bridge statuses, as after a backend restart.
    fn restart_bridge_monitoring(&mut self) {
        let status_db = MockBridgeStatusDb::from_snapshot(self.bridge_monitoring.snapshot());
        self.bridge_monitoring = BridgeStatusFixture::from_context(make_context(
            self.bridge_monitoring.context().config().clone(),
            make_bitcoin_params(&[(&self.bitcoin_observer.bridge, 1)]),
            Arc::clone(&self.btc_client),
            Arc::clone(&self.bitcoin_observer_db),
            status_db,
        ));
    }

    /// Extends the chain with empty blocks until it reaches `tip`, then observes it.
    async fn observe_to(&mut self, tip: L1Height) {
        let current = self
            .bitcoin_observer
            .bitcoin_source
            .get_chain_info()
            .await
            .expect("chain tip")
            .tip
            .height;
        self.bitcoin_observer
            .bitcoin_source
            .append_empty(tip.saturating_sub(current));
        self.observe().await;
    }

    /// Runs the deposit-status task over this fixture's context and observer status watch.
    fn spawn_task(&self) -> RunningTask {
        let manager = TaskManager::new(Handle::current());
        let context = Arc::clone(self.bridge_monitoring.context());
        let bitcoin_observer_status_rx = self.bitcoin_observer_status_rx.clone();
        manager
            .create_executor()
            .spawn_critical_async_with_shutdown(
                "test-deposit-status",
                move |shutdown| async move {
                    run_deposit_status_task(&context, bitcoin_observer_status_rx, shutdown).await
                },
            );
        RunningTask { manager }
    }

    /// Waits on simulated time until the published deposit rows satisfy `ready`.
    async fn wait_for_rows(&self, ready: impl Fn(&[DepositInfo]) -> bool) -> Vec<DepositInfo> {
        for _ in 0..10_000 {
            let rows = self.rows().await;
            if ready(&rows) {
                return rows;
            }
            sleep(Duration::from_millis(1)).await;
        }
        panic!("deposit rows did not reach the expected state");
    }

    /// Interval at which the deposit-status task re-derives rows without other wake-ups.
    fn refresh_interval(&self) -> Duration {
        Duration::from_secs(
            self.bridge_monitoring
                .context()
                .config()
                .status_refetch_interval(),
        )
    }

    fn request(&self, funding_vout: u32) -> Transaction {
        self.bitcoin_observer
            .user_wallet
            .make_request(self.bitcoin_observer.bridge.params(), funding_vout)
    }

    async fn observe(&mut self) {
        loop {
            let bitcoin_observer_status =
                self.bitcoin_observer.poll().await.expect("observe chain");
            let caught_up = bitcoin_observer_status.caught_up;
            self.bitcoin_observer_status_tx
                .send_replace(bitcoin_observer_status);
            if caught_up {
                break;
            }
        }
    }

    async fn publish_deposits(&mut self) -> Result<(), DepositStatusError> {
        publish_deposits(
            self.bridge_monitoring.context(),
            &mut self.bitcoin_observer_status_rx,
        )
        .await
    }

    fn deposit_info(
        &self,
        request_confirmations: u64,
        spend: Option<DepositSpendEvidence>,
        bridge_status: Option<&BridgeDepositStatus>,
    ) -> Option<DepositInfo> {
        deposit_info(
            self.bridge_monitoring.context(),
            Txid::all_zeros(),
            request_confirmations,
            spend,
            bridge_status,
        )
    }

    async fn rows(&self) -> Vec<DepositInfo> {
        self.bridge_monitoring.bridge_status().await.deposits
    }

    async fn record_bridge_status(&self, request: &Transaction, status: BridgeDepositStatus) {
        self.bridge_monitoring
            .state()
            .apply_bridge_deposit_status_updates(
                self.bridge_monitoring.status_db(),
                &[(deposit_request_outpoint(request.compute_txid()), status)],
            )
            .await
            .expect("record bridge status");
    }

    /// Request outpoints with a saved bridge status, after checking storage and cache agree.
    async fn saved_bridge_statuses(&self) -> Vec<OutPoint> {
        let stored = self
            .bridge_monitoring
            .snapshot()
            .bridge_deposit_statuses
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let cached = self
            .bridge_monitoring
            .state()
            .bridge_deposit_statuses()
            .await;
        assert_eq!(stored, cached);
        cached.into_keys().collect()
    }
}

/// Bridge settings with the tests' deposit retention.
fn make_deposit_status_config() -> BridgeMonitoringConfig {
    // Retries use a 1 ms backoff, distinguishable from the periodic refresh.
    make_bridge_config(LOCAL_ESPLORA_URL, &[], Some(0)).with_deposit_max_tx_confirmations(RETENTION)
}

/// Monitoring context reading the given Bitcoin client and observer storage.
fn make_context<B>(
    config: BridgeMonitoringConfig,
    params: BitcoinParams,
    btc_client: Arc<B>,
    bitcoin_observer_db: Arc<impl BitcoinObserverDb>,
    status_db: impl BridgeStatusDb,
) -> BridgeMonitoringContext<B> {
    BridgeMonitoringContext::new(
        config,
        make_bitcoin_observer_config(),
        Arc::new(params),
        btc_client,
        bitcoin_observer_db,
        Arc::new(status_db),
        Arc::new(MockWithdrawalIndexerDb::default()),
    )
    .expect("deposit status context")
}

/// Deposit-status task stopped when the test ends.
struct RunningTask {
    manager: TaskManager,
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        self.manager.get_shutdown_signal().send();
    }
}

/// Mock chain whose next transaction lookup fails once when `fail_next_lookup` is set.
struct FailingTransactionSource {
    inner: MockBitcoinSource,
    fail_next_lookup: AtomicBool,
}

impl BitcoinSource for FailingTransactionSource {
    async fn get_chain_info(&self) -> Result<BitcoinChainInfo, BitcoinRpcError> {
        self.inner.get_chain_info().await
    }

    async fn get_block_hash(&self, height: L1Height) -> Result<BlockHash, BitcoinRpcError> {
        self.inner.get_block_hash(height).await
    }

    async fn get_block_at(&self, height: L1Height) -> Result<Block, BitcoinRpcError> {
        self.inner.get_block_at(height).await
    }
}

impl BitcoinTransactionSource for FailingTransactionSource {
    async fn get_transaction_block(
        &self,
        txid: Txid,
    ) -> Result<Option<L1BlockCommitment>, BitcoinRpcError> {
        if self.fail_next_lookup.swap(false, Ordering::SeqCst) {
            return Err(ClientError::Server(-28, "warming up".into()).into());
        }
        self.inner.get_transaction_block(txid).await
    }
}

/// Observer DB that stores a queued replacement state once while deposits are being read.
///
/// Injects a snapshot race only; reads and writes otherwise delegate unchanged.
struct ReplayingBitcoinObserverDb {
    inner: Arc<FailingBitcoinObserverDb>,
    state_during_read: Mutex<Option<BitcoinObserverState>>,
}

impl BitcoinObserverDb for ReplayingBitcoinObserverDb {
    fn get_observer_state(&self) -> DbResult<Option<BitcoinObserverState>> {
        self.inner.get_observer_state()
    }

    fn put_observer_state(&self, state: &BitcoinObserverState) -> DbResult<()> {
        self.inner.put_observer_state(state)
    }

    fn get_deposit(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDeposit>> {
        self.inner.get_deposit(outpoint)
    }

    fn get_deposits(&self) -> DbResult<Vec<ObservedDeposit>> {
        let replacement = self
            .state_during_read
            .lock()
            .expect("replacement state")
            .take();
        if let Some(state) = replacement {
            self.inner.put_observer_state(&state)?;
        }
        self.inner.get_deposits()
    }

    fn del_deposits(&self, outpoints: &[OutPoint], state: &BitcoinObserverState) -> DbResult<()> {
        self.inner.del_deposits(outpoints, state)
    }

    fn get_block_observations(&self, height: L1Height) -> DbResult<Option<BlockObservations>> {
        self.inner.get_block_observations(height)
    }

    fn put_block_observations(
        &self,
        block: &BlockObservations,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        self.inner.put_block_observations(block, state)
    }

    fn del_block_observations(
        &self,
        block: L1BlockCommitment,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        self.inner.del_block_observations(block, state)
    }

    fn prune_block_observations_to_height(&self, height: L1Height) -> DbResult<()> {
        self.inner.prune_block_observations_to_height(height)
    }
}

fn assert_status(row: &DepositInfo, expected: DepositStatus) {
    assert_eq!(
        std::mem::discriminant(&row.status),
        std::mem::discriminant(&expected)
    );
}

#[tokio::test]
async fn request_is_in_progress_at_one_confirmation() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    fixture
        .publish_deposits()
        .await
        .expect("derive request status");

    // No bridge response or deposit index is needed to show a mined request.
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_request_txid, request.compute_txid());
    assert_eq!(rows[0].deposit_txid, None);
    assert_status(&rows[0], DepositStatus::InProgress);
}

#[tokio::test]
async fn deposit_completes_and_expires_at_confirmation_boundaries() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit.clone()]);

    // The DT appears immediately; completion and display expiry are separate boundaries.
    for (confirmations, expected) in [
        (1, Some(DepositStatus::InProgress)),
        (5, Some(DepositStatus::InProgress)),
        (6, Some(DepositStatus::Complete)),
        (11, Some(DepositStatus::Complete)),
        (12, None),
    ] {
        let current = fixture
            .bitcoin_observer
            .observer
            .status()
            .tip
            .map(|tip| tip.height)
            .unwrap_or(2);
        let target = confirmations + 1;
        if target > current {
            fixture
                .bitcoin_observer
                .bitcoin_source
                .append_empty(target - current);
        }
        fixture.observe().await;
        fixture.publish_deposits().await.expect("refresh deposit");
        let rows = fixture.rows().await;
        if let Some(expected) = expected {
            assert_eq!(rows.len(), 1, "DT confirmations: {confirmations}");
            assert_eq!(rows[0].deposit_txid, Some(deposit.compute_txid()));
            assert_status(&rows[0], expected);
        } else {
            assert!(rows.is_empty());
        }
    }
}

#[tokio::test]
async fn bridge_failure_expires_from_request_confirmation_anchor() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;
    for (confirmations, visible) in [(1, true), (6, true), (11, true), (12, false)] {
        let current = fixture
            .bitcoin_observer
            .observer
            .status()
            .tip
            .map(|tip| tip.height)
            .unwrap_or(1);
        fixture
            .bitcoin_observer
            .bitcoin_source
            .append_empty(confirmations - current);
        fixture.observe().await;
        fixture
            .publish_deposits()
            .await
            .expect("refresh failed deposit");
        let rows = fixture.rows().await;
        assert_eq!(rows.len(), usize::from(visible));
        if visible {
            assert_status(&rows[0], DepositStatus::Reclaimable);
        }
    }
}

#[tokio::test]
async fn silent_bridge_request_becomes_reclaimable_at_recovery_delay() {
    let mut fixture = DepositStatusFixture::new();
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![fixture.request(0)]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(u32::from(OBSERVER_RECOVERY_DELAY) - 2);
    fixture.observe().await;
    fixture
        .publish_deposits()
        .await
        .expect("before recovery delay");
    assert_status(&fixture.rows().await[0], DepositStatus::InProgress);

    fixture.bitcoin_observer.bitcoin_source.append_empty(1);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("at recovery delay");
    assert_status(&fixture.rows().await[0], DepositStatus::Reclaimable);

    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(RETENTION as u32 - 1);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("before expiry");
    assert_eq!(fixture.rows().await.len(), 1);
    fixture.bitcoin_observer.bitcoin_source.append_empty(1);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("at expiry");
    assert!(fixture.rows().await.is_empty());
}

#[tokio::test]
async fn bridge_in_progress_does_not_prevent_recovery_override() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::InProgress)
        .await;
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(u32::from(OBSERVER_RECOVERY_DELAY) - 1);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("recovery override");
    assert_status(&fixture.rows().await[0], DepositStatus::Reclaimable);
}

#[tokio::test]
async fn bridge_complete_without_observed_dt_stays_in_progress() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    fixture
        .record_bridge_status(
            &request,
            BridgeDepositStatus::Complete {
                deposit_txid: deposit.compute_txid(),
            },
        )
        .await;
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(u32::from(OBSERVER_RECOVERY_DELAY) + RETENTION as u32);
    fixture.observe().await;
    fixture
        .publish_deposits()
        .await
        .expect("completed bridge response");
    let rows = fixture.rows().await;
    assert_status(&rows[0], DepositStatus::InProgress);
    assert_eq!(rows[0].deposit_txid, None);
}

#[tokio::test]
async fn mined_deposit_overrides_bridge_failure() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;
    fixture.observe().await;
    fixture.publish_deposits().await.expect("bridge failure");
    assert_status(&fixture.rows().await[0], DepositStatus::Reclaimable);

    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit.clone()]);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("mined DT wins");
    assert_status(&fixture.rows().await[0], DepositStatus::InProgress);
    assert_eq!(
        fixture.rows().await[0].deposit_txid,
        Some(deposit.compute_txid())
    );
}

#[tokio::test]
async fn reclaim_hides_request_and_rollback_restores_it() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(u32::from(OBSERVER_RECOVERY_DELAY) - 1);
    fixture.observe().await;
    fixture
        .publish_deposits()
        .await
        .expect("eligible for reclaim");
    assert_eq!(fixture.rows().await.len(), 1);
    let reclaim = fixture.bitcoin_observer.user_wallet.make_reclaim(
        &request,
        fixture.bitcoin_observer.bridge.params(),
        None,
    );
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![reclaim]);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("reclaimed");
    assert!(fixture.rows().await.is_empty());

    // Replace only the reclaim block; the request remains canonical and reclaimable.
    fixture
        .bitcoin_observer
        .bitcoin_source
        .truncate(u32::from(OBSERVER_RECOVERY_DELAY));
    fixture.bitcoin_observer.bitcoin_source.append_empty(1);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("reclaim orphaned");
    assert_status(&fixture.rows().await[0], DepositStatus::Reclaimable);
}

#[tokio::test]
async fn deposit_completion_does_not_advance_protocol_pairing() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH - 1);
    fixture.observe().await;
    fixture
        .publish_deposits()
        .await
        .expect("complete from chain");
    assert_status(&fixture.rows().await[0], DepositStatus::Complete);
    let snapshot = fixture.bridge_monitoring.snapshot();
    assert!(snapshot.withdrawal_pairings.is_empty());
    assert_eq!(snapshot.cursors.deposit_info, 0);
    assert_eq!(snapshot.cursors.withdrawal_pairing.next_deposit_idx, 0);
}

#[tokio::test]
async fn lagging_observation_keeps_deposits_and_readiness() {
    let mut fixture = DepositStatusFixture::new();
    fixture
        .bridge_monitoring
        .context()
        .mark_initial_status_poll_completed();
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![fixture.request(0)]);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("first deposits");
    assert!(fixture.bridge_monitoring.context().is_status_available());

    // Later lag or a failed read keeps the last published deposits and the latched readiness.
    fixture
        .bitcoin_observer_status_tx
        .send_modify(|status| status.caught_up = false);
    assert!(matches!(
        fixture.publish_deposits().await,
        Err(DepositStatusError::NotReady)
    ));
    assert_eq!(fixture.rows().await.len(), 1);
    assert!(fixture.bridge_monitoring.context().is_status_available());
}

#[tokio::test]
async fn empty_caught_up_snapshot_completes_readiness() {
    let mut fixture = DepositStatusFixture::new();
    fixture
        .bridge_monitoring
        .context()
        .mark_initial_status_poll_completed();
    assert!(!fixture.bridge_monitoring.context().is_status_available());

    // A lagging observer publishes nothing, so the API stays unavailable.
    assert!(matches!(
        fixture.publish_deposits().await,
        Err(DepositStatusError::NotReady)
    ));
    assert!(!fixture.bridge_monitoring.context().is_status_available());

    // A caught-up chain with no requests is a valid, empty deposit snapshot.
    fixture.observe().await;
    fixture.publish_deposits().await.expect("no deposits");
    assert!(fixture.rows().await.is_empty());
    assert!(fixture.bridge_monitoring.context().is_status_available());
}

#[tokio::test]
async fn mismatched_metadata_rejects_the_snapshot() {
    let mut fixture = DepositStatusFixture::new();
    fixture.observe().await;
    let mut state = fixture
        .bitcoin_observer
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    state.metadata.params_hash = bitcoin::hashes::sha256::Hash::all_zeros();
    fixture
        .bitcoin_observer
        .db
        .put_observer_state(&state)
        .expect("simulate mismatched metadata");
    assert!(matches!(
        fixture.publish_deposits().await,
        Err(DepositStatusError::MetadataMismatch)
    ));
}

#[tokio::test]
async fn rescan_to_same_tip_during_read_keeps_previous_view() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("first view");

    // Simulated race: while rows are read, a rollback and rescan return to the same tip.
    let mut rescanned = fixture
        .bitcoin_observer
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    rescanned.revision += 2;
    *fixture
        .bitcoin_observer_db
        .state_during_read
        .lock()
        .expect("replacement state") = Some(rescanned);
    // A new bridge answer would change the deposit if this read were published.
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;

    assert!(matches!(
        fixture.publish_deposits().await,
        Err(DepositStatusError::SnapshotChanged)
    ));
    assert_status(&fixture.rows().await[0], DepositStatus::InProgress);
}

#[test]
fn other_spend_is_hidden_regardless_of_bridge_status() {
    let fixture = DepositStatusFixture::new();
    assert!(fixture
        .deposit_info(
            1,
            Some(DepositSpendEvidence::Consumed),
            Some(&BridgeDepositStatus::InProgress)
        )
        .is_none());
}

#[test]
fn unconfirmed_request_is_not_displayed() {
    let fixture = DepositStatusFixture::new();
    assert!(fixture.deposit_info(0, None, None).is_none());
}

#[tokio::test]
async fn bridge_only_deposit_uses_node_confirmations() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(UNSCANNED_HISTORY);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit.clone()]);
    fixture.observe().await;
    // The request predates the first sync, so only the bridge reports this deposit.
    assert!(fixture.bitcoin_observer.observed_all().is_empty());
    fixture
        .record_bridge_status(
            &request,
            BridgeDepositStatus::Complete {
                deposit_txid: deposit.compute_txid(),
            },
        )
        .await;

    fixture
        .publish_deposits()
        .await
        .expect("bridge-only deposit");
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_request_txid, request.compute_txid());
    assert_eq!(rows[0].deposit_txid, Some(deposit.compute_txid()));
    assert_status(&rows[0], DepositStatus::InProgress);

    // Completion is counted from the reported DT's canonical inclusion on the node.
    let deposit_height = UNSCANNED_HISTORY + 2;
    fixture
        .observe_to(deposit_height + REORG_SAFE_DEPTH - 1)
        .await;
    fixture
        .publish_deposits()
        .await
        .expect("bridge-only completion");
    assert_status(&fixture.rows().await[0], DepositStatus::Complete);
    // A bridge-only status that still determines a visible deposit is kept.
    assert_eq!(fixture.saved_bridge_statuses().await.len(), 1);
}

#[tokio::test]
async fn retired_observer_row_keeps_bridge_reported_status() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let unmined_deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(
            &request,
            BridgeDepositStatus::Complete {
                deposit_txid: unmined_deposit.compute_txid(),
            },
        )
        .await;
    fixture.observe().await;
    fixture.publish_deposits().await.expect("observed request");
    assert_status(&fixture.rows().await[0], DepositStatus::InProgress);

    // Once the request leaves the first-sync window, the observer retires its row.
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(UNSCANNED_HISTORY);
    fixture.observe().await;
    assert!(fixture.bitcoin_observer.observed_all().is_empty());

    // The bridge fallback derives the same deposit: completion without a mined DT stays in
    // progress.
    fixture
        .publish_deposits()
        .await
        .expect("bridge-only request");
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_request_txid, request.compute_txid());
    assert_eq!(rows[0].deposit_txid, None);
    assert_status(&rows[0], DepositStatus::InProgress);
    // The deposit is never terminal, so its bridge status is not retired.
    assert_eq!(
        fixture.saved_bridge_statuses().await,
        vec![deposit_request_outpoint(request.compute_txid())]
    );
}

#[tokio::test]
async fn stale_bridge_only_status_is_retired_again_after_late_response() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(UNSCANNED_HISTORY);
    fixture.observe().await;
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;

    // The observer does not track the request and the failure is past its visibility window.
    fixture.publish_deposits().await.expect("stale failure");
    assert!(fixture.rows().await.is_empty());
    assert!(fixture.saved_bridge_statuses().await.is_empty());

    // A response already in flight restores the status; the next pass retires it again.
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;
    assert_eq!(fixture.saved_bridge_statuses().await.len(), 1);
    fixture.publish_deposits().await.expect("restored failure");
    assert!(fixture.saved_bridge_statuses().await.is_empty());
}

#[tokio::test]
async fn bridge_status_with_observer_row_is_kept_after_expiry() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;

    // The deposit is hidden, but the observer still tracks the request, so its status stays.
    fixture
        .observe_to(REORG_SAFE_DEPTH + RETENTION as u32)
        .await;
    fixture.publish_deposits().await.expect("expired failure");
    assert!(fixture.rows().await.is_empty());
    assert!(fixture
        .bitcoin_observer
        .observed(deposit_request_outpoint(request.compute_txid()))
        .is_some());
    assert_eq!(fixture.saved_bridge_statuses().await.len(), 1);
}

#[tokio::test]
async fn observed_request_replaces_bridge_fallback_row() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::InProgress)
        .await;
    fixture.observe().await;
    fixture.publish_deposits().await.expect("observed request");

    // Both sources know the request; the view holds one row from observer evidence.
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_request_txid, request.compute_txid());
}

#[tokio::test]
async fn persisted_bridge_failure_survives_restart() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;
    // Rebuild monitoring state from persisted records, as after a backend restart.
    fixture.restart_bridge_monitoring();

    fixture.observe_to(REORG_SAFE_DEPTH).await;
    fixture.publish_deposits().await.expect("restored failure");
    assert_status(&fixture.rows().await[0], DepositStatus::Reclaimable);

    fixture
        .observe_to(REORG_SAFE_DEPTH + RETENTION as u32)
        .await;
    fixture.publish_deposits().await.expect("expired failure");
    assert!(fixture.rows().await.is_empty());
}

#[tokio::test]
async fn one_deposit_expires_while_another_remains() {
    let mut fixture = DepositStatusFixture::new();
    let completed = fixture.request(0);
    let silent = fixture.request(1);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&completed, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![completed.clone(), silent.clone()]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit]);

    // The DT at height 2 expires at 12 confirmations; the other request is past its
    // recovery delay but still within retention.
    fixture
        .observe_to(2 + REORG_SAFE_DEPTH + RETENTION as u32 - 1)
        .await;
    fixture.publish_deposits().await.expect("mixed rows");
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_request_txid, silent.compute_txid());
    assert_status(&rows[0], DepositStatus::Reclaimable);
}

#[tokio::test]
async fn reorg_removes_only_orphaned_request() {
    let mut fixture = DepositStatusFixture::new();
    let kept = fixture.request(0);
    let orphaned = fixture.request(1);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![kept.clone()]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![orphaned]);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("two requests");
    assert_eq!(fixture.rows().await.len(), 2);

    // Replace block 2 with an empty block; the request in block 1 is unaffected.
    fixture.bitcoin_observer.bitcoin_source.truncate(1);
    fixture.bitcoin_observer.bitcoin_source.append_empty(1);
    fixture.observe().await;
    fixture.publish_deposits().await.expect("after reorg");
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_request_txid, kept.compute_txid());
}

#[tokio::test]
async fn deposit_completes_after_observer_restart_and_catch_up() {
    let bridge = make_observer_bridge();
    let params = Arc::new(make_bitcoin_params(&[(&bridge, 1)]));
    let request = TestUserWallet::new(TEST_WALLET_SEED).make_request(bridge.params(), 0);
    let source = MockBitcoinSource::default();
    source.append(vec![request.clone()]);
    source.append(vec![bridge.make_deposit(&request, TEST_DEPOSIT_INDEX)]);
    let config = make_bitcoin_observer_config();
    let path = make_unique_db_path("deposit_status_observer_reopen");

    // Observe the DT, then close the observer and its store as on shutdown.
    {
        let db = Arc::new(BitcoinObserverDbSled::open(&path).expect("open DB"));
        let mut observer = BitcoinObserver::new(
            db,
            Arc::new(source.clone()),
            Arc::clone(&params),
            config.clone(),
            OBSERVER_MAX_TX_CONFIRMATIONS,
        );
        observer.poll().await.expect("observe DT");
        assert!(observer.status().caught_up);
    }

    // Blocks arrive while stopped; a new observer catches up from the saved tip.
    source.append_empty(REORG_SAFE_DEPTH - 1);
    let db = Arc::new(BitcoinObserverDbSled::open(&path).expect("reopen DB"));
    let btc_client = Arc::new(source);
    let mut observer = BitcoinObserver::new(
        Arc::clone(&db),
        Arc::clone(&btc_client),
        Arc::clone(&params),
        config,
        OBSERVER_MAX_TX_CONFIRMATIONS,
    );
    observer.poll().await.expect("catch up");
    let (_bitcoin_observer_status_tx, mut bitcoin_observer_status_rx) =
        watch::channel(observer.status().clone());
    let bridge_monitoring = BridgeStatusFixture::from_context(make_context(
        make_deposit_status_config(),
        make_bitcoin_params(&[(&bridge, 1)]),
        btc_client,
        Arc::clone(&db),
        MockBridgeStatusDb::default(),
    ));

    publish_deposits(bridge_monitoring.context(), &mut bitcoin_observer_status_rx)
        .await
        .expect("complete after restart");
    let rows = bridge_monitoring.bridge_status().await.deposits;
    assert_eq!(rows.len(), 1);
    assert_status(&rows[0], DepositStatus::Complete);
    drop((observer, bridge_monitoring, db));
    fs::remove_dir_all(path).expect("remove test DB");
}

#[tokio::test(start_paused = true)]
async fn task_processes_initial_watch_value() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    // Progress is published before the task starts; no later watch change is sent.
    fixture.observe().await;
    let started = Instant::now();
    let _task = fixture.spawn_task();

    let rows = fixture.wait_for_rows(|rows| !rows.is_empty()).await;
    assert_eq!(rows[0].deposit_request_txid, request.compute_txid());
    assert!(Instant::now() - started < fixture.refresh_interval());
}

#[tokio::test(start_paused = true)]
async fn task_retries_failed_lookup_without_new_block() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(UNSCANNED_HISTORY);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit.clone()]);
    fixture.observe().await;
    // A recent reported DT keeps this bridge-only deposit visible.
    fixture
        .record_bridge_status(
            &request,
            BridgeDepositStatus::Complete {
                deposit_txid: deposit.compute_txid(),
            },
        )
        .await;
    fixture
        .btc_client
        .fail_next_lookup
        .store(true, Ordering::SeqCst);
    let started = Instant::now();
    let _task = fixture.spawn_task();

    // The bridge-only lookup fails once; the retry timer recovers before any refresh.
    fixture.wait_for_rows(|rows| !rows.is_empty()).await;
    assert!(!fixture.btc_client.fail_next_lookup.load(Ordering::SeqCst));
    assert!(Instant::now() - started < fixture.refresh_interval());
}

#[tokio::test(start_paused = true)]
async fn task_applies_changed_bridge_status_at_unchanged_tip() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    let started = Instant::now();
    let _task = fixture.spawn_task();
    let rows = fixture.wait_for_rows(|rows| !rows.is_empty()).await;
    assert_status(&rows[0], DepositStatus::InProgress);

    // No block or observer progress follows; the periodic refresh applies the new answer.
    fixture
        .record_bridge_status(&request, BridgeDepositStatus::Reclaimable)
        .await;
    let rows = fixture
        .wait_for_rows(|rows| {
            rows.first()
                .is_some_and(|row| matches!(row.status, DepositStatus::Reclaimable))
        })
        .await;
    assert_eq!(rows.len(), 1);
    assert!(Instant::now() - started >= fixture.refresh_interval());
}

#[test]
fn maximum_retention_does_not_overflow() {
    let fixture = DepositStatusFixture::with_config(
        make_bridge_config(LOCAL_ESPLORA_URL, &[], Some(0))
            .with_deposit_max_tx_confirmations(u64::MAX),
    );
    let row = fixture
        .deposit_info(u64::MAX, None, Some(&BridgeDepositStatus::Reclaimable))
        .expect("retention has not elapsed");
    assert_status(&row, DepositStatus::Reclaimable);
}
