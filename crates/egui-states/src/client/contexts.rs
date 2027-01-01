//! Repaint targets for the lifetime of one state tree.

use std::sync::{Arc, Weak};
use std::time::Duration;

use egui::Context;
use parking_lot::Mutex;

/// The effect of one received message. The receive loop combines these
/// until the end of the WebSocket frame.
#[derive(Debug)]
pub(crate) enum Repaint {
    None,
    One(Context),
    All,
}

#[derive(Clone)]
pub(crate) enum Contexts {
    Single(Context),
    Shared(Arc<Registry>),
}

impl From<Context> for Contexts {
    fn from(ctx: Context) -> Self {
        Self::Single(ctx)
    }
}

type Entries = Vec<(Context, Weak<Registration>)>;

#[derive(Default)]
pub(crate) struct Registry {
    // Repaint is much more frequent than mount or unmount. Snapshot the
    // targets with one Arc clone and copy the list only on concurrent edits.
    entries: Mutex<Arc<Entries>>,
}

/// Only the client handles of this widget own the registration. The state
/// tree and the background task can outlive every widget.
pub(crate) struct Registration {
    pub(crate) context: Context,
    pub(crate) registry: Arc<Registry>,
    cleanup: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl Registration {
    pub(crate) fn on_drop(&self, cleanup: impl FnOnce() + Send + 'static) {
        self.cleanup.lock().push(Box::new(cleanup));
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        Arc::make_mut(&mut self.registry.entries.lock())
            .retain(|(_, entry)| !std::ptr::eq(entry.as_ptr(), self));
        for cleanup in self.cleanup.get_mut().drain(..) {
            cleanup();
        }
    }
}

impl Registry {
    pub(crate) fn register(self: &Arc<Self>, context: &Context) -> Arc<Registration> {
        let mut entries = self.entries.lock();
        if let Some(registration) = entries
            .iter()
            .find(|(ctx, _)| ctx == context)
            .and_then(|(_, weak)| weak.upgrade())
        {
            return registration;
        }
        let registration = Arc::new(Registration {
            context: context.clone(),
            registry: self.clone(),
            cleanup: Mutex::default(),
        });
        let entries = Arc::make_mut(&mut entries);
        entries.retain(|(ctx, _)| ctx != context);
        entries.push((context.clone(), Arc::downgrade(&registration)));
        registration
    }
}

impl Contexts {
    pub(crate) fn request_repaint(&self) {
        self.repaint(None, None);
    }

    pub(crate) fn repaint(&self, delay: Option<Duration>, except: Option<&Context>) {
        let request = |ctx: &Context| match delay {
            Some(delay) if !delay.is_zero() => ctx.request_repaint_after(delay),
            _ => ctx.request_repaint(),
        };
        match self {
            Self::Single(ctx) => {
                if except != Some(ctx) {
                    request(ctx);
                }
            }
            Self::Shared(registry) => {
                // A repaint callback may itself add or drop a registration.
                let entries = registry.entries.lock().clone();
                for (ctx, _) in entries.iter() {
                    if except != Some(ctx) {
                        request(ctx);
                    }
                }
            }
        }
    }
}
