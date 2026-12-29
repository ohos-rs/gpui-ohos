#[path = "../../../src/ohos/dynamic_textures.rs"]
mod dynamic_textures;
#[path = "../../../src/ohos/features.rs"]
mod features;
#[path = "../../../src/ohos/image_alpha.rs"]
mod image_alpha;
#[path = "../../../src/ohos/presentation.rs"]
mod presentation;
#[path = "../../../src/ohos/quad_pipeline.rs"]
mod quad_pipeline;
#[path = "../../../src/ohos/render_cache.rs"]
mod render_cache;
#[path = "../../../src/ohos/wgpu_atlas.rs"]
mod wgpu_atlas;
#[path = "../../../src/ohos/wgpu_context.rs"]
mod wgpu_context;
#[path = "../../../src/ohos/wgpu_renderer.rs"]
mod wgpu_renderer;

#[cfg(test)]
mod features_tier_tests {
    use super::features::{api_capabilities, ApiCapabilities, MIN_API};

    #[test]
    fn compiled_feature_tier_matches_min_api_and_capabilities() {
        let (expected_min, expected_compiled23, expected_compiled26) = if cfg!(feature = "api-26") {
            (26, true, true)
        } else if cfg!(feature = "api-23") {
            (23, true, false)
        } else {
            (20, false, false)
        };
        assert_eq!(MIN_API, expected_min);

        for api in [19, 20, 22, 23, 25, 26, 27] {
            let caps = ApiCapabilities::for_api(api);
            assert_eq!(caps.api_level, api);
            assert_eq!(caps.minimum_api_level, expected_min);
            assert_eq!(caps.compiled_api23, expected_compiled23);
            assert_eq!(caps.compiled_api26, expected_compiled26);
            assert_eq!(caps.api23, expected_compiled23 && api >= 23);
            assert_eq!(caps.api26, expected_compiled26 && api >= 26);
        }

        let host_caps = api_capabilities();
        assert_eq!(host_caps, ApiCapabilities::for_api(0));
        assert!(!host_caps.api23);
        assert!(!host_caps.api26);
    }
}
