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
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::file_transfer::engine::Repaint;
use crate::file_transfer::shared::TransferShared;
use crate::file_transfer::{TransferError, TransferProgress, TransferStatus};

pub(crate) const IDLE: u8 = 0;
pub(crate) const OFFERED: u8 = 1;
pub(crate) const PENDING: u8 = 2;
pub(crate) const RUNNING: u8 = 3;
pub(crate) const DONE: u8 = 4;
pub(crate) const FAILED: u8 = 5;

pub(crate) struct EndpointView {
    /// The status kind, read without a lock. Every change is made while the
    /// slot is locked, and stored after the error it reports.
    kind: AtomicU8,
    /// The key of the transfer shown while `Offered`.
    offer_key: AtomicU64,
    /// The key of the offer last handed to `read_offer`, or [`NO_KEY`].
    read_key: AtomicU64,
    slot: Mutex<ViewSlot>,
    repaint: Option<Repaint>,
}

#[derive(Default)]
struct ViewSlot {
    /// The transfer the status belongs to.
    shown: Option<Arc<TransferShared>>,
    /// The error of `Failed`, set before the kind is stored.
    error: Option<TransferError>,
    /// The data of a download accepted into memory, until it is taken,
    /// cleared or replaced by the next accept; a new offer leaves it.
    data: Option<Vec<u8>>,
}

/// No offer was read.
pub(crate) const NO_KEY: u64 = u64::MAX;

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
            offer_key: AtomicU64::new(NO_KEY),
            read_key: AtomicU64::new(NO_KEY),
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

    /// Shows the offer `shared`, replacing what was shown; memory data
    /// stays.
    pub(crate) fn show_offer(&self, shared: &Arc<TransferShared>) {
        {
            let mut slot = self.slot.lock();
            slot.shown = Some(shared.clone());
            self.offer_key.store(shared.key, Ordering::Release);
            self.store(&mut slot, OFFERED);
        }
        self.repaint();
    }

    /// Moves to `kind` if `shared` is shown: a download is accepted, or its
    /// destination is being picked.
    pub(crate) fn set_kind_for(&self, shared: &TransferShared, kind: u8) {
        let changed = {
            let mut slot = self.slot.lock();
            slot.shows(shared) && self.store(&mut slot, kind)
        };
        if changed {
            self.repaint();
        }
    }

    pub(crate) fn offer_key(&self) -> u64 {
        self.offer_key.load(Ordering::Acquire)
    }

    pub(crate) fn read_key(&self) -> u64 {
        self.read_key.load(Ordering::Acquire)
    }

    pub(crate) fn set_read_key(&self, key: u64) {
        self.read_key.store(key, Ordering::Release);
    }

    /// Keeps the data of a download accepted into memory.
    pub(crate) fn store_data(&self, data: Vec<u8>) {
        self.slot.lock().data = Some(data);
    }

    pub(crate) fn take_data(&self) -> Option<Vec<u8>> {
        self.slot.lock().data.take()
    }

    pub(crate) fn drop_data(&self) {
        let data = self.slot.lock().data.take();
        drop(data);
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

    /// Forgets a finished result, and data not taken yet, and returns to
    /// `Idle`. Does nothing otherwise; returns whether it cleared.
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
            slot.data = None;
            self.store(&mut slot, IDLE);
        }
        self.repaint();
        true
    }

    pub(crate) fn status(&self) -> TransferStatus {
        loop {
            match self.kind() {
                IDLE => return TransferStatus::Idle,
                OFFERED => return TransferStatus::Offered,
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
