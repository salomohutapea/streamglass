//! Crate version metadata.

/// Return the `streamglass-core` crate version from Cargo metadata.
#[must_use]
pub fn core_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
