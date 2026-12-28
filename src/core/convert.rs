//! Word and selection conversion (slice S3).
//!
//! The conversion takes the source and the target layout as input and must not assume
//! particular languages. Choosing the direction belongs to `LayoutPair::convert_text`.

use crate::core::layout_map::{LayoutMap, LayoutPair};
use crate::core::types::{Converted, KeyStroke, LayoutId};

/// Converts text typed in layout `from` into layout `to`. Stub until slice S3.
pub fn convert(text: &str, _from: &LayoutMap, _to: &LayoutMap) -> String {
    text.to_owned()
}

impl LayoutPair {
    /// Characters the same keys produce in layout `to`. Stub until slice S3.
    pub fn render(&self, _keys: &[KeyStroke], _to: LayoutId) -> String {
        String::new()
    }

    /// Chooses the direction and converts; `None` if there is nothing to convert.
    /// Stub until slice S3.
    pub fn convert_text(&self, _text: &str, _current: LayoutId) -> Option<Converted> {
        None
    }
}
