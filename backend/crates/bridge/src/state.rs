use std::collections::{BTreeMap, BTreeSet};

use bitcoin::OutPoint;
use strata_bridge_primitives::types::DepositIdx;
use tokio::sync::RwLock;
use tracing::warn;

use super::{
    cache::BridgeStatusCache,
    db::{
        error::DbResult,
        traits::BridgeStatusDb,
        types::{BridgeDepositStatus, BridgeStatusDbSnapshot, DbWithdrawalRequestRow},
    },
    types::{
        BridgeStatus, DepositInfo, DepositStatus, OperatorStatus, ReimbursementInfo,
        ReimbursementStatus, ReimbursementStatusCursor, WithdrawalInfo, WithdrawalPairing,
        WithdrawalPairingCursor, WithdrawalSeq, WithdrawalStatus, WithdrawalStatusCursor,
    },
};

/// Deposit status update collected during one monitoring tick.
///
/// The update carries the cache key separately because [`DepositInfo`] is the
/// dashboard row value and does not include its bridge deposit index.
#[derive(Debug)]
pub(crate) struct DepositInfoUpdate {
    pub(crate) deposit_idx: DepositIdx,
    pub(crate) info: DepositInfo,
    pub(crate) confirmations: Option<u64>,
}

/// Withdrawal status update collected during one monitoring tick.
#[derive(Debug)]
pub(crate) struct WithdrawalInfoUpdate {
    pub(crate) deposit_idx: DepositIdx,
    pub(crate) info: WithdrawalInfo,
    pub(crate) confirmations: Option<u64>,
}

/// Reimbursement status update collected during one monitoring tick.
#[derive(Debug)]
pub(crate) struct ReimbursementInfoUpdate {
    pub(crate) deposit_idx: DepositIdx,
    pub(crate) info: ReimbursementInfo,
    pub(crate) confirmations: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WithdrawalPairingUpdate {
    pairings: Vec<WithdrawalPairing>,
    cursor: WithdrawalPairingCursor,
}

/// Mutable bridge monitoring state shared by the polling task and HTTP handler.
#[derive(Debug, Default)]
pub(crate) struct BridgeMonitoringState {
    cache: RwLock<BridgeStatusCache>,
}

impl BridgeMonitoringState {
    pub(crate) fn from_snapshot(snapshot: BridgeStatusDbSnapshot) -> Self {
        Self {
            cache: RwLock::new(BridgeStatusCache::from_status_snapshot(snapshot)),
        }
    }

    /// Persists changed bridge statuses before publishing them in memory.
    pub(crate) async fn apply_bridge_deposit_status_updates(
        &self,
        status_db: &(impl BridgeStatusDb + ?Sized),
        statuses: &[(OutPoint, BridgeDepositStatus)],
    ) -> DbResult<()> {
        let mut cache = self.cache.write().await;
        let changed = statuses
            .iter()
            .filter(|(outpoint, status)| {
                cache.bridge_deposit_statuses().get(outpoint) != Some(status)
            })
            .copied()
            .collect::<Vec<_>>();
        if changed.is_empty() {
            return Ok(());
        }

        // Serialize persistence and cache updates with retirement of the same statuses.
        status_db.put_bridge_deposit_statuses(&changed)?;
        cache.update_bridge_deposit_statuses(&changed);
        Ok(())
    }

    /// Deletes retired bridge statuses that still match the values they were retired with.
    pub(crate) async fn retire_bridge_deposit_statuses(
        &self,
        status_db: &(impl BridgeStatusDb + ?Sized),
        retired: &[(OutPoint, BridgeDepositStatus)],
    ) -> DbResult<()> {
        let unchanged = |cache: &BridgeStatusCache| {
            retired
                .iter()
                .filter(|(outpoint, status)| {
                    cache.bridge_deposit_statuses().get(outpoint) == Some(status)
                })
                .map(|(outpoint, _)| *outpoint)
                .collect::<Vec<_>>()
        };
        // A newer status recorded meanwhile is kept; it is reconsidered on a later pass.
        let mut cache = self.cache.write().await;
        let outpoints = unchanged(&cache);
        if outpoints.is_empty() {
            return Ok(());
        }
        status_db.del_bridge_deposit_statuses(&outpoints)?;
        cache.purge_bridge_deposit_statuses(&outpoints);
        Ok(())
    }

    pub(crate) async fn bridge_deposit_statuses(&self) -> BTreeMap<OutPoint, BridgeDepositStatus> {
        self.cache.read().await.bridge_deposit_statuses().clone()
    }

    /// Replaces the deposit rows only if the bridge statuses used to derive them are still current.
    pub(crate) async fn replace_deposits(
        &self,
        bridge_statuses: &BTreeMap<OutPoint, BridgeDepositStatus>,
        deposits: BTreeMap<OutPoint, DepositInfo>,
    ) -> bool {
        let mut cache = self.cache.write().await;
        if cache.bridge_deposit_statuses() != bridge_statuses {
            return false;
        }
        cache.replace_deposits(deposits);
        true
    }

    pub(crate) async fn select_deposit_info_candidates(
        &self,
        deposit_indices: &[DepositIdx],
    ) -> Vec<DepositIdx> {
        let cache = self.cache.read().await;
        let deposit_info_cursor = cache.deposit_info_cursor();
        deposit_indices
            .iter()
            .copied()
            .filter(|deposit_idx| *deposit_idx >= deposit_info_cursor)
            .collect()
    }

    pub(crate) async fn apply_deposit_info_updates(
        &self,
        status_db: &(impl BridgeStatusDb + ?Sized),
        updates: Vec<DepositInfoUpdate>,
        max_confirmations: u64,
    ) -> DbResult<()> {
        let terminal_deposit_indices_to_purge = updates
            .iter()
            .filter(|update| {
                matches!(
                    update.info.status,
                    DepositStatus::Reclaimable | DepositStatus::Complete
                ) && has_reached_confirmation_cutoff(update.confirmations, max_confirmations)
            })
            .map(|update| update.deposit_idx)
            .collect::<Vec<_>>();

        let current_cursor = {
            let cache = self.cache.read().await;
            cache.deposit_info_cursor()
        };
        let next_cursor =
            next_deposit_info_cursor(current_cursor, &terminal_deposit_indices_to_purge);
        status_db.put_deposit_info_cursor(next_cursor)?;

        let mut cache = self.cache.write().await;
        cache.set_deposit_info_cursor(next_cursor);
        Ok(())
    }

    pub(crate) async fn withdrawal_pairing_cursor(&self) -> WithdrawalPairingCursor {
        let cache = self.cache.read().await;
        cache.withdrawal_pairing_cursor()
    }

    pub(crate) async fn advance_withdrawal_pairings(
        &self,
        status_db: &(impl BridgeStatusDb + ?Sized),
        deposit_indices: &[DepositIdx],
        deposit_infos: &[(DepositIdx, DepositInfo)],
        withdrawal_requests: &[DbWithdrawalRequestRow],
    ) -> DbResult<Vec<WithdrawalPairing>> {
        let withdrawal_seqs = withdrawal_requests
            .iter()
            .map(|row| row.seq)
            .collect::<Vec<_>>();
        let current_cursor = {
            let cache = self.cache.read().await;
            cache.withdrawal_pairing_cursor()
        };
        let update = plan_withdrawal_pairings(
            current_cursor,
            deposit_indices,
            deposit_infos,
            &withdrawal_seqs,
        );
        if update.pairings.is_empty() && update.cursor == current_cursor {
            return Ok(update.pairings);
        }

        if !update.pairings.is_empty() {
            status_db.put_withdrawal_pairings(&update.pairings)?;
        }
        if update.cursor != current_cursor {
            status_db.put_withdrawal_pairing_cursor(update.cursor)?;
        }

        let mut cache = self.cache.write().await;
        cache.update_withdrawal_pairings(&update.pairings, update.cursor);
        Ok(update.pairings)
    }

    pub(crate) async fn select_withdrawal_status_candidates(&self) -> Vec<WithdrawalPairing> {
        let cache = self.cache.read().await;
        let cursor = cache.withdrawal_status_cursor().next_deposit_idx;
        cache.withdrawal_pairings_from(cursor)
    }

    pub(crate) async fn update_operators(&self, operators: Vec<OperatorStatus>) {
        let mut cache = self.cache.write().await;
        cache.update_operators(operators);
    }

    pub(crate) async fn apply_withdrawal_updates(
        &self,
        status_db: &(impl BridgeStatusDb + ?Sized),
        updates: Vec<WithdrawalInfoUpdate>,
        max_confirmations: u64,
    ) -> DbResult<()> {
        let mut cache_updates = Vec::new();
        let mut withdrawal_infos_to_persist = Vec::new();
        let mut terminal_deposit_indices = Vec::new();

        for update in updates {
            match update.info.status {
                WithdrawalStatus::InProgress => {
                    cache_updates.push((update.deposit_idx, update.info, None));
                }
                WithdrawalStatus::Complete => {
                    if has_reached_confirmation_cutoff(update.confirmations, max_confirmations) {
                        terminal_deposit_indices.push(update.deposit_idx);
                    }
                    withdrawal_infos_to_persist.push((update.deposit_idx, update.info));
                    cache_updates.push((update.deposit_idx, update.info, update.confirmations));
                }
            }
        }

        let (current_cursor, pairing_frontier, unconfirmed_fulfillment_indices) = {
            let cache = self.cache.read().await;
            let current_cursor = cache.withdrawal_status_cursor();
            let mut unconfirmed_fulfillment_indices = cache
                .withdrawal_pairings_from(current_cursor.next_deposit_idx)
                .into_iter()
                .map(|pairing| pairing.deposit_idx)
                .collect::<BTreeSet<_>>();
            for deposit_idx in &terminal_deposit_indices {
                unconfirmed_fulfillment_indices.remove(deposit_idx);
            }
            (
                current_cursor,
                cache.withdrawal_pairing_cursor().next_deposit_idx,
                unconfirmed_fulfillment_indices,
            )
        };
        let next_cursor = next_withdrawal_status_cursor(
            current_cursor,
            pairing_frontier,
            &unconfirmed_fulfillment_indices,
        );
        for (deposit_idx, info) in &withdrawal_infos_to_persist {
            status_db.put_withdrawal_info(*deposit_idx, info)?;
        }
        status_db.put_withdrawal_status_cursor(next_cursor)?;

        let pairing_purge_frontier = next_cursor.next_deposit_idx;
        let pairings_purged =
            match status_db.del_withdrawal_pairings_range(0, pairing_purge_frontier) {
                Ok(()) => true,
                Err(e) => {
                    warn!(error = %e, "failed to purge old withdrawal pairings");
                    false
                }
            };

        let mut cache = self.cache.write().await;
        cache.apply_withdrawal_updates(cache_updates);
        if pairings_purged {
            cache.purge_withdrawal_pairings_range(0, pairing_purge_frontier);
        }
        cache.set_withdrawal_status_cursor(next_cursor);
        Ok(())
    }

    pub(crate) async fn select_reimbursement_status_candidates(&self) -> Vec<DepositIdx> {
        let cache = self.cache.read().await;
        let reimbursement_cursor = cache.reimbursement_status_cursor().next_deposit_idx;
        cache
            .filter_withdrawals(|deposit_idx, info, _| {
                deposit_idx >= reimbursement_cursor
                    && matches!(info.status, WithdrawalStatus::Complete)
            })
            .into_iter()
            .map(|(deposit_idx, _)| deposit_idx)
            .collect()
    }

    pub(crate) async fn apply_reimbursement_updates(
        &self,
        status_db: &(impl BridgeStatusDb + ?Sized),
        updates: Vec<ReimbursementInfoUpdate>,
        max_confirmations: u64,
    ) -> DbResult<()> {
        let mut cache_updates = Vec::new();
        let mut terminal_deposit_indices_to_purge = Vec::new();

        for update in updates {
            match update.info.status {
                ReimbursementStatus::NotStarted => continue,
                ReimbursementStatus::InProgress => {
                    cache_updates.push((update.deposit_idx, update.info, None));
                }
                ReimbursementStatus::Slashed
                | ReimbursementStatus::Aborted
                | ReimbursementStatus::Complete => {
                    if has_reached_confirmation_cutoff(update.confirmations, max_confirmations) {
                        terminal_deposit_indices_to_purge.push(update.deposit_idx);
                    } else {
                        cache_updates.push((update.deposit_idx, update.info, update.confirmations));
                    }
                }
            }
        }

        let (next_cursor, withdrawal_deposit_indices_to_purge) = {
            let cache = self.cache.read().await;
            let current_cursor = cache.reimbursement_status_cursor();
            let withdrawal_frontier = cache.withdrawal_status_cursor().next_deposit_idx;
            let mut unconfirmed_reimbursement_indices = cache
                .filter_withdrawals(|deposit_idx, info, _| {
                    deposit_idx >= current_cursor.next_deposit_idx
                        && deposit_idx < withdrawal_frontier
                        && matches!(info.status, WithdrawalStatus::Complete)
                })
                .into_iter()
                .map(|(deposit_idx, _)| deposit_idx)
                .collect::<BTreeSet<_>>();
            for deposit_idx in &terminal_deposit_indices_to_purge {
                unconfirmed_reimbursement_indices.remove(deposit_idx);
            }
            let next_cursor = next_reimbursement_status_cursor(
                current_cursor,
                withdrawal_frontier,
                &unconfirmed_reimbursement_indices,
            );
            (
                next_cursor,
                cache
                    .filter_withdrawals(|deposit_idx, _, _| {
                        deposit_idx < next_cursor.next_deposit_idx
                    })
                    .into_iter()
                    .map(|(deposit_idx, _)| deposit_idx)
                    .collect::<Vec<_>>(),
            )
        };

        status_db.put_reimbursement_status_cursor(next_cursor)?;

        let mut purged_withdrawal_deposit_indices = Vec::new();
        for deposit_idx in withdrawal_deposit_indices_to_purge {
            match status_db.del_withdrawal_info(deposit_idx) {
                Ok(_) => purged_withdrawal_deposit_indices.push(deposit_idx),
                Err(e) => {
                    warn!(deposit_idx, error = %e, "failed to purge old withdrawal row");
                }
            }
        }

        let mut cache = self.cache.write().await;
        cache.apply_reimbursement_updates(cache_updates);
        cache.purge_reimbursements(terminal_deposit_indices_to_purge);
        cache.purge_withdrawals(purged_withdrawal_deposit_indices);
        cache.set_reimbursement_status_cursor(next_cursor);
        Ok(())
    }

    pub(crate) async fn bridge_status(&self, max_confirmations: u64) -> BridgeStatus {
        let cache = self.cache.read().await;

        BridgeStatus {
            operators: cache.get_operators(),
            deposits: cache.deposits(),
            withdrawals: cache
                // Complete withdrawals may be retained as reimbursement handoff state; omit
                // them from this response at `max_confirmations` or when confirmations are unknown.
                .filter_withdrawals(|_, info, confirmations| {
                    !matches!(info.status, WithdrawalStatus::Complete)
                        || is_below_confirmation_cutoff(confirmations, max_confirmations)
                })
                .into_iter()
                .map(|(_, info)| info)
                .collect(),
            reimbursements: cache
                // Omit terminal rows whose confirmations reached `max_confirmations` or are unknown.
                .filter_reimbursements(|_, info, confirmations| {
                    !matches!(
                        info.status,
                        ReimbursementStatus::Complete
                            | ReimbursementStatus::Slashed
                            | ReimbursementStatus::Aborted
                    ) || is_below_confirmation_cutoff(confirmations, max_confirmations)
                })
                .into_iter()
                .map(|(_, info)| info)
                .collect(),
        }
    }
}

/// Whether confirmations are known and below `max_confirmations`.
fn is_below_confirmation_cutoff(confirmations: Option<u64>, max_confirmations: u64) -> bool {
    confirmations.is_some_and(|confirmations| confirmations < max_confirmations)
}

/// Whether confirmations are known and at least `max_confirmations`.
fn has_reached_confirmation_cutoff(confirmations: Option<u64>, max_confirmations: u64) -> bool {
    confirmations.is_some_and(|confirmations| confirmations >= max_confirmations)
}

fn next_deposit_info_cursor(
    current_cursor: DepositIdx,
    terminal_deposit_indices_to_purge: &[DepositIdx],
) -> DepositIdx {
    let terminal_deposit_indices_to_purge = terminal_deposit_indices_to_purge
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let mut next_cursor = current_cursor;

    while terminal_deposit_indices_to_purge.contains(&next_cursor) {
        let Some(next) = next_cursor.checked_add(1) else {
            break;
        };
        next_cursor = next;
    }

    next_cursor
}

/// Returns the first paired index from `current_cursor` whose fulfillment has not reached
/// `max_tx_confirmations`, capped at `pairing_frontier` since later indices are not paired yet.
///
/// Snapshot restore relies on this cursor never passing an unconfirmed fulfillment.
fn next_withdrawal_status_cursor(
    current_cursor: WithdrawalStatusCursor,
    pairing_frontier: DepositIdx,
    unconfirmed_fulfillment_indices: &BTreeSet<DepositIdx>,
) -> WithdrawalStatusCursor {
    let start = current_cursor.next_deposit_idx;
    let end = pairing_frontier.max(start);
    WithdrawalStatusCursor {
        next_deposit_idx: unconfirmed_fulfillment_indices
            .range(start..end)
            .next()
            .copied()
            .unwrap_or(end),
    }
}

/// Returns the first index from `current_cursor` whose reimbursement has not reached
/// `max_tx_confirmations`, capped at `withdrawal_frontier` since later
/// fulfillments are not confirmed yet.
fn next_reimbursement_status_cursor(
    current_cursor: ReimbursementStatusCursor,
    withdrawal_frontier: DepositIdx,
    unconfirmed_reimbursement_indices: &BTreeSet<DepositIdx>,
) -> ReimbursementStatusCursor {
    let start = current_cursor.next_deposit_idx;
    let end = withdrawal_frontier.max(start);
    ReimbursementStatusCursor {
        next_deposit_idx: unconfirmed_reimbursement_indices
            .range(start..end)
            .next()
            .copied()
            .unwrap_or(end),
    }
}

fn plan_withdrawal_pairings(
    cursor: WithdrawalPairingCursor,
    discovered_deposit_indices: &[DepositIdx],
    deposit_infos: &[(DepositIdx, DepositInfo)],
    indexed_withdrawal_seqs: &[WithdrawalSeq],
) -> WithdrawalPairingUpdate {
    let discovered_deposit_indices = discovered_deposit_indices
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let deposit_infos = deposit_infos
        .iter()
        .map(|(deposit_idx, info)| (*deposit_idx, info.status))
        .collect::<BTreeMap<_, _>>();
    let indexed_withdrawal_seqs = indexed_withdrawal_seqs
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let mut next_cursor = cursor;
    let mut pairings = Vec::new();

    while discovered_deposit_indices.contains(&next_cursor.next_deposit_idx) {
        match deposit_infos.get(&next_cursor.next_deposit_idx) {
            Some(DepositStatus::Complete) => {
                if !indexed_withdrawal_seqs.contains(&next_cursor.next_withdrawal_seq) {
                    break;
                }
                pairings.push(WithdrawalPairing::new(
                    next_cursor.next_deposit_idx,
                    next_cursor.next_withdrawal_seq,
                ));

                let Some(next_deposit_idx) = next_cursor.next_deposit_idx.checked_add(1) else {
                    break;
                };
                let Some(next_withdrawal_seq) = next_cursor.next_withdrawal_seq.checked_add(1)
                else {
                    break;
                };
                next_cursor = WithdrawalPairingCursor {
                    next_deposit_idx,
                    next_withdrawal_seq,
                };
            }
            Some(DepositStatus::Reclaimable) => {
                let Some(next_deposit_idx) = next_cursor.next_deposit_idx.checked_add(1) else {
                    break;
                };
                next_cursor = WithdrawalPairingCursor {
                    next_deposit_idx,
                    next_withdrawal_seq: next_cursor.next_withdrawal_seq,
                };
            }
            Some(DepositStatus::InProgress) | None => break,
        }
    }

    WithdrawalPairingUpdate {
        pairings,
        cursor: next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::{
        db::{
            error::DbError, status::mock::MockBridgeStatusDb, traits::BridgeStatusDb,
            types::BridgeStatusDbSnapshot, BridgeStatusDbSled,
        },
        l1::deposits::deposit_request_outpoint,
        test_utils::{
            make_deposit_info, make_reimbursement_info, make_unique_db_path, make_withdrawal_info,
            make_withdrawal_request_row, BridgeDepositStatusWriteFailure, BridgeStatusFixture,
            FailingBridgeDepositStatusDb, TEST_MAX_CONFIRMATIONS,
        },
    };

    /// Mock status database that fails the next pairing-row or pairing-cursor write.
    #[derive(Default)]
    struct FailingPairingWriteDb {
        inner: MockBridgeStatusDb,
        fail_next_pairings: AtomicBool,
        fail_next_pairing_cursor: AtomicBool,
        retirement_barrier: Option<(
            std::sync::mpsc::Sender<()>,
            std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        )>,
    }

    impl BridgeStatusDb for FailingPairingWriteDb {
        fn get_status_snapshot(&self) -> DbResult<BridgeStatusDbSnapshot> {
            self.inner.get_status_snapshot()
        }

        fn put_bridge_deposit_statuses(
            &self,
            statuses: &[(OutPoint, BridgeDepositStatus)],
        ) -> DbResult<()> {
            self.inner.put_bridge_deposit_statuses(statuses)
        }

        fn del_bridge_deposit_statuses(&self, outpoints: &[OutPoint]) -> DbResult<()> {
            if let Some((started, resume)) = &self.retirement_barrier {
                started.send(()).unwrap();
                resume.lock().unwrap().recv().unwrap();
            }
            self.inner.del_bridge_deposit_statuses(outpoints)
        }

        fn put_withdrawal_info(
            &self,
            deposit_idx: DepositIdx,
            info: &WithdrawalInfo,
        ) -> DbResult<()> {
            self.inner.put_withdrawal_info(deposit_idx, info)
        }

        fn del_withdrawal_info(&self, deposit_idx: DepositIdx) -> DbResult<bool> {
            self.inner.del_withdrawal_info(deposit_idx)
        }

        fn put_withdrawal_pairings(&self, pairings: &[WithdrawalPairing]) -> DbResult<()> {
            if self.fail_next_pairings.swap(false, Ordering::Relaxed) {
                return Err(injected_write_failure());
            }
            self.inner.put_withdrawal_pairings(pairings)
        }

        fn del_withdrawal_pairings_range(
            &self,
            start: DepositIdx,
            end: DepositIdx,
        ) -> DbResult<()> {
            self.inner.del_withdrawal_pairings_range(start, end)
        }

        fn put_deposit_info_cursor(&self, cursor: DepositIdx) -> DbResult<()> {
            self.inner.put_deposit_info_cursor(cursor)
        }

        fn put_withdrawal_pairing_cursor(&self, cursor: WithdrawalPairingCursor) -> DbResult<()> {
            if self.fail_next_pairing_cursor.swap(false, Ordering::Relaxed) {
                return Err(injected_write_failure());
            }
            self.inner.put_withdrawal_pairing_cursor(cursor)
        }

        fn put_withdrawal_status_cursor(&self, cursor: WithdrawalStatusCursor) -> DbResult<()> {
            self.inner.put_withdrawal_status_cursor(cursor)
        }

        fn put_reimbursement_status_cursor(
            &self,
            cursor: ReimbursementStatusCursor,
        ) -> DbResult<()> {
            self.inner.put_reimbursement_status_cursor(cursor)
        }
    }

    fn injected_write_failure() -> DbError {
        DbError::from(sled::Error::Unsupported(
            "injected write failure".to_owned(),
        ))
    }

    /// Pairs deposit 0 with withdrawal 0 after one failed write, then retries.
    async fn assert_pairing_retry_after_failed_write(status_db: FailingPairingWriteDb) {
        let fixture = BridgeStatusFixture::new(status_db);
        let deposit_infos = [(0, make_deposit_info(DepositStatus::Complete))];
        let requests = [make_withdrawal_request_row(0, 1)];
        let advance = || {
            fixture.state().advance_withdrawal_pairings(
                fixture.status_db(),
                &[0],
                &deposit_infos,
                &requests,
            )
        };

        assert!(advance().await.is_err());
        assert_eq!(
            fixture.state().withdrawal_pairing_cursor().await,
            WithdrawalPairingCursor::default()
        );

        let expected = vec![WithdrawalPairing::new(0, 0)];
        assert_eq!(advance().await.expect("retry pairing"), expected);
        assert_eq!(
            fixture.state().withdrawal_pairing_cursor().await,
            WithdrawalPairingCursor::new(1, 1)
        );
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.withdrawal_pairings, expected);
        assert_eq!(
            snapshot.cursors.withdrawal_pairing,
            WithdrawalPairingCursor::new(1, 1)
        );
    }

    fn make_deposit_infos(
        statuses: &[(DepositIdx, DepositStatus)],
    ) -> Vec<(DepositIdx, DepositInfo)> {
        statuses
            .iter()
            .map(|(deposit_idx, status)| (*deposit_idx, make_deposit_info(*status)))
            .collect()
    }

    fn make_pairing(deposit_idx: DepositIdx, withdrawal_seq: WithdrawalSeq) -> WithdrawalPairing {
        WithdrawalPairing::new(deposit_idx, withdrawal_seq)
    }

    #[test]
    fn deposit_info_cursor_advances_over_contiguous_purged_deposits() {
        // Only contiguous terminal deposits advance this cursor; a gap must block it.
        assert_eq!(next_deposit_info_cursor(0, &[0, 1, 3]), 2);
        assert_eq!(next_deposit_info_cursor(2, &[3, 4]), 2);
        assert_eq!(next_deposit_info_cursor(2, &[2, 3, 4]), 5);
    }

    #[test]
    fn withdrawal_status_cursor_stops_at_first_unconfirmed_or_pairing_frontier() {
        let next = |pairing_frontier, cursor, unconfirmed: &BTreeSet<DepositIdx>| {
            next_withdrawal_status_cursor(
                WithdrawalStatusCursor {
                    next_deposit_idx: cursor,
                },
                pairing_frontier,
                unconfirmed,
            )
            .next_deposit_idx
        };
        let unconfirmed = BTreeSet::from([1, 4, 8]);

        // A pending index at the cursor blocks advancement; gaps before it are skipped.
        assert_eq!(next(3, 0, &BTreeSet::from([0])), 0);
        assert_eq!(next(3, 0, &BTreeSet::from([2])), 2);
        assert_eq!(next(2, 0, &BTreeSet::new()), 2);
        assert_eq!(next(3, 0, &BTreeSet::new()), 3);

        // Ignore indices before the cursor and stop at the first unconfirmed one in range.
        assert_eq!(next(6, 2, &unconfirmed), 4);
        assert_eq!(next(3, 2, &unconfirmed), 3);

        // Never move backward, even if the pairing cursor is behind.
        assert_eq!(next(4, 4, &unconfirmed), 4);
        assert_eq!(next(4, 5, &unconfirmed), 5);

        // With nothing unconfirmed, advance directly to the pairing cursor.
        assert_eq!(next(DepositIdx::MAX, 0, &BTreeSet::new()), DepositIdx::MAX);
    }

    #[test]
    fn reimbursement_status_cursor_stops_at_first_unconfirmed_or_withdrawal_frontier() {
        let next = |withdrawal_frontier, cursor, unconfirmed: &BTreeSet<DepositIdx>| {
            next_reimbursement_status_cursor(
                ReimbursementStatusCursor {
                    next_deposit_idx: cursor,
                },
                withdrawal_frontier,
                unconfirmed,
            )
            .next_deposit_idx
        };
        let unconfirmed = BTreeSet::from([1, 4, 8]);

        // A pending index at the cursor blocks advancement; gaps before it are skipped.
        assert_eq!(next(3, 0, &BTreeSet::from([0])), 0);
        assert_eq!(next(3, 0, &BTreeSet::from([2])), 2);
        assert_eq!(next(2, 0, &BTreeSet::new()), 2);
        assert_eq!(next(3, 0, &BTreeSet::new()), 3);

        // Ignore indices before the cursor and stop at the first unconfirmed one in range.
        assert_eq!(next(6, 2, &unconfirmed), 4);
        assert_eq!(next(3, 2, &unconfirmed), 3);

        // Never move backward, even if the withdrawal-status cursor is behind.
        assert_eq!(next(4, 4, &unconfirmed), 4);
        assert_eq!(next(4, 5, &unconfirmed), 5);

        // With nothing unconfirmed, advance directly to the withdrawal-status cursor.
        assert_eq!(next(DepositIdx::MAX, 0, &BTreeSet::new()), DepositIdx::MAX);
    }

    #[test]
    fn withdrawal_pairing_planner_stops_at_deposit_gap() {
        // Deposit 2 is missing, so later complete deposits cannot consume a withdrawal request.
        let deposit_infos = make_deposit_infos(&[
            (0, DepositStatus::Complete),
            (1, DepositStatus::Complete),
            (3, DepositStatus::Complete),
        ]);
        let update = plan_withdrawal_pairings(
            WithdrawalPairingCursor::default(),
            &[0, 1, 3],
            &deposit_infos,
            &[0, 1, 2],
        );

        assert_eq!(
            update.pairings,
            vec![make_pairing(0, 0), make_pairing(1, 1)]
        );
        assert_eq!(
            update.cursor,
            WithdrawalPairingCursor {
                next_deposit_idx: 2,
                next_withdrawal_seq: 2
            }
        );
    }

    #[test]
    fn withdrawal_pairing_planner_stops_without_indexed_wrt() {
        // A complete deposit cannot be paired before its withdrawal request is indexed.
        let deposit_infos = make_deposit_infos(&[(0, DepositStatus::Complete)]);
        let update = plan_withdrawal_pairings(
            WithdrawalPairingCursor::default(),
            &[0],
            &deposit_infos,
            &[],
        );

        assert!(update.pairings.is_empty());
        assert_eq!(update.cursor, WithdrawalPairingCursor::default());
    }

    #[test]
    fn withdrawal_pairing_planner_skips_failed_deposits() {
        // A failed deposit advances the deposit cursor without consuming a withdrawal request.
        let deposit_infos = make_deposit_infos(&[
            (0, DepositStatus::Reclaimable),
            (1, DepositStatus::Complete),
            (2, DepositStatus::Complete),
        ]);
        let update = plan_withdrawal_pairings(
            WithdrawalPairingCursor::default(),
            &[0, 1, 2],
            &deposit_infos,
            &[0, 1],
        );

        assert_eq!(
            update.pairings,
            vec![make_pairing(1, 0), make_pairing(2, 1)]
        );
        assert_eq!(
            update.cursor,
            WithdrawalPairingCursor {
                next_deposit_idx: 3,
                next_withdrawal_seq: 2
            }
        );
    }

    #[test]
    fn withdrawal_pairing_planner_stops_at_unresolved_deposit() {
        // An in-progress deposit blocks later pairings to preserve FIFO order.
        let deposit_infos =
            make_deposit_infos(&[(0, DepositStatus::InProgress), (1, DepositStatus::Complete)]);
        let update = plan_withdrawal_pairings(
            WithdrawalPairingCursor::default(),
            &[0, 1],
            &deposit_infos,
            &[0],
        );

        assert!(update.pairings.is_empty());
        assert_eq!(update.cursor, WithdrawalPairingCursor::default());
    }

    #[test]
    fn withdrawal_pairing_planner_does_not_repair_old_indices() {
        // Previously processed indices must not be paired again.
        let cursor = WithdrawalPairingCursor {
            next_deposit_idx: 2,
            next_withdrawal_seq: 2,
        };
        let deposit_infos =
            make_deposit_infos(&[(0, DepositStatus::Complete), (1, DepositStatus::Complete)]);
        let update = plan_withdrawal_pairings(cursor, &[0, 1], &deposit_infos, &[0, 1]);

        assert!(update.pairings.is_empty());
        assert_eq!(update.cursor, cursor);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_retirement_does_not_lose_newer_persisted_status() {
        use std::time::Duration;
        use std::{
            future::{poll_fn, Future},
            sync::Arc,
            task::Poll,
        };
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let db = Arc::new(FailingPairingWriteDb {
            retirement_barrier: Some((started_tx, std::sync::Mutex::new(resume_rx))),
            ..Default::default()
        });
        let state = Arc::new(BridgeMonitoringState::default());
        let outpoint = deposit_request_outpoint(
            make_deposit_info(DepositStatus::InProgress).deposit_request_txid,
        );
        state
            .apply_bridge_deposit_status_updates(
                &*db,
                &[(outpoint, BridgeDepositStatus::InProgress)],
            )
            .await
            .unwrap();

        // Pause deletion after retirement selects the old value.
        let retire = {
            let state = Arc::clone(&state);
            let db = Arc::clone(&db);
            tokio::spawn(async move {
                state
                    .retire_bridge_deposit_statuses(
                        &*db,
                        &[(outpoint, BridgeDepositStatus::InProgress)],
                    )
                    .await
                    .unwrap();
            })
        };
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();
        let update = [(outpoint, BridgeDepositStatus::Reclaimable)];
        let mut writer = Box::pin(state.apply_bridge_deposit_status_updates(&*db, &update));
        // Poll once while deletion is paused: without serialization it writes immediately;
        // with serialization it waits for retirement to finish.
        let first_poll = poll_fn(|cx| Poll::Ready(writer.as_mut().poll(cx))).await;
        resume_tx.send(()).unwrap();
        retire.await.unwrap();
        match first_poll {
            Poll::Ready(result) => result.unwrap(),
            Poll::Pending => writer.await.unwrap(),
        }
        assert_eq!(
            db.get_status_snapshot().unwrap().bridge_deposit_statuses,
            vec![(outpoint, BridgeDepositStatus::Reclaimable)]
        );
        assert_eq!(
            state.bridge_deposit_statuses().await.get(&outpoint),
            Some(&BridgeDepositStatus::Reclaimable)
        );
    }

    #[tokio::test]
    async fn retiring_bridge_status_keeps_newer_status() {
        let db = MockBridgeStatusDb::default();
        let state = BridgeMonitoringState::default();
        let outpoint = deposit_request_outpoint(
            make_deposit_info(DepositStatus::InProgress).deposit_request_txid,
        );
        state
            .apply_bridge_deposit_status_updates(
                &db,
                &[(outpoint, BridgeDepositStatus::InProgress)],
            )
            .await
            .expect("save status");

        // Retirement was decided from an earlier status; the newer one stays.
        state
            .retire_bridge_deposit_statuses(&db, &[(outpoint, BridgeDepositStatus::Reclaimable)])
            .await
            .expect("skip changed status");
        assert_eq!(
            db.get_status_snapshot()
                .expect("snapshot")
                .bridge_deposit_statuses,
            vec![(outpoint, BridgeDepositStatus::InProgress)]
        );

        // The matching status is removed from storage and the cache.
        state
            .retire_bridge_deposit_statuses(&db, &[(outpoint, BridgeDepositStatus::InProgress)])
            .await
            .expect("retire status");
        assert!(db
            .get_status_snapshot()
            .expect("snapshot")
            .bridge_deposit_statuses
            .is_empty());
        assert!(state.bridge_deposit_statuses().await.is_empty());
    }

    #[tokio::test]
    async fn unchanged_bridge_deposit_statuses_skip_writes() {
        let db = FailingBridgeDepositStatusDb::default();
        let state = BridgeMonitoringState::default();
        let outpoint = deposit_request_outpoint(
            make_deposit_info(DepositStatus::InProgress).deposit_request_txid,
        );
        let initial = [(outpoint, BridgeDepositStatus::InProgress)];
        state
            .apply_bridge_deposit_status_updates(&db, &initial)
            .await
            .expect("save status");

        // Repeated successful queries should not trigger another disk flush.
        state
            .apply_bridge_deposit_status_updates(&db, &initial)
            .await
            .expect("repeat status");
        state
            .apply_bridge_deposit_status_updates(&db, &[])
            .await
            .expect("no statuses");
        assert_eq!(db.writes(), 1);

        state
            .apply_bridge_deposit_status_updates(
                &db,
                &[(outpoint, BridgeDepositStatus::Reclaimable)],
            )
            .await
            .expect("save changed status");
        assert_eq!(db.writes(), 2);
        assert_eq!(
            state
                .cache
                .read()
                .await
                .bridge_deposit_statuses()
                .get(&outpoint),
            Some(&BridgeDepositStatus::Reclaimable)
        );
    }

    #[tokio::test]
    async fn failed_bridge_deposit_status_write_keeps_cached_status() {
        let db = FailingBridgeDepositStatusDb::default();
        let state = BridgeMonitoringState::default();
        let outpoint = deposit_request_outpoint(
            make_deposit_info(DepositStatus::InProgress).deposit_request_txid,
        );
        state
            .apply_bridge_deposit_status_updates(
                &db,
                &[(outpoint, BridgeDepositStatus::InProgress)],
            )
            .await
            .expect("save previous status");

        // A failed write must leave readers seeing the last persisted status.
        db.fail_next_write(BridgeDepositStatusWriteFailure::BeforeWrite);
        assert!(state
            .apply_bridge_deposit_status_updates(
                &db,
                &[(outpoint, BridgeDepositStatus::Reclaimable)]
            )
            .await
            .is_err());
        assert_eq!(
            state
                .cache
                .read()
                .await
                .bridge_deposit_statuses()
                .get(&outpoint),
            Some(&BridgeDepositStatus::InProgress)
        );
        assert_eq!(
            db.get_status_snapshot()
                .expect("snapshot")
                .bridge_deposit_statuses,
            vec![(outpoint, BridgeDepositStatus::InProgress)]
        );
    }

    #[tokio::test]
    async fn bridge_deposit_status_retry_handles_applied_write_error() {
        let db = FailingBridgeDepositStatusDb::default();
        let state = BridgeMonitoringState::default();
        let outpoint = deposit_request_outpoint(
            make_deposit_info(DepositStatus::Reclaimable).deposit_request_txid,
        );
        let statuses = [(outpoint, BridgeDepositStatus::Reclaimable)];

        // Model a flush error after the transaction applied: storage may contain the new status,
        // but the cache must wait for a successful write before publishing it.
        db.fail_next_write(BridgeDepositStatusWriteFailure::AfterWrite);
        assert!(state
            .apply_bridge_deposit_status_updates(&db, &statuses)
            .await
            .is_err());
        assert!(state
            .cache
            .read()
            .await
            .bridge_deposit_statuses()
            .is_empty());
        assert_eq!(
            db.get_status_snapshot()
                .expect("snapshot")
                .bridge_deposit_statuses,
            statuses
        );

        state
            .apply_bridge_deposit_status_updates(&db, &statuses)
            .await
            .expect("retry status");
        assert_eq!(db.writes(), 2);
        assert_eq!(
            state
                .cache
                .read()
                .await
                .bridge_deposit_statuses()
                .get(&outpoint),
            Some(&BridgeDepositStatus::Reclaimable)
        );
    }

    #[tokio::test]
    async fn bridge_deposit_statuses_survive_restart_after_cursor_advance() {
        let path = make_unique_db_path("bridge_deposit_statuses_restart");
        let info = make_deposit_info(DepositStatus::Reclaimable);
        let outpoint = deposit_request_outpoint(info.deposit_request_txid);
        {
            let fixture =
                BridgeStatusFixture::new(BridgeStatusDbSled::open(&path).expect("open DB"));
            fixture
                .state()
                .apply_bridge_deposit_status_updates(
                    fixture.status_db(),
                    &[(outpoint, BridgeDepositStatus::Reclaimable)],
                )
                .await
                .expect("save bridge failure");

            // Legacy display expiry advances its cursor, but must keep the saved bridge status.
            fixture
                .apply_deposit_update(0, info, Some(TEST_MAX_CONFIRMATIONS))
                .await;
            assert!(fixture.bridge_status().await.deposits.is_empty());
            assert_eq!(fixture.snapshot().cursors.deposit_info, 1);
        }
        {
            let db = BridgeStatusDbSled::open(&path).expect("reopen DB");
            let state =
                BridgeMonitoringState::from_snapshot(db.get_status_snapshot().expect("snapshot"));
            assert!(state.select_deposit_info_candidates(&[0]).await.is_empty());
            assert_eq!(
                state
                    .cache
                    .read()
                    .await
                    .bridge_deposit_statuses()
                    .get(&outpoint),
                Some(&BridgeDepositStatus::Reclaimable)
            );
        }
        std::fs::remove_dir_all(path).expect("remove test DB");
    }

    #[tokio::test]
    async fn status_snapshot_restores_withdrawals_and_cursors() {
        // Seed persisted records directly to exercise restoration and retained storage.
        let mut fixture = BridgeStatusFixture::default();
        let withdrawal_info = make_withdrawal_info(2, WithdrawalStatus::Complete);

        // Deposit 2 passed withdrawal processing but still awaits reimbursement.
        fixture
            .status_db()
            .put_withdrawal_info(2, &withdrawal_info)
            .expect("put withdrawal info");
        fixture
            .status_db()
            .put_withdrawal_pairings(&[make_pairing(2, 7)])
            .expect("put withdrawal pairing");
        fixture
            .status_db()
            .put_deposit_info_cursor(2)
            .expect("put deposit cursor");
        fixture
            .status_db()
            .put_withdrawal_pairing_cursor(WithdrawalPairingCursor {
                next_deposit_idx: 3,
                next_withdrawal_seq: 8,
            })
            .expect("put pairing cursor");
        fixture
            .status_db()
            .put_withdrawal_status_cursor(WithdrawalStatusCursor {
                next_deposit_idx: 3,
            })
            .expect("put withdrawal cursor");
        fixture
            .status_db()
            .put_reimbursement_status_cursor(ReimbursementStatusCursor {
                next_deposit_idx: 2,
            })
            .expect("put reimbursement cursor");

        // Restore persisted cursors even when storage retains an old pairing.
        fixture.restart();

        assert_eq!(
            fixture.state().withdrawal_pairing_cursor().await,
            WithdrawalPairingCursor {
                next_deposit_idx: 3,
                next_withdrawal_seq: 8,
            }
        );
        assert_eq!(
            fixture
                .state()
                .select_deposit_info_candidates(&[0, 1, 2])
                .await,
            vec![2]
        );
        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            Vec::<WithdrawalPairing>::new()
        );
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![2]
        );

        // Retention for reimbursement must not expose the completed withdrawal.
        let status = fixture.bridge_status().await;
        assert!(status.deposits.is_empty());
        assert!(status.withdrawals.is_empty());
        assert!(status.reimbursements.is_empty());
    }

    #[tokio::test]
    async fn withdrawal_at_confirmation_cutoff_remains_excluded_after_restart() {
        let mut fixture = BridgeStatusFixture::default();

        // Reach the cutoff while retaining the withdrawal for reimbursement.
        let info = fixture
            .seed_completed_withdrawal(TEST_MAX_CONFIRMATIONS)
            .await;
        assert!(fixture.bridge_status().await.withdrawals.is_empty());

        // Cursor advancement and pairing removal stop further withdrawal polling.
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.cursors.withdrawal_status.next_deposit_idx, 1);
        assert!(snapshot.withdrawal_pairings.is_empty());
        assert_eq!(snapshot.withdrawals.len(), 1);
        assert_eq!(snapshot.withdrawals[0].0, 0);
        assert_eq!(
            snapshot.withdrawals[0].1.fulfillment_txid,
            info.fulfillment_txid
        );

        // Losing cached counts on restart must not include the retained row.
        fixture.restart();
        assert!(fixture
            .state()
            .select_withdrawal_status_candidates()
            .await
            .is_empty());
        assert!(fixture.bridge_status().await.withdrawals.is_empty());

        // With no candidates, the next monitoring cycle cannot refresh this row.
        fixture.apply_withdrawal_updates([]).await;
        assert!(fixture.bridge_status().await.withdrawals.is_empty());

        // Retain the completed withdrawal for reimbursement processing.
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![0]
        );
        let retained = fixture.snapshot();
        assert_eq!(retained.withdrawals.len(), 1);
        assert_eq!(retained.withdrawals[0].0, 0);
        assert_eq!(
            retained.withdrawals[0].1.fulfillment_txid,
            info.fulfillment_txid
        );
    }

    #[tokio::test]
    async fn terminal_rows_with_unknown_confirmations_stay_polled_and_excluded() {
        let fixture = BridgeStatusFixture::default();
        let requests = vec![make_withdrawal_request_row(0, 1)];
        fixture
            .advance_withdrawal_pairings(
                &[0],
                &make_deposit_infos(&[(0, DepositStatus::Complete)]),
                &requests,
            )
            .await;

        // A newly completed withdrawal whose lookup fails has no count and is left out.
        let withdrawal_info = make_withdrawal_info(1, WithdrawalStatus::Complete);
        fixture
            .apply_withdrawal_update(0, withdrawal_info, None)
            .await;
        // The same holds for terminal deposits.
        fixture
            .apply_deposit_update(1, make_deposit_info(DepositStatus::Complete), None)
            .await;

        let status = fixture.bridge_status().await;
        assert!(status.withdrawals.is_empty());
        assert!(status.deposits.is_empty());
        // The completed row is saved and its pairing stays a polling candidate.
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.withdrawal_status,
            WithdrawalStatusCursor::default()
        );
        assert_eq!(snapshot.withdrawals.len(), 1);
        let (deposit_idx, persisted) = &snapshot.withdrawals[0];
        assert_eq!(*deposit_idx, 0);
        assert_eq!(
            persisted.withdrawal_request_txid,
            withdrawal_info.withdrawal_request_txid
        );
        assert_eq!(persisted.fulfillment_txid, withdrawal_info.fulfillment_txid);
        assert!(matches!(persisted.status, WithdrawalStatus::Complete));
        assert_eq!(snapshot.withdrawal_pairings, vec![make_pairing(0, 0)]);
        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            vec![make_pairing(0, 0)]
        );
    }

    #[tokio::test]
    async fn restored_withdrawal_remains_excluded_until_confirmations_are_known() {
        let mut fixture = BridgeStatusFixture::default();

        // Below the cutoff, the row is included and its pairing remains active.
        let info = fixture
            .seed_completed_withdrawal(TEST_MAX_CONFIRMATIONS - 1)
            .await;
        assert_eq!(fixture.bridge_status().await.withdrawals.len(), 1);

        // After restart, the row has no count and is left out until its confirmations are refreshed.
        fixture.restart();
        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            vec![make_pairing(0, 0)]
        );
        assert!(fixture.bridge_status().await.withdrawals.is_empty());

        // Only a known count below the cutoff includes the row; a failed lookup or a count at
        // the cutoff leaves it out.
        for (confirmations, included) in [
            (None, false),
            (Some(TEST_MAX_CONFIRMATIONS - 1), true),
            (Some(TEST_MAX_CONFIRMATIONS), false),
        ] {
            fixture
                .apply_withdrawal_update(0, info, confirmations)
                .await;
            let withdrawals = fixture.bridge_status().await.withdrawals;
            assert_eq!(withdrawals.len(), usize::from(included));
            if included {
                assert_eq!(withdrawals[0].fulfillment_txid, info.fulfillment_txid);
                assert_eq!(
                    withdrawals[0].withdrawal_request_txid,
                    info.withdrawal_request_txid
                );
            }
        }

        // Reaching the cutoff affects inclusion, not reimbursement eligibility.
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![0]
        );
    }

    #[tokio::test]
    async fn withdrawal_ahead_of_blocked_cursor_never_reuses_previous_confirmations() {
        let mut fixture = BridgeStatusFixture::default();
        let requests = [
            make_withdrawal_request_row(0, 1),
            make_withdrawal_request_row(1, 2),
        ];
        let first = make_withdrawal_info(1, WithdrawalStatus::InProgress);
        let second = make_withdrawal_info(2, WithdrawalStatus::Complete);

        // The in-progress first withdrawal holds the cursor before one at the cutoff.
        fixture
            .advance_withdrawal_pairings(
                &[0, 1],
                &make_deposit_infos(&[(0, DepositStatus::Complete), (1, DepositStatus::Complete)]),
                &requests,
            )
            .await;
        fixture
            .apply_withdrawal_updates([
                WithdrawalInfoUpdate {
                    deposit_idx: 0,
                    info: first,
                    confirmations: None,
                },
                WithdrawalInfoUpdate {
                    deposit_idx: 1,
                    info: second,
                    confirmations: Some(TEST_MAX_CONFIRMATIONS),
                },
            ])
            .await;
        let included = fixture.bridge_status().await.withdrawals;
        assert_eq!(included.len(), 1);
        assert_eq!(
            included[0].withdrawal_request_txid,
            first.withdrawal_request_txid
        );
        assert_eq!(
            fixture
                .snapshot()
                .cursors
                .withdrawal_status
                .next_deposit_idx,
            0
        );

        // Above the saved cursor, even a row past the cutoff restores without a count.
        fixture.restart();
        assert!(fixture.bridge_status().await.withdrawals.is_empty());
        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            vec![make_pairing(0, 0), make_pairing(1, 1)]
        );

        // Only a known count below the cutoff includes the row; a failed lookup never
        // reuses an earlier count.
        for (confirmations, included) in [
            (None, false),
            (Some(TEST_MAX_CONFIRMATIONS), false),
            (None, false),
            (Some(TEST_MAX_CONFIRMATIONS - 1), true),
            (None, false),
        ] {
            fixture
                .apply_withdrawal_update(1, second, confirmations)
                .await;
            let withdrawals = fixture.bridge_status().await.withdrawals;
            assert_eq!(withdrawals.len(), usize::from(included));
            if included {
                assert_eq!(withdrawals[0].fulfillment_txid, second.fulfillment_txid);
            }
        }
        assert_eq!(
            fixture
                .snapshot()
                .cursors
                .withdrawal_status
                .next_deposit_idx,
            0
        );
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![1]
        );
    }

    #[tokio::test]
    async fn deposit_updates_persist_cursor_only() {
        // Bridge polling advances only its cursor; deposit rows are derived separately.
        let fixture = BridgeStatusFixture::default();
        let in_progress = make_deposit_info(DepositStatus::InProgress);
        let complete = make_deposit_info(DepositStatus::Complete);

        fixture.apply_deposit_update(0, in_progress, None).await;
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.cursors.deposit_info, 0);
        assert!(snapshot.withdrawals.is_empty());

        // The cursor stays below the cutoff and passes a terminal deposit at it.
        for (confirmations, cursor) in
            [(TEST_MAX_CONFIRMATIONS - 1, 0), (TEST_MAX_CONFIRMATIONS, 1)]
        {
            fixture
                .apply_deposit_update(0, complete, Some(confirmations))
                .await;
            assert_eq!(fixture.snapshot().cursors.deposit_info, cursor);
            assert!(fixture.bridge_status().await.deposits.is_empty());
        }

        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.cursors.deposit_info, 1);
        assert!(snapshot.withdrawals.is_empty());
        assert_eq!(
            fixture
                .state()
                .select_deposit_info_candidates(&[0, 1])
                .await,
            vec![1]
        );
    }

    #[tokio::test]
    async fn withdrawal_pairings_persist_rows_and_cursor() {
        // Pair two complete deposits through the production transition.
        let fixture = BridgeStatusFixture::default();
        let requests = vec![
            make_withdrawal_request_row(0, 1),
            make_withdrawal_request_row(1, 2),
        ];

        let complete_deposit_infos =
            make_deposit_infos(&[(0, DepositStatus::Complete), (1, DepositStatus::Complete)]);
        let pairings = fixture
            .advance_withdrawal_pairings(&[0, 1], &complete_deposit_infos, &requests)
            .await;

        // The returned pairings and persisted cursor must describe the same FIFO progress.
        assert_eq!(pairings, vec![make_pairing(0, 0), make_pairing(1, 1)]);
        assert_eq!(
            fixture.state().withdrawal_pairing_cursor().await,
            WithdrawalPairingCursor {
                next_deposit_idx: 2,
                next_withdrawal_seq: 2
            }
        );
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.withdrawal_pairings,
            vec![make_pairing(0, 0), make_pairing(1, 1)]
        );
        assert_eq!(
            snapshot.cursors.withdrawal_pairing,
            WithdrawalPairingCursor {
                next_deposit_idx: 2,
                next_withdrawal_seq: 2
            }
        );
    }

    #[tokio::test]
    async fn withdrawal_pairings_persist_cursor_when_skipping_failed_deposits() {
        // Skip a failed deposit without consuming or persisting a withdrawal pairing.
        let fixture = BridgeStatusFixture::default();
        let failed_deposit_infos = make_deposit_infos(&[(0, DepositStatus::Reclaimable)]);

        let pairings = fixture
            .advance_withdrawal_pairings(&[0], &failed_deposit_infos, &[])
            .await;

        // Persist deposit progress even when no pairing row is produced.
        assert!(pairings.is_empty());
        assert_eq!(
            fixture.state().withdrawal_pairing_cursor().await,
            WithdrawalPairingCursor {
                next_deposit_idx: 1,
                next_withdrawal_seq: 0
            }
        );
        let snapshot = fixture.snapshot();
        assert!(snapshot.withdrawal_pairings.is_empty());
        assert_eq!(
            snapshot.cursors.withdrawal_pairing,
            WithdrawalPairingCursor {
                next_deposit_idx: 1,
                next_withdrawal_seq: 0
            }
        );
    }

    #[tokio::test]
    async fn withdrawal_status_candidates_exclude_indices_below_cursor() {
        // Only pairings at or above the status cursor remain polling candidates.
        let fixture = BridgeStatusFixture::default();
        let requests = vec![
            make_withdrawal_request_row(0, 1),
            make_withdrawal_request_row(1, 2),
        ];

        let complete_deposit_infos =
            make_deposit_infos(&[(0, DepositStatus::Complete), (1, DepositStatus::Complete)]);
        fixture
            .advance_withdrawal_pairings(&[0, 1], &complete_deposit_infos, &requests)
            .await;
        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            vec![make_pairing(0, 0), make_pairing(1, 1)]
        );

        // Reaching the cutoff removes only the first pairing from future polling.
        fixture
            .apply_withdrawal_update(
                0,
                make_withdrawal_info(1, WithdrawalStatus::Complete),
                Some(TEST_MAX_CONFIRMATIONS),
            )
            .await;

        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            vec![make_pairing(1, 1)]
        );
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.withdrawal_pairings,
            vec![make_pairing(1, 1)],
            "pairings at the cutoff below the cursor are removed"
        );
        assert_eq!(
            snapshot.cursors.withdrawal_status,
            WithdrawalStatusCursor {
                next_deposit_idx: 1
            }
        );
        assert_eq!(snapshot.withdrawals.len(), 1);
        assert_eq!(snapshot.withdrawals[0].0, 0);
    }

    #[tokio::test]
    async fn withdrawal_pairing_cleanup_removes_rows_below_status_cursor() {
        // Seed persisted records directly to exercise restoration and retained storage.
        let mut fixture = BridgeStatusFixture::default();
        fixture
            .status_db()
            .put_withdrawal_pairings(&[make_pairing(0, 0), make_pairing(1, 1)])
            .expect("put withdrawal pairings");
        fixture
            .status_db()
            .put_withdrawal_status_cursor(WithdrawalStatusCursor {
                next_deposit_idx: 1,
            })
            .expect("put withdrawal status cursor");

        fixture.restart();

        // A monitoring cycle removes pairings left below the saved status cursor.
        fixture.apply_withdrawal_updates([]).await;

        // Cleanup preserves the pairing that is still an active polling candidate.
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.withdrawal_pairings, vec![make_pairing(1, 1)]);
        assert_eq!(
            fixture.state().select_withdrawal_status_candidates().await,
            vec![make_pairing(1, 1)]
        );
    }

    #[tokio::test]
    async fn withdrawal_pairing_cleanup_skips_gaps_below_pairing_cursor() {
        // Seed persisted records directly to exercise restoration and retained storage.
        let mut fixture = BridgeStatusFixture::default();
        fixture
            .status_db()
            .put_withdrawal_pairings(&[make_pairing(0, 0), make_pairing(2, 1)])
            .expect("put withdrawal pairings");
        fixture
            .status_db()
            .put_withdrawal_pairing_cursor(WithdrawalPairingCursor {
                next_deposit_idx: 3,
                next_withdrawal_seq: 2,
            })
            .expect("put withdrawal pairing cursor");

        fixture.restart();

        // Complete the first pairing; the absent deposit 1 must not block the cursor at 2.
        fixture
            .apply_withdrawal_update(
                0,
                make_withdrawal_info(20, WithdrawalStatus::Complete),
                Some(TEST_MAX_CONFIRMATIONS),
            )
            .await;

        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.withdrawal_status,
            WithdrawalStatusCursor {
                next_deposit_idx: 2
            }
        );
        assert_eq!(snapshot.withdrawal_pairings, vec![make_pairing(2, 1)]);

        // Completing the last pairing advances to the pairing cursor and removes all pairings.
        fixture
            .apply_withdrawal_update(
                2,
                make_withdrawal_info(22, WithdrawalStatus::Complete),
                Some(TEST_MAX_CONFIRMATIONS),
            )
            .await;

        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.withdrawal_status,
            WithdrawalStatusCursor {
                next_deposit_idx: 3
            }
        );
        assert!(snapshot.withdrawal_pairings.is_empty());
    }

    #[tokio::test]
    async fn withdrawal_cache_allows_shared_request_tx_hash() {
        // Two deposits can share one request transaction; cache identity is the deposit index.
        let fixture = BridgeStatusFixture::default();
        let info = make_withdrawal_info(1, WithdrawalStatus::InProgress);
        let withdrawal_request_txid = info.withdrawal_request_txid;
        fixture.apply_withdrawal_update(0, info, None).await;
        fixture.apply_withdrawal_update(1, info, None).await;

        let status = fixture.bridge_status().await;

        assert_eq!(status.withdrawals.len(), 2);
        assert!(status
            .withdrawals
            .iter()
            .all(|info| info.withdrawal_request_txid == withdrawal_request_txid));
        assert!(
            fixture.snapshot().withdrawals.is_empty(),
            "in-progress withdrawal rows are cache-only"
        );
    }

    #[tokio::test]
    async fn reimbursement_candidates_include_complete_withdrawals_before_and_after_cutoff() {
        let fixture = BridgeStatusFixture::default();

        // Neither an empty state nor a pairing without a completed withdrawal is eligible.
        assert!(fixture
            .state()
            .select_reimbursement_status_candidates()
            .await
            .is_empty());
        fixture
            .advance_withdrawal_pairings(
                &[0],
                &make_deposit_infos(&[(0, DepositStatus::Complete)]),
                &[make_withdrawal_request_row(0, 1)],
            )
            .await;
        assert!(fixture
            .state()
            .select_reimbursement_status_candidates()
            .await
            .is_empty());

        // Completion enables reimbursement polling even before fulfillment reaches the cutoff.
        let info = make_withdrawal_info(1, WithdrawalStatus::Complete);
        fixture.apply_withdrawal_update(0, info, Some(1)).await;
        assert_eq!(
            fixture.snapshot().cursors.withdrawal_status,
            WithdrawalStatusCursor::default()
        );
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![0]
        );
        assert_eq!(fixture.bridge_status().await.withdrawals.len(), 1);

        // Reaching the cutoff leaves the withdrawal out but preserves reimbursement eligibility.
        fixture
            .apply_withdrawal_update(0, info, Some(TEST_MAX_CONFIRMATIONS))
            .await;
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![0]
        );
        assert!(fixture.bridge_status().await.withdrawals.is_empty());
    }

    #[tokio::test]
    async fn reimbursement_in_progress_retains_completed_withdrawal() {
        let fixture = BridgeStatusFixture::default();
        let withdrawal = fixture
            .seed_completed_withdrawal(TEST_MAX_CONFIRMATIONS)
            .await;

        // An active reimbursement remains included without a terminal confirmation count.
        let reimbursement = make_reimbursement_info(1, ReimbursementStatus::InProgress);
        fixture
            .apply_reimbursement_update(0, reimbursement, None)
            .await;
        let reimbursements = fixture.bridge_status().await.reimbursements;
        assert_eq!(reimbursements, vec![reimbursement]);

        // Keep the completed withdrawal and cursor until its reimbursement reaches the cutoff.
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.reimbursement_status,
            ReimbursementStatusCursor::default()
        );
        assert_eq!(snapshot.withdrawals.len(), 1);
        assert_eq!(snapshot.withdrawals[0].0, 0);
        assert_eq!(
            snapshot.withdrawals[0].1.fulfillment_txid,
            withdrawal.fulfillment_txid
        );
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![0]
        );
    }

    #[tokio::test]
    async fn reimbursement_cleanup_removes_completed_withdrawal_at_cutoff() {
        let fixture = BridgeStatusFixture::default();
        fixture
            .seed_completed_withdrawal(TEST_MAX_CONFIRMATIONS)
            .await;
        let reimbursement = make_reimbursement_info(1, ReimbursementStatus::Complete);

        // Confirmed reimbursements remain included and retain the withdrawal below the cutoff.
        fixture
            .apply_reimbursement_update(0, reimbursement, Some(TEST_MAX_CONFIRMATIONS - 1))
            .await;
        assert_eq!(
            fixture.bridge_status().await.reimbursements,
            vec![reimbursement]
        );
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![0]
        );
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.reimbursement_status,
            ReimbursementStatusCursor::default()
        );
        assert_eq!(snapshot.withdrawals.len(), 1);

        // Reaching the cutoff removes both rows and advances past the completed handoff.
        fixture
            .apply_reimbursement_update(0, reimbursement, Some(TEST_MAX_CONFIRMATIONS))
            .await;
        let status = fixture.bridge_status().await;
        assert!(status.reimbursements.is_empty());
        assert!(status.withdrawals.is_empty());
        assert!(fixture
            .state()
            .select_reimbursement_status_candidates()
            .await
            .is_empty());
        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.reimbursement_status,
            ReimbursementStatusCursor {
                next_deposit_idx: 1
            }
        );
        assert!(snapshot.withdrawals.is_empty());
    }

    #[tokio::test]
    async fn reimbursement_cleanup_skips_gaps_below_withdrawal_status_cursor() {
        // Seed persisted records directly to exercise restoration and retained storage.
        let mut fixture = BridgeStatusFixture::default();
        fixture
            .status_db()
            .put_withdrawal_info(0, &make_withdrawal_info(30, WithdrawalStatus::Complete))
            .expect("put withdrawal info");
        fixture
            .status_db()
            .put_withdrawal_info(2, &make_withdrawal_info(32, WithdrawalStatus::Complete))
            .expect("put withdrawal info");
        fixture
            .status_db()
            .put_withdrawal_status_cursor(WithdrawalStatusCursor {
                next_deposit_idx: 3,
            })
            .expect("put withdrawal cursor");

        fixture.restart();

        // Complete reimbursement 0; the missing withdrawal 1 must not block the cursor at 2.
        fixture
            .apply_reimbursement_update(
                0,
                make_reimbursement_info(34, ReimbursementStatus::Complete),
                Some(TEST_MAX_CONFIRMATIONS),
            )
            .await;

        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.reimbursement_status,
            ReimbursementStatusCursor {
                next_deposit_idx: 2
            }
        );
        assert_eq!(snapshot.withdrawals.len(), 1);
        assert_eq!(snapshot.withdrawals[0].0, 2);

        // Completing the remaining reimbursement removes the last retained withdrawal.
        fixture
            .apply_reimbursement_update(
                2,
                make_reimbursement_info(36, ReimbursementStatus::Complete),
                Some(TEST_MAX_CONFIRMATIONS),
            )
            .await;

        let snapshot = fixture.snapshot();
        assert_eq!(
            snapshot.cursors.reimbursement_status,
            ReimbursementStatusCursor {
                next_deposit_idx: 3
            }
        );
        assert!(snapshot.withdrawals.is_empty());
    }

    #[tokio::test]
    async fn reimbursement_candidates_skip_incomplete_withdrawals() {
        // Drive mixed withdrawal states; only a Complete row can start reimbursement polling.
        let fixture = BridgeStatusFixture::default();

        fixture
            .apply_withdrawal_updates([
                WithdrawalInfoUpdate {
                    deposit_idx: 0,
                    info: make_withdrawal_info(10, WithdrawalStatus::InProgress),
                    confirmations: None,
                },
                WithdrawalInfoUpdate {
                    deposit_idx: 1,
                    info: make_withdrawal_info(11, WithdrawalStatus::Complete),
                    confirmations: Some(1),
                },
            ])
            .await;

        // The in-progress withdrawal is excluded even though it is present in the cache.
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![1]
        );
    }

    #[tokio::test]
    async fn reimbursement_candidates_use_retained_complete_rows_when_cursor_lags() {
        // Seed persisted records directly to exercise restoration and retained storage.
        let mut fixture = BridgeStatusFixture::default();
        fixture
            .status_db()
            .put_withdrawal_info(2, &make_withdrawal_info(13, WithdrawalStatus::Complete))
            .expect("put withdrawal info");
        fixture
            .status_db()
            .put_withdrawal_status_cursor(WithdrawalStatusCursor {
                next_deposit_idx: 3,
            })
            .expect("put withdrawal status cursor");
        fixture
            .status_db()
            .put_reimbursement_status_cursor(ReimbursementStatusCursor {
                next_deposit_idx: 1,
            })
            .expect("put reimbursement status cursor");

        fixture.restart();

        // A gap at index 1 does not exclude the retained complete withdrawal at index 2.
        assert_eq!(
            fixture
                .state()
                .select_reimbursement_status_candidates()
                .await,
            vec![2]
        );
    }

    #[tokio::test]
    async fn failed_pairing_row_write_keeps_cursor_and_retry_pairs_once() {
        assert_pairing_retry_after_failed_write(FailingPairingWriteDb {
            fail_next_pairings: AtomicBool::new(true),
            ..FailingPairingWriteDb::default()
        })
        .await;
    }

    #[tokio::test]
    async fn failed_pairing_cursor_write_keeps_cursor_and_retry_pairs_once() {
        // The pairing rows are already written when the cursor write fails.
        assert_pairing_retry_after_failed_write(FailingPairingWriteDb {
            fail_next_pairing_cursor: AtomicBool::new(true),
            ..FailingPairingWriteDb::default()
        })
        .await;
    }
}
