//! Application identifiers: terminals, browsers, line-copy editors (slice S6).

use crate::core::types::AppKind;

/// Stub until slice S6.
pub fn classify(_bundle_id: &str) -> AppKind {
    AppKind::Ordinary
}
