//! Goal-wide token ledger.
//!
//! Every model call a goal causes — controller turns, evaluator turns and
//! delegated coordination tasks — is reserved against one shared allowance
//! before dispatch and settled with the usage the provider reported. Reserving
//! first means a goal cannot start a call it has no budget for, even when
//! several coordinated tasks dispatch at the same time.
//!
//! The numbers are only as good as what providers report. When a provider
//! returns no token counts the ledger settles with an estimate derived from
//! text sizes and remembers how much of the total was estimated, so a budget is
//! a guard rail rather than an exact billing limit.

use crate::config::SafetyConfig;
use std::sync::{Arc, Mutex};

/// A share of the remaining allowance, held while a call is in flight.
#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    tokens: u64,
}

impl Reservation {
    pub fn tokens(&self) -> u64 {
        self.tokens
    }
}

/// Why a reservation could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetExhausted;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub total: u64,
    pub consumed: u64,
    pub reserved: u64,
    /// Part of `consumed` that no provider reported.
    pub estimated: u64,
}

impl LedgerSnapshot {
    pub fn remaining(&self) -> u64 {
        self.total
            .saturating_sub(self.consumed)
            .saturating_sub(self.reserved)
    }
}

#[derive(Debug)]
struct LedgerState {
    total: u64,
    consumed: u64,
    reserved: u64,
    estimated: u64,
}

/// Shared, cloneable token allowance for one goal.
#[derive(Debug, Clone)]
pub struct GoalLedger {
    inner: Arc<Mutex<LedgerState>>,
}

impl GoalLedger {
    /// A ledger for `total` tokens that has already consumed `consumed`
    /// (`estimated` of which was estimated), as restored from the database.
    pub fn restored(total: u64, consumed: u64, estimated: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LedgerState {
                total,
                consumed,
                reserved: 0,
                estimated,
            })),
        }
    }

    pub fn new(total: u64) -> Self {
        Self::restored(total, 0, 0)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        self.inner.lock().expect("goal ledger poisoned")
    }

    pub fn snapshot(&self) -> LedgerSnapshot {
        let state = self.lock();
        LedgerSnapshot {
            total: state.total,
            consumed: state.consumed,
            reserved: state.reserved,
            estimated: state.estimated,
        }
    }

    pub fn remaining(&self) -> u64 {
        self.snapshot().remaining()
    }

    /// Whether another call would have nothing left to spend.
    pub fn exhausted(&self) -> bool {
        self.remaining() == 0
    }

    /// Reserve up to `want` tokens for one call. The reservation is the whole
    /// remaining allowance when less than `want` is left, and fails outright
    /// when nothing is left, so the caller pauses instead of dispatching.
    pub fn reserve(&self, want: u64) -> Result<Reservation, BudgetExhausted> {
        let mut state = self.lock();
        let remaining = state
            .total
            .saturating_sub(state.consumed)
            .saturating_sub(state.reserved);
        if remaining == 0 {
            return Err(BudgetExhausted);
        }
        let tokens = want.clamp(1, remaining);
        state.reserved += tokens;
        Ok(Reservation { tokens })
    }

    /// Release a reservation and record what the call actually used.
    pub fn settle(&self, reservation: Reservation, actual: u64, estimated: bool) {
        let mut state = self.lock();
        state.reserved = state.reserved.saturating_sub(reservation.tokens);
        state.consumed = state.consumed.saturating_add(actual);
        if estimated {
            state.estimated = state.estimated.saturating_add(actual);
        }
    }

    /// Raise the total without touching consumption. Returns false when the
    /// new total is not above the current one.
    pub fn raise_total(&self, total: u64) -> bool {
        let mut state = self.lock();
        if total <= state.total {
            return false;
        }
        state.total = total;
        true
    }

    /// Per-call limits for the next dispatch: output tokens are clamped to
    /// what is left so a single call cannot overshoot the goal budget.
    pub fn clamp_safety(&self, base: &SafetyConfig) -> SafetyConfig {
        let remaining = self.remaining();
        let mut config = base.clone();
        let clamp = remaining.min(u32::MAX as u64) as u32;
        config.max_output_tokens_per_call = base.max_output_tokens_per_call.min(clamp.max(1));
        config.max_total_tokens_per_run = base.max_total_tokens_per_run.min(remaining.max(1));
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_clamps_to_whatever_is_left() {
        let ledger = GoalLedger::new(100);
        let first = ledger.reserve(80).unwrap();
        assert_eq!(first.tokens(), 80);
        let second = ledger.reserve(80).unwrap();
        assert_eq!(second.tokens(), 20, "only the remainder is reserved");
        assert_eq!(ledger.remaining(), 0);
        assert_eq!(ledger.reserve(1), Err(BudgetExhausted));
        ledger.settle(first, 10, false);
        ledger.settle(second, 10, true);
        let snapshot = ledger.snapshot();
        assert_eq!(snapshot.consumed, 20);
        assert_eq!(snapshot.estimated, 10);
        assert_eq!(snapshot.remaining(), 80, "unused reservations return");
    }

    #[test]
    fn exact_exhaustion_refuses_the_next_reservation() {
        let ledger = GoalLedger::new(50);
        let held = ledger.reserve(50).unwrap();
        ledger.settle(held, 50, false);
        assert!(ledger.exhausted());
        assert_eq!(ledger.reserve(1), Err(BudgetExhausted));
    }

    #[test]
    fn raising_the_total_keeps_consumption() {
        let ledger = GoalLedger::restored(100, 100, 25);
        assert!(!ledger.raise_total(100), "the same total is not a raise");
        assert!(!ledger.raise_total(80), "lowering is refused");
        assert!(ledger.raise_total(200));
        let snapshot = ledger.snapshot();
        assert_eq!(snapshot.consumed, 100);
        assert_eq!(snapshot.estimated, 25);
        assert_eq!(snapshot.remaining(), 100);
        assert!(ledger.reserve(10).is_ok());
    }

    #[test]
    fn parallel_tasks_share_one_allowance() {
        let ledger = GoalLedger::new(30);
        let a = ledger.reserve(10).unwrap();
        let b = ledger.reserve(10).unwrap();
        let c = ledger.reserve(10).unwrap();
        assert_eq!(ledger.reserve(10), Err(BudgetExhausted));
        for (reservation, used) in [(a, 12), (b, 9), (c, 4)] {
            ledger.settle(reservation, used, false);
        }
        assert_eq!(ledger.snapshot().consumed, 25);
        assert_eq!(ledger.remaining(), 5);
    }

    #[test]
    fn output_tokens_are_clamped_to_the_remaining_budget() {
        let base = SafetyConfig::default();
        let ledger = GoalLedger::new(64);
        let clamped = ledger.clamp_safety(&base);
        assert_eq!(clamped.max_output_tokens_per_call, 64);
        assert_eq!(clamped.max_total_tokens_per_run, 64);
        let generous = GoalLedger::new(u64::MAX);
        let unclamped = generous.clamp_safety(&base);
        assert_eq!(
            unclamped.max_output_tokens_per_call,
            base.max_output_tokens_per_call
        );
    }
}
