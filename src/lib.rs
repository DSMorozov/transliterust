//! transliterust: re-types the selected text or the last word in the other keyboard layout.

pub mod core;
pub mod platform;
pub mod worker;

/// Commit the application was built from.
pub const BUILD_COMMIT: &str = env!("BUILD_COMMIT");

#[cfg(test)]
mod tests {
    #[test]
    fn the_build_names_its_commit() {
        assert!(!super::BUILD_COMMIT.is_empty());
    }
}
