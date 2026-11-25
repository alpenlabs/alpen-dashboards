//! Bitcoin transaction builders, mock chain and observer fixtures for tests.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use bitcoin::{
    absolute::LockTime,
    blockdata::constants::genesis_block,
    hashes::Hash,
    key::TapTweak,
    secp256k1::{Keypair, Message, Parity, PublicKey, SecretKey, SECP256K1},
    sighash::{Annex, Prevouts, SighashCache, TapSighashType},
    taproot::{ControlBlock, Signature, TapLeafHash},
    transaction::Version,
    Amount, Block, BlockHash, Network, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
    TxMerkleNode, TxOut, Txid, Witness, XOnlyPublicKey,
};
use bitcoind_async_client::error::ClientError;
use musig2::KeyAggContext;
use status_config::{test_utils::TEST_MAX_CONFIRMATIONS, BitcoinObserverConfig};
use strata_asm_proto_bridge_v1_txs::{
    deposit::DepositTxHeaderAux,
    deposit_request::{
        build_deposit_request_spend_info, create_deposit_request_locking_script, parse_drt,
        DrtHeaderAux, DRT_OUTPUT_INDEX,
    },
};
use strata_bridge_tx_graph::transactions::deposit::DepositTx;
use strata_btc_types::BlockHashExt;
use strata_identifiers::L1BlockCommitment;
use strata_l1_txfmt::{MagicBytes, ParseConfig, TagData};
use tokio::sync::watch;

use super::{
    deposits::{deposit_request_outpoint, DepositParams},
    observations::{ObservedDeposit, TransactionInclusion},
    observer::{BitcoinObserver, BitcoinObserverError, BitcoinObserverStatus, ScanOutcome},
    params::BitcoinParams,
    rpc::{BitcoinChainInfo, BitcoinRpcError, BitcoinSource, BitcoinTransaction},
};
use crate::db::{bitcoin_observer::mock::MockBitcoinObserverDb, traits::BitcoinObserverDb};

pub(crate) const TEST_DEPOSIT_INDEX: u32 = 7;
pub(crate) const TEST_DEPOSIT_DESTINATION: &[u8] = b"deposit destination";

pub(crate) const TEST_ANNEX: &[u8] = &[0x50, 1];
pub(crate) const TEST_WALLET_SEED: u8 = 2;
pub(crate) const TEST_MAGIC: MagicBytes = MagicBytes::new(*b"ALPN");
pub(crate) const TEST_DEPOSIT_AMOUNT: Amount = Amount::from_sat(100_000_000);
pub(crate) const TEST_RECOVERY_DELAY: u16 = 144;
const TEST_OPERATOR_KEY_SEED: u8 = 1;
// Valid, distinct Ed25519 identities for params validation; no P2P behavior is simulated.
const TEST_P2P_KEYS: [&str; 3] = [
    "0de7729dcbeb5069136ee4bff1c4f2fd822fe8fbc9b518df434d4f0c6312d8f5",
    "255ab0da6d468a22910a7cf54021763417c63c28bbafd4e2359daf103bb61e9d",
    "5866666666666666666666666666666666666666666666666666666666666666",
];

/// Constructs deposits using the aggregate signing key of a test operator set.
pub(crate) struct BridgeOperatorsFixture {
    params: DepositParams,
    operator_keypairs: Vec<Keypair>,
    covenant_keypair: Keypair,
}

impl Default for BridgeOperatorsFixture {
    fn default() -> Self {
        Self::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY)
    }
}

impl BridgeOperatorsFixture {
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
pub(crate) struct UserWalletFixture {
    keypair: Keypair,
    funding_txid: Txid,
}

impl UserWalletFixture {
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

/// Canonical test blocks and one-shot failures for Bitcoin source queries.
pub(crate) struct MockBitcoinSource {
    blocks: Mutex<Vec<Block>>,
    fetched: Mutex<Vec<u64>>,
    failing_heights: Mutex<BTreeSet<u64>>,
    transaction_overrides:
        Mutex<BTreeMap<Txid, Result<Option<BitcoinTransaction>, BitcoinRpcError>>>,
}

impl MockBitcoinSource {
    pub(crate) fn new() -> Self {
        Self {
            blocks: Mutex::new(vec![genesis_block(Network::Regtest)]),
            fetched: Mutex::new(Vec::new()),
            failing_heights: Mutex::new(BTreeSet::new()),
            transaction_overrides: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn append(&self, transactions: Vec<Transaction>) -> L1BlockCommitment {
        let mut chain = self.blocks.lock().expect("chain");
        let previous = chain.last().expect("genesis");
        let mut block = Block {
            header: previous.header,
            txdata: transactions,
        };
        block.header.prev_blockhash = previous.block_hash();
        block.header.time += 1;
        block.header.nonce += 1;
        block.header.merkle_root = block
            .compute_merkle_root()
            .unwrap_or_else(TxMerkleNode::all_zeros);
        let commitment = L1BlockCommitment::new(
            chain.len().try_into().expect("test height"),
            block.block_hash().to_l1_block_id(),
        );
        chain.push(block);
        commitment
    }

    /// Mines empty blocks on the current branch.
    pub(crate) fn append_empty(&self, count: u64) {
        for _ in 0..count {
            self.append(Vec::new());
        }
    }

    /// Removes descendants so subsequent appends build on the common ancestor.
    pub(crate) fn fork_after(&self, height: usize) {
        let mut chain = self.blocks.lock().expect("chain");
        assert!(height < chain.len(), "fork ancestor must exist");
        chain.truncate(height + 1);
    }

    pub(crate) fn fail_block_once(&self, height: u64) {
        assert!(
            self.failing_heights
                .lock()
                .expect("block faults")
                .insert(height),
            "previous fault at this height must be consumed"
        );
    }

    pub(crate) fn override_transaction_once(
        &self,
        txid: Txid,
        result: Result<Option<BitcoinTransaction>, BitcoinRpcError>,
    ) {
        let previous = self
            .transaction_overrides
            .lock()
            .expect("transaction overrides")
            .insert(txid, result);
        assert!(
            previous.is_none(),
            "previous transaction fault must be consumed"
        );
    }

    pub(crate) fn assert_faults_consumed(&self) {
        assert!(
            self.failing_heights
                .lock()
                .expect("block faults")
                .is_empty(),
            "block fault was not consumed"
        );
        assert!(
            self.transaction_overrides
                .lock()
                .expect("transaction overrides")
                .is_empty(),
            "transaction fault was not consumed"
        );
    }

    pub(crate) fn fetched_blocks(&self) -> Vec<u64> {
        self.fetched.lock().expect("fetched blocks").clone()
    }

    pub(crate) fn block_by_hash(&self, hash: BlockHash) -> Option<Block> {
        self.blocks
            .lock()
            .expect("chain")
            .iter()
            .find(|block| block.block_hash() == hash)
            .cloned()
    }
}

#[async_trait]
impl BitcoinSource for MockBitcoinSource {
    async fn chain_info(&self) -> Result<BitcoinChainInfo, BitcoinRpcError> {
        let chain = self.blocks.lock().expect("chain");
        Ok(BitcoinChainInfo {
            blocks: chain.len() as u64 - 1,
            bestblockhash: chain.last().expect("tip").block_hash(),
            chain: "regtest".into(),
        })
    }

    async fn block_hash(&self, height: u64) -> Result<BlockHash, BitcoinRpcError> {
        self.blocks
            .lock()
            .expect("chain")
            .get(height as usize)
            .map(Block::block_hash)
            .ok_or(BitcoinRpcError::Client(ClientError::Server(
                -8,
                "height out of range".into(),
            )))
    }

    async fn block(&self, height: u64) -> Result<Block, BitcoinRpcError> {
        self.fetched.lock().expect("fetched blocks").push(height);
        if self
            .failing_heights
            .lock()
            .expect("block faults")
            .remove(&height)
        {
            return Err(BitcoinRpcError::Client(ClientError::Server(
                -28,
                "node warming up".into(),
            )));
        }
        self.blocks
            .lock()
            .expect("chain")
            .get(height as usize)
            .cloned()
            .ok_or(BitcoinRpcError::Client(ClientError::Server(
                -8,
                "height out of range".into(),
            )))
    }

    async fn transaction(&self, txid: Txid) -> Result<Option<BitcoinTransaction>, BitcoinRpcError> {
        if let Some(result) = self
            .transaction_overrides
            .lock()
            .expect("transaction overrides")
            .remove(&txid)
        {
            return result;
        }
        let chain = self.blocks.lock().expect("chain");
        for (height, block) in chain.iter().enumerate() {
            if let Some((position, tx)) = block
                .txdata
                .iter()
                .enumerate()
                .find(|(_, tx)| tx.compute_txid() == txid)
            {
                return Ok(Some(BitcoinTransaction {
                    tx: tx.clone(),
                    inclusion: TransactionInclusion {
                        block: L1BlockCommitment::new(
                            height.try_into().expect("height"),
                            block.block_hash().to_l1_block_id(),
                        ),
                        position: position.try_into().expect("position"),
                    },
                }));
            }
        }
        Ok(None)
    }
}

/// Real observer with handles to its test chain, database and published progress.
pub(crate) struct ObserverFixture<D = MockBitcoinObserverDb> {
    pub(crate) observer: BitcoinObserver<D, MockBitcoinSource>,
    pub(crate) db: Arc<D>,
    pub(crate) rpc: Arc<MockBitcoinSource>,
    pub(crate) status: watch::Receiver<BitcoinObserverStatus>,
}

impl ObserverFixture<MockBitcoinObserverDb> {
    pub(crate) fn new(params: BitcoinParams) -> Self {
        Self::with_config(params, toml::from_str("").expect("default observer config"))
    }

    pub(crate) fn with_config(params: BitcoinParams, config: BitcoinObserverConfig) -> Self {
        Self::with_db(
            MockBitcoinObserverDb::default(),
            Arc::new(MockBitcoinSource::new()),
            config,
            params,
        )
    }
}

impl<D: BitcoinObserverDb> ObserverFixture<D> {
    pub(crate) fn with_db(
        db: D,
        rpc: Arc<MockBitcoinSource>,
        config: BitcoinObserverConfig,
        params: BitcoinParams,
    ) -> Self {
        let db = Arc::new(db);
        let (status_sender, status) = watch::channel(BitcoinObserverStatus::default());
        let observer = BitcoinObserver::new(
            Arc::clone(&db),
            Arc::clone(&rpc),
            config,
            params,
            TEST_MAX_CONFIRMATIONS,
            status_sender,
        );
        Self {
            observer,
            db,
            rpc,
            status,
        }
    }

    pub(crate) async fn poll(&self) -> Result<ScanOutcome, BitcoinObserverError> {
        self.observer.poll().await
    }

    pub(crate) fn observed(&self, outpoint: OutPoint) -> Option<ObservedDeposit> {
        self.db.get_deposit(outpoint).expect("observed deposit")
    }

    pub(crate) fn observed_all(&self) -> Vec<ObservedDeposit> {
        self.db
            .get_deposits_from(None, usize::MAX)
            .expect("observed deposits")
    }

    pub(crate) fn tip(&self) -> L1BlockCommitment {
        self.db
            .get_observer_state()
            .expect("observer state")
            .expect("initialized state")
            .last_processed_block
            .expect("tip")
    }
}

/// Loads regtest observation parameters for the supplied operator schedule.
pub(crate) fn make_bitcoin_params(schedule: &[(&BridgeOperatorsFixture, u64)]) -> BitcoinParams {
    BitcoinParams::from_toml(&make_params_toml(schedule)).expect("bridge parameters")
}

/// Builds a bridge params document using individual operator keys in signing order.
pub(crate) fn make_params_toml(schedule: &[(&BridgeOperatorsFixture, u64)]) -> String {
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
            previous_output: deposit_request_outpoint(request_tx.compute_txid()),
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
