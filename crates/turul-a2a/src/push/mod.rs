//! Push notification delivery.
//!
//! This module hosts the framework's push-delivery surface: the
//! delivery-coordination storage contract, the worker that dispatches
//! outbound HTTP POSTs, and the supporting invariants around SSRF
//! safety and secret redaction.
//!
//! The storage contract — [`A2aPushDeliveryStore`] — is additive to
//! [`crate::storage::A2aPushNotificationStorage`]: configs are still
//! CRUD'd through the push-notification-storage trait; this trait
//! handles only the per-delivery claim bookkeeping that multi-instance
//! deployments need. Adopters that do not wire a delivery worker do
//! not need to implement this trait — configs remain stored, just
//! not delivered (the current framework behaviour).
//!
//! The trait docstrings carry the normative contract; backend parity
//! tests in `crates/turul-a2a/src/storage/parity_tests.rs` gate
//! per-backend acceptance.

pub mod claim;
pub mod delivery;
pub mod dispatcher;
pub mod secret;
pub mod ssrf;
mod transport;

pub use claim::{
    A2aPushDeliveryStore, AbandonedReason, ClaimStatus, DeliveryClaim, DeliveryErrorClass,
    DeliveryOutcome, FailedDelivery, GaveUpReason, PendingDispatch, ReclaimableClaim,
};
pub use dispatcher::PushDispatcher;
pub use secret::{Secret, redact_in_str};
pub use ssrf::{SsrfBlockReason, SsrfDecision, is_blocked_ip};
pub use transport::PushTransport;
#[cfg(test)]
pub(crate) use transport::for_tests as test_transport;
