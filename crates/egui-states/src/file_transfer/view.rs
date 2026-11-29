//! What a client endpoint shows: the status of its latest transfer, read
//! without the engine's lock.
//!
//! The engine changes the view in the same critical section as the endpoint,
//! and a transfer forwards its status changes while its own lock is held, so
//! the view follows each transfer in the order of its changes. The view's
//! lock is the last one taken: while it is held, no other lock is taken.

// A server has no views; only the engine's part is used there.
#![cfg_attr(not(feature = "client"), allow(dead_code))]

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use parking_lot::Mutex;

use crate::file_transfer::engine::Repaint;
use crate::file_transfer::shared::TransferShared;
use crate::file_transfer::{TransferError, TransferProgress, TransferStatus};

pub(crate) const IDLE: u8 = 0;
pub(crate) const PENDING: u8 = 2;
pub(crate) const RUNNING: u8 = 3;
pub(crate) const DONE: u8 = 4;
pub(crate) const FAILED: u8 = 5;

pub(crate) struct EndpointView {
    /// The status kind, read without a lock. Every change is made while the
    /// slot is locked, and stored after the error it reports.
    kind: AtomicU8,
    slot: Mutex<ViewSlot>,
    repaint: Option<Repaint>,
}

#[derive(Default)]
struct ViewSlot {
    /// The transfer the status belongs to.
    shown: Option<Arc<TransferShared>>,
    /// The error of `Failed`, set before the kind is stored.
    error: Option<TransferError>,
}

impl ViewSlot {
    fn shows(&self, shared: &TransferShared) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|shown| std::ptr::eq(Arc::as_ptr(shown), shared))
    }
}

impl EndpointView {
    pub(crate) fn new(repaint: Option<Repaint>) -> Arc<Self> {
        Arc::new(Self {
            kind: AtomicU8::new(IDLE),
            slot: Mutex::new(ViewSlot::default()),
            repaint,
        })
    }

    pub(crate) fn kind(&self) -> u8 {
        self.kind.load(Ordering::Acquire)
    }

    fn repaint(&self) {
        if let Some(repaint) = &self.repaint {
            repaint(None);
        }
    }

    /// Stores `kind`; the slot must be locked, and its error set for
    /// `Failed`. Returns whether the kind changed.
    fn store(&self, slot: &mut ViewSlot, kind: u8) -> bool {
        if kind != FAILED {
            slot.error = None;
        }
        self.kind.swap(kind, Ordering::AcqRel) != kind
    }

    /// Shows `shared`, a new send, with `kind`.
    pub(crate) fn show(&self, shared: &Arc<TransferShared>, kind: u8) {
        {
            let mut slot = self.slot.lock();
            slot.shown = Some(shared.clone());
            self.store(&mut slot, kind);
        }
        self.repaint();
    }

    /// Goes to `Idle` if `shared` is shown.
    pub(crate) fn unshow(&self, shared: &TransferShared) {
        let changed = {
            let mut slot = self.slot.lock();
            if !slot.shows(shared) {
                return;
            }
            slot.shown = None;
            self.store(&mut slot, IDLE)
        };
        if changed {
            self.repaint();
        }
    }

    /// Fails a send that was refused before any transfer exists.
    pub(crate) fn fail_now(&self, error: TransferError) {
        {
            let mut slot = self.slot.lock();
            slot.shown = None;
            slot.error = Some(error);
            self.store(&mut slot, FAILED);
        }
        self.repaint();
    }

    /// Follows a status change of `shared`, if it is shown. The transfer
    /// calls it with its own lock held and repaints afterwards.
    pub(crate) fn on_status(&self, shared: &TransferShared, status: &TransferStatus) {
        let mut slot = self.slot.lock();
        if !slot.shows(shared) {
            return;
        }
        let kind = match status {
            TransferStatus::Running => RUNNING,
            TransferStatus::Done => DONE,
            TransferStatus::Failed(error) => {
                slot.error = Some(error.clone());
                FAILED
            }
            _ => PENDING,
        };
        self.store(&mut slot, kind);
    }

    /// Forgets a finished result and returns to `Idle`. Does nothing
    /// otherwise; returns whether it cleared.
    pub(crate) fn clear(&self) -> bool {
        if !matches!(self.kind(), DONE | FAILED) {
            return false;
        }
        {
            let mut slot = self.slot.lock();
            if !matches!(self.kind(), DONE | FAILED) {
                return false;
            }
            slot.shown = None;
            self.store(&mut slot, IDLE);
        }
        self.repaint();
        true
    }

    pub(crate) fn status(&self) -> TransferStatus {
        loop {
            match self.kind() {
                IDLE => return TransferStatus::Idle,
                PENDING => return TransferStatus::Pending,
                RUNNING => return TransferStatus::Running,
                DONE => return TransferStatus::Done,
                _ => {
                    // The kind may have left `Failed` since the load; then the
                    // next load shows where it went.
                    if let Some(error) = self.slot.lock().error.clone() {
                        return TransferStatus::Failed(error);
                    }
                }
            }
        }
    }

    fn shown(&self) -> Option<Arc<TransferShared>> {
        self.slot.lock().shown.clone()
    }

    pub(crate) fn progress(&self) -> TransferProgress {
        self.shown()
            .map(|shared| shared.progress())
            .unwrap_or_default()
    }

    pub(crate) fn name(&self) -> String {
        self.shown()
            .map(|shared| shared.name().to_string())
            .unwrap_or_default()
    }
}
