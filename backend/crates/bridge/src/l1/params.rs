//! Bridge protocol parameters for Bitcoin observation.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use bitcoin::{
    hashes::{sha256, Hash, HashEngine},
    Network,
};
use musig2::errors::KeyAggError;
use strata_bridge_common::params::Params;
use strata_bridge_primitives::{covenant::CovenantId, operator_table::PublicOperatorTable};
use strata_identifiers::L1Height;
use strata_l1_txfmt::MagicBytes;
use thiserror::Error;

use super::deposits::{DepositError, DepositParams};

const PARAMS_HASH_VERSION: u8 = 1;

/// Errors loading Bitcoin observation parameters.
#[derive(Debug, Error)]
pub(crate) enum BitcoinParamsError {
    #[error("cannot read bridge parameters from {path}: {source}")]
    Read { path: PathBuf, source: io::Error },

    #[error("invalid bridge parameters: {0}")]
    Parse(#[from] toml::de::Error),

    #[error("cannot aggregate covenant keys at height {height}: {source}")]
    Covenant {
        height: L1Height,
        source: KeyAggError,
    },

    #[error("Bitcoin block height {0} exceeds the supported range")]
    HeightOutOfRange(u64),

    #[error(transparent)]
    Deposit(#[from] DepositError),
}

/// Covenant effective from `activation_height` until the next activation.
#[derive(Debug)]
struct CovenantActivation {
    activation_height: L1Height,
    /// `None` when no operator remains active.
    deposit_params: Option<DepositParams>,
}

/// Validated bridge parameters for Bitcoin observation.
#[derive(Debug)]
pub struct BitcoinParams {
    network: Network,
    genesis_height: L1Height,
    recovery_delay: u16,
    params_hash: sha256::Hash,
    covenant_activations: Vec<CovenantActivation>,
}

impl BitcoinParams {
    /// Loads bridge parameters from a TOML file.
    pub fn from_path(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let input = fs::read_to_string(path).map_err(|source| BitcoinParamsError::Read {
            path: path.to_owned(),
            source,
        })?;
        Ok(Self::from_toml(&input)?)
    }

    /// Parses bridge parameters and derives their covenant activations.
    pub(super) fn from_toml(input: &str) -> Result<Self, BitcoinParamsError> {
        let params: Params = toml::from_str(input)?;
        let genesis_height = L1Height::try_from(params.genesis_height)
            .map_err(|_| BitcoinParamsError::HeightOutOfRange(params.genesis_height))?;
        let magic = params.protocol.magic_bytes;
        let covenant_activations = derive_covenant_activations(&params, magic)?;
        let params_hash =
            compute_params_hash(&params, genesis_height, magic, &covenant_activations);

        Ok(Self {
            network: params.network,
            genesis_height,
            recovery_delay: params.protocol.recovery_delay,
            params_hash,
            covenant_activations,
        })
    }

    pub(crate) fn network(&self) -> Network {
        self.network
    }

    pub(crate) fn genesis_height(&self) -> L1Height {
        self.genesis_height
    }

    pub(crate) fn recovery_delay(&self) -> u16 {
        self.recovery_delay
    }

    /// Identifies the parameters that Bitcoin observation depends on.
    pub(crate) fn params_hash(&self) -> sha256::Hash {
        self.params_hash
    }

    /// Returns the deposit parameters active at the given block height.
    pub(crate) fn deposit_params_at(&self, height: L1Height) -> Option<&DepositParams> {
        self.covenant_activations
            .iter()
            .rev()
            .find(|activation| activation.activation_height <= height)
            .and_then(|activation| activation.deposit_params.as_ref())
    }
}

/// Derives a covenant activation at each height where the active operator set changes.
fn derive_covenant_activations(
    params: &Params,
    magic: MagicBytes,
) -> Result<Vec<CovenantActivation>, BitcoinParamsError> {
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
    let mut covenant_activations = Vec::with_capacity(heights.len());
    for height in heights {
        let activation_height =
            L1Height::try_from(height).map_err(|_| BitcoinParamsError::HeightOutOfRange(height))?;
        let entries = params
            .keys
            .operators
            .active_at(height)
            .map(|op| (op.index(), op.p2p_key().clone(), op.covenant_public_key()))
            .collect();
        // The schedule rejects duplicate keys, so no table means no operator is active.
        let deposit_params = match PublicOperatorTable::from_entries(entries) {
            None => None,
            Some(operators) => {
                let covenant =
                    CovenantId::from_operator_table(&operators, height).map_err(|source| {
                        BitcoinParamsError::Covenant {
                            height: activation_height,
                            source,
                        }
                    })?;
                Some(DepositParams::new(
                    magic,
                    covenant.aggregate_pubkey,
                    params.protocol.deposit_amount,
                    params.protocol.recovery_delay,
                )?)
            }
        };
        covenant_activations.push(CovenantActivation {
            activation_height,
            deposit_params,
        });
    }
    Ok(covenant_activations)
}

/// Hashes observation inputs in a versioned, fixed-width encoding, in activation-height order.
fn compute_params_hash(
    params: &Params,
    genesis_height: L1Height,
    magic: MagicBytes,
    covenant_activations: &[CovenantActivation],
) -> sha256::Hash {
    let mut engine = sha256::Hash::engine();
    engine.input(&[PARAMS_HASH_VERSION]);
    engine.input(&params.network.magic().to_bytes());
    engine.input(&genesis_height.to_be_bytes());
    engine.input(&magic.into_inner());
    engine.input(&params.protocol.deposit_amount.to_sat().to_be_bytes());
    engine.input(&params.protocol.recovery_delay.to_be_bytes());
    for activation in covenant_activations {
        engine.input(&activation.activation_height.to_be_bytes());
        match &activation.deposit_params {
            Some(deposit_params) => {
                engine.input(&[1]);
                engine.input(&deposit_params.covenant_key().serialize());
            }
            None => engine.input(&[0]),
        }
    }
    sha256::Hash::from_engine(engine)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use bitcoin::{Amount, Network};
    use strata_identifiers::L1Height;

    use super::{BitcoinParams, BitcoinParamsError};
    use crate::{
        l1::{
            deposits::{DepositError, DepositParser, DepositSpend},
            test_utils::{
                make_bitcoin_params, make_params_toml, TestBridgeOperators, TestUserWallet,
                TEST_DEPOSIT_AMOUNT, TEST_DEPOSIT_INDEX, TEST_MAGIC, TEST_RECOVERY_DELAY,
                TEST_WALLET_SEED,
            },
        },
        test_utils::make_unique_db_path,
    };

    #[test]
    fn bitcoin_params_select_covenant_by_height() {
        let bridge = TestBridgeOperators::default();
        let replacement = TestBridgeOperators::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            bridge.params().recovery_delay(),
            &[4],
        );
        let params = make_bitcoin_params(&[(&bridge, 1), (&replacement, 3)]);
        assert_eq!(params.network(), Network::Regtest);
        assert_eq!(params.genesis_height(), 1);
        assert!(params.deposit_params_at(0).is_none());
        let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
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
        let bridge = TestBridgeOperators::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            TEST_RECOVERY_DELAY,
            &[1, 3],
        );
        let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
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
    fn bitcoin_params_aggregate_in_operator_index_order() {
        let bridge = TestBridgeOperators::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            TEST_RECOVERY_DELAY,
            &[1, 3],
        );
        let input = make_params_toml(&[(&bridge, 1)]);
        let original = BitcoinParams::from_toml(&input).expect("operator schedule");
        let mut document: toml::Table = toml::from_str(&input).expect("parameter document");
        // File order is incidental; operator indices determine the aggregate covenant.
        document["keys"]["operators"]
            .as_array_mut()
            .expect("operators")
            .reverse();
        let reordered =
            BitcoinParams::from_toml(&toml::to_string(&document).expect("reordered TOML"))
                .expect("reordered operator schedule");
        assert_eq!(
            reordered
                .deposit_params_at(1)
                .expect("active covenant")
                .covenant_key(),
            bridge.params().covenant_key()
        );
        assert_eq!(original.params_hash(), reordered.params_hash());
    }

    #[test]
    fn bitcoin_params_hash_ignores_formatting() {
        let bridge = TestBridgeOperators::default();
        let original = make_params_toml(&[(&bridge, 1)]);
        let first = BitcoinParams::from_toml(&original).expect("parameters");
        let formatted =
            BitcoinParams::from_toml(&format!("# comment\n{original}\n")).expect("same parameters");
        assert_eq!(first.params_hash(), formatted.params_hash());
    }

    #[test]
    fn bitcoin_params_hash_changes_with_recovery_delay() {
        let bridge = TestBridgeOperators::default();
        let original = make_params_toml(&[(&bridge, 1)]);
        let first = BitcoinParams::from_toml(&original).expect("parameters");
        let changed = original.replace(
            &format!("recovery_delay = {}", bridge.params().recovery_delay()),
            &format!("recovery_delay = {}", bridge.params().recovery_delay() + 1),
        );
        let changed = BitcoinParams::from_toml(&changed).expect("changed parameters");
        assert_ne!(first.params_hash(), changed.params_hash());
    }

    #[test]
    fn bitcoin_params_hash_changes_with_schedule() {
        let bridge = TestBridgeOperators::default();
        let first = make_bitcoin_params(&[(&bridge, 1)]);
        let delayed = make_bitcoin_params(&[(&bridge, 2)]);
        assert_ne!(first.params_hash(), delayed.params_hash());
    }

    #[test]
    fn bitcoin_params_hash_ignores_unobserved_params() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]);
        let original = BitcoinParams::from_toml(&input).expect("parameters");
        let mut document: toml::Table = toml::from_str(&input).expect("parameter document");
        let operator_fee = document["protocol"]["operator_fee"]
            .as_integer()
            .expect("operator fee");
        document["protocol"]["operator_fee"] = (operator_fee + 1).into();
        let changed = BitcoinParams::from_toml(&toml::to_string(&document).expect("changed TOML"))
            .expect("changed parameters");
        assert_eq!(original.params_hash(), changed.params_hash());
    }

    #[test]
    fn bitcoin_params_hash_changes_with_deposit_amount() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]);
        let original = BitcoinParams::from_toml(&input).expect("parameters");
        let mut document: toml::Table = toml::from_str(&input).expect("parameter document");
        let amount = document["protocol"]["deposit_amount"]
            .as_integer()
            .expect("deposit amount");
        document["protocol"]["deposit_amount"] = (amount + 1).into();
        let changed = BitcoinParams::from_toml(&toml::to_string(&document).expect("changed TOML"))
            .expect("changed parameters");
        assert_ne!(original.params_hash(), changed.params_hash());
    }

    #[test]
    fn bitcoin_params_load_from_file() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]);
        let path = make_unique_db_path("bitcoin_params").with_extension("toml");
        fs::write(&path, &input).expect("write parameter file");
        let params = BitcoinParams::from_path(&path).expect("load parameter file");
        fs::remove_file(path).expect("remove parameter file");

        assert_eq!(params.network(), Network::Regtest);
        assert_eq!(params.genesis_height(), 1);
        assert_eq!(
            params
                .deposit_params_at(1)
                .expect("active covenant")
                .magic(),
            bridge.params().magic()
        );
        assert_eq!(params.recovery_delay(), bridge.params().recovery_delay());
        assert_eq!(
            params.params_hash(),
            make_bitcoin_params(&[(&bridge, 1)]).params_hash()
        );
    }

    #[test]
    fn bitcoin_params_report_missing_file() {
        let path = make_unique_db_path("missing_bitcoin_params").with_extension("toml");
        let error = BitcoinParams::from_path(&path).expect_err("missing parameter file");
        assert!(matches!(
            error.downcast_ref::<BitcoinParamsError>(),
            Some(BitcoinParamsError::Read { path: reported, source })
                if reported == &path && source.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn bitcoin_params_load_network_from_toml() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]).replace("regtest", "signet");
        assert_eq!(
            BitcoinParams::from_toml(&input)
                .expect("signet parameters")
                .network(),
            Network::Signet
        );
    }

    #[test]
    fn bitcoin_params_reject_unknown_network() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]).replace("regtest", "unknown");
        assert!(matches!(
            BitcoinParams::from_toml(&input),
            Err(BitcoinParamsError::Parse(_))
        ));
    }

    #[test]
    fn bitcoin_params_reject_invalid_operator_schedule() {
        let bridge = TestBridgeOperators::default();
        let input = format!(
            "{}\ndeactivation_height = 1",
            make_params_toml(&[(&bridge, 1)])
        );
        assert!(matches!(
            BitcoinParams::from_toml(&input),
            Err(BitcoinParamsError::Parse(_))
        ));
    }

    #[test]
    fn bitcoin_params_reject_zero_recovery_delay() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]).replace(
            &format!("recovery_delay = {}", bridge.params().recovery_delay()),
            "recovery_delay = 0",
        );
        assert!(matches!(
            BitcoinParams::from_toml(&input),
            Err(BitcoinParamsError::Parse(_))
        ));
    }

    #[test]
    fn bitcoin_params_reject_unfundable_deposits() {
        let bridge = TestBridgeOperators::default();
        let input = make_params_toml(&[(&bridge, 1)]).replace(
            &format!(
                "deposit_amount = {}",
                bridge.params().deposit_amount().to_sat()
            ),
            &format!("deposit_amount = {}", Amount::MAX_MONEY.to_sat()),
        );
        assert!(matches!(
            BitcoinParams::from_toml(&input),
            Err(BitcoinParamsError::Deposit(
                DepositError::InvalidDepositAmount
            ))
        ));
    }

    #[test]
    fn bitcoin_params_reject_unsupported_genesis_height() {
        let bridge = TestBridgeOperators::default();
        let height = u64::from(L1Height::MAX) + 1;
        let input = make_params_toml(&[(&bridge, 1)])
            .replace("genesis_height = 1", &format!("genesis_height = {height}"));
        assert!(
            matches!(BitcoinParams::from_toml(&input), Err(BitcoinParamsError::HeightOutOfRange(actual)) if actual == height)
        );
    }

    #[test]
    fn bitcoin_params_reject_unsupported_schedule_height() {
        let bridge = TestBridgeOperators::default();
        let height = u64::from(L1Height::MAX) + 1;
        let input = make_params_toml(&[(&bridge, 1)]).replace(
            "activation_height = 1",
            &format!("activation_height = {height}"),
        );
        assert!(
            matches!(BitcoinParams::from_toml(&input), Err(BitcoinParamsError::HeightOutOfRange(actual)) if actual == height)
        );
    }

    #[test]
    fn bitcoin_params_have_no_covenant_after_deactivation() {
        let bridge = TestBridgeOperators::default();
        let input = format!(
            "{}\ndeactivation_height = 3",
            make_params_toml(&[(&bridge, 1)])
        );
        let params = BitcoinParams::from_toml(&input).expect("finite operator schedule");
        assert_eq!(
            params
                .deposit_params_at(2)
                .expect("active covenant")
                .covenant_key(),
            bridge.params().covenant_key()
        );
        assert!(params.deposit_params_at(3).is_none());
        assert!(params.deposit_params_at(4).is_none());
    }
}
