//! Schema and codecs for Bitcoin block observations and their deposit rows.

use bitcoin::OutPoint;
use strata_identifiers::L1Height;
use typed_sled::{schema::TreeName, Schema};

use crate::{
    db::{
        macros::{impl_json_value_codec, impl_outpoint_key_codec},
        types::BitcoinObserverState,
    },
    l1::observations::{BlockObservations, ObservedDeposit, ObservedDepositSpend},
};

/// Observer metadata and scan progress stored under a singleton key.
#[derive(Debug)]
pub(crate) struct BitcoinObserverStateSchema;

impl Schema for BitcoinObserverStateSchema {
    const TREE_NAME: TreeName = TreeName("bitcoin_observer_state");
    type Key = u8;
    type Value = BitcoinObserverState;
}

/// Deposit observations keyed by request outpoint.
#[derive(Debug)]
pub(crate) struct DepositObservationSchema;

impl Schema for DepositObservationSchema {
    const TREE_NAME: TreeName = TreeName("deposit_observation");
    type Key = OutPoint;
    type Value = ObservedDeposit;
}

/// Finalized spend evidence retained for withdrawal pairing after a display row expires.
#[derive(Debug)]
pub(crate) struct ArchivedDepositSpendSchema;

impl Schema for ArchivedDepositSpendSchema {
    const TREE_NAME: TreeName = TreeName("archived_deposit_spend");
    type Key = OutPoint;
    type Value = ObservedDepositSpend;
}

/// Deposit manifests keyed by Bitcoin block height.
#[derive(Debug)]
pub(crate) struct BlockObservationsSchema;

impl Schema for BlockObservationsSchema {
    const TREE_NAME: TreeName = TreeName("block_observations");
    type Key = L1Height;
    type Value = BlockObservations;
}

impl_outpoint_key_codec!(DepositObservationSchema);
impl_outpoint_key_codec!(ArchivedDepositSpendSchema);

impl_json_value_codec!(BitcoinObserverStateSchema, BitcoinObserverState);
impl_json_value_codec!(DepositObservationSchema, ObservedDeposit);
impl_json_value_codec!(ArchivedDepositSpendSchema, ObservedDepositSpend);
impl_json_value_codec!(BlockObservationsSchema, BlockObservations);
