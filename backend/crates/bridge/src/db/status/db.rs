use std::path::Path;

use anyhow::Context;
use strata_bridge_primitives::types::DepositIdx;
use typed_sled::{SledDb, SledTree};

use crate::{
    db::{
        error::{DbError, DbResult},
        traits::BridgeStatusDb,
        types::{BridgeStatusDbSnapshot, StatusCursors},
    },
    types::{
        ReimbursementStatusCursor, WithdrawalInfo, WithdrawalPairing, WithdrawalPairingCursor,
        WithdrawalStatusCursor,
    },
};

use super::schema::{
    DepositInfoCursorSchema, ReimbursementStatusCursorSchema, WithdrawalInfoSchema,
    WithdrawalPairingCursorSchema, WithdrawalPairingSchema, WithdrawalStatusCursorSchema,
};

const CURSOR_CELL_KEY: u8 = 0;

/// Sled-backed bridge-status database.
#[derive(Debug)]
pub struct BridgeStatusDbSled {
    _db: SledDb,
    withdrawals: SledTree<WithdrawalInfoSchema>,
    withdrawal_pairings: SledTree<WithdrawalPairingSchema>,
    deposit_info_cursor: SledTree<DepositInfoCursorSchema>,
    withdrawal_pairing_cursor: SledTree<WithdrawalPairingCursorSchema>,
    withdrawal_status_cursor: SledTree<WithdrawalStatusCursorSchema>,
    reimbursement_status_cursor: SledTree<ReimbursementStatusCursorSchema>,
}

impl BridgeStatusDbSled {
    /// Open the status database under `{datadir}/status`.
    pub fn open(datadir: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = datadir.as_ref().join("status");
        std::fs::create_dir_all(&path)
            .with_context(|| format!("create bridge status db dir {}", path.display()))?;
        let sled_db = sled::open(&path)
            .with_context(|| format!("open bridge status sled db at {}", path.display()))?;
        // typed-sled codec errors are not Send + Sync, so anyhow::Context cannot preserve them.
        Self::from_sled_db(sled_db)
            .map_err(|e| anyhow::anyhow!("initialize bridge status trees: {e}"))
    }

    /// Open a temporary in-memory-like sled database deleted on drop.
    #[cfg(test)]
    pub fn open_temporary() -> anyhow::Result<Self> {
        let sled_db = sled::Config::new()
            .temporary(true)
            .open()
            .context("open temporary bridge status sled db")?;
        // typed-sled codec errors are not Send + Sync, so anyhow::Context cannot preserve them.
        Self::from_sled_db(sled_db)
            .map_err(|e| anyhow::anyhow!("initialize temporary bridge status trees: {e}"))
    }

    fn from_sled_db(sled_db: sled::Db) -> DbResult<Self> {
        let db = SledDb::new(sled_db)?;

        Ok(Self {
            withdrawals: db.get_tree::<WithdrawalInfoSchema>()?,
            withdrawal_pairings: db.get_tree::<WithdrawalPairingSchema>()?,
            deposit_info_cursor: db.get_tree::<DepositInfoCursorSchema>()?,
            withdrawal_pairing_cursor: db.get_tree::<WithdrawalPairingCursorSchema>()?,
            withdrawal_status_cursor: db.get_tree::<WithdrawalStatusCursorSchema>()?,
            reimbursement_status_cursor: db.get_tree::<ReimbursementStatusCursorSchema>()?,
            _db: db,
        })
    }

    fn status_cursors(&self) -> DbResult<StatusCursors> {
        Ok(StatusCursors::new(
            self.deposit_info_cursor
                .get(&CURSOR_CELL_KEY)?
                .unwrap_or_default(),
            self.withdrawal_pairing_cursor
                .get(&CURSOR_CELL_KEY)?
                .unwrap_or_default(),
            self.withdrawal_status_cursor
                .get(&CURSOR_CELL_KEY)?
                .unwrap_or_default(),
            self.reimbursement_status_cursor
                .get(&CURSOR_CELL_KEY)?
                .unwrap_or_default(),
        ))
    }
}

impl BridgeStatusDb for BridgeStatusDbSled {
    fn get_status_snapshot(&self) -> DbResult<BridgeStatusDbSnapshot> {
        Ok(BridgeStatusDbSnapshot::new(
            self.withdrawals
                .iter()
                .map(|result| result.map_err(DbError::from))
                .collect::<DbResult<_>>()?,
            self.withdrawal_pairings
                .iter()
                .map(|result| result.map_err(DbError::from))
                .map(|result| {
                    result.map(|(deposit_idx, withdrawal_seq)| {
                        WithdrawalPairing::new(deposit_idx, withdrawal_seq)
                    })
                })
                .collect::<DbResult<_>>()?,
            self.status_cursors()?,
        ))
    }

    fn put_withdrawal_info(&self, deposit_idx: DepositIdx, info: &WithdrawalInfo) -> DbResult<()> {
        self.withdrawals.insert(&deposit_idx, info)?;
        Ok(())
    }

    fn del_withdrawal_info(&self, deposit_idx: DepositIdx) -> DbResult<bool> {
        Ok(self.withdrawals.take(&deposit_idx)?.is_some())
    }

    fn put_withdrawal_pairings(&self, pairings: &[WithdrawalPairing]) -> DbResult<()> {
        for pairing in pairings {
            self.withdrawal_pairings
                .insert(&pairing.deposit_idx, &pairing.withdrawal_seq)?;
        }
        Ok(())
    }

    fn del_withdrawal_pairings_range(&self, start: DepositIdx, end: DepositIdx) -> DbResult<()> {
        if start >= end {
            return Ok(());
        }

        let deposit_indices = self
            .withdrawal_pairings
            .range(start..end)?
            .map(|result| {
                result
                    .map(|(deposit_idx, _)| deposit_idx)
                    .map_err(DbError::from)
            })
            .collect::<DbResult<Vec<_>>>()?;
        for deposit_idx in deposit_indices {
            self.withdrawal_pairings.remove(&deposit_idx)?;
        }
        Ok(())
    }

    fn put_deposit_info_cursor(&self, cursor: DepositIdx) -> DbResult<()> {
        self.deposit_info_cursor.insert(&CURSOR_CELL_KEY, &cursor)?;
        Ok(())
    }

    fn put_withdrawal_pairing_cursor(&self, cursor: WithdrawalPairingCursor) -> DbResult<()> {
        self.withdrawal_pairing_cursor
            .insert(&CURSOR_CELL_KEY, &cursor)?;
        Ok(())
    }

    fn put_withdrawal_status_cursor(&self, cursor: WithdrawalStatusCursor) -> DbResult<()> {
        self.withdrawal_status_cursor
            .insert(&CURSOR_CELL_KEY, &cursor)?;
        Ok(())
    }

    fn put_reimbursement_status_cursor(&self, cursor: ReimbursementStatusCursor) -> DbResult<()> {
        self.reimbursement_status_cursor
            .insert(&CURSOR_CELL_KEY, &cursor)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    use bitcoin::{hashes::Hash, Txid};
    use strata_primitives::buf::Buf32;

    use super::*;
    use crate::{
        db::status::mock::MockBridgeStatusDb,
        test_utils::make_unique_db_path,
        types::{WithdrawalInfo, WithdrawalPairing, WithdrawalStatus},
    };

    fn make_txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn make_withdrawal_info(byte: u8, status: WithdrawalStatus) -> WithdrawalInfo {
        WithdrawalInfo {
            withdrawal_request_txid: Buf32([byte; 32]),
            fulfillment_txid: Some(make_txid(byte + 1)),
            status,
        }
    }

    fn assert_empty_snapshot(db: &impl BridgeStatusDb) {
        let snapshot = db.get_status_snapshot().expect("snapshot");
        assert!(snapshot.withdrawals.is_empty());
        assert!(snapshot.withdrawal_pairings.is_empty());
        assert_eq!(snapshot.cursors, StatusCursors::default());
    }

    fn assert_snapshot_reflects_puts_and_deletes(db: &impl BridgeStatusDb) {
        let withdrawal = make_withdrawal_info(3, WithdrawalStatus::Complete);
        let cursors = StatusCursors {
            deposit_info: 11,
            withdrawal_pairing: WithdrawalPairingCursor {
                next_deposit_idx: 12,
                next_withdrawal_seq: 13,
            },
            withdrawal_status: WithdrawalStatusCursor {
                next_deposit_idx: 14,
            },
            reimbursement_status: ReimbursementStatusCursor {
                next_deposit_idx: 15,
            },
        };

        db.put_withdrawal_info(2, &withdrawal)
            .expect("put withdrawal");
        let pairings = [WithdrawalPairing::new(1, 7), WithdrawalPairing::new(2, 8)];
        db.put_withdrawal_pairings(&pairings).expect("put pairings");
        db.put_deposit_info_cursor(cursors.deposit_info)
            .expect("put deposit cursor");
        db.put_withdrawal_pairing_cursor(cursors.withdrawal_pairing)
            .expect("put pairing cursor");
        db.put_withdrawal_status_cursor(cursors.withdrawal_status)
            .expect("put withdrawal cursor");
        db.put_reimbursement_status_cursor(cursors.reimbursement_status)
            .expect("put reimbursement cursor");

        let snapshot = db.get_status_snapshot().expect("snapshot");
        assert_eq!(snapshot.withdrawals.len(), 1);
        assert_eq!(snapshot.withdrawals[0].0, 2);
        assert_eq!(
            snapshot.withdrawals[0].1.withdrawal_request_txid,
            Buf32([3; 32])
        );
        assert_eq!(snapshot.withdrawal_pairings, pairings);
        assert_eq!(snapshot.cursors, cursors);

        db.del_withdrawal_pairings_range(0, 2)
            .expect("del pairings range");
        assert!(db.del_withdrawal_info(2).expect("del withdrawal"));
        assert!(!db.del_withdrawal_info(2).expect("del missing withdrawal"));

        let snapshot = db.get_status_snapshot().expect("snapshot after deletes");
        assert!(snapshot.withdrawals.is_empty());
        assert_eq!(
            snapshot.withdrawal_pairings,
            vec![WithdrawalPairing::new(2, 8)]
        );
        assert_eq!(snapshot.cursors, cursors);
    }

    fn assert_pairing_range_delete_removes_only_rows_in_range(db: &impl BridgeStatusDb) {
        let pairings = [1, 2, 4, 5]
            .map(|deposit_idx| WithdrawalPairing::new(deposit_idx, u64::from(deposit_idx) * 10));
        db.put_withdrawal_pairings(&pairings).expect("put pairings");
        let remaining = vec![WithdrawalPairing::new(1, 10), WithdrawalPairing::new(5, 50)];

        db.del_withdrawal_pairings_range(2, 5)
            .expect("delete middle range");
        assert_eq!(
            db.get_status_snapshot()
                .expect("snapshot")
                .withdrawal_pairings,
            remaining
        );

        db.del_withdrawal_pairings_range(5, 5)
            .expect("delete empty range");
        db.del_withdrawal_pairings_range(6, 2)
            .expect("delete reversed range");
        assert_eq!(
            db.get_status_snapshot()
                .expect("snapshot")
                .withdrawal_pairings,
            remaining
        );
    }

    #[test]
    fn new_status_db_returns_empty_snapshot_sled() {
        let db = BridgeStatusDbSled::open_temporary().expect("open db");
        assert_empty_snapshot(&db);
    }

    #[test]
    fn new_status_db_returns_empty_snapshot_mock() {
        assert_empty_snapshot(&MockBridgeStatusDb::default());
    }

    #[test]
    fn status_db_snapshot_reflects_puts_and_deletes_sled() {
        let db = BridgeStatusDbSled::open_temporary().expect("open db");
        assert_snapshot_reflects_puts_and_deletes(&db);
    }

    #[test]
    fn status_db_snapshot_reflects_puts_and_deletes_mock() {
        assert_snapshot_reflects_puts_and_deletes(&MockBridgeStatusDb::default());
    }

    #[test]
    fn pairing_range_delete_removes_only_rows_in_range_sled() {
        let db = BridgeStatusDbSled::open_temporary().expect("open db");
        assert_pairing_range_delete_removes_only_rows_in_range(&db);
    }

    #[test]
    fn pairing_range_delete_removes_only_rows_in_range_mock() {
        assert_pairing_range_delete_removes_only_rows_in_range(&MockBridgeStatusDb::default());
    }

    // Sled wraps the OS error as ErrorKind::Other and includes its kind in the message.
    fn is_temporarily_locked(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            matches!(cause.downcast_ref::<sled::Error>(), Some(sled::Error::Io(io)) if io.to_string().starts_with("could not acquire lock on ") && io.to_string().contains("kind: WouldBlock"))
        })
    }

    // Sled can briefly retain its file lock while its background work shuts down.
    // Retry only that transient condition; other database errors fail immediately.
    fn reopen_after_unlock(path: &Path) -> anyhow::Result<BridgeStatusDbSled> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match BridgeStatusDbSled::open(path) {
                Ok(db) => return Ok(db),
                Err(error) => {
                    if !is_temporarily_locked(&error) || Instant::now() >= deadline {
                        return Err(error);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    fn reopen_waits_for_a_temporarily_held_sled_lock() {
        let path = make_unique_db_path("bridge_status_db_lock");
        let db = BridgeStatusDbSled::open(&path).expect("open db");
        let error = BridgeStatusDbSled::open(&path).expect_err("lock is held");
        assert!(is_temporarily_locked(&error));
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(db);
        });
        let reopened = reopen_after_unlock(&path).expect("reopen after lock release");
        holder.join().expect("lock holder");
        drop(reopened);
        fs::remove_dir_all(path).expect("remove test database");
    }

    #[test]
    fn status_rows_persist_across_reopen() {
        let path = make_unique_db_path("bridge_status_db_reopen");
        let withdrawal = make_withdrawal_info(9, WithdrawalStatus::Complete);
        let deposit_info_cursor = 42;

        {
            let db = BridgeStatusDbSled::open(&path).expect("open db");
            db.put_withdrawal_info(7, &withdrawal)
                .expect("put withdrawal");
            db.put_deposit_info_cursor(deposit_info_cursor)
                .expect("put cursor");
        }

        {
            let db = reopen_after_unlock(&path).expect("reopen db");
            let snapshot = db.get_status_snapshot().expect("snapshot");
            assert_eq!(snapshot.withdrawals.len(), 1);
            assert_eq!(snapshot.withdrawals[0].0, 7);
            assert_eq!(
                snapshot.withdrawals[0].1.withdrawal_request_txid,
                Buf32([9; 32])
            );
            assert_eq!(snapshot.cursors.deposit_info, deposit_info_cursor);
        }

        let _ = fs::remove_dir_all(path);
    }
}
