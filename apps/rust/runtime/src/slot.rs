//! The host's limit on calls to one model provider.
//!
//! The worker makes the provider's HTTP calls, but the host owns the per-provider limit that every conversation of the
//! server shares (Go's `providerLoad`), so the worker asks the host for a slot before each model request and tells it
//! how the request went: the response status when it arrives, and the end of the reply's stream.

use async_trait::async_trait;
use octet_ai::{AiError, ProviderRequestContext, ProviderRequestHook};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::{mpsc, Mutex};

#[derive(Clone)]
pub struct Slot {
    grants: Arc<Mutex<mpsc::UnboundedReceiver<()>>>,
    held: Arc<AtomicBool>,
    wire: crate::Wire,
}

impl Slot {
    pub fn new(grants: mpsc::UnboundedReceiver<()>, wire: crate::Wire) -> Self {
        Self {
            grants: Arc::new(Mutex::new(grants)),
            held: Arc::default(),
            wire,
        }
    }

    /// Waits until the host grants a slot. A host that is gone has nothing to wait for: the request goes out and fails
    /// with the rest of the run.
    pub async fn enter(&self) {
        if self.held.swap(false, Ordering::SeqCst) {
            let _ = self.wire.write(&json!({"type": "slot_end"}));
        }
        if self.wire.write(&json!({"type": "slot"})).is_err() {
            return;
        }
        if self.grants.lock().await.recv().await.is_some() {
            self.held.store(true, Ordering::SeqCst);
        }
    }

    /// The provider answered with this status.
    pub fn response(&self, status: u16) {
        if self.held.load(Ordering::SeqCst) {
            let _ = self
                .wire
                .write(&json!({"type": "slot_status", "status": status}));
            if !(200..300).contains(&status) {
                self.held.store(false, Ordering::SeqCst);
            }
        }
    }

    /// The reply's stream, or the run, ended.
    pub fn end(&self) {
        if self.held.swap(false, Ordering::SeqCst) {
            let _ = self.wire.write(&json!({"type": "slot_end"}));
        }
    }
}

/// Tells the host how each response went.
pub struct SlotHook(pub Slot);

#[async_trait]
impl ProviderRequestHook for SlotHook {
    async fn after_response(
        &self,
        _context: &ProviderRequestContext,
        status: http::StatusCode,
        _headers: &http::HeaderMap,
    ) -> Result<(), AiError> {
        self.0.response(status.as_u16());
        Ok(())
    }
}
