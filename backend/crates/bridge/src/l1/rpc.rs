//! Bitcoin Core queries for block observation.

use std::{collections::HashMap, future::Future};

use bitcoin::{Block, BlockHash, Network, Txid};
use bitcoind_async_client::{error::ClientError, traits::Reader, Auth, Client};
use reqwest::Url;
use serde::Deserialize;
use status_config::BitcoinConfig;
use strata_btc_types::BlockHashExt;
use strata_identifiers::{L1BlockCommitment, L1Height};
use strata_retry::{retry_with_backoff_async, RetryConfig};
use thiserror::Error;

const RPC_IN_WARMUP: i32 = -28;
// getrawtransaction returns this generic Core error for an unknown transaction.
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;

/// Failure to construct a Bitcoin RPC client.
#[derive(Debug, Error)]
pub enum BitcoinRpcInitError {
    #[error("invalid Bitcoin RPC endpoint; expected HTTP(S) without embedded credentials")]
    Endpoint,

    #[error(transparent)]
    Client(#[from] ClientError),
}

/// Failure to query or validate Bitcoin node data.
#[derive(Debug, Error)]
pub(crate) enum BitcoinRpcError {
    #[error(transparent)]
    Client(#[from] ClientError),

    #[error("Bitcoin node returned an invalid block at height {0}")]
    InvalidBlock(L1Height),

    #[error("Bitcoin node returned a different transaction for {0}")]
    InvalidTransaction(Txid),

    #[error("Bitcoin block height {0} exceeds the supported range")]
    HeightOutOfRange(u64),

    #[error("Bitcoin transaction index is missing or not synced; enable txindex and wait for it to sync")]
    TransactionIndexUnavailable,
}

#[derive(Debug, Deserialize)]
struct IndexInfo {
    synced: bool,
}

#[derive(Debug, Deserialize)]
struct BlockHeaderInfo {
    height: u64,
}

/// Network and fully validated chain tip reported by the node.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BitcoinChainInfo {
    /// Network the node is following.
    pub(crate) network: Network,
    /// Active chain tip.
    pub(crate) tip: L1BlockCommitment,
}

/// Bitcoin reads needed to observe the active chain.
pub(crate) trait BitcoinSource: Send + Sync {
    /// Returns the node's network and active chain tip.
    fn get_chain_info(
        &self,
    ) -> impl Future<Output = Result<BitcoinChainInfo, BitcoinRpcError>> + Send;

    /// Returns the active block hash at the given height.
    fn get_block_hash(
        &self,
        height: L1Height,
    ) -> impl Future<Output = Result<BlockHash, BitcoinRpcError>> + Send;

    /// Fetches the block selected at this height; the active chain may change during the query.
    fn get_block_at(
        &self,
        height: L1Height,
    ) -> impl Future<Output = Result<Block, BitcoinRpcError>> + Send;
}

/// Transaction inclusion lookups on a node with `txindex` enabled.
pub(crate) trait BitcoinTransactionSource: BitcoinSource {
    /// Returns the containing block, or `None` for an unknown or mempool transaction.
    /// The block may be orphaned; canonicality is checked separately.
    fn get_transaction_block(
        &self,
        txid: Txid,
    ) -> impl Future<Output = Result<Option<L1BlockCommitment>, BitcoinRpcError>> + Send;
}

/// Bitcoin Core client with configured request timeouts and bounded retries.
#[derive(Debug)]
pub struct BitcoinRpcClient {
    client: Client,
    retry: RetryConfig,
}

impl BitcoinRpcClient {
    /// Creates a client using the configured endpoint and credentials without contacting the node.
    pub fn new(config: &BitcoinConfig) -> Result<Self, BitcoinRpcInitError> {
        let url = Url::parse(config.rpc_url()).map_err(|_| BitcoinRpcInitError::Endpoint)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(BitcoinRpcInitError::Endpoint);
        }

        let client = Client::new(
            url.into(),
            Auth::UserPass(
                config.rpc_user().to_owned(),
                config.rpc_password().to_owned(),
            ),
            // One request per attempt; the outer policy handles retries, including Core warmup.
            Some(0),
            None,
            Some(config.request_timeout_s()),
        )?;
        Ok(Self {
            client,
            retry: config.retry_policy(),
        })
    }

    /// Returns whether txindex is synced, or `None` when the index is disabled.
    pub async fn transaction_index_status(&self) -> Result<Option<bool>, ClientError> {
        let indexes: HashMap<String, IndexInfo> = self
            .request_with_retry("Bitcoin index info", || {
                self.client.call_raw("getindexinfo", &[])
            })
            .await?;
        Ok(indexes.get("txindex").map(|index| index.synced))
    }

    async fn request_with_retry<T, F, Fut>(
        &self,
        name: &str,
        operation: F,
    ) -> Result<T, ClientError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, ClientError>>,
    {
        let backoff = self.retry.backoff();
        retry_with_backoff_async(name, self.retry.max_retries, &backoff, || async {
            match operation().await {
                Err(error) if is_retryable(&error) => Err(error),
                outcome => Ok(outcome),
            }
        })
        .await?
    }
}

impl BitcoinSource for BitcoinRpcClient {
    async fn get_chain_info(&self) -> Result<BitcoinChainInfo, BitcoinRpcError> {
        let info = self
            .request_with_retry("Bitcoin chain info", || self.client.get_blockchain_info())
            .await?;
        Ok(BitcoinChainInfo {
            network: info.chain,
            tip: L1BlockCommitment::new(info.blocks, info.best_block_hash.to_l1_block_id()),
        })
    }

    async fn get_block_hash(&self, height: L1Height) -> Result<BlockHash, BitcoinRpcError> {
        Ok(self
            .request_with_retry("Bitcoin block hash", || {
                self.client.get_block_hash(u64::from(height))
            })
            .await?)
    }

    async fn get_block_at(&self, height: L1Height) -> Result<Block, BitcoinRpcError> {
        let hash = self.get_block_hash(height).await?;
        let block = self
            .request_with_retry("Bitcoin block", || self.client.get_block(&hash))
            .await?;
        if block.block_hash() != hash
            || !block.check_merkle_root()
            || !block.check_witness_commitment()
        {
            return Err(BitcoinRpcError::InvalidBlock(height));
        }
        Ok(block)
    }
}

impl BitcoinTransactionSource for BitcoinRpcClient {
    async fn get_transaction_block(
        &self,
        txid: Txid,
    ) -> Result<Option<L1BlockCommitment>, BitcoinRpcError> {
        let lookup = || self.client.get_raw_transaction_verbosity_one(&txid);
        let response = match self
            .request_with_retry("Bitcoin transaction", &lookup)
            .await
        {
            Ok(response) => response,
            Err(ClientError::Server(RPC_INVALID_ADDRESS_OR_KEY, _)) => {
                if self.transaction_index_status().await? != Some(true) {
                    return Err(BitcoinRpcError::TransactionIndexUnavailable);
                }
                // Retry after checking the index: it could have finished syncing after the first lookup.
                match self.request_with_retry("Bitcoin transaction", lookup).await {
                    Ok(response) => response,
                    Err(ClientError::Server(RPC_INVALID_ADDRESS_OR_KEY, _)) => return Ok(None),
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        if response.transaction.compute_txid() != txid {
            return Err(BitcoinRpcError::InvalidTransaction(txid));
        }
        let Some(hash) = response.block_hash else {
            return Ok(None);
        };
        let header_args = [serde_json::json!(hash), serde_json::json!(true)];
        let header: BlockHeaderInfo = self
            .request_with_retry("Bitcoin transaction block header", || {
                self.client.call_raw("getblockheader", &header_args)
            })
            .await?;
        let height = L1Height::try_from(header.height)
            .map_err(|_| BitcoinRpcError::HeightOutOfRange(header.height))?;
        Ok(Some(L1BlockCommitment::new(height, hash.to_l1_block_id())))
    }
}

/// Counts canonical inclusion against a fixed tip; newer and orphaned transactions count as zero.
pub(crate) async fn transaction_confirmations(
    source: &impl BitcoinTransactionSource,
    txid: Txid,
    tip: L1BlockCommitment,
) -> Result<u64, BitcoinRpcError> {
    let Some(block) = source.get_transaction_block(txid).await? else {
        return Ok(0);
    };
    if block.height > tip.height
        || source.get_block_hash(block.height).await?.to_l1_block_id() != block.blkid
    {
        return Ok(0);
    }
    Ok(u64::from(tip.height - block.height) + 1)
}

fn is_retryable(error: &ClientError) -> bool {
    error.is_retriable()
        || matches!(
            error,
            ClientError::Server(RPC_IN_WARMUP, _) | ClientError::Status(408 | 429, _)
        )
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use axum::{
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
        Json, Router,
    };
    use bitcoin::{blockdata::constants::genesis_block, consensus::serialize, Network};
    use bitcoind_async_client::error::ClientError;
    use serde_json::{json, Value};
    use status_config::BitcoinConfig;
    use status_utils::test_utils::{TestHttpServer, TestRpcServer};
    use strata_btc_types::BlockHashExt;
    use strata_identifiers::L1BlockCommitment;

    use super::{
        BitcoinChainInfo, BitcoinRpcClient, BitcoinRpcError, BitcoinRpcInitError, BitcoinSource,
        BitcoinTransactionSource,
    };

    use crate::l1::test_utils::{
        make_bitcoin_block, TestBridgeOperators, TestUserWallet, TEST_DEPOSIT_INDEX,
        TEST_WALLET_SEED,
    };

    const TEST_RPC_USER: &str = "test";
    const TEST_RPC_PASSWORD: &str = "password";
    const TEST_AUTHORIZATION: &str = "Basic dGVzdDpwYXNzd29yZA==";

    struct AuthState {
        expected: &'static str,
        attempts: AtomicUsize,
    }

    /// Runs a Bitcoin RPC endpoint that accepts only the expected authorization header.
    struct BitcoinAuthFixture {
        server: TestHttpServer,
        state: Arc<AuthState>,
    }

    impl BitcoinAuthFixture {
        async fn new(expected: &'static str) -> Self {
            let state = Arc::new(AuthState {
                expected,
                attempts: AtomicUsize::new(0),
            });
            let server = TestHttpServer::new(
                Router::new()
                    .route("/", post(authenticated_chain_info))
                    .with_state(state.clone()),
            )
            .await;
            Self { server, state }
        }

        fn attempts(&self) -> usize {
            self.state.attempts.load(Ordering::SeqCst)
        }
    }

    fn make_config(url: &str, max_retries: u16) -> BitcoinConfig {
        serde_json::from_value(json!({
            "rpc_url": url,
            "rpc_user": TEST_RPC_USER,
            "rpc_password": TEST_RPC_PASSWORD,
            "request_timeout_s": 1,
            "retry": {"max_retries": max_retries, "base_delay_ms": 1, "max_delay_ms": 1}
        }))
        .expect("Bitcoin RPC config")
    }

    fn make_client(url: &str, max_retries: u16) -> BitcoinRpcClient {
        BitcoinRpcClient::new(&make_config(url, max_retries)).expect("Bitcoin RPC client")
    }

    fn confirmed_transaction_reply(
        tx: &bitcoin::Transaction,
        block_hash: bitcoin::BlockHash,
    ) -> Value {
        let txid = tx.compute_txid();
        json!({"result": {
            "hex": hex::encode(serialize(tx)), "txid": txid, "hash": txid,
            "size": 10, "vsize": 10, "weight": 40, "version": tx.version.0,
            "locktime": tx.lock_time.to_consensus_u32(), "vin": [], "vout": [],
            "blockhash": block_hash
        }})
    }

    fn make_chain_info() -> Value {
        let block = genesis_block(Network::Regtest);
        json!({
            "chain": "regtest",
            "blocks": 0,
            "headers": 0,
            "bestblockhash": block.block_hash(),
            "bits": format!("{:08x}", block.header.bits.to_consensus()),
            "target": hex::encode(block.header.target().to_be_bytes()),
            "difficulty": block.header.difficulty_float(),
            "time": block.header.time,
            "mediantime": block.header.time,
            "verificationprogress": 1.0,
            "initialblockdownload": false,
            "chainwork": hex::encode(block.header.work().to_be_bytes()),
            "size_on_disk": serialize(&block).len(),
            "pruned": false,
            "warnings": []
        })
    }

    async fn authenticated_chain_info(
        State(state): State<Arc<AuthState>>,
        headers: HeaderMap,
        Json(request): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        state.attempts.fetch_add(1, Ordering::SeqCst);
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(state.expected)
        {
            return (StatusCode::UNAUTHORIZED, Json(Value::Null));
        }
        (
            StatusCode::OK,
            Json(json!({"id": request["id"], "result": make_chain_info(), "error": null})),
        )
    }

    async fn stalled_response(State(attempts): State<Arc<AtomicUsize>>) -> StatusCode {
        attempts.fetch_add(1, Ordering::SeqCst);
        // Keep the connection open without a response so the client's configured timeout expires.
        pending().await
    }

    #[tokio::test]
    async fn bitcoin_rpc_reports_transaction_index_status() {
        for (indexes, expected) in [
            (json!({}), None),
            (json!({"txindex": {"synced": false}}), Some(false)),
            (json!({"txindex": {"synced": true}}), Some(true)),
        ] {
            let server = TestRpcServer::new(vec![json!({"result": indexes})]).await;
            let actual = make_client(server.url(), 0)
                .transaction_index_status()
                .await
                .expect("index status");
            assert_eq!(actual, expected);
            assert_eq!(server.methods(), vec!["getindexinfo"]);
        }
    }

    #[tokio::test]
    async fn bitcoin_rpc_missing_transaction_without_index_is_an_error() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -5, "message": "No such mempool transaction. Use -txindex"}}),
            json!({"result": {}}),
        ])
        .await;
        let txid = genesis_block(Network::Regtest).txdata[0].compute_txid();
        assert!(matches!(
            make_client(server.url(), 0)
                .get_transaction_block(txid)
                .await,
            Err(BitcoinRpcError::TransactionIndexUnavailable)
        ));
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_missing_transaction_with_unsynced_index_is_an_error() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -5, "message": "No such mempool or blockchain transaction"}}),
            json!({"result": {"txindex": {"synced": false, "best_block_height": 10}}}),
        ])
        .await;
        let txid = genesis_block(Network::Regtest).txdata[0].compute_txid();
        assert!(matches!(
            make_client(server.url(), 0)
                .get_transaction_block(txid)
                .await,
            Err(BitcoinRpcError::TransactionIndexUnavailable)
        ));
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_missing_transaction_with_synced_index_is_absent() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -5, "message": "No such mempool or blockchain transaction"}}),
            json!({"result": {"txindex": {"synced": true, "best_block_height": 10}}}),
            json!({"error": {"code": -5, "message": "No such mempool or blockchain transaction"}}),
        ])
        .await;
        let txid = genesis_block(Network::Regtest).txdata[0].compute_txid();
        assert!(make_client(server.url(), 0)
            .get_transaction_block(txid)
            .await
            .expect("transaction lookup")
            .is_none());
        assert_eq!(server.attempts(), 3);
    }

    #[tokio::test]
    async fn bitcoin_rpc_mempool_transaction_found_after_index_sync_has_no_block() {
        let mut tx = genesis_block(Network::Regtest).txdata[0].clone();
        tx.input.clear();
        tx.output.clear();
        let txid = tx.compute_txid();
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -5, "message": "Transaction unavailable"}}),
            json!({"result": {"txindex": {"synced": true}}}),
            json!({"result": {
                "hex": hex::encode(serialize(&tx)), "txid": txid, "hash": txid,
                "size": 10, "vsize": 10, "weight": 40, "version": tx.version.0,
                "locktime": tx.lock_time.to_consensus_u32(), "vin": [], "vout": []
            }}),
        ])
        .await;
        // A found but unconfirmed transaction still has no containing block.
        assert!(make_client(server.url(), 0)
            .get_transaction_block(txid)
            .await
            .expect("transaction lookup")
            .is_none());
        assert_eq!(server.attempts(), 3);
    }

    #[tokio::test]
    async fn bitcoin_rpc_index_info_failure_is_propagated() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -5, "message": "Transaction unavailable"}}),
            json!({"error": {"code": -8, "message": "Index query failed"}}),
        ])
        .await;
        let txid = genesis_block(Network::Regtest).txdata[0].compute_txid();
        assert!(matches!(
            make_client(server.url(), 0)
                .get_transaction_block(txid)
                .await,
            Err(BitcoinRpcError::Client(ClientError::Server(-8, _)))
        ));
    }

    #[tokio::test]
    async fn bitcoin_rpc_confirmed_transaction_uses_block_header() {
        let block = genesis_block(Network::Regtest);
        let mut tx = block.txdata[0].clone();
        tx.input.clear();
        tx.output.clear();
        let hash = block.block_hash();
        let server = TestRpcServer::new(vec![
            confirmed_transaction_reply(&tx, hash),
            json!({"result": {"height": 42}}),
        ])
        .await;
        let result = make_client(server.url(), 0)
            .get_transaction_block(tx.compute_txid())
            .await
            .expect("transaction lookup");
        assert_eq!(
            result,
            Some(L1BlockCommitment::new(42, hash.to_l1_block_id()))
        );
        assert_eq!(
            server.methods(),
            vec!["getrawtransaction", "getblockheader"]
        );
    }

    #[tokio::test]
    async fn bitcoin_rpc_rejects_mismatched_transaction() {
        let block = genesis_block(Network::Regtest);
        let mut tx = block.txdata[0].clone();
        tx.input.clear();
        tx.output.clear();
        let expected = block.txdata[0].compute_txid();
        let server =
            TestRpcServer::new(vec![confirmed_transaction_reply(&tx, block.block_hash())]).await;
        assert!(
            matches!(make_client(server.url(), 0).get_transaction_block(expected).await,
            Err(BitcoinRpcError::InvalidTransaction(txid)) if txid == expected)
        );
        assert_eq!(server.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_rejects_block_height_out_of_range() {
        let block = genesis_block(Network::Regtest);
        let mut tx = block.txdata[0].clone();
        tx.input.clear();
        tx.output.clear();
        let height = u64::from(u32::MAX) + 1;
        let server = TestRpcServer::new(vec![
            confirmed_transaction_reply(&tx, block.block_hash()),
            json!({"result": {"height": height}}),
        ])
        .await;
        assert!(
            matches!(make_client(server.url(), 0).get_transaction_block(tx.compute_txid()).await,
            Err(BitcoinRpcError::HeightOutOfRange(actual)) if actual == height)
        );
    }

    #[test]
    fn bitcoin_rpc_rejects_invalid_endpoints() {
        let config = make_config("not a URL", 1);
        assert!(matches!(
            BitcoinRpcClient::new(&config),
            Err(BitcoinRpcInitError::Endpoint)
        ));
    }

    #[test]
    fn bitcoin_rpc_rejects_non_http_endpoints() {
        let config = make_config("ftp://localhost", 1);
        assert!(matches!(
            BitcoinRpcClient::new(&config),
            Err(BitcoinRpcInitError::Endpoint)
        ));
    }

    #[test]
    fn bitcoin_rpc_rejects_embedded_credentials() {
        let config = make_config("http://user:password@localhost:8332", 1);
        assert!(matches!(
            BitcoinRpcClient::new(&config),
            Err(BitcoinRpcInitError::Endpoint)
        ));
    }

    #[test]
    fn bitcoin_rpc_rejects_empty_password() {
        let config = serde_json::from_value(json!({
            "rpc_url": "http://localhost:8332",
            "rpc_user": TEST_RPC_USER,
            "rpc_password": ""
        }))
        .expect("config with empty password");
        assert!(matches!(
            BitcoinRpcClient::new(&config),
            Err(BitcoinRpcInitError::Client(
                ClientError::MissingUserPassword
            ))
        ));
    }

    #[tokio::test]
    async fn bitcoin_rpc_uses_configured_credentials() {
        let fixture = BitcoinAuthFixture::new(TEST_AUTHORIZATION).await;
        let client = make_client(fixture.server.url(), 1);
        assert_eq!(
            client
                .get_chain_info()
                .await
                .expect("authenticated query")
                .network,
            Network::Regtest
        );
        assert_eq!(fixture.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_does_not_retry_rejected_credentials() {
        let fixture = BitcoinAuthFixture::new("Basic bmV3OnBhc3N3b3Jk").await;
        let error = make_client(fixture.server.url(), 1)
            .get_chain_info()
            .await
            .expect_err("authentication rejected");
        assert!(matches!(
            error,
            BitcoinRpcError::Client(ClientError::Status(401, _))
        ));
        assert_eq!(fixture.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_returns_chain_info() {
        let server = TestRpcServer::new(vec![json!({"result": make_chain_info()})]).await;
        assert_eq!(
            make_client(server.url(), 1)
                .get_chain_info()
                .await
                .expect("chain info"),
            BitcoinChainInfo {
                network: Network::Regtest,
                tip: L1BlockCommitment::new(
                    0,
                    genesis_block(Network::Regtest)
                        .block_hash()
                        .to_l1_block_id()
                ),
            }
        );
        assert_eq!(server.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_recovers_after_node_warmup() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -28, "message": "warming up"}}),
            json!({"result": make_chain_info()}),
        ])
        .await;
        let info = make_client(server.url(), 1)
            .get_chain_info()
            .await
            .expect("recovered node");
        assert_eq!(info.tip.height, 0);
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_returns_warmup_error_after_retry_exhaustion() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -28, "message": "warming up"}}),
        ])
        .await;
        let error = make_client(server.url(), 1)
            .get_chain_info()
            .await
            .expect_err("node still warming up");
        assert!(matches!(
            error,
            BitcoinRpcError::Client(ClientError::Server(-28, _))
        ));
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_respects_disabled_retries() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -28, "message": "warming up"}}),
        ])
        .await;
        let error = make_client(server.url(), 0)
            .get_chain_info()
            .await
            .expect_err("no retry");
        assert!(matches!(
            error,
            BitcoinRpcError::Client(ClientError::Server(-28, _))
        ));
        assert_eq!(server.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_does_not_retry_permanent_rpc_errors() {
        let server = TestRpcServer::new(vec![
            json!({"error": {"code": -8, "message": "Block height out of range"}}),
        ])
        .await;
        let error = make_client(server.url(), 1)
            .get_block_hash(100)
            .await
            .expect_err("unknown height");
        assert!(matches!(
            error,
            BitcoinRpcError::Client(ClientError::Server(-8, _))
        ));
        assert_eq!(server.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_does_not_retry_invalid_chain_info() {
        let server = TestRpcServer::new(vec![json!({"result": {"chain": "regtest"}})]).await;
        let error = make_client(server.url(), 1)
            .get_chain_info()
            .await
            .expect_err("missing chain fields");
        assert!(matches!(
            error,
            BitcoinRpcError::Client(ClientError::Parse(_))
        ));
        assert_eq!(server.attempts(), 1);
    }

    #[tokio::test]
    async fn bitcoin_rpc_times_out_and_exhausts_retries() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let server = TestHttpServer::new(
            Router::new()
                .route("/", post(stalled_response))
                .with_state(attempts.clone()),
        )
        .await;
        let error = make_client(server.url(), 1)
            .get_chain_info()
            .await
            .expect_err("stalled node");
        // The underlying client reports a transport timeout as exhausted inner retries (disabled).
        assert!(matches!(
            error,
            BitcoinRpcError::Client(ClientError::MaxRetriesExceeded(0))
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_returns_block_at_height() {
        let block = genesis_block(Network::Regtest);
        let server = TestRpcServer::new(vec![
            json!({"result": block.block_hash()}),
            json!({"result": hex::encode(serialize(&block))}),
        ])
        .await;
        assert_eq!(
            make_client(server.url(), 1)
                .get_block_at(0)
                .await
                .expect("genesis block"),
            block
        );
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_retries_block_reads() {
        let block = genesis_block(Network::Regtest);
        let server = TestRpcServer::new(vec![
            json!({"result": block.block_hash()}),
            json!({"error": {"code": -28, "message": "warming up"}}),
            json!({"result": hex::encode(serialize(&block))}),
        ])
        .await;
        assert_eq!(
            make_client(server.url(), 1)
                .get_block_at(0)
                .await
                .expect("block after retry"),
            block
        );
        assert_eq!(server.attempts(), 3);
    }

    #[tokio::test]
    async fn bitcoin_rpc_rejects_a_different_block_hash() {
        let block = genesis_block(Network::Regtest);
        let server = TestRpcServer::new(vec![
            json!({"result": genesis_block(Network::Bitcoin).block_hash()}),
            json!({"result": hex::encode(serialize(&block))}),
        ])
        .await;
        assert!(matches!(
            make_client(server.url(), 1).get_block_at(0).await,
            Err(BitcoinRpcError::InvalidBlock(0))
        ));
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_rejects_a_wrong_merkle_root() {
        let mut block = genesis_block(Network::Regtest);
        // Simulate a corrupted response: the header hash is correct, but a transaction changed.
        let hash = block.block_hash();
        block.txdata[0].output[0].value = bitcoin::Amount::ZERO;
        let server = TestRpcServer::new(vec![
            json!({"result": hash}),
            json!({"result": hex::encode(serialize(&block))}),
        ])
        .await;
        assert!(matches!(
            make_client(server.url(), 1).get_block_at(0).await,
            Err(BitcoinRpcError::InvalidBlock(0))
        ));
        assert_eq!(server.attempts(), 2);
    }

    #[tokio::test]
    async fn bitcoin_rpc_accepts_witness_commitment() {
        let bridge = TestBridgeOperators::default();
        let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
        let request = user_wallet.make_request(bridge.params(), 0);
        let deposit = bridge.make_deposit(&request, TEST_DEPOSIT_INDEX);
        let block = make_bitcoin_block(
            genesis_block(Network::Regtest).block_hash(),
            1,
            1,
            vec![request, deposit],
        );
        let server = TestRpcServer::new(vec![
            json!({"result": block.block_hash()}),
            json!({"result": hex::encode(serialize(&block))}),
        ])
        .await;
        assert_eq!(
            make_client(server.url(), 0)
                .get_block_at(1)
                .await
                .expect("witness-bearing block"),
            block
        );
    }

    #[tokio::test]
    async fn bitcoin_rpc_rejects_tampered_witness() {
        let bridge = TestBridgeOperators::default();
        let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
        let request = user_wallet.make_request(bridge.params(), 0);
        let deposit = bridge.make_deposit(&request, TEST_DEPOSIT_INDEX);
        let mut block = make_bitcoin_block(
            genesis_block(Network::Regtest).block_hash(),
            1,
            1,
            vec![request, deposit],
        );
        let hash = block.block_hash();
        // A corrupted witness leaves txids and the header unchanged; only BIP141 catches it.
        block.txdata[2].input[0].witness = bitcoin::Witness::from_slice(&[[0u8; 64]]);
        assert_eq!(block.block_hash(), hash);
        assert!(block.check_merkle_root());
        assert!(!block.check_witness_commitment());
        let server = TestRpcServer::new(vec![
            json!({"result": hash}),
            json!({"result": hex::encode(serialize(&block))}),
        ])
        .await;
        assert!(matches!(
            make_client(server.url(), 0).get_block_at(1).await,
            Err(BitcoinRpcError::InvalidBlock(1))
        ));
    }
}
