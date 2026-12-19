//! The session Inertia keeps flash data, validation errors and history
//! flags in between requests.

#[cfg(feature = "tower-sessions")]
mod tower;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::errors::ErrorBags;

/// The session keys used by Inertia.
pub mod key {
    /// Flash data for the next page.
    pub const FLASH: &str = "inertia.flash_data";

    /// Validation error bags for the next page.
    pub const ERRORS: &str = "inertia.errors";

    /// Whether the next page should clear the browser history.
    pub const CLEAR_HISTORY: &str = "inertia.clear_history";

    /// Whether the next page should keep the URL fragment of its visit.
    pub const PRESERVE_FRAGMENT: &str = "inertia.preserve_fragment";
}

/// A session store, scoped to the current request.
///
/// Implement it to back Inertia with your framework's session. With the
/// `tower-sessions` feature it is implemented for `tower_sessions::Session`.
/// Failures should be logged rather than surfaced: losing a flash message
/// shouldn't fail a page.
pub trait Session: Send + Sync + 'static {
    /// Get a value.
    fn get(&self, key: &str) -> impl Future<Output = Option<Value>> + Send;

    /// Store a value.
    fn put(&self, key: &str, value: Value) -> impl Future<Output = ()> + Send;

    /// Get a value and remove it from the session.
    fn pull(&self, key: &str) -> impl Future<Output = Option<Value>> + Send;

    /// Remove a value.
    fn forget(&self, key: &str) -> impl Future<Output = ()> + Send;

    /// Merge a new value into the value stored under `key`.
    ///
    /// `merge` receives the stored value (or [`Value::Null`] when the key
    /// is absent) together with the new value, and updates the stored
    /// value in place; the result is then stored under `key`.
    ///
    /// The default implementation does a separate get and put, which is
    /// not atomic: a concurrent request can overwrite this merge, or be
    /// overwritten by it. Stores that can should override it to hold
    /// their lock across the whole read-modify-write, as [`ArraySession`]
    /// does. Existing implementations keep compiling unchanged and gain
    /// atomicity only when they override this method.
    fn merge_value(&self, key: &str, value: Value, merge: fn(&mut Value, Value)) -> impl Future<Output = ()> + Send {
        async move {
            let mut stored = self.get(key).await.unwrap_or(Value::Null);
            merge(&mut stored, value);
            self.put(key, stored).await;
        }
    }
}

/// An object-safe [`Session`], so a request can hold any session type.
///
/// It mirrors every [`Session`] operation, including ones the handoff no
/// longer calls through it (`get` and `forget`, replaced by `pull` and
/// `merge_value`), so the mirror stays complete for other callers and tests.
#[allow(dead_code)]
pub(crate) trait DynSession: Send + Sync {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Option<Value>>;
    fn put<'a>(&'a self, key: &'a str, value: Value) -> BoxFuture<'a, ()>;
    fn pull<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Option<Value>>;
    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, ()>;
    fn merge_value<'a>(&'a self, key: &'a str, value: Value, merge: fn(&mut Value, Value)) -> BoxFuture<'a, ()>;
}

impl<S: Session> DynSession for S {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Option<Value>> {
        Box::pin(Session::get(self, key))
    }

    fn put<'a>(&'a self, key: &'a str, value: Value) -> BoxFuture<'a, ()> {
        Box::pin(Session::put(self, key, value))
    }

    fn pull<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Option<Value>> {
        Box::pin(Session::pull(self, key))
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(Session::forget(self, key))
    }

    fn merge_value<'a>(&'a self, key: &'a str, value: Value, merge: fn(&mut Value, Value)) -> BoxFuture<'a, ()> {
        Box::pin(Session::merge_value(self, key, value, merge))
    }
}

pub(crate) type SharedSession = Arc<dyn DynSession>;

/// What one request leaves in the session for the next page render.
#[derive(Default)]
pub(crate) struct Handoff {
    pub(crate) flash: Map<String, Value>,
    pub(crate) errors: ErrorBags,
    pub(crate) clear_history: bool,
    pub(crate) preserve_fragment: bool,
}

impl Handoff {
    /// Take what earlier requests left, so it's delivered to this page only.
    pub(crate) async fn pull(session: Option<&SharedSession>) -> Self {
        let Some(session) = session else {
            return Self::default();
        };

        Self {
            flash: decode(session.pull(key::FLASH).await),
            errors: decode(session.pull(key::ERRORS).await),
            clear_history: decode(session.pull(key::CLEAR_HISTORY).await),
            preserve_fragment: decode(session.pull(key::PRESERVE_FRAGMENT).await),
        }
    }

    /// Drop what earlier requests left for a page this request didn't render, since, as with
    /// Laravel's session flash, it lasts one request. A redirect keeps the flash data for the page
    /// it leads to. History flags wait for the next page.
    pub(crate) async fn expire(session: &SharedSession, redirect: bool) {
        let keys: &[&str] = if redirect {
            &[key::ERRORS]
        } else {
            &[key::FLASH, key::ERRORS]
        };

        // Pull each key in a single operation and discard the value. The
        // previous get-then-forget was check-then-act: a concurrent
        // request could save new data for a key between the get and the
        // forget, and the forget then deleted that fresh data. Stores
        // whose removal of an absent key has a side effect (tower-sessions
        // marks the session modified) guard against it in their own
        // `pull`, below the trait.
        for key in keys {
            session.pull(key).await;
        }
    }

    /// Add a later handoff's data, whose flash data wins on conflicts.
    pub(crate) fn merge(&mut self, later: Self) {
        self.flash.extend(later.flash);
        self.errors.merge(later.errors);
        self.clear_history |= later.clear_history;
        self.preserve_fragment |= later.preserve_fragment;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.flash.is_empty() && self.errors.is_empty() && !self.clear_history && !self.preserve_fragment
    }

    /// Store the data on top of what earlier requests left.
    ///
    /// Each key goes through [`Session::merge_value`], so on a store that
    /// overrides it atomically (the bundled [`ArraySession`]) concurrent
    /// saves no longer lose each other's flash data or errors. This does
    /// not order save against expire: leftover and new data share one key
    /// with no generation marker, so a concurrent `expire` can still pull
    /// data saved moments earlier.
    pub(crate) async fn save(self, session: &SharedSession) {
        if !self.flash.is_empty() {
            session
                .merge_value(key::FLASH, Value::Object(self.flash), merge_flash)
                .await;
        }

        if !self.errors.is_empty() {
            session
                .merge_value(
                    key::ERRORS,
                    serde_json::to_value(self.errors).unwrap_or_default(),
                    merge_errors,
                )
                .await;
        }

        if self.clear_history {
            session.put(key::CLEAR_HISTORY, Value::Bool(true)).await;
        }

        if self.preserve_fragment {
            session.put(key::PRESERVE_FRAGMENT, Value::Bool(true)).await;
        }
    }
}

/// Merge a new flash object into the stored one; new entries win.
fn merge_flash(stored: &mut Value, new: Value) {
    let Value::Object(new) = new else {
        return;
    };

    if !stored.is_object() {
        *stored = Value::Object(Map::new());
    }

    stored
        .as_object_mut()
        .expect("the stored value was just made an object")
        .extend(new);
}

/// Merge new error bags into the stored ones.
fn merge_errors(stored: &mut Value, new: Value) {
    let mut bags: ErrorBags = decode(Some(std::mem::take(stored)));
    bags.merge(decode(Some(new)));
    *stored = serde_json::to_value(bags).unwrap_or_default();
}

/// A stored value, or the default when it's missing or no longer decodes.
fn decode<T: DeserializeOwned + Default>(value: Option<Value>) -> T {
    value
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// An in-memory session. Clones share their data.
///
/// Useful in tests, or as a starting point for an adapter.
#[derive(Debug, Clone, Default)]
pub struct ArraySession {
    values: Arc<Mutex<HashMap<String, Value>>>,
}

impl ArraySession {
    /// Create an empty session.
    pub fn new() -> Self {
        Self::default()
    }

    fn values(&self) -> std::sync::MutexGuard<'_, HashMap<String, Value>> {
        self.values.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Session for ArraySession {
    async fn get(&self, key: &str) -> Option<Value> {
        self.values().get(key).cloned()
    }

    async fn put(&self, key: &str, value: Value) {
        self.values().insert(key.to_owned(), value);
    }

    async fn pull(&self, key: &str) -> Option<Value> {
        self.values().remove(key)
    }

    async fn forget(&self, key: &str) {
        self.values().remove(key);
    }

    async fn merge_value(&self, key: &str, value: Value, merge: fn(&mut Value, Value)) {
        // Hold the lock across the whole read-modify-write, with no await
        // in between, so concurrent saves (and a save against a pull)
        // cannot lose each other's data.
        let mut values = self.values();
        let mut stored = values.get(key).cloned().unwrap_or(Value::Null);
        merge(&mut stored, value);
        values.insert(key.to_owned(), stored);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::errors::ValidationErrors;

    fn handoff(flash_key: &str, field: &str) -> Handoff {
        let mut handoff = Handoff::default();
        handoff.flash.insert(flash_key.to_owned(), json!("notice"));
        handoff
            .errors
            .add("default", ValidationErrors::new().with(field, "Invalid."));
        handoff
    }

    #[tokio::test]
    async fn concurrent_saves_on_array_session_keep_the_union() {
        let session: SharedSession = Arc::new(ArraySession::new());

        let (first, second) = (session.clone(), session.clone());
        tokio::join!(
            async move { handoff("first", "email").save(&first).await },
            async move { handoff("second", "name").save(&second).await },
        );

        let flash: Map<String, Value> = decode(session.get(key::FLASH).await);
        assert!(flash.contains_key("first"), "flash was lost: {flash:?}");
        assert!(flash.contains_key("second"), "flash was lost: {flash:?}");

        let errors: ErrorBags = decode(session.get(key::ERRORS).await);
        assert_eq!(
            errors.to_prop(None, false),
            json!({ "email": "Invalid.", "name": "Invalid." })
        );
    }

    /// A session implementing only the original four operations: it must
    /// keep compiling, and the default `merge_value` must merge for it.
    struct FourOpSession(ArraySession);

    impl Session for FourOpSession {
        async fn get(&self, key: &str) -> Option<Value> {
            Session::get(&self.0, key).await
        }

        async fn put(&self, key: &str, value: Value) {
            Session::put(&self.0, key, value).await;
        }

        async fn pull(&self, key: &str) -> Option<Value> {
            Session::pull(&self.0, key).await
        }

        async fn forget(&self, key: &str) {
            Session::forget(&self.0, key).await;
        }
    }

    #[tokio::test]
    async fn the_default_merge_value_merges_through_get_and_put() {
        let session = FourOpSession(ArraySession::new());

        Session::merge_value(&session, key::FLASH, json!({ "first": 1 }), merge_flash).await;
        Session::merge_value(&session, key::FLASH, json!({ "second": 2 }), merge_flash).await;

        assert_eq!(
            Session::get(&session, key::FLASH).await,
            Some(json!({ "first": 1, "second": 2 }))
        );
    }

    /// Counts get/forget calls, to prove `expire` removes in one pull.
    struct CountingSession {
        inner: ArraySession,
        gets: AtomicUsize,
        forgets: AtomicUsize,
    }

    impl Session for CountingSession {
        async fn get(&self, key: &str) -> Option<Value> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Session::get(&self.inner, key).await
        }

        async fn put(&self, key: &str, value: Value) {
            Session::put(&self.inner, key, value).await;
        }

        async fn pull(&self, key: &str) -> Option<Value> {
            Session::pull(&self.inner, key).await
        }

        async fn forget(&self, key: &str) {
            self.forgets.fetch_add(1, Ordering::SeqCst);
            Session::forget(&self.inner, key).await;
        }
    }

    #[tokio::test]
    async fn expire_removes_each_key_with_a_single_pull() {
        let session = CountingSession {
            inner: ArraySession::new(),
            gets: AtomicUsize::new(0),
            forgets: AtomicUsize::new(0),
        };
        Session::put(&session, key::FLASH, json!({ "stale": true })).await;
        Session::put(&session, key::ERRORS, json!({ "stale": true })).await;

        let session: SharedSession = Arc::new(session);
        Handoff::expire(&session, false).await;

        assert_eq!(session.get(key::FLASH).await, None);
        assert_eq!(session.get(key::ERRORS).await, None);
    }

    #[tokio::test]
    async fn expire_never_calls_get_or_forget() {
        let counting = Arc::new(CountingSession {
            inner: ArraySession::new(),
            gets: AtomicUsize::new(0),
            forgets: AtomicUsize::new(0),
        });
        Session::put(counting.as_ref(), key::FLASH, json!({ "stale": true })).await;

        let session: SharedSession = counting.clone();
        Handoff::expire(&session, false).await;

        assert_eq!(counting.gets.load(Ordering::SeqCst), 0);
        assert_eq!(counting.forgets.load(Ordering::SeqCst), 0);
        assert_eq!(Session::get(&counting.inner, key::FLASH).await, None);
    }
}
