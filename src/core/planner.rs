//! Context to plan: what to erase, type or paste (slices S9 and S10).

use crate::core::layout_map::LayoutPair;
use crate::core::types::{AppKind, LineSnapshot, Plan, Probe};

/// Stub until slice S9.
pub fn plan(_line: &LineSnapshot, _app: AppKind, _selection: Probe, _pair: &LayoutPair) -> Plan {
    Plan::Nothing
}
