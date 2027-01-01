//! Texture ownership for one image state, including all keys of an ImageMulti.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use egui::Context;
use parking_lot::Mutex;

use crate::Client;
use crate::client::contexts::{Contexts, Registration, Registry, Repaint};
use crate::client::messages::{ChannelMessage, MessageSender};

/// Why [`crate::Image::bind`] or [`crate::ImageMulti::bind`] failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageBindError {
    /// Another runtime owns this state. Retry when that runtime releases it.
    Owned,
    /// The supplied client has no context registration.
    NotRegistered,
    /// The state has a fixed context from [`crate::ClientBuilder::new`].
    FixedContext,
    /// The registered handle belongs to another state tree.
    OtherClient,
}

impl std::fmt::Display for ImageBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Owned => "Another context owns this image",
            Self::NotRegistered => "Bind the image with a client returned by for_context",
            Self::FixedContext => "The image already has a fixed context",
            Self::OtherClient => "The image and context belong to different clients",
        })
    }
}

impl std::error::Error for ImageBindError {}

struct Receiver {
    // A replacement may mount before the previous owner unmounts.
    retry: Vec<Weak<Registration>>,
    registration: Weak<Registration>,
    context: Context,
    // Only the receive task changes this. A newly bound widget may join
    // mid-transfer, even between two chunks of a single image.
    waiting: bool,
}

#[derive(Clone)]
enum Target {
    Fixed(Context),
    Shared {
        registry: Arc<Registry>,
        receiver: Arc<Mutex<Option<Receiver>>>,
    },
}

#[derive(Clone)]
pub(crate) struct ImageTarget {
    target: Target,
    connected: Arc<AtomicBool>,
}

impl ImageTarget {
    pub(crate) fn new(contexts: &Contexts, connected: Arc<AtomicBool>) -> Self {
        let target = match contexts {
            Contexts::Single(ctx) => Target::Fixed(ctx.clone()),
            Contexts::Shared(registry) => Target::Shared {
                registry: registry.clone(),
                receiver: Arc::default(),
            },
        };
        Self { target, connected }
    }

    pub(super) fn bind(
        &self,
        client: &Client,
        sender: &MessageSender,
        id: u64,
        initialize: impl FnOnce(&Context),
        release: impl FnOnce() + Send + 'static,
    ) -> Result<(), ImageBindError> {
        let Target::Shared { registry, receiver } = &self.target else {
            return Err(ImageBindError::FixedContext);
        };
        let registration = client
            .registration
            .as_ref()
            .ok_or(ImageBindError::NotRegistered)?;
        if !Arc::ptr_eq(registry, &registration.registry) {
            return Err(ImageBindError::OtherClient);
        }
        let mut slot = receiver.lock();
        if let Some(owner) = slot.as_mut() {
            let weak = Arc::downgrade(registration);
            if owner.registration.ptr_eq(&weak) {
                return Ok(());
            }
            owner.retry.retain(|entry| entry.strong_count() > 0);
            if !owner.retry.iter().any(|entry| entry.ptr_eq(&weak)) {
                owner.retry.push(weak);
            }
            return Err(ImageBindError::Owned);
        }
        initialize(&registration.context);
        *slot = Some(Receiver {
            retry: Vec::new(),
            registration: Arc::downgrade(registration),
            context: registration.context.clone(),
            waiting: true,
        });
        let receiver = receiver.clone();
        registration.on_drop(move || {
            let mut slot = receiver.lock();
            release();
            let previous = slot.take();
            drop(slot);
            // Repaint callbacks can call bind again.
            if let Some(previous) = previous {
                for registration in previous.retry.iter().filter_map(Weak::upgrade) {
                    registration.context.request_repaint();
                }
            }
        });
        drop(slot);
        self.sync(sender, id);
        Ok(())
    }

    pub(super) fn sync(&self, sender: &MessageSender, id: u64) {
        // The initial synchronization already covers a bind before connect.
        if self.connected.load(Ordering::SeqCst) {
            self.with_context(|ctx| {
                if ctx.is_some() {
                    sender.send(ChannelMessage::SyncImage(id));
                }
            });
        }
    }

    /// Keep ownership stable through a complete message. Dropping a widget
    /// waits for this operation before clearing the texture and chunk buffer.
    pub(super) fn receive<R>(
        &self,
        starts: bool,
        visible: bool,
        apply: impl FnOnce(&Context) -> R,
    ) -> Option<(R, Repaint)> {
        match &self.target {
            Target::Fixed(ctx) => Some((
                apply(ctx),
                if visible { Repaint::All } else { Repaint::None },
            )),
            Target::Shared { receiver, .. } => {
                let mut slot = receiver.lock();
                let owner = slot.as_mut()?;
                if starts {
                    owner.waiting = false;
                } else if owner.waiting {
                    return None;
                }
                let result = apply(&owner.context);
                let repaint = if visible {
                    Repaint::One(owner.context.clone())
                } else {
                    Repaint::None
                };
                Some((result, repaint))
            }
        }
    }

    pub(super) fn with_context<R>(&self, f: impl FnOnce(Option<&Context>) -> R) -> R {
        match &self.target {
            Target::Fixed(ctx) => f(Some(ctx)),
            Target::Shared { receiver, .. } => {
                let slot = receiver.lock();
                f(slot.as_ref().map(|r| &r.context))
            }
        }
    }
}

impl From<Context> for ImageTarget {
    fn from(ctx: Context) -> Self {
        Self::new(&Contexts::Single(ctx), Arc::default())
    }
}
