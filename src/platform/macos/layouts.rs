//! Installed system layouts: tables, current, select (slice S4).

use crate::core::layout_map::LayoutPair;
use crate::core::types::LayoutId;
use crate::platform::LayoutProvider;

/// Stub until slice S4.
#[derive(Debug, Default)]
pub struct MacLayouts {}

impl LayoutProvider for MacLayouts {
    fn pair(&self) -> Option<LayoutPair> {
        None
    }

    fn current(&self) -> LayoutId {
        LayoutId(0)
    }

    fn select(&self, _id: LayoutId) {}
}
