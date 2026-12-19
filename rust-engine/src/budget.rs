//! Deterministic forward-work accounting. Rollback never consumes this budget.
use crate::model::{Failure, Limits, Status};
use std::{cell::Cell, time::Instant};

const CONTROL_POLL_UNITS: u64 = 8192;

/// Operation-wide wall clock and cancellation, independent of the work limit.
#[derive(Clone, Copy, Debug)]
pub struct RouteControl {
    pub deadline: Instant,
    pub cancelled: fn() -> bool,
}

#[derive(Debug)]
pub(crate) struct WorkBudget {
    pub limits: Limits,
    #[cfg(feature = "route-trace")]
    pub(crate) trace: crate::trace::Trace,
    used: Cell<u64>,
    active: Cell<bool>,
    pending_setup_work: Cell<u64>,
    control: Option<RouteControl>,
    next_poll: Cell<u64>,
}
impl WorkBudget {
    pub fn new(limits: Limits) -> Self {
        Self::with_control(limits, None)
    }
    pub fn with_control(limits: Limits, control: Option<RouteControl>) -> Self {
        Self {
            limits,
            #[cfg(feature = "route-trace")]
            trace: Default::default(),
            used: Cell::new(0),
            active: Cell::new(false),
            pending_setup_work: Cell::new(0),
            control,
            next_poll: Cell::new(if control.is_some() { 0 } else { u64::MAX }),
        }
    }
    pub fn with_setup_work(limits: Limits, control: Option<RouteControl>, setup_work: u64) -> Self {
        Self {
            limits,
            #[cfg(feature = "route-trace")]
            trace: Default::default(),
            used: Cell::new(setup_work),
            active: Cell::new(false),
            pending_setup_work: Cell::new(setup_work),
            control,
            next_poll: Cell::new(if control.is_some() { 0 } else { u64::MAX }),
        }
    }
    pub fn control(&self) -> Option<RouteControl> {
        self.control
    }
    pub fn used(&self) -> u64 {
        self.used.get()
    }
    #[cold]
    #[inline(never)]
    pub fn failure(&self, status: Status, reason: &str) -> Failure {
        let mut e = Failure::new(status, reason);
        e.work_used = self.used();
        e
    }
    #[inline(always)]
    pub fn remaining(&self) -> u64 {
        self.limits.max_work - self.used()
    }
    /// Reuse a completed query only when it cannot cross a budget or control
    /// boundary. At a boundary the original sequence of charges must run,
    /// including the exact partial charge before exhaustion or cancellation.
    #[inline]
    pub(crate) fn try_replay(&self, units: u64) -> bool {
        if !self.can_batch(units) {
            return false;
        }
        self.used.set(self.used() + units);
        true
    }
    #[inline]
    pub(crate) fn can_batch(&self, units: u64) -> bool {
        units <= self.remaining() && self.used() + units < self.next_poll.get()
    }
    /// A sequence of one-unit inspections can be coalesced only up to
    /// the next control poll or work limit.
    #[inline]
    pub(crate) fn charge_each(&self, units: u64) -> Result<(), Failure> {
        if self.try_replay(units) {
            return Ok(());
        }
        self.charge_through_poll(units)
    }

    #[inline(never)]
    fn charge_through_poll(&self, mut left: u64) -> Result<(), Failure> {
        while left != 0 {
            let span = self
                .next_poll
                .get()
                .saturating_sub(self.used())
                .saturating_sub(1)
                .min(self.remaining());
            if span > 0 {
                self.used.set(self.used() + span);
            }
            self.charge(1)?;
            left -= span + 1;
            if self.try_replay(left) {
                break;
            }
        }
        Ok(())
    }
    #[inline(always)]
    pub fn charge(&self, units: u64) -> Result<(), Failure> {
        if units > self.remaining() {
            return Err(self.failure(Status::WorkExhausted, "total engine work limit exhausted"));
        }
        let next = self.used() + units;
        if next >= self.next_poll.get() {
            self.poll_control(next)?;
        }
        self.used.set(next);
        Ok(())
    }
    #[inline(never)]
    fn poll_control(&self, next: u64) -> Result<(), Failure> {
        if let Some(control) = self.control {
            if (control.cancelled)() {
                return Err(self.failure(Status::Cancelled, "routing was cancelled"));
            }
            if Instant::now() >= control.deadline {
                return Err(self.failure(
                    Status::OperationTimeout,
                    "routing wall-clock deadline exceeded",
                ));
            }
            self.next_poll.set(next + CONTROL_POLL_UNITS);
        }
        Ok(())
    }
    #[allow(dead_code)]
    pub fn carry_setup_into_first_scope(&self) {
        self.pending_setup_work.set(self.used());
    }
    // Nested entry must never reset consumed work, including after handled errors.
    pub fn start(&self) -> bool {
        let outer = !self.active.replace(true);
        if outer {
            self.used.set(self.pending_setup_work.replace(0));
            if self.control.is_some() {
                self.next_poll.set(0);
            }
        }
        outer
    }
    pub fn end(&self, outer: bool) {
        if outer {
            self.active.set(false);
        }
    }
    pub fn scope(&self) -> WorkScope<'_> {
        WorkScope {
            budget: self,
            outer: self.start(),
        }
    }
    pub fn search_storage(&self, entries: usize) -> Result<(), Failure> {
        if entries > self.limits.max_search_entries {
            return Err(self.failure(
                Status::AdmissionExceeded,
                "search storage entry limit exceeded",
            ));
        }
        Ok(())
    }
}
pub(crate) struct WorkScope<'a> {
    budget: &'a WorkBudget,
    outer: bool,
}
impl Drop for WorkScope<'_> {
    fn drop(&mut self) {
        self.budget.end(self.outer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_running_solve_polls_deadlines_and_cancellation_without_spending_work_on_stop() {
        thread_local! { static CANCEL: Cell<bool> = const { Cell::new(false) }; }
        let control = RouteControl {
            deadline: Instant::now() + Duration::from_secs(60),
            cancelled: || CANCEL.with(Cell::get),
        };
        let budget = WorkBudget::with_control(Limits::default(), Some(control));
        budget.charge(1).unwrap();
        CANCEL.with(|flag| flag.set(true));
        assert!(!budget.try_replay(CONTROL_POLL_UNITS));
        assert_eq!(budget.used(), 1);
        budget.charge(CONTROL_POLL_UNITS - 1).unwrap();
        let error = budget.charge(1).unwrap_err();
        assert_eq!(error.status, Status::Cancelled);
        assert_eq!(error.work_used, CONTROL_POLL_UNITS);
        assert_eq!(budget.used(), error.work_used);
        CANCEL.with(|flag| flag.set(false));

        let expired = WorkBudget::with_control(
            Limits::default(),
            Some(RouteControl {
                deadline: Instant::now(),
                ..control
            }),
        );
        assert_eq!(
            expired.charge(1).unwrap_err().status,
            Status::OperationTimeout
        );
        assert_eq!(expired.used(), 0);
    }
    #[test]
    fn charging_a_run_matches_each_poll_and_partial_exhaustion() {
        thread_local! { static POLLS: Cell<u8> = const { Cell::new(0) }; }
        let run = |bulk: bool, starting: u64, allowance: u64, units: u64, polls: u8| {
            POLLS.set(polls);
            let limits = Limits {
                max_work: starting + allowance,
                ..Limits::default()
            };
            let work = WorkBudget::with_control(
                limits,
                Some(RouteControl {
                    deadline: Instant::now() + Duration::from_secs(60),
                    cancelled: || {
                        let remaining = POLLS.get();
                        POLLS.set(remaining.saturating_sub(1));
                        remaining == 0
                    },
                }),
            );
            if starting > 0 {
                work.charge(starting).unwrap();
            }
            let result = if bulk {
                work.charge_each(units)
            } else {
                (0..units).try_for_each(|_| work.charge(1))
            };
            (
                result.map_err(|e| (e.status, e.work_used)),
                work.used(),
                work.next_poll.get(),
                POLLS.get(),
            )
        };
        for starting in [0, 97] {
            for allowance in [0, 1, 8191, 8192, 8193, 24581] {
                for units in [0, 1, 8191, 8192, 8193, 24580] {
                    for polls in [1, 2, 4] {
                        assert_eq!(
                            run(true, starting, allowance, units, polls),
                            run(false, starting, allowance, units, polls)
                        );
                    }
                }
            }
        }
    }
}
