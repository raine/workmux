//! Guest-side detection helpers for sandbox environments.
//!
//! When `WM_SANDBOX_GUEST=1` is set, the workmux binary is running inside
//! a sandbox (Lima VM or Docker container) and should use RPC instead of
//! direct tmux/host operations.

/// Check if running inside a sandbox guest VM.
pub fn is_sandbox_guest() -> bool {
    std::env::var_os("WM_SANDBOX_GUEST").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_sandbox_guest_when_unset() {
        // Should be false when env var is not set (default in test env)
        // Note: this test assumes WM_SANDBOX_GUEST is not set in the test runner
        if std::env::var_os("WM_SANDBOX_GUEST").is_none() {
            assert!(!is_sandbox_guest());
        }
    }
}
