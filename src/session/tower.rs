use serde_json::Value;

use super::Session;

/// Backs Inertia with [`tower_sessions::Session`], and so with any of its
/// stores (memory, Redis, SQL, signed cookies, ...).
impl Session for tower_sessions::Session {
    async fn get(&self, key: &str) -> Option<Value> {
        self.get::<Value>(key)
            .await
            .inspect_err(|error| tracing::warn!(key, %error, "failed to read from the session"))
            .ok()
            .flatten()
    }

    async fn put(&self, key: &str, value: Value) {
        if let Err(error) = self.insert(key, value).await {
            tracing::warn!(key, %error, "failed to write to the session");
        }
    }

    async fn pull(&self, key: &str) -> Option<Value> {
        // `remove_value` (under `remove`) marks the session modified even
        // when the key is absent, which would save an otherwise untouched
        // session - and `Handoff::expire` pulls keys that usually are
        // absent. Check first, so an absent key is not removed at all.
        // This check-then-remove is not atomic, but tower-sessions loads
        // a per-request record snapshot and writes the whole record back
        // at the end of the response, so cross-request atomicity cannot
        // be provided at this level anyway (see `merge_value` below).
        let value = Session::get(self, key).await?;

        self.remove::<Value>(key)
            .await
            .inspect_err(|error| tracing::warn!(key, %error, "failed to read from the session"))
            .ok()
            .flatten()
            .or(Some(value))
    }

    async fn forget(&self, key: &str) {
        if let Err(error) = self.remove_value(key).await {
            tracing::warn!(key, %error, "failed to write to the session");
        }
    }

    async fn merge_value(&self, key: &str, value: Value, merge: fn(&mut Value, Value)) {
        // Get and insert back to back on this handle, with no intervening
        // await on another key: this narrows the read-modify-write window
        // but does not close it. tower-sessions snapshots the whole record
        // for a request and writes it back whole at the end, so
        // whole-record last-writer-wins between concurrent requests lives
        // below this crate's session trait and cannot be fixed here.
        let mut stored = Session::get(self, key).await.unwrap_or(Value::Null);
        merge(&mut stored, value);
        Session::put(self, key, stored).await;
    }
}
