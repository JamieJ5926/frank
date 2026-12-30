//! The live settings pair: one snapshot per revision, a publisher that wakes each subscriber, and
//! a domain subscription that only wakes for the keys it names.
//!
//! A snapshot is immutable. `SettingsManager::reload` reads the layers again and publishes a new
//! revision, with the dotted keys that changed since the last one. A subscriber of the whole pair
//! sees every revision; a `DomainSubscription` skips the ones that changed no key of its domain,
//! so a bash consumer is not woken by a theme edit.

use std::marker;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::Loaded;

/// One published settings generation.
#[derive(Debug)]
pub struct SettingsSnapshot {
    revision: u64,
    loaded: Loaded,
    changes: Vec<String>,
}

impl SettingsSnapshot {
    pub fn new(revision: u64, loaded: Loaded, changes: Vec<String>) -> Self {
        Self {
            revision,
            loaded,
            changes,
        }
    }

    /// The generation number. It rises by one each time a reload changed a value.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The settings this generation resolved to.
    pub fn loaded(&self) -> &Loaded {
        &self.loaded
    }

    /// The dotted keys that changed from the previous generation, in key order.
    pub fn changes(&self) -> &[String] {
        &self.changes
    }
}

/// Every live subscriber of one value. A send drops a subscriber whose receiver is gone.
pub struct Publisher<T> {
    subscribers: Mutex<Vec<Sender<Arc<T>>>>,
}

impl<T> Default for Publisher<T> {
    fn default() -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
        }
    }
}

impl<T: Send + Sync + 'static> Publisher<T> {
    /// A subscription that receives every value published from now on.
    pub fn subscribe(&self) -> Subscription<T> {
        let (sender, receiver) = channel();
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sender);
        Subscription { receiver }
    }

    /// Publishes one value to every live subscriber.
    pub fn send(&self, value: Arc<T>) {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|sender| sender.send(Arc::clone(&value)).is_ok());
    }
}

/// One subscriber's end of a [`Publisher`].
pub struct Subscription<T> {
    receiver: Receiver<Arc<T>>,
}

impl<T> Subscription<T> {
    /// The next published value, or `None` once the publisher is gone.
    pub fn recv(&mut self) -> Option<Arc<T>> {
        self.receiver.recv().ok()
    }

    /// The next published value when one is already waiting.
    pub fn try_recv(&mut self) -> Option<Arc<T>> {
        self.receiver.try_recv().ok()
    }

    /// The next published value, waiting at most `within`.
    pub fn recv_timeout(&mut self, within: Duration) -> Option<Arc<T>> {
        self.receiver.recv_timeout(within).ok()
    }
}

/// A group of settings keys a consumer subscribes to. `DOMAIN` is the table or key stem: `bash`
/// covers `bash.maxJobs` and `bash.minify.enabled`.
pub trait SettingsDomain {
    const DOMAIN: &'static str;
}

/// The `[bash]` keys.
pub struct BashDomain;
impl SettingsDomain for BashDomain {
    const DOMAIN: &'static str = "bash";
}

/// The `[chat]` keys.
pub struct ChatDomain;
impl SettingsDomain for ChatDomain {
    const DOMAIN: &'static str = "chat";
}

/// The `[panel]` keys.
pub struct PanelDomain;
impl SettingsDomain for PanelDomain {
    const DOMAIN: &'static str = "panel";
}

/// A snapshot subscription filtered to one domain: a revision only arrives when one of the
/// domain's keys changed.
pub struct DomainSubscription<D> {
    inner: Subscription<SettingsSnapshot>,
    _domain: marker::PhantomData<fn() -> D>,
}

impl<D: SettingsDomain> DomainSubscription<D> {
    pub fn new(inner: Subscription<SettingsSnapshot>) -> Self {
        Self {
            inner,
            _domain: marker::PhantomData,
        }
    }

    /// The next generation that changed a key of this domain, or `None` once the publisher is gone.
    pub fn recv(&mut self) -> Option<Arc<SettingsSnapshot>> {
        while let Some(snapshot) = self.inner.recv() {
            if touches::<D>(snapshot.changes()) {
                return Some(snapshot);
            }
        }
        None
    }

    /// The next generation that changed a key of this domain when one is already waiting.
    pub fn try_recv(&mut self) -> Option<Arc<SettingsSnapshot>> {
        while let Some(snapshot) = self.inner.try_recv() {
            if touches::<D>(snapshot.changes()) {
                return Some(snapshot);
            }
        }
        None
    }

    /// The next generation that changed a key of this domain, waiting at most `within` per poll.
    pub fn recv_timeout(&mut self, within: Duration) -> Option<Arc<SettingsSnapshot>> {
        loop {
            match self.inner.recv_timeout(within) {
                Some(snapshot) if touches::<D>(snapshot.changes()) => return Some(snapshot),
                Some(_) => continue,
                None => return None,
            }
        }
    }
}

/// True when one of the changed dotted keys belongs to the domain.
pub fn touches<D: SettingsDomain>(changes: &[String]) -> bool {
    changes.iter().any(|key| {
        key == D::DOMAIN
            || key
                .strip_prefix(D::DOMAIN)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}
