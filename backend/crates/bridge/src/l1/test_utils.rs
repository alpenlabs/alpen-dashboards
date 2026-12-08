//! Deposit actors, Bitcoin blocks and observer fixtures for tests.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Write,
    io,
    sync::{Arc, Mutex},
};

use bitcoin::{
    absolute::LockTime,
    blockdata::constants::genesis_block,
    hashes::Hash,
    key::TapTweak,
    secp256k1::{Keypair, Message, Parity, PublicKey, SecretKey, SECP256K1},
    sighash::{Annex, Prevouts, SighashCache, TapSighashType},
    taproot::{ControlBlock, Signature, TapLeafHash},
    transaction::Version,
    Amount, Block, BlockHash, Network, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Txid, Witness, XOnlyPublicKey,
};
use bitcoind_async_client::error::ClientError;
use musig2::KeyAggContext;
use status_config::BitcoinObserverConfig;
use strata_asm_proto_bridge_txs::{
    deposit::DepositTxHeaderAux,
    deposit_request::{
        build_deposit_request_spend_info, create_deposit_request_locking_script, parse_drt,
        DrtHeaderAux, DRT_OUTPUT_INDEX,
    },
};
use strata_bridge_tx_graph::transactions::deposit::DepositTx;
use strata_btc_types::BlockHashExt;
use strata_identifiers::{L1BlockCommitment, L1Height};
use strata_l1_txfmt::{MagicBytes, ParseConfig, TagData};

use super::{
    deposits::DepositParams,
    observations::{BlockObservations, ObservedDeposit},
    observer::{BitcoinObserver, BitcoinObserverError, BitcoinObserverStatus},
    params::BitcoinParams,
    rpc::{BitcoinChainInfo, BitcoinRpcError, BitcoinSource, BitcoinTransactionSource},
};
use crate::db::{
    bitcoin_observer::mock::MockBitcoinObserverDb,
    error::{DbError, DbResult},
    traits::BitcoinObserverDb,
    types::BitcoinObserverState,
};

pub(crate) const TEST_DEPOSIT_INDEX: u32 = 7;
pub(crate) const TEST_DEPOSIT_DESTINATION: &[u8] = b"deposit destination";

pub(crate) const TEST_ANNEX: &[u8] = &[0x50, 1];
pub(crate) const TEST_WALLET_SEED: u8 = 2;
pub(crate) const TEST_MAGIC: MagicBytes = MagicBytes::new(*b"ALPN");
pub(crate) const TEST_DEPOSIT_AMOUNT: Amount = Amount::from_sat(100_000_000);
pub(crate) const TEST_RECOVERY_DELAY: u16 = 144;
pub(crate) const OBSERVER_MAX_TX_CONFIRMATIONS: u64 = 12;
// Longer than the default six-block rollback window, while keeping test chains small.
pub(crate) const OBSERVER_RECOVERY_DELAY: u16 = 12;
const TEST_OPERATOR_KEY_SEED: u8 = 1;
// Valid, distinct Ed25519 identities for params validation; no P2P behavior is simulated.
const TEST_P2P_KEYS: [&str; 3] = [
    "0de7729dcbeb5069136ee4bff1c4f2fd822fe8fbc9b518df434d4f0c6312d8f5",
    "255ab0da6d468a22910a7cf54021763417c63c28bbafd4e2359daf103bb61e9d",
    "5866666666666666666666666666666666666666666666666666666666666666",
];

/// Constructs deposits using the aggregate signing key of a test operator set.
pub(crate) struct TestBridgeOperators {
    params: DepositParams,
    operator_keypairs: Vec<Keypair>,
    covenant_keypair: Keypair,
}

impl Default for TestBridgeOperators {
    fn default() -> Self {
        Self::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY)
    }
}

impl TestBridgeOperators {
    pub(crate) fn new(magic: MagicBytes, deposit_amount: Amount, recovery_delay: u16) -> Self {
        Self::with_operator_seeds(
            magic,
            deposit_amount,
            recovery_delay,
            &[TEST_OPERATOR_KEY_SEED],
        )
    }

    pub(crate) fn with_operator_seeds(
        magic: MagicBytes,
        deposit_amount: Amount,
        recovery_delay: u16,
        seeds: &[u8],
    ) -> Self {
        // Production lifts x-only operator keys to even Y; normalize the secrets to match.
        let operator_keypairs = seeds
            .iter()
            .map(|seed| {
                let keypair = make_keypair(*seed);
                let secret = match keypair.x_only_public_key().1 {
                    Parity::Even => keypair.secret_key(),
                    Parity::Odd => keypair.secret_key().negate(),
                };
                Keypair::from_secret_key(SECP256K1, &secret)
            })
            .collect::<Vec<_>>();
        let context = KeyAggContext::new(operator_keypairs.iter().map(Keypair::public_key))
            .expect("operator key aggregation");
        let aggregate_secret: SecretKey = context
            .aggregated_seckey(
                operator_keypairs
                    .iter()
                    .map(|keypair| keypair.secret_key().into()),
            )
            .expect("aggregate operator secret");
        let covenant_keypair = Keypair::from_secret_key(SECP256K1, &aggregate_secret);
        let aggregate_public: PublicKey = context.aggregated_pubkey();
        let params = DepositParams::new(
            magic,
            aggregate_public.x_only_public_key().0,
            deposit_amount,
            recovery_delay,
        )
        .expect("deposit parameters");
        Self {
            params,
            operator_keypairs,
            covenant_keypair,
        }
    }

    pub(crate) fn params(&self) -> &DepositParams {
        &self.params
    }

    /// Builds a signed deposit transaction spending the supplied request.
    pub(crate) fn make_deposit(&self, request_tx: &Transaction, deposit_idx: u32) -> Transaction {
        let mut tx = make_request_spend(request_tx);
        tx.output = vec![
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::new(),
            },
            TxOut {
                value: self.params.deposit_amount(),
                script_pubkey: ScriptBuf::new_p2tr(SECP256K1, self.params.covenant_key(), None),
            },
        ];
        set_header(
            &mut tx,
            self.params.magic(),
            DepositTxHeaderAux::new(deposit_idx).build_tag_data(),
        );
        self.sign_key_spend(request_tx, &mut tx, None);
        tx
    }

    /// Signs the first input via the covenant key path, setting its sequence to `Sequence::MAX`.
    pub(crate) fn sign_key_spend(
        &self,
        request_tx: &Transaction,
        tx: &mut Transaction,
        annex: Option<&[u8]>,
    ) {
        tx.input[0].sequence = Sequence::MAX;
        let prevouts = [request_tx.output[DRT_OUTPUT_INDEX].clone()];
        let sighash = SighashCache::new(&*tx)
            .taproot_signature_hash(
                0,
                &Prevouts::All(&prevouts),
                annex.map(|bytes| Annex::new(bytes).expect("test annex")),
                None,
                TapSighashType::Default,
            )
            .expect("key-spend signature hash");
        let request = parse_drt(request_tx).expect("request header");
        let spend_info = build_deposit_request_spend_info(
            request.header_aux().recovery_pk(),
            self.params.covenant_key(),
            self.params.recovery_delay(),
        );
        let keypair = self
            .covenant_keypair
            .tap_tweak(SECP256K1, spend_info.merkle_root());
        let signature = SECP256K1.sign_schnorr_no_aux_rand(
            &Message::from_digest(sighash.to_byte_array()),
            keypair.as_keypair(),
        );
        tx.input[0].witness = Witness::from_slice(&[signature.as_ref()]);
        if let Some(annex) = annex {
            tx.input[0].witness.push(annex);
        }
        // Verify the final witness against the actual request output, including any annex.
        let witness = &tx.input[0].witness;
        let signature = Signature::from_slice(witness.nth(0).expect("covenant signature"))
            .expect("Taproot signature");
        let sighash = SighashCache::new(&*tx)
            .taproot_signature_hash(
                0,
                &Prevouts::All(&prevouts),
                witness
                    .taproot_annex()
                    .map(|bytes| Annex::new(bytes).expect("test annex")),
                None,
                signature.sighash_type,
            )
            .expect("final key-spend signature hash");
        let output_key = XOnlyPublicKey::from_slice(&prevouts[0].script_pubkey.as_bytes()[2..])
            .expect("request Taproot output key");
        SECP256K1
            .verify_schnorr(
                &signature.signature,
                &Message::from_digest(sighash.to_byte_array()),
                &output_key,
            )
            .expect("covenant signature verifies against the request output");
    }
}

/// A user wallet that constructs deposit requests and signs their recovery spends.
pub(crate) struct TestUserWallet {
    keypair: Keypair,
    funding_txid: Txid,
}

impl TestUserWallet {
    pub(crate) fn new(seed: u8) -> Self {
        Self {
            keypair: make_keypair(seed),
            funding_txid: Txid::from_byte_array([seed; 32]),
        }
    }

    /// Builds a DRT with a synthetic, unsigned funding input.
    pub(crate) fn make_request(&self, params: &DepositParams, funding_vout: u32) -> Transaction {
        let recovery_pubkey = self.keypair.x_only_public_key().0;
        let mut aux = recovery_pubkey.serialize().to_vec();
        aux.extend_from_slice(TEST_DEPOSIT_DESTINATION);
        let header = DrtHeaderAux::from_aux_data(&aux).expect("request auxiliary data");
        let mut request_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(self.funding_txid, funding_vout),
                ..Default::default()
            }],
            output: vec![
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::new(),
                },
                TxOut {
                    value: DepositTx::drt_required(params.deposit_amount()),
                    script_pubkey: create_deposit_request_locking_script(
                        header.recovery_pk(),
                        params.covenant_key(),
                        params.recovery_delay(),
                    ),
                },
            ],
        };
        set_header(&mut request_tx, params.magic(), header.build_tag_data());
        request_tx
    }

    /// Builds a signed recovery transaction spending the supplied request back to this wallet.
    pub(crate) fn make_reclaim(
        &self,
        request_tx: &Transaction,
        params: &DepositParams,
        annex: Option<&[u8]>,
    ) -> Transaction {
        let mut tx = make_request_spend(request_tx);
        tx.output.push(TxOut {
            value: params.deposit_amount(),
            script_pubkey: ScriptBuf::new_p2tr(SECP256K1, self.keypair.x_only_public_key().0, None),
        });
        self.sign_reclaim(request_tx, params, &mut tx, annex);
        tx
    }

    /// Signs the first input's recovery path, setting its sequence to `params.recovery_delay()`.
    pub(crate) fn sign_reclaim(
        &self,
        request_tx: &Transaction,
        params: &DepositParams,
        tx: &mut Transaction,
        annex: Option<&[u8]>,
    ) {
        tx.input[0].sequence = Sequence::from_height(params.recovery_delay());
        let spend_info = build_deposit_request_spend_info(
            &self.keypair.x_only_public_key().0.serialize(),
            params.covenant_key(),
            params.recovery_delay(),
        );
        let script_ver = spend_info
            .script_map()
            .keys()
            .next()
            .expect("recovery leaf");
        let prevouts = [request_tx.output[DRT_OUTPUT_INDEX].clone()];
        let sighash = SighashCache::new(&*tx)
            .taproot_signature_hash(
                0,
                &Prevouts::All(&prevouts),
                annex.map(|bytes| Annex::new(bytes).expect("test annex")),
                Some((
                    TapLeafHash::from_script(&script_ver.0, script_ver.1),
                    u32::MAX,
                )),
                TapSighashType::Default,
            )
            .expect("recovery signature hash");
        let signature = SECP256K1.sign_schnorr_no_aux_rand(
            &Message::from_digest(sighash.to_byte_array()),
            &self.keypair,
        );
        let control = spend_info
            .control_block(script_ver)
            .expect("recovery control block");
        tx.input[0].witness = Witness::from_slice(&[
            signature.as_ref(),
            script_ver.0.as_bytes(),
            &control.serialize(),
        ]);
        if let Some(annex) = annex {
            tx.input[0].witness.push(annex);
        }
        // A valid recovery signature also needs a script/control block committed by the DRT.
        let witness = &tx.input[0].witness;
        let leaf = witness.taproot_leaf_script().expect("recovery leaf");
        let control = ControlBlock::decode(
            witness
                .taproot_control_block()
                .expect("recovery control block"),
        )
        .expect("valid control block");
        let output_key = XOnlyPublicKey::from_slice(&prevouts[0].script_pubkey.as_bytes()[2..])
            .expect("request Taproot output key");
        assert!(
            control.verify_taproot_commitment(SECP256K1, output_key, leaf.script),
            "recovery path commits to the request output"
        );

        // Recompute the signature hash from the final witness so the annex is checked too.
        let signature = Signature::from_slice(witness.nth(0).expect("recovery signature"))
            .expect("Taproot signature");
        let sighash = SighashCache::new(&*tx)
            .taproot_signature_hash(
                0,
                &Prevouts::All(&prevouts),
                witness
                    .taproot_annex()
                    .map(|bytes| Annex::new(bytes).expect("test annex")),
                Some((
                    TapLeafHash::from_script(leaf.script, leaf.version),
                    u32::MAX,
                )),
                signature.sighash_type,
            )
            .expect("final recovery signature hash");
        SECP256K1
            .verify_schnorr(
                &signature.signature,
                &Message::from_digest(sighash.to_byte_array()),
                &self.keypair.x_only_public_key().0,
            )
            .expect("recovery signature verifies against the user's key");
    }
}

/// Active Bitcoin chain with one-shot block-read failures or replacement responses.
#[derive(Debug, Clone)]
pub(crate) struct MockBitcoinSource {
    chain: Arc<Mutex<TestBitcoinChain>>,
}

#[derive(Debug)]
struct TestBitcoinChain {
    blocks: Vec<Block>,
    next_nonce: u32,
    block_replies: BTreeMap<L1Height, VecDeque<Result<Block, BitcoinRpcError>>>,
}

impl Default for MockBitcoinSource {
    fn default() -> Self {
        Self {
            chain: Arc::new(Mutex::new(TestBitcoinChain {
                blocks: vec![genesis_block(Network::Regtest)],
                next_nonce: 1,
                block_replies: BTreeMap::new(),
            })),
        }
    }
}

impl MockBitcoinSource {
    /// Appends a block with a coinbase and valid transaction and witness commitments.
    pub(crate) fn append(&self, transactions: Vec<Transaction>) -> Block {
        let mut chain = self.chain.lock().expect("test chain");
        let height = L1Height::try_from(chain.blocks.len()).expect("test height");
        let parent = chain.blocks.last().expect("genesis").block_hash();
        let block = make_bitcoin_block(parent, height, chain.next_nonce, transactions);
        chain.next_nonce += 1;
        chain.blocks.push(block.clone());
        block
    }

    pub(crate) fn append_empty(&self, count: u32) {
        for _ in 0..count {
            self.append(Vec::new());
        }
    }

    /// Removes the active suffix; subsequent appends form a different branch.
    pub(crate) fn truncate(&self, tip: L1Height) {
        self.chain
            .lock()
            .expect("test chain")
            .blocks
            .truncate(tip as usize + 1);
    }

    pub(crate) fn block(&self, height: L1Height) -> Block {
        self.chain.lock().expect("test chain").blocks[height as usize].clone()
    }

    pub(crate) fn reply_once(&self, height: L1Height, reply: Result<Block, BitcoinRpcError>) {
        self.chain
            .lock()
            .expect("test chain")
            .block_replies
            .entry(height)
            .or_default()
            .push_back(reply);
    }

    pub(crate) fn assert_faults_consumed(&self) {
        assert!(self
            .chain
            .lock()
            .expect("test chain")
            .block_replies
            .values()
            .all(VecDeque::is_empty));
    }
}

impl BitcoinSource for MockBitcoinSource {
    async fn get_chain_info(&self) -> Result<BitcoinChainInfo, BitcoinRpcError> {
        let chain = self.chain.lock().expect("test chain");
        Ok(BitcoinChainInfo {
            network: Network::Regtest,
            tip: L1BlockCommitment::new(
                (chain.blocks.len() - 1) as L1Height,
                chain
                    .blocks
                    .last()
                    .expect("genesis")
                    .block_hash()
                    .to_l1_block_id(),
            ),
        })
    }

    async fn get_block_hash(&self, height: L1Height) -> Result<BlockHash, BitcoinRpcError> {
        self.chain
            .lock()
            .expect("test chain")
            .blocks
            .get(height as usize)
            .map(Block::block_hash)
            .ok_or_else(|| ClientError::Server(-8, "height beyond tip".into()).into())
    }

    async fn get_block_at(&self, height: L1Height) -> Result<Block, BitcoinRpcError> {
        let mut chain = self.chain.lock().expect("test chain");
        if let Some(reply) = chain
            .block_replies
            .get_mut(&height)
            .and_then(VecDeque::pop_front)
        {
            return reply;
        }
        chain
            .blocks
            .get(height as usize)
            .cloned()
            .ok_or_else(|| ClientError::Server(-8, "height beyond tip".into()).into())
    }
}

impl BitcoinTransactionSource for MockBitcoinSource {
    async fn get_transaction_block(
        &self,
        txid: Txid,
    ) -> Result<Option<L1BlockCommitment>, BitcoinRpcError> {
        let chain = self.chain.lock().expect("test chain");
        Ok(chain.blocks.iter().enumerate().find_map(|(height, block)| {
            block
                .txdata
                .iter()
                .any(|tx| tx.compute_txid() == txid)
                .then(|| {
                    L1BlockCommitment::new(
                        L1Height::try_from(height).expect("test height"),
                        block.block_hash().to_l1_block_id(),
                    )
                })
        }))
    }
}

/// Point at which a one-shot block write fails.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BlockWriteFailure {
    BeforeCommit,
    AfterCommit,
}

/// Observer storage with narrowly scoped, one-shot persistence failures.
#[derive(Debug, Clone, Default)]
pub(crate) struct FailingBitcoinObserverDb {
    inner: Arc<MockBitcoinObserverDb>,
    faults: Arc<Mutex<ObserverDbFaults>>,
}

#[derive(Debug, Default)]
struct ObserverDbFaults {
    block_write: Option<BlockWriteFailure>,
    prune: bool,
    deposit_deletion: bool,
    missing_state: bool,
}

impl FailingBitcoinObserverDb {
    pub(crate) fn fail_block_write(&self, failure: BlockWriteFailure) {
        let mut faults = self.faults.lock().expect("DB faults");
        assert!(
            faults.block_write.replace(failure).is_none(),
            "unconsumed write fault"
        );
    }

    pub(crate) fn fail_prune(&self) {
        let mut faults = self.faults.lock().expect("DB faults");
        assert!(!faults.prune, "unconsumed prune fault");
        faults.prune = true;
    }

    pub(crate) fn fail_deposit_deletion(&self) {
        let mut faults = self.faults.lock().expect("DB faults");
        assert!(!faults.deposit_deletion, "unconsumed deletion fault");
        faults.deposit_deletion = true;
    }

    /// Simulates state disappearing after initialization without modifying the shared mock.
    pub(crate) fn hide_state_once(&self) {
        self.faults.lock().expect("DB faults").missing_state = true;
    }

    pub(crate) fn assert_faults_consumed(&self) {
        let faults = self.faults.lock().expect("DB faults");
        assert!(
            faults.block_write.is_none()
                && !faults.prune
                && !faults.deposit_deletion
                && !faults.missing_state
        );
    }
}

impl BitcoinObserverDb for FailingBitcoinObserverDb {
    fn get_observer_state(&self) -> DbResult<Option<BitcoinObserverState>> {
        if std::mem::take(&mut self.faults.lock().expect("DB faults").missing_state) {
            return Ok(None);
        }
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
        self.inner.get_deposits()
    }

    fn del_deposits(&self, outpoints: &[OutPoint], state: &BitcoinObserverState) -> DbResult<()> {
        if std::mem::take(&mut self.faults.lock().expect("DB faults").deposit_deletion) {
            return Err(make_db_io_error());
        }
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
        let fault = self.faults.lock().expect("DB faults").block_write.take();
        if matches!(fault, Some(BlockWriteFailure::BeforeCommit)) {
            return Err(make_db_io_error());
        }
        self.inner.put_block_observations(block, state)?;
        if matches!(fault, Some(BlockWriteFailure::AfterCommit)) {
            return Err(make_db_io_error());
        }
        Ok(())
    }

    fn del_block_observations(
        &self,
        block: L1BlockCommitment,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        self.inner.del_block_observations(block, state)
    }

    fn prune_block_observations_to_height(&self, height: L1Height) -> DbResult<()> {
        if std::mem::take(&mut self.faults.lock().expect("DB faults").prune) {
            return Err(make_db_io_error());
        }
        self.inner.prune_block_observations_to_height(height)
    }
}

/// Deposit actors and a real observer over a controllable chain and shared storage.
pub(crate) struct BitcoinObserverFixture {
    pub(crate) bridge: TestBridgeOperators,
    pub(crate) user_wallet: TestUserWallet,
    pub(crate) bitcoin_source: MockBitcoinSource,
    pub(crate) db: Arc<FailingBitcoinObserverDb>,
    pub(crate) observer: BitcoinObserver<FailingBitcoinObserverDb, MockBitcoinSource>,
}

impl BitcoinObserverFixture {
    pub(crate) fn new(
        bridge: TestBridgeOperators,
        user_wallet: TestUserWallet,
        params: BitcoinParams,
        config: BitcoinObserverConfig,
    ) -> Self {
        let bitcoin_source = MockBitcoinSource::default();
        let db = Arc::new(FailingBitcoinObserverDb::default());
        let observer = BitcoinObserver::new(
            Arc::clone(&db),
            Arc::new(bitcoin_source.clone()),
            Arc::new(params),
            config,
            OBSERVER_MAX_TX_CONFIRMATIONS,
        );
        Self {
            bridge,
            user_wallet,
            bitcoin_source,
            db,
            observer,
        }
    }

    /// Replaces the observer over the same DB and Bitcoin source, as after a process restart.
    pub(crate) fn restart(&mut self, params: BitcoinParams, config: BitcoinObserverConfig) {
        self.observer = BitcoinObserver::new(
            Arc::clone(&self.db),
            Arc::new(self.bitcoin_source.clone()),
            Arc::new(params),
            config,
            OBSERVER_MAX_TX_CONFIRMATIONS,
        );
    }

    pub(crate) async fn poll(&mut self) -> Result<BitcoinObserverStatus, BitcoinObserverError> {
        self.observer.poll().await?;
        Ok(self.observer.status().clone())
    }

    pub(crate) fn observed(&self, outpoint: OutPoint) -> Option<ObservedDeposit> {
        self.db.get_deposit(outpoint).expect("deposit row")
    }

    pub(crate) fn observed_all(&self) -> Vec<ObservedDeposit> {
        self.db.get_deposits().expect("deposit rows")
    }
}

/// Builds block commitments without simulating mining or wallet funding validation.
pub(crate) fn make_bitcoin_block(
    parent: BlockHash,
    height: L1Height,
    nonce: u32,
    transactions: Vec<Transaction>,
) -> Block {
    let mut block = genesis_block(Network::Regtest);
    block.header.prev_blockhash = parent;
    block.header.time += height;
    block.header.nonce = nonce;
    let coinbase = &mut block.txdata[0];
    coinbase.input[0].script_sig = ScriptBuf::builder()
        .push_int(i64::from(height))
        .into_script();
    coinbase.input[0].witness = Witness::from_slice(&[[0u8; 32]]);
    block.txdata.extend(transactions);
    let commitment =
        Block::compute_witness_commitment(&block.witness_root().expect("witness root"), &[0; 32]);
    let mut script = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    script.extend_from_slice(commitment.as_byte_array());
    block.txdata[0].output.push(TxOut {
        value: Amount::ZERO,
        script_pubkey: ScriptBuf::from_bytes(script),
    });
    block.header.merkle_root = block.compute_merkle_root().expect("transaction root");
    assert!(block.check_merkle_root() && block.check_witness_commitment());
    block
}

fn make_db_io_error() -> DbError {
    sled::Error::Io(io::Error::other("injected observer storage failure")).into()
}

/// Bridge operators with the observer tests' recovery delay.
pub(crate) fn make_observer_bridge() -> TestBridgeOperators {
    TestBridgeOperators::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, OBSERVER_RECOVERY_DELAY)
}

/// Loads observation parameters from the test operator schedule.
pub(crate) fn make_bitcoin_params(schedule: &[(&TestBridgeOperators, L1Height)]) -> BitcoinParams {
    BitcoinParams::from_toml(&make_params_toml(schedule)).expect("bridge parameters")
}

/// Builds a bridge params document with operator indices in schedule order.
pub(crate) fn make_params_toml(schedule: &[(&TestBridgeOperators, L1Height)]) -> String {
    let (first_bridge, _) = schedule.first().expect("at least one operator set");
    let params = first_bridge.params();
    let admin_key = first_bridge.operator_keypairs[0].x_only_public_key().0;
    let mut document = format!(
        r#"
network = "regtest"
genesis_height = 1
[keys.admin]
pubkeys = ["{admin_key}"]
threshold = 1
[protocol]
bury_depth = 6
magic_bytes = "{}"
deposit_amount = {}
stake_amount = 10000000
operator_fee = 1000
sweep_fee_rate = 10
recovery_delay = {}
contest_timelock = 144
proof_timelock = 144
ack_timelock = 432
nack_timelock = 144
contested_payout_timelock = 1008
unstaking_timelock = 2016
"#,
        params.magic().as_str().expect("test network magic"),
        params.deposit_amount().to_sat(),
        params.recovery_delay()
    );
    let mut operator_index = 0;
    for (period, (bridge, height)) in schedule.iter().enumerate() {
        for keypair in &bridge.operator_keypairs {
            let covenant_key = keypair.x_only_public_key().0;
            let p2p_key = TEST_P2P_KEYS
                .get(operator_index)
                .expect("add a TEST_P2P_KEYS entry for each operator in the test schedule");
            writeln!(
                document,
                r#"
[[keys.operators]]
index = {operator_index}
covenant_key = "{covenant_key}"
p2p_key = "{p2p_key}"
payout_descriptor = "04{covenant_key}"
activation_height = {height}"#
            )
            .expect("operator TOML");
            if let Some((_, next_height)) = schedule.get(period + 1) {
                writeln!(document, "deactivation_height = {next_height}")
                    .expect("deactivation height");
            }
            operator_index += 1;
        }
    }
    document
}

/// Builds an unsigned request spend; the caller supplies its outputs and witness.
pub(crate) fn make_request_spend(request_tx: &Transaction) -> Transaction {
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(request_tx.compute_txid(), DRT_OUTPUT_INDEX as u32),
            sequence: Sequence::MAX,
            ..Default::default()
        }],
        output: Vec::new(),
    }
}

pub(crate) fn make_keypair(seed: u8) -> Keypair {
    let secret = SecretKey::from_slice(&[seed; 32]).expect("test secret key");
    Keypair::from_secret_key(SECP256K1, &secret)
}

pub(crate) fn set_header(tx: &mut Transaction, magic: MagicBytes, tag: TagData) {
    tx.output[0].script_pubkey = ParseConfig::new(magic)
        .encode_script_buf(&tag.as_ref())
        .expect("SPS-50 header");
}
