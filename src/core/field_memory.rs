//! What was last typed in a few recent input fields, so that a click or a switch of window
//! does not lose it. Kept in memory only, never written or logged.

use std::time::{Duration, Instant};

use crate::core::types::FieldId;

/// Most fields remembered; the one remembered longest ago is dropped first.
pub const FIELDS: usize = 8;
/// A field is forgotten this long after it was left.
pub const IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug)]
pub struct FieldMemory<T> {
    /// Oldest first.
    entries: Vec<(FieldId, Instant, T)>,
}

impl<T> Default for FieldMemory<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<T: Clone> FieldMemory<T> {
    pub fn put(&mut self, field: FieldId, content: T, now: Instant) {
        self.expire(now);
        self.remove(field);
        if self.entries.len() == FIELDS {
            self.entries.remove(0);
        }
        self.entries.push((field, now, content));
    }

    pub fn get(&mut self, field: FieldId, now: Instant) -> Option<T> {
        self.expire(now);
        self.entries
            .iter()
            .find(|(id, ..)| *id == field)
            .map(|(.., content)| content.clone())
    }

    pub fn remove(&mut self, field: FieldId) {
        self.entries.retain(|(id, ..)| *id != field);
    }

    pub fn expire(&mut self, now: Instant) {
        self.entries
            .retain(|(_, stored, _)| now.duration_since(*stored) < IDLE_LIMIT);
    }

    pub fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        self.entries.retain(|(.., content)| keep(content));
    }

    pub fn for_each_mut(&mut self, mut change: impl FnMut(&mut T)) {
        for (.., content) in &mut self.entries {
            change(content);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(element: u64) -> FieldId {
        FieldId {
            pid: 1,
            window: 2,
            element,
        }
    }

    #[test]
    fn one_entry_per_field_bounded_and_expiring() {
        let start = Instant::now();
        let mut memory = FieldMemory::default();
        memory.put(field(0), 1, start);
        memory.put(field(0), 2, start);
        assert_eq!(memory.get(field(0), start), Some(2));
        assert_eq!(memory.get(field(1), start), None);
        for n in 1..=FIELDS as u64 {
            memory.put(field(n), 3, start);
        }
        assert_eq!(memory.get(field(0), start), None, "the oldest is dropped");
        assert_eq!(memory.get(field(1), start), Some(3));
        let almost = start + IDLE_LIMIT - Duration::from_secs(1);
        assert_eq!(memory.get(field(1), almost), Some(3));
        assert_eq!(memory.get(field(1), start + IDLE_LIMIT), None);
        assert!(memory.is_empty());
    }
}
