//! Deposit visibility, snapshot consistency and monitoring tests.

use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use bitcoin::{hashes::Hash, OutPoint, Transaction, Txid};
use status_config::{
    test_utils::{make_bitcoin_observer_config, make_bridge_config, LOCAL_ESPLORA_URL},
    BridgeMonitoringConfig,
};
use strata_bridge_rpc::types::{RpcDepositInfo, RpcDepositStatus};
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
        types::BitcoinObserverState,
        withdrawal_index::mock::MockWithdrawalIndexerDb,
        BitcoinObserverDbSled,
    },
    l1::{
        observations::{BlockObservations, ObservedDeposit},
        observer::{BitcoinObserver, BitcoinObserverStatus},
        params::BitcoinParams,
        rpc::BitcoinSource,
        test_utils::{
            make_bitcoin_params, make_observer_bridge, BitcoinObserverFixture,
            FailingBitcoinObserverDb, MockBitcoinSource, TestUserWallet,
            OBSERVER_MAX_TX_CONFIRMATIONS, OBSERVER_RECOVERY_DELAY, TEST_DEPOSIT_INDEX,
            TEST_WALLET_SEED,
        },
    },
    test_utils::{make_unique_db_path, make_withdrawal_request_row, BridgeStatusFixture},
    types::{DepositInfo, DepositStatus, WithdrawalPairingCursor},
};

const REORG_SAFE_DEPTH: u32 = 6;
const RETENTION: u64 = 6;
/// Blocks after a request that place it well before the observer's first sync.
const UNSCANNED_HISTORY: u32 = 100;

#[tokio::test]
async fn request_does_not_become_reclaimable_before_recovery_timelock() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    fixture.publish_deposits().await.unwrap();
    assert_status(&fixture.rows().await[0], DepositStatus::InProgress);
}

#[tokio::test]
async fn fresh_observer_finds_late_deposit_without_bridge_response() {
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
    fixture.publish_deposits().await.unwrap();
    let rows = fixture.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].deposit_txid, Some(deposit.compute_txid()));
    assert_status(&rows[0], DepositStatus::InProgress);
}

#[tokio::test]
async fn skipped_unspent_drt_does_not_block_later_withdrawal_pairing() {
    let mut fixture = DepositStatusFixture::new();
    let skipped = fixture.request(0);
    let next = fixture.request(1);
    let dt = fixture.bitcoin_observer.bridge.make_deposit(&next, 1);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![skipped.clone(), next.clone()]);
    fixture.bitcoin_observer.bitcoin_source.append(vec![dt]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH);
    fixture.observe().await;
    fixture.publish_deposits().await.unwrap();
    let skipped_row = fixture
        .rows()
        .await
        .into_iter()
        .find(|row| row.deposit_request_txid == skipped.compute_txid())
        .unwrap();
    assert_status(&skipped_row, DepositStatus::InProgress);
    let responses = [
        RpcDepositInfo {
            deposit_idx: 0,
            deposit_request_txid: skipped.compute_txid(),
            status: RpcDepositStatus::Failed {
                reason: "Deposit cap reached".into(),
            },
        },
        RpcDepositInfo {
            deposit_idx: 1,
            deposit_request_txid: next.compute_txid(),
            status: RpcDepositStatus::InProgress,
        },
    ];
    let infos =
        crate::status::pairing_deposit_infos(fixture.bridge_monitoring.context(), &responses).await;
    let pairings = fixture
        .bridge_monitoring
        .advance_withdrawal_pairings(&[0, 1], &infos, &[make_withdrawal_request_row(0, 1)])
        .await;
    assert_eq!(pairings, vec![crate::types::WithdrawalPairing::new(1, 0)]);
    assert_eq!(
        fixture
            .bridge_monitoring
            .state()
            .withdrawal_pairing_cursor()
            .await,
        WithdrawalPairingCursor::new(2, 1)
    );
}

#[tokio::test]
async fn failed_drt_waits_if_observer_is_behind_bitcoin_tip() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    let response = RpcDepositInfo {
        deposit_idx: TEST_DEPOSIT_INDEX,
        deposit_request_txid: request.compute_txid(),
        status: RpcDepositStatus::Failed {
            reason: "Deposit cap reached".into(),
        },
    };
    // A DT can exist beyond the observer's committed tip. Do not skip until caught up.
    let dt = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture.bitcoin_observer.bitcoin_source.append(vec![dt]);
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
    fixture.observe().await;
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
}

#[tokio::test]
async fn observed_dt_takes_precedence_over_failed_bridge_answer() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture.observe().await;
    let response = RpcDepositInfo {
        deposit_idx: TEST_DEPOSIT_INDEX,
        deposit_request_txid: request.compute_txid(),
        status: RpcDepositStatus::Failed {
            reason: "failed".into(),
        },
    };
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::Reclaimable,
    );
    let deposit = fixture
        .bitcoin_observer
        .bridge
        .make_deposit(&request, TEST_DEPOSIT_INDEX);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit.clone()]);
    fixture.observe().await;
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH - 1);
    fixture.observe().await;
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
    fixture.bitcoin_observer.bitcoin_source.append_empty(1);
    fixture.observe().await;
    let info = fixture.pairing_info(&response).await;
    assert_status(&info, DepositStatus::Complete);
    assert_eq!(info.deposit_txid, Some(deposit.compute_txid()));
    // Evidence remains available after the display row is retired.
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(OBSERVER_MAX_TX_CONFIRMATIONS as u32);
    fixture.observe().await;
    assert!(fixture.bitcoin_observer.observed_all().is_empty());
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::Complete,
    );
}

#[tokio::test]
async fn unfailed_bridge_answer_only_skips_after_finalized_reclaim() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(u32::from(OBSERVER_RECOVERY_DELAY) - 1);
    fixture.observe().await;
    let response = RpcDepositInfo {
        deposit_idx: TEST_DEPOSIT_INDEX,
        deposit_request_txid: request.compute_txid(),
        status: RpcDepositStatus::InProgress,
    };
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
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
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH - 1);
    fixture.observe().await;
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
    fixture.bitcoin_observer.bitcoin_source.append_empty(1);
    fixture.observe().await;
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::Reclaimable,
    );
    // A reorg before the observer catches up must make the decision inconclusive.
    fixture
        .bitcoin_observer
        .bitcoin_source
        .truncate(u32::from(OBSERVER_RECOVERY_DELAY));
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH);
    assert_status(
        &fixture.pairing_info(&response).await,
        DepositStatus::InProgress,
    );
}

#[tokio::test]
async fn pairing_cursor_waits_through_supported_reorg() {
    let mut fixture = DepositStatusFixture::new();
    let request = fixture.request(0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![request.clone()]);
    let request_height = 1;
    let deposit = fixture.bitcoin_observer.bridge.make_deposit(&request, 0);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append(vec![deposit]);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH - 1);
    fixture.observe().await;
    let response = RpcDepositInfo {
        deposit_idx: 0,
        deposit_request_txid: request.compute_txid(),
        status: RpcDepositStatus::InProgress,
    };
    let info = fixture.pairing_info(&response).await;
    let requests = [make_withdrawal_request_row(0, 1)];
    assert!(fixture
        .bridge_monitoring
        .advance_withdrawal_pairings(&[0], &[(0, info)], &requests)
        .await
        .is_empty());
    assert_eq!(
        fixture
            .bridge_monitoring
            .state()
            .withdrawal_pairing_cursor()
            .await,
        WithdrawalPairingCursor::default()
    );
    fixture
        .bitcoin_observer
        .bitcoin_source
        .truncate(request_height);
    fixture
        .bitcoin_observer
        .bitcoin_source
        .append_empty(REORG_SAFE_DEPTH);
    fixture.observe().await;
    let info = fixture.pairing_info(&response).await;
    assert!(fixture
        .bridge_monitoring
        .advance_withdrawal_pairings(&[0], &[(0, info)], &requests)
        .await
        .is_empty());
    assert_eq!(
        fixture
            .bridge_monitoring
            .state()
            .withdrawal_pairing_cursor()
            .await,
        WithdrawalPairingCursor::default()
    );
}

/// Bitcoin observer over a mock chain and a monitoring context reading the same storage and chain.
struct DepositStatusFixture {
    bitcoin_observer: BitcoinObserverFixture,
    bitcoin_observer_db: Arc<ReplayingBitcoinObserverDb>,
    bridge_monitoring: BridgeStatusFixture<MockBitcoinSource>,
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
        let btc_client = Arc::new(bitcoin_observer.bitcoin_source.clone());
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
            bitcoin_observer_db,
            bridge_monitoring,
            bitcoin_observer_status_tx,
            bitcoin_observer_status_rx,
        }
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
    ) -> Option<DepositInfo> {
        deposit_info(
            self.bridge_monitoring.context(),
            Txid::all_zeros(),
            request_confirmations,
            spend,
        )
    }

    async fn pairing_info(&self, response: &RpcDepositInfo) -> DepositInfo {
        crate::status::pairing_deposit_infos(
            self.bridge_monitoring.context(),
            std::slice::from_ref(response),
        )
        .await[0]
            .1
    }

    async fn rows(&self) -> Vec<DepositInfo> {
        self.bridge_monitoring.bridge_status().await.deposits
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

    fn get_archived_spend(
        &self,
        outpoint: OutPoint,
    ) -> DbResult<Option<crate::l1::observations::ObservedDepositSpend>> {
        self.inner.get_archived_spend(outpoint)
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
async fn lagging_observation_keeps_deposits_but_invalidates_readiness() {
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

    // Later lag keeps cached deposits but makes them unavailable until refreshed.
    fixture
        .bitcoin_observer_status_tx
        .send_modify(|status| status.caught_up = false);
    assert!(matches!(
        fixture.publish_deposits().await,
        Err(DepositStatusError::NotReady)
    ));
    assert_eq!(fixture.rows().await.len(), 1);
    assert!(!fixture.bridge_monitoring.context().is_status_available());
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

    assert!(matches!(
        fixture.publish_deposits().await,
        Err(DepositStatusError::SnapshotChanged)
    ));
    assert_status(&fixture.rows().await[0], DepositStatus::InProgress);
}

#[test]
fn other_spend_is_hidden() {
    let fixture = DepositStatusFixture::new();
    assert!(fixture
        .deposit_info(1, Some(DepositSpendEvidence::Consumed))
        .is_none());
}

#[test]
fn unconfirmed_request_is_not_displayed() {
    let fixture = DepositStatusFixture::new();
    assert!(fixture.deposit_info(0, None).is_none());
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

#[test]
fn maximum_retention_does_not_overflow() {
    let fixture = DepositStatusFixture::with_config(
        make_bridge_config(LOCAL_ESPLORA_URL, &[], Some(0))
            .with_deposit_max_tx_confirmations(u64::MAX),
    );
    let row = fixture
        .deposit_info(u64::MAX, None)
        .expect("retention has not elapsed");
    assert_status(&row, DepositStatus::Reclaimable);
}
