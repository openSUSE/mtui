//! Test isolation shared with dependent crates' tests (the `test-support`
//! feature): nothing here is part of a shipped binary.

/// Points `$OSC_CONFIG` at a missing file for its lifetime, so building the
/// OBS or teregen client fails offline instead of reading the operator's
/// real oscrc, and restores the previous value on drop. Only valid inside
/// `#[serial(osc_config_env)]`.
pub struct NoOscrc {
    prev: Option<std::ffi::OsString>,
}

impl NoOscrc {
    /// Points `$OSC_CONFIG` at a file that does not exist.
    #[allow(unsafe_code)]
    #[must_use]
    pub fn set() -> Self {
        let prev = std::env::var_os("OSC_CONFIG");
        // SAFETY: callers hold `#[serial(osc_config_env)]`.
        unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
        Self { prev }
    }

    /// Points `$OSC_CONFIG` at `oscrc` instead, for tests that need the
    /// credentials to resolve.
    #[allow(unsafe_code)]
    #[must_use]
    pub fn set_to(oscrc: &std::path::Path) -> Self {
        let prev = std::env::var_os("OSC_CONFIG");
        // SAFETY: callers hold `#[serial(osc_config_env)]`.
        unsafe { std::env::set_var("OSC_CONFIG", oscrc) };
        Self { prev }
    }
}

impl Drop for NoOscrc {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: still inside the caller's `#[serial(osc_config_env)]`.
        unsafe {
            match self.prev.take() {
                Some(prev) => std::env::set_var("OSC_CONFIG", prev),
                None => std::env::remove_var("OSC_CONFIG"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NoOscrc;

    #[test]
    #[serial_test::serial(osc_config_env)]
    fn an_inner_guard_hands_the_outer_value_back() {
        let _outer = NoOscrc::set();
        let outer = std::env::var_os("OSC_CONFIG");
        {
            let _inner = NoOscrc::set_to(std::path::Path::new("/nonexistent/inner"));
            assert_eq!(
                std::env::var_os("OSC_CONFIG").as_deref(),
                Some(std::ffi::OsStr::new("/nonexistent/inner"))
            );
        }
        assert_eq!(std::env::var_os("OSC_CONFIG"), outer);
    }
}
