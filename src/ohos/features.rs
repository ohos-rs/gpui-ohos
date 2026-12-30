//! Compiled OpenHarmony API tier capabilities intersected with a runtime SDK API level.

/// Minimum OpenHarmony SDK API level required by the features compiled into this crate.
pub const MIN_API: u32 = if cfg!(feature = "api-26") {
    26
} else if cfg!(feature = "api-23") {
    23
} else {
    20
};

/// Effective OpenHarmony API capabilities compiled into this crate intersected with a runtime SDK
/// API level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub struct ApiCapabilities {
    /// Runtime OpenHarmony SDK API level reported by `OH_GetSdkApiVersion`.
    pub api_level: u32,
    /// Minimum OpenHarmony SDK API level required by the compiled Cargo feature tier.
    pub minimum_api_level: u32,
    /// Whether API 23 enhancements (`api-23`) were compiled into this crate.
    pub compiled_api23: bool,
    /// Whether API 26 enhancements (`api-26`) were compiled into this crate.
    pub compiled_api26: bool,
    /// Whether API 23 enhancements are both compiled in and supported on this runtime.
    pub api23: bool,
    /// Whether API 26 enhancements are both compiled in and supported on this runtime.
    pub api26: bool,
}

impl ApiCapabilities {
    /// Computes effective API capabilities for a supplied OpenHarmony SDK API level.
    pub const fn for_api(api_level: u32) -> Self {
        Self::with_compiled(
            api_level,
            cfg!(feature = "api-23"),
            cfg!(feature = "api-26"),
        )
    }

    const fn with_compiled(api_level: u32, api23: bool, api26: bool) -> Self {
        let api23 = api23 || api26;
        Self {
            api_level,
            minimum_api_level: MIN_API,
            compiled_api23: api23,
            compiled_api26: api26,
            api23: api23 && api_level >= 23,
            api26: api26 && api_level >= 26,
        }
    }

    #[cfg(feature = "api-26")]
    pub(crate) const fn consume_ime_key_events(self) -> bool {
        self.api26 && cfg!(feature = "ime-consume-key-events")
    }

    /// Queries the current device's OpenHarmony SDK API level and computes effective capabilities.
    pub fn current() -> Self {
        #[cfg(target_env = "ohos")]
        {
            Self::for_api(ohos_device_binding::sdk_api_version())
        }
        #[cfg(not(target_env = "ohos"))]
        {
            Self::for_api(0)
        }
    }
}

/// Returns the effective OpenHarmony API capabilities for the running device.
pub fn api_capabilities() -> ApiCapabilities {
    ApiCapabilities::current()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_api_matches_compiled_feature_tier() {
        let expected = if cfg!(feature = "api-26") {
            26
        } else if cfg!(feature = "api-23") {
            23
        } else {
            20
        };
        assert_eq!(MIN_API, expected);
    }

    #[test]
    fn for_api_intersects_compiled_features_with_runtime_level() {
        let expected_compiled26 = cfg!(feature = "api-26");
        let expected_compiled23 = cfg!(feature = "api-23") || expected_compiled26;

        for api in [19, 20, 22, 23, 25, 26, 27] {
            let caps = ApiCapabilities::for_api(api);
            assert_eq!(caps.api_level, api);
            assert_eq!(caps.minimum_api_level, MIN_API);
            assert_eq!(caps.compiled_api23, expected_compiled23);
            assert_eq!(caps.compiled_api26, expected_compiled26);
            assert_eq!(caps.api23, expected_compiled23 && api >= 23);
            assert_eq!(caps.api26, expected_compiled26 && api >= 26);
        }
    }

    #[test]
    fn enhancements_require_both_build_and_runtime_support() {
        for api in [19, 20, 22, 23, 25, 26, 27] {
            for (compiled23, compiled26) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let expected_compiled23 = compiled23 || compiled26;
                let caps = ApiCapabilities::with_compiled(api, compiled23, compiled26);
                assert_eq!(caps.api_level, api);
                assert_eq!(caps.minimum_api_level, MIN_API);
                assert_eq!(caps.compiled_api23, expected_compiled23);
                assert_eq!(caps.compiled_api26, compiled26);
                assert_eq!(caps.api23, expected_compiled23 && api >= 23);
                assert_eq!(caps.api26, compiled26 && api >= 26);
            }
        }
    }

    #[cfg(not(target_env = "ohos"))]
    #[test]
    fn non_ohos_current_reports_api_zero() {
        assert_eq!(ApiCapabilities::current(), ApiCapabilities::for_api(0));
        assert_eq!(api_capabilities(), ApiCapabilities::for_api(0));
    }
}
