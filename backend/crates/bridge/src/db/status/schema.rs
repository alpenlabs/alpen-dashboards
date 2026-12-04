//! Schema and codec definitions for the bridge-status DB trees.

use bitcoin::OutPoint;
use strata_bridge_primitives::types::DepositIdx;
use typed_sled::{schema::TreeName, Schema};

use crate::{
    db::{
        macros::{impl_json_value_codec, impl_outpoint_key_codec},
        types::BridgeDepositStatus,
    },
    types::{
        ReimbursementStatusCursor, WithdrawalInfo, WithdrawalPairingCursor, WithdrawalSeq,
        WithdrawalStatusCursor,
    },
};

/// Bridge deposit statuses keyed by request outpoint.
#[derive(Debug)]
pub(crate) struct BridgeDepositStatusSchema;

impl Schema for BridgeDepositStatusSchema {
    const TREE_NAME: TreeName = TreeName("bridge_deposit_status");
    type Key = OutPoint;
    type Value = BridgeDepositStatus;
}

impl_outpoint_key_codec!(BridgeDepositStatusSchema);

/// Withdrawal status rows keyed by bridge deposit index.
#[derive(Debug)]
pub(crate) struct WithdrawalInfoSchema;

impl Schema for WithdrawalInfoSchema {
    const TREE_NAME: TreeName = TreeName("withdrawal_info");
    type Key = DepositIdx;
    type Value = WithdrawalInfo;
}

/// Withdrawal-to-deposit pairing rows keyed by bridge deposit index.
#[derive(Debug)]
pub(crate) struct WithdrawalPairingSchema;

impl Schema for WithdrawalPairingSchema {
    const TREE_NAME: TreeName = TreeName("withdrawal_pairing");
    type Key = DepositIdx;
    type Value = WithdrawalSeq;
}

/// Deposit-info cursor cell.
#[derive(Debug)]
pub(crate) struct DepositInfoCursorSchema;

impl Schema for DepositInfoCursorSchema {
    const TREE_NAME: TreeName = TreeName("deposit_info_cursor");
    type Key = u8;
    type Value = DepositIdx;
}

/// Withdrawal-pairing cursor cell.
#[derive(Debug)]
pub(crate) struct WithdrawalPairingCursorSchema;

impl Schema for WithdrawalPairingCursorSchema {
    const TREE_NAME: TreeName = TreeName("withdrawal_pairing_cursor");
    type Key = u8;
    type Value = WithdrawalPairingCursor;
}

/// Withdrawal-status cursor cell.
#[derive(Debug)]
pub(crate) struct WithdrawalStatusCursorSchema;

impl Schema for WithdrawalStatusCursorSchema {
    const TREE_NAME: TreeName = TreeName("withdrawal_status_cursor");
    type Key = u8;
    type Value = WithdrawalStatusCursor;
}

/// Reimbursement-status cursor cell.
#[derive(Debug)]
pub(crate) struct ReimbursementStatusCursorSchema;

impl Schema for ReimbursementStatusCursorSchema {
    const TREE_NAME: TreeName = TreeName("reimbursement_status_cursor");
    type Key = u8;
    type Value = ReimbursementStatusCursor;
}

// ---- Value codecs ----

impl_json_value_codec!(BridgeDepositStatusSchema, BridgeDepositStatus);
impl_json_value_codec!(WithdrawalInfoSchema, WithdrawalInfo);
impl_json_value_codec!(WithdrawalPairingSchema, WithdrawalSeq);
impl_json_value_codec!(DepositInfoCursorSchema, DepositIdx);
impl_json_value_codec!(WithdrawalPairingCursorSchema, WithdrawalPairingCursor);
impl_json_value_codec!(WithdrawalStatusCursorSchema, WithdrawalStatusCursor);
impl_json_value_codec!(ReimbursementStatusCursorSchema, ReimbursementStatusCursor);
