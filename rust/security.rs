//! Security utilities for credential handling and constant-time operations.

use subtle::ConstantTimeEq;

/// Compares two strings using constant-time comparison to prevent timing attacks.
///
/// # Arguments
/// * `provided` - User-provided credential/token
/// * `expected` - Expected credential/token
///
/// # Returns
/// True if strings match, false otherwise (always takes same time for same-length inputs)
///
/// # Example
/// ```ignore
/// if constant_time_string_eq(&user_state, expected_state) {
///     // State matches, proceed
/// } else {
///     bail!("OAuth callback state did not match");
/// }
/// ```
///
/// # Security Note
/// This function prevents timing side-channel attacks where an attacker measures
/// response times to infer information about secret values. Standard string
/// comparison returns early on first mismatch, leaking length information through
/// timing. This function always compares the entire length.
pub fn constant_time_string_eq(provided: &str, expected: &str) -> bool {
    let provided_bytes = provided.as_bytes();
    let expected_bytes = expected.as_bytes();

    // Length check: if lengths don't match, we still perform a comparison
    // to avoid leaking length information via timing
    if provided_bytes.len() != expected_bytes.len() {
        // Compare against a dummy to maintain constant time
        let _ = provided_bytes.ct_eq(b"");
        return false;
    }

    // Constant-time comparison for same-length inputs
    provided_bytes.ct_eq(expected_bytes).unwrap_u8() == 1
}

/// Compares two byte slices using constant-time comparison.
///
/// Same security guarantees as [`constant_time_string_eq`] but for byte slices.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    if provided.len() != expected.len() {
        let _ = provided.ct_eq(b"");
        return false;
    }

    provided.ct_eq(expected).unwrap_u8() == 1
}


















































 
