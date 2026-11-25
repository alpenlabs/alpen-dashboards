//! Historical covenant selection from the bridge's protocol-parameter file.

use std::{collections::BTreeSet, fs, io, path::Path};

use bitcoin::{
    hashes::{sha256, Hash},
    secp256k1::{Parity, PublicKey},
    Network,
};
use musig2::KeyAggContext;
use strata_bridge_common::params::Params;
use strata_l1_txfmt::MagicBytes;

use super::deposits::{DepositError, DepositParams};

#[derive(Debug, thiserror::Error)]
pub enum BitcoinParamsError {
    #[error("cannot read Bitcoin protocol parameters: {0}")]
    Read(#[from] io::Error),
    #[error("invalid bridge protocol parameters: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("cannot serialize Bitcoin protocol parameters: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("cannot aggregate covenant keys at height {0}")]
    Covenant(u64),
    #[error(transparent)]
    Deposit(#[from] DepositError),
}

struct CovenantPeriod {
    start_height: u64,
    deposit_params: Option<DepositParams>,
}

/// Validated deposit parameters for every operator-set activation interval.
/// Requests keep the covenant selected at their inclusion height when spent later.
pub struct BitcoinParams {
    network: Network,
    magic: MagicBytes,
    genesis_height: u64,
    recovery_delay: u16,
    params_hash: sha256::Hash,
    covenant_periods: Vec<CovenantPeriod>,
}

impl BitcoinParams {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, BitcoinParamsError> {
        Self::from_toml(&fs::read_to_string(path)?)
    }

    pub(super) fn from_toml(input: &str) -> Result<Self, BitcoinParamsError> {
        let params: Params = toml::from_str(input)?;
        let params_hash = sha256::Hash::hash(toml::to_string(&params)?.as_bytes());
        let magic = MagicBytes::new(params.protocol.magic_bytes.into_inner());
        let heights = params
            .keys
            .operators
            .iter()
            .flat_map(|op| {
                [Some(op.activation_height()), op.deactivation_height()]
                    .into_iter()
                    .flatten()
            })
            .collect::<BTreeSet<_>>();
        let mut covenant_periods = Vec::with_capacity(heights.len());
        for height in heights {
            // Match strata-bridge's `CovenantId::from_operator_table`: aggregate keys in
            // operator-index order, lifting each x-only key to even Y.
            let keys = params
                .keys
                .operators
                .active_at(height)
                .map(|op| PublicKey::from_x_only_public_key(op.covenant_key(), Parity::Even))
                .collect::<Vec<_>>();
            let deposit = if keys.is_empty() {
                None
            } else {
                let context =
                    KeyAggContext::new(keys).map_err(|_| BitcoinParamsError::Covenant(height))?;
                let aggregate: PublicKey = context.aggregated_pubkey();
                Some(DepositParams::new(
                    magic,
                    aggregate.x_only_public_key().0,
                    params.protocol.deposit_amount,
                    params.protocol.recovery_delay,
                )?)
            };
            covenant_periods.push(CovenantPeriod {
                start_height: height,
                deposit_params: deposit,
            });
        }
        Ok(Self {
            network: params.network,
            magic,
            genesis_height: params.genesis_height,
            recovery_delay: params.protocol.recovery_delay,
            params_hash,
            covenant_periods,
        })
    }

    pub(crate) fn network(&self) -> Network {
        self.network
    }

    pub(crate) fn magic(&self) -> MagicBytes {
        self.magic
    }

    pub(crate) fn genesis_height(&self) -> u64 {
        self.genesis_height
    }

    pub(crate) fn recovery_delay(&self) -> u16 {
        self.recovery_delay
    }

    pub(crate) fn params_hash(&self) -> sha256::Hash {
        self.params_hash
    }

    /// Returns the deposit parameters active at the given block height.
    pub(crate) fn deposit_params_at(&self, height: u64) -> Option<&DepositParams> {
        self.covenant_periods
            .iter()
            .rev()
            .find(|period| period.start_height <= height)
            .and_then(|period| period.deposit_params.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::Network;

    use super::BitcoinParams;
    use crate::l1::deposits::{DepositParser, DepositSpend};
    use crate::l1::test_utils::{
        make_bitcoin_params, make_params_toml, BridgeOperatorsFixture, UserWalletFixture,
        TEST_DEPOSIT_AMOUNT, TEST_DEPOSIT_INDEX, TEST_MAGIC, TEST_RECOVERY_DELAY, TEST_WALLET_SEED,
    };

    #[test]
    fn bitcoin_params_select_the_covenant_active_at_the_request_height() {
        let bridge = BridgeOperatorsFixture::default();
        let replacement = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            bridge.params().recovery_delay(),
            &[4],
        );
        let params = make_bitcoin_params(&[(&bridge, 1), (&replacement, 3)]);
        assert_eq!(params.network(), Network::Regtest);
        assert_eq!(params.genesis_height(), 1);
        assert!(params.deposit_params_at(0).is_none());
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request = user_wallet.make_request(bridge.params(), 0);
        let parser =
            DepositParser::new(params.deposit_params_at(1).expect("first covenant").clone());
        assert!(parser
            .parse_deposit_request(&request)
            .expect("request accepted")
            .is_some());
        let parser = DepositParser::new(
            params
                .deposit_params_at(2)
                .expect("first covenant still active")
                .clone(),
        );
        assert!(parser
            .parse_deposit_request(&request)
            .expect("request accepted")
            .is_some());
        let parser = DepositParser::new(
            params
                .deposit_params_at(3)
                .expect("replacement covenant")
                .clone(),
        );
        assert!(parser.parse_deposit_request(&request).is_err());
    }

    #[test]
    fn bitcoin_params_match_multi_operator_deposit_signatures() {
        let bridge = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            TEST_RECOVERY_DELAY,
            &[1, 2],
        );
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        // The fixture signs with both operators' aggregate secret; TOML carries their individual keys.
        let deposit_tx = bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
        let params = make_bitcoin_params(&[(&bridge, 1)]);
        let parser = DepositParser::new(
            params
                .deposit_params_at(1)
                .expect("active covenant")
                .clone(),
        );
        let request = parser
            .parse_deposit_request(&request_tx)
            .expect("valid request")
            .expect("bridge request");
        assert!(matches!(
            parser.parse_deposit_request_spend(&request, &deposit_tx),
            Ok(Some(DepositSpend::Deposit { txid, deposit_idx }))
                if txid == deposit_tx.compute_txid() && deposit_idx == TEST_DEPOSIT_INDEX
        ));
    }

    #[test]
    fn bitcoin_params_ignore_source_formatting_when_binding_stored_observations() {
        let bridge = BridgeOperatorsFixture::default();
        let original = make_params_toml(&[(&bridge, 1)]);
        let first = BitcoinParams::from_toml(&original).expect("parameters");
        let formatted =
            BitcoinParams::from_toml(&format!("# comment\n{original}\n")).expect("same parameters");
        assert_eq!(first.params_hash(), formatted.params_hash());
        let changed = BitcoinParams::from_toml(
            &original.replace("recovery_delay = 144", "recovery_delay = 145"),
        )
        .expect("changed parameters");
        assert_ne!(first.params_hash(), changed.params_hash());
    }
}
