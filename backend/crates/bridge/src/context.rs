use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use tokio::sync::Notify;
use tokio::time::Duration;

use super::{
    bridge_rpc::RpcClientManager,
    db::traits::{BitcoinObserverDb, BridgeStatusDb, WithdrawalIndexerDb},
    l1::{esplora::EsploraClient, observer::BitcoinObserver, params::BitcoinParams},
    state::BridgeMonitoringState,
    types::BridgeStatus,
};
use status_config::{BitcoinObserverConfig, BridgeMonitoringConfig};

/// Clients, storage and settings shared by Bitcoin observation and bridge monitoring.
pub struct BridgeMonitoringContext<B> {
    config: BridgeMonitoringConfig,
    bitcoin_observer_config: BitcoinObserverConfig,
    params: Arc<BitcoinParams>,
    btc_client: Arc<B>,
    bridge_rpc: RpcClientManager,
    esplora_client: EsploraClient,
    bitcoin_observer_db: Arc<dyn BitcoinObserverDb>,
    status_db: Arc<dyn BridgeStatusDb>,
    withdrawal_index_db: Arc<dyn WithdrawalIndexerDb>,
    state: BridgeMonitoringState,
    initial_status_poll_completed: AtomicBool,
    initial_deposits_published: AtomicBool,
    initial_status_available: Notify,
}

impl<B> BridgeMonitoringContext<B> {
    pub fn new(
        config: BridgeMonitoringConfig,
        bitcoin_observer_config: BitcoinObserverConfig,
        params: Arc<BitcoinParams>,
        btc_client: Arc<B>,
        bitcoin_observer_db: Arc<impl BitcoinObserverDb>,
        status_db: Arc<impl BridgeStatusDb>,
        withdrawal_index_db: Arc<impl WithdrawalIndexerDb>,
    ) -> anyhow::Result<Self> {
        let bridge_rpc = RpcClientManager::new(&config);
        let esplora_client = EsploraClient::new(
            config.esplora_url(),
            config.esplora_request_timeout_s(),
            config.retry_policy(),
        );
        let snapshot = status_db
            .get_status_snapshot()
            .map_err(|e| anyhow::anyhow!("hydrate bridge status state: {e}"))?;
        let state = BridgeMonitoringState::from_snapshot(snapshot);

        Ok(Self {
            config,
            bitcoin_observer_config,
            params,
            btc_client,
            bridge_rpc,
            esplora_client,
            bitcoin_observer_db,
            status_db,
            withdrawal_index_db,
            state,
            initial_status_poll_completed: AtomicBool::new(false),
            initial_deposits_published: AtomicBool::new(false),
            initial_status_available: Notify::new(),
        })
    }

    pub(crate) fn config(&self) -> &BridgeMonitoringConfig {
        &self.config
    }

    pub(crate) fn bitcoin_observer_config(&self) -> &BitcoinObserverConfig {
        &self.bitcoin_observer_config
    }

    pub(crate) fn params(&self) -> &BitcoinParams {
        &self.params
    }

    pub(crate) fn btc_client(&self) -> &B {
        &self.btc_client
    }

    pub(crate) fn bridge_rpc(&self) -> &RpcClientManager {
        &self.bridge_rpc
    }

    pub(crate) fn esplora(&self) -> &EsploraClient {
        &self.esplora_client
    }

    pub(crate) fn bitcoin_observer_db(&self) -> &dyn BitcoinObserverDb {
        self.bitcoin_observer_db.as_ref()
    }

    pub(crate) fn status_db(&self) -> &dyn BridgeStatusDb {
        self.status_db.as_ref()
    }

    pub(crate) fn withdrawal_index_db(&self) -> &dyn WithdrawalIndexerDb {
        self.withdrawal_index_db.as_ref()
    }

    pub(crate) fn state(&self) -> &BridgeMonitoringState {
        &self.state
    }

    /// Marks the first status poll as complete.
    pub(crate) fn mark_initial_status_poll_completed(&self) {
        self.mark_initial_condition(&self.initial_status_poll_completed);
    }

    /// Marks the first deposit statuses from a caught-up observer as published.
    pub(crate) fn mark_initial_deposits_published(&self) {
        self.mark_initial_condition(&self.initial_deposits_published);
    }

    pub(crate) fn initial_status_wait_timeout(&self) -> Duration {
        Duration::from_secs(self.config.initial_status_wait_timeout_s().max(1))
    }

    fn mark_initial_condition(&self, condition: &AtomicBool) {
        // Sequential consistency lets one of two concurrent marks observe both conditions.
        if !condition.swap(true, Ordering::SeqCst) && self.is_status_available() {
            self.initial_status_available.notify_waiters();
        }
    }

    /// Whether the first status poll and the first deposit statuses have both completed.
    pub(crate) fn is_status_available(&self) -> bool {
        self.initial_status_poll_completed.load(Ordering::SeqCst)
            && self.initial_deposits_published.load(Ordering::SeqCst)
    }

    pub(crate) async fn wait_until_initial_status(&self) {
        if self.is_status_available() {
            return;
        }

        let notified = self.initial_status_available.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if self.is_status_available() {
            return;
        }

        notified.await;
    }

    pub(crate) async fn bridge_status(&self) -> BridgeStatus {
        self.state
            .bridge_status(self.config.max_tx_confirmations())
            .await
    }

    /// Observer sharing this context's storage, client, params and settings.
    pub(crate) fn bitcoin_observer(&self) -> BitcoinObserver<dyn BitcoinObserverDb, B> {
        BitcoinObserver::new(
            Arc::clone(&self.bitcoin_observer_db),
            Arc::clone(&self.btc_client),
            Arc::clone(&self.params),
            self.bitcoin_observer_config.clone(),
            self.config.deposit_max_tx_confirmations(),
        )
    }
}

#[cfg(test)]
mod tests {
    use status_config::test_utils::{make_bridge_config, LOCAL_ESPLORA_URL};

    use super::*;
    use crate::{
        db::{status::mock::MockBridgeStatusDb, withdrawal_index::mock::MockWithdrawalIndexerDb},
        l1::{deposits::deposit_request_outpoint, test_utils::MockBitcoinSource},
        test_utils::{make_bridge_context, make_deposit_info},
        types::DepositStatus,
    };

    fn make_context() -> BridgeMonitoringContext<MockBitcoinSource> {
        make_bridge_context(
            make_bridge_config(LOCAL_ESPLORA_URL, &[], None),
            MockWithdrawalIndexerDb::default(),
            MockBridgeStatusDb::default(),
        )
    }

    #[tokio::test]
    async fn bridge_status_returns_cached_deposits() {
        // Store derived deposits, then query them through the context used by HTTP.
        let context = make_context();
        let info = make_deposit_info(DepositStatus::Complete);

        assert!(
            context
                .state()
                .replace_deposits(
                    &Default::default(),
                    [(deposit_request_outpoint(info.deposit_request_txid), info)]
                        .into_iter()
                        .collect(),
                )
                .await
        );

        let status = context.bridge_status().await;

        assert_eq!(status.deposits.len(), 1);
        assert_eq!(
            status.deposits[0].deposit_request_txid,
            info.deposit_request_txid
        );
        assert_eq!(status.deposits[0].deposit_txid, info.deposit_txid);
    }

    #[tokio::test]
    async fn initial_status_wait_times_out_when_unavailable() {
        let context = make_context();

        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            context.wait_until_initial_status()
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn initial_status_waits_for_poll_after_deposits() {
        let context = make_context();

        context.mark_initial_deposits_published();
        assert!(!context.is_status_available());
        context.mark_initial_status_poll_completed();
        assert!(context.is_status_available());
    }

    #[tokio::test]
    async fn initial_status_waits_for_deposits_after_poll() {
        let context = make_context();

        context.mark_initial_status_poll_completed();
        assert!(!context.is_status_available());
        context.mark_initial_deposits_published();
        assert!(context.is_status_available());

        // Readiness latches: repeating either condition does not reset it.
        context.mark_initial_deposits_published();
        assert!(context.is_status_available());
    }

    #[tokio::test]
    async fn initial_status_waiter_wakes_when_last_condition_completes() {
        let context = Arc::new(make_context());
        context.mark_initial_status_poll_completed();
        let waiter = tokio::spawn({
            let context = Arc::clone(&context);
            async move { context.wait_until_initial_status().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        context.mark_initial_deposits_published();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter woke")
            .expect("waiter task");
    }
}
