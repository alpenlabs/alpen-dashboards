//! Construction of deposit requests and signed spends for tests.

use bitcoin::{
    absolute::LockTime,
    hashes::Hash,
    key::TapTweak,
    secp256k1::{Keypair, Message, SecretKey, SECP256K1},
    sighash::{Annex, Prevouts, SighashCache, TapSighashType},
    taproot::{ControlBlock, Signature, TapLeafHash},
    transaction::Version,
    Amount, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness, XOnlyPublicKey,
};
use strata_asm_proto_bridge_v1_txs::{
    deposit::DepositTxHeaderAux,
    deposit_request::{
        build_deposit_request_spend_info, create_deposit_request_locking_script, parse_drt,
        DrtHeaderAux, DRT_OUTPUT_INDEX,
    },
};
use strata_bridge_tx_graph::transactions::deposit::DepositTx;
use strata_l1_txfmt::{MagicBytes, ParseConfig, TagData};

use super::deposits::DepositParams;

pub(crate) const TEST_DEPOSIT_INDEX: u32 = 7;
pub(crate) const TEST_DEPOSIT_DESTINATION: &[u8] = b"deposit destination";

pub(crate) const TEST_ANNEX: &[u8] = &[0x50, 1];
pub(crate) const TEST_WALLET_SEED: u8 = 2;
const TEST_MAGIC: MagicBytes = MagicBytes::new(*b"ALPN");
const TEST_DEPOSIT_AMOUNT: Amount = Amount::from_sat(100_000_000);
const TEST_RECOVERY_DELAY: u16 = 144;
const TEST_COVENANT_KEY_SEED: u8 = 1;

/// Constructs deposits using a test key representing the bridge operators' covenant authority.
pub(crate) struct BridgeOperatorsFixture {
    params: DepositParams,
    covenant_keypair: Keypair,
}

impl Default for BridgeOperatorsFixture {
    fn default() -> Self {
        Self::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY)
    }
}

impl BridgeOperatorsFixture {
    pub(crate) fn new(magic: MagicBytes, deposit_amount: Amount, recovery_delay: u16) -> Self {
        let covenant_keypair = make_keypair(TEST_COVENANT_KEY_SEED);
        let params = DepositParams::new(
            magic,
            covenant_keypair.x_only_public_key().0,
            deposit_amount,
            recovery_delay,
        )
        .expect("deposit parameters");
        Self {
            params,
            covenant_keypair,
        }
    }

    pub(crate) fn params(&self) -> &DepositParams {
        &self.params
    }

    /// Builds a signed deposit transaction spending the supplied request.
    pub(crate) fn make_deposit(&self, request_tx: &Transaction) -> Transaction {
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
            DepositTxHeaderAux::new(TEST_DEPOSIT_INDEX).build_tag_data(),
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
