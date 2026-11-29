//! Schema and codecs for Bitcoin block observations and their deposit rows.

use bitcoin::{
    consensus::{deserialize, serialize},
    OutPoint,
};
use strata_identifiers::L1Height;
use typed_sled::{
    codec::{CodecError, KeyCodec},
    schema::TreeName,
    Schema,
};

use crate::{
    db::{macros::impl_json_value_codec, types::BitcoinObserverState},
    l1::observations::{BlockObservations, ObservedDeposit},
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

/// Deposit manifests keyed by Bitcoin block height.
#[derive(Debug)]
pub(crate) struct BlockObservationsSchema;

impl Schema for BlockObservationsSchema {
    const TREE_NAME: TreeName = TreeName("block_observations");
    type Key = L1Height;
    type Value = BlockObservations;
}

impl KeyCodec<DepositObservationSchema> for OutPoint {
    fn encode_key(&self) -> Result<Vec<u8>, CodecError> {
        Ok(serialize(self))
    }
    fn decode_key(bytes: &[u8]) -> Result<Self, CodecError> {
        deserialize(bytes).map_err(|error| CodecError::DeserializationFailed {
            schema: DepositObservationSchema::TREE_NAME.0,
            source: error.into(),
        })
    }
}

impl_json_value_codec!(BitcoinObserverStateSchema, BitcoinObserverState);
impl_json_value_codec!(DepositObservationSchema, ObservedDeposit);
impl_json_value_codec!(BlockObservationsSchema, BlockObservations);
