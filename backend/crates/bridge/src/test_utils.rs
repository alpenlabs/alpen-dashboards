//! Shared constants, config, row factories and monitoring fixture for bridge tests.

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use bitcoin::{hashes::Hash, OutPoint, Txid};
pub(crate) use status_config::test_utils::TEST_MAX_CONFIRMATIONS;
use status_config::{
    test_utils::{make_bridge_config, LOCAL_ESPLORA_URL},
    BridgeMonitoringConfig,
};
use strata_bridge_primitives::types::DepositIdx;
use strata_retry::RetryConfig;

use crate::{
    context::BridgeMonitoringContext,
    db::{
        error::{DbError, DbResult},
        status::mock::MockBridgeStatusDb,
        traits::{BridgeStatusDb, WithdrawalIndexerDb},
        types::{BridgeStatusDbSnapshot, DbWithdrawalRequestRow, DepositAnswer},
        withdrawal_index::{mock::MockWithdrawalIndexerDb, test_utils::make_withdrawal_request},
    },
    l1::deposits::deposit_request_outpoint,
    state::{
        BridgeMonitoringState, DepositInfoUpdate, ReimbursementInfoUpdate, WithdrawalInfoUpdate,
    },
    types::{
        BridgeStatus, ChallengeStep, DepositInfo, DepositStatus, ObservedDepositStatusRow,
        ReimbursementInfo, ReimbursementStatus, ReimbursementStatusCursor, WithdrawalInfo,
        WithdrawalPairing, WithdrawalPairingCursor, WithdrawalSeq, WithdrawalStatus,
        WithdrawalStatusCursor,
    },
    withdrawal_indexer::TASK_NAME,
};

/// Monitoring context over mock databases, with setup through production transitions.
pub(crate) struct BridgeStatusFixture {
    context: Arc<BridgeMonitoringContext>,
}

impl Default for BridgeStatusFixture {
    fn default() -> Self {
        Self::new(MockBridgeStatusDb::default())
    }
}

impl BridgeStatusFixture {
    pub(crate) fn new(status_db: impl BridgeStatusDb) -> Self {
        Self::with_dbs(
            make_bridge_config(LOCAL_ESPLORA_URL, &[], None),
            MockWithdrawalIndexerDb::default(),
            status_db,
        )
    }

    pub(crate) fn with_config(config: BridgeMonitoringConfig) -> Self {
        Self::with_dbs(
            config,
            MockWithdrawalIndexerDb::default(),
            MockBridgeStatusDb::default(),
        )
    }

    pub(crate) fn with_dbs(
        config: BridgeMonitoringConfig,
        withdrawal_index_db: impl WithdrawalIndexerDb,
        status_db: impl BridgeStatusDb,
    ) -> Self {
        Self {
            context: Arc::new(
                BridgeMonitoringContext::new(
                    config,
                    Arc::new(withdrawal_index_db),
                    Arc::new(status_db),
                )
                .expect("create bridge monitoring context"),
            ),
        }
    }

    pub(crate) fn context(&self) -> &Arc<BridgeMonitoringContext> {
        &self.context
    }

    pub(crate) fn state(&self) -> &BridgeMonitoringState {
        self.context.state()
    }

    pub(crate) fn status_db(&self) -> &dyn BridgeStatusDb {
        self.context.status_db()
    }

    pub(crate) fn snapshot(&self) -> BridgeStatusDbSnapshot {
        self.status_db()
            .get_status_snapshot()
            .expect("load status snapshot")
    }

    /// Rebuilds the context from a copy of both databases' persisted records.
    pub(crate) fn restart(&mut self) {
        let withdrawal_index_db = self.context.withdrawal_index_db();
        let rows = withdrawal_index_db
            .fetch_withdrawal_requests_from(0, usize::MAX)
            .expect("read indexed withdrawal requests");
        let state = withdrawal_index_db
            .get_indexer_state(TASK_NAME)
            .expect("read indexer state");
        *self = Self::with_dbs(
            self.context.config().clone(),
            MockWithdrawalIndexerDb::from_snapshot(rows, state),
            MockBridgeStatusDb::from_snapshot(self.snapshot()),
        );
    }

    /// Bridge status at the configured confirmation cutoff.
    pub(crate) async fn bridge_status(&self) -> BridgeStatus {
        self.context.bridge_status().await
    }

    pub(crate) fn index_withdrawal_event(&self, seed: u8) {
        self.context
            .withdrawal_index_db()
            .insert_withdrawal_event(&[make_withdrawal_request(seed)])
            .expect("index withdrawal event");
    }

    pub(crate) async fn apply_deposit_update(
        &self,
        deposit_idx: DepositIdx,
        info: DepositInfo,
        confirmations: Option<u64>,
    ) {
        self.state()
            .apply_deposit_info_updates(
                self.status_db(),
                vec![DepositInfoUpdate {
                    deposit_idx,
                    info,
                    confirmations,
                }],
                self.context.config().max_tx_confirmations(),
            )
            .await
            .expect("apply deposit update");
    }

    pub(crate) async fn apply_withdrawal_update(
        &self,
        deposit_idx: DepositIdx,
        info: WithdrawalInfo,
        confirmations: Option<u64>,
    ) {
        self.apply_withdrawal_updates([WithdrawalInfoUpdate {
            deposit_idx,
            info,
            confirmations,
        }])
        .await;
    }

    pub(crate) async fn apply_withdrawal_updates(
        &self,
        updates: impl IntoIterator<Item = WithdrawalInfoUpdate>,
    ) {
        self.state()
            .apply_withdrawal_updates(
                self.status_db(),
                updates.into_iter().collect(),
                self.context.config().max_tx_confirmations(),
            )
            .await
            .expect("apply withdrawal updates");
    }

    pub(crate) async fn apply_reimbursement_update(
        &self,
        deposit_idx: DepositIdx,
        info: ReimbursementInfo,
        confirmations: Option<u64>,
    ) {
        self.state()
            .apply_reimbursement_updates(
                self.status_db(),
                vec![ReimbursementInfoUpdate {
                    deposit_idx,
                    info,
                    confirmations,
                }],
                self.context.config().max_tx_confirmations(),
            )
            .await
            .expect("apply reimbursement update");
    }

    pub(crate) async fn advance_withdrawal_pairings(
        &self,
        deposit_indices: &[DepositIdx],
        deposit_infos: &[(DepositIdx, DepositInfo)],
        requests: &[DbWithdrawalRequestRow],
    ) -> Vec<WithdrawalPairing> {
        self.state()
            .advance_withdrawal_pairings(self.status_db(), deposit_indices, deposit_infos, requests)
            .await
            .expect("advance withdrawal pairings")
    }

    /// Seeds deposit 0 and its completed withdrawal through production transitions.
    pub(crate) async fn seed_completed_withdrawal(&self, confirmations: u64) -> WithdrawalInfo {
        let request = make_withdrawal_request_row(0, 1);
        let info = make_withdrawal_info(1, WithdrawalStatus::Complete);
        self.advance_withdrawal_pairings(
            &[0],
            &[(0, make_deposit_info(DepositStatus::Complete))],
            &[request],
        )
        .await;
        self.apply_withdrawal_update(0, info, Some(confirmations))
            .await;
        info
    }
}

/// Mock status database that fails selected writes once.
#[derive(Default)]
pub(crate) struct FailingStatusWriteDb {
    pub(crate) inner: MockBridgeStatusDb,
    pub(crate) fail_next_deposit_answers: AtomicBool,
    pub(crate) deposit_answer_write_count: AtomicUsize,
    pub(crate) deposit_answer_row_count: AtomicUsize,
    pub(crate) fail_next_pairings: AtomicBool,
    pub(crate) fail_next_pairing_cursor: AtomicBool,
}

impl BridgeStatusDb for FailingStatusWriteDb {
    fn get_status_snapshot(&self) -> DbResult<BridgeStatusDbSnapshot> {
        self.inner.get_status_snapshot()
    }

    fn put_deposit_answers(&self, answers: &[(OutPoint, DepositAnswer)]) -> DbResult<()> {
        if self
            .fail_next_deposit_answers
            .swap(false, Ordering::Relaxed)
        {
            return Err(injected_write_failure());
        }
        self.deposit_answer_write_count
            .fetch_add(1, Ordering::Relaxed);
        self.deposit_answer_row_count
            .fetch_add(answers.len(), Ordering::Relaxed);
        self.inner.put_deposit_answers(answers)
    }

    fn put_withdrawal_info(&self, deposit_idx: DepositIdx, info: &WithdrawalInfo) -> DbResult<()> {
        self.inner.put_withdrawal_info(deposit_idx, info)
    }

    fn del_withdrawal_info(&self, deposit_idx: DepositIdx) -> DbResult<bool> {
        self.inner.del_withdrawal_info(deposit_idx)
    }

    fn put_withdrawal_pairings(&self, pairings: &[WithdrawalPairing]) -> DbResult<()> {
        if self.fail_next_pairings.swap(false, Ordering::Relaxed) {
            return Err(injected_write_failure());
        }
        self.inner.put_withdrawal_pairings(pairings)
    }

    fn del_withdrawal_pairings_range(&self, start: DepositIdx, end: DepositIdx) -> DbResult<()> {
        self.inner.del_withdrawal_pairings_range(start, end)
    }

    fn put_deposit_info_cursor(&self, cursor: DepositIdx) -> DbResult<()> {
        self.inner.put_deposit_info_cursor(cursor)
    }

    fn put_withdrawal_pairing_cursor(&self, cursor: WithdrawalPairingCursor) -> DbResult<()> {
        if self.fail_next_pairing_cursor.swap(false, Ordering::Relaxed) {
            return Err(injected_write_failure());
        }
        self.inner.put_withdrawal_pairing_cursor(cursor)
    }

    fn put_withdrawal_status_cursor(&self, cursor: WithdrawalStatusCursor) -> DbResult<()> {
        self.inner.put_withdrawal_status_cursor(cursor)
    }

    fn put_reimbursement_status_cursor(&self, cursor: ReimbursementStatusCursor) -> DbResult<()> {
        self.inner.put_reimbursement_status_cursor(cursor)
    }
}

fn injected_write_failure() -> DbError {
    DbError::from(sled::Error::Unsupported(
        "injected write failure".to_owned(),
    ))
}

/// Returns a unique temporary database path prefixed by the test name.
pub(crate) fn make_unique_db_path(test_name: &str) -> PathBuf {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("current time must be >= UNIX_EPOCH")
        .as_nanos();
    std::env::temp_dir().join(format!("{test_name}_{}_{}", std::process::id(), now_nanos))
}

pub(crate) fn make_retry_config() -> RetryConfig {
    make_bridge_config(LOCAL_ESPLORA_URL, &[], Some(3)).retry_policy()
}

pub(crate) fn make_deposit_info(status: DepositStatus) -> DepositInfo {
    DepositInfo {
        deposit_request_txid: Txid::from_byte_array([1; 32]),
        deposit_txid: matches!(status, DepositStatus::Complete)
            .then_some(Txid::from_byte_array([2; 32])),
        status,
    }
}

pub(crate) fn make_withdrawal_info(seed: u8, status: WithdrawalStatus) -> WithdrawalInfo {
    WithdrawalInfo {
        withdrawal_request_txid: make_withdrawal_request(seed).tx_hash,
        fulfillment_txid: matches!(status, WithdrawalStatus::Complete)
            .then_some(Txid::from_byte_array([seed.wrapping_add(1); 32])),
        status,
    }
}

pub(crate) fn make_reimbursement_info(seed: u8, status: ReimbursementStatus) -> ReimbursementInfo {
    ReimbursementInfo {
        claim_txid: Txid::from_byte_array([seed; 32]),
        challenge_step: if status == ReimbursementStatus::InProgress {
            ChallengeStep::Claimed
        } else {
            ChallengeStep::NotApplicable
        },
        payout_txid: (status == ReimbursementStatus::Complete)
            .then_some(Txid::from_byte_array([seed.wrapping_add(1); 32])),
        status,
    }
}

pub(crate) fn make_withdrawal_request_row(seq: WithdrawalSeq, seed: u8) -> DbWithdrawalRequestRow {
    DbWithdrawalRequestRow {
        seq,
        request: make_withdrawal_request(seed),
    }
}

/// A published reader row for cache and HTTP tests.
pub(crate) fn make_observed_deposit_status(info: DepositInfo) -> ObservedDepositStatusRow {
    ObservedDepositStatusRow {
        request_outpoint: deposit_request_outpoint(info.deposit_request_txid),
        info,
    }
}
