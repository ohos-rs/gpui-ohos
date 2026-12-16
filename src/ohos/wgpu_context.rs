use super::{
    render_cache::RenderCache,
    wgpu_renderer::{PipelineKey, WgpuBindGroupLayouts, WgpuPipelines},
};
use anyhow::Context as _;
use parking_lot::Mutex;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use wgpu::hal::Instance as _;

#[derive(Debug)]
struct OhosDisplayHandle;

impl raw_window_handle::HasDisplayHandle for OhosDisplayHandle {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(raw_window_handle::DisplayHandle::ohos())
    }
}

/// Errors reported by wgpu's device-wide callbacks.
///
/// A device has exactly one lost callback and one uncaptured-error callback, so this
/// state is installed once per device and shared by every renderer using it.
#[derive(Default)]
pub struct DeviceErrorState {
    lost: AtomicBool,
    #[cfg(feature = "fast")]
    destroyed_or_lost: Arc<AtomicBool>,
    last_error: Mutex<(u64, Option<String>)>,
}

impl DeviceErrorState {
    fn install(device: &wgpu::Device) -> Arc<Self> {
        let errors = Arc::new(Self::default());
        device.set_device_lost_callback({
            let errors = Arc::clone(&errors);
            move |reason, message| {
                log::error!("wgpu device lost: reason={reason:?}, message={message}");
                #[cfg(feature = "fast")]
                errors.destroyed_or_lost.store(true, Ordering::Release);
                if reason != wgpu::DeviceLostReason::Destroyed {
                    errors.lost.store(true, Ordering::Release);
                }
            }
        });
        device.on_uncaptured_error(Arc::new({
            let errors = Arc::clone(&errors);
            move |error| {
                log::error!("wgpu uncaptured error: {error}");
                errors.record(error.to_string());
            }
        }));
        errors
    }

    pub fn device_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    #[cfg(feature = "fast")]
    pub(crate) fn destroyed_or_lost_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.destroyed_or_lost)
    }

    fn record(&self, error: String) {
        let mut last_error = self.last_error.lock();
        last_error.0 = last_error.0.wrapping_add(1);
        last_error.1 = Some(error);
    }

    #[allow(dead_code)]
    pub fn observe_error(&self, generation: &mut u64) -> Option<String> {
        let last_error = self.last_error.lock();
        if *generation == last_error.0 {
            return None;
        }
        *generation = last_error.0;
        last_error.1.clone()
    }
}

pub struct WgpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    #[cfg(feature = "fast")]
    pub(crate) dynamic_textures: Arc<super::dynamic_textures::DynamicTextures>,
    dual_source_blending: bool,
    color_texture_format: wgpu::TextureFormat,
    errors: Arc<DeviceErrorState>,
    pub(super) render_shader: OnceLock<wgpu::ShaderModule>,
    pub(super) render_layouts: OnceLock<WgpuBindGroupLayouts>,
    pub(super) render_pipelines: RenderCache<PipelineKey, WgpuPipelines>,
}

impl WgpuContext {
    pub(crate) fn create_instance() -> wgpu::Instance {
        let default_backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        let backends = match wgpu::Backends::from_env() {
            Some(configured_backends) if configured_backends.is_empty() => {
                log::warn!(
                    "WGPU_BACKEND is set but no valid backend was parsed; falling back to {:?}",
                    default_backends
                );
                default_backends
            }
            Some(configured_backends) => configured_backends,
            None => default_backends,
        };

        log::info!("OHOS WGPU backends configured: {:?}", backends);
        let mut instance_flags = wgpu::InstanceFlags::from_env_or_default();
        let validation_override_present = std::env::var_os("WGPU_VALIDATION").is_some();
        let debug_override_present = std::env::var_os("WGPU_DEBUG").is_some();
        if !validation_override_present && !debug_override_present {
            instance_flags.remove(wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::DEBUG);
        }

        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            flags: instance_flags,
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: Some(Box::new(OhosDisplayHandle)),
        })
    }

    #[allow(dead_code)]
    pub fn new() -> anyhow::Result<Self> {
        let instance = Self::create_instance();
        Self::from_instance(instance, None)
    }

    pub(crate) fn from_instance(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> anyhow::Result<Self> {
        let device_id_filter = match std::env::var("ZED_DEVICE_ID") {
            Ok(val) => match parse_pci_id(&val)
                .context("Failed to parse device ID from `ZED_DEVICE_ID` environment variable")
            {
                Ok(device_id) => Some(device_id),
                Err(error) => {
                    log::error!("{error:#}");
                    None
                }
            },
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => {
                log::error!(
                    "Failed to read value of `ZED_DEVICE_ID` environment variable: {error}"
                );
                None
            }
        };

        let dual_source_blending_available = false;

        let mut required_features = wgpu::Features::empty();
        if dual_source_blending_available {
            required_features |= wgpu::Features::DUAL_SOURCE_BLENDING;
        } else {
            log::warn!(
                "Dual-source blending not available on this GPU. \
                Subpixel text antialiasing will be disabled."
            );
        }

        let (adapter, device, queue, color_texture_format) =
            smol::block_on(Self::select_adapter_and_device(
                &instance,
                device_id_filter,
                required_features,
                compatible_surface,
            ))?;

        let errors = DeviceErrorState::install(&device);

        log_adapter_details(
            &adapter,
            color_texture_format,
            dual_source_blending_available,
        );

        let device = Arc::new(device);
        let queue = Arc::new(queue);
        #[cfg(feature = "fast")]
        let dynamic_textures = Arc::new(super::dynamic_textures::DynamicTextures::new_with_lost(
            device.clone(),
            queue.clone(),
            super::dynamic_textures::DynamicTextureUploads::install(
                device.limits().max_texture_dimension_2d,
            ),
            errors.destroyed_or_lost_flag(),
        ));
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            #[cfg(feature = "fast")]
            dynamic_textures,
            dual_source_blending: dual_source_blending_available,
            color_texture_format,
            errors,
            render_shader: OnceLock::new(),
            render_layouts: OnceLock::new(),
            render_pipelines: RenderCache::default(),
        })
    }

    async fn select_adapter_and_device(
        instance: &wgpu::Instance,
        device_id_filter: Option<u32>,
        required_features: wgpu::Features,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> anyhow::Result<(
        wgpu::Adapter,
        wgpu::Device,
        wgpu::Queue,
        wgpu::TextureFormat,
    )> {
        let mut adapters: Vec<_> = instance.enumerate_adapters(wgpu::Backends::all()).await;

        if adapters.is_empty() {
            anyhow::bail!("No GPU adapters found");
        }

        if let Some(device_id) = device_id_filter {
            log::info!("ZED_DEVICE_ID filter: {:#06x}", device_id);
        }

        Self::sort_adapters(&mut adapters, device_id_filter);

        log::info!("Found {} GPU adapter(s):", adapters.len());
        for adapter in &adapters {
            let info = adapter.get_info();
            log::info!(
                "  - {} (vendor={:#06x}, device={:#06x}, backend={:?}, type={:?})",
                info.name,
                info.vendor,
                info.device,
                info.backend,
                info.device_type,
            );
        }

        if let Some(device_id) = device_id_filter {
            let matched = adapters.iter().any(|adapter| {
                let info = adapter.get_info();
                info.device != 0 && info.device == device_id
            });
            if !matched {
                log::warn!(
                    "No GPU found matching ZED_DEVICE_ID={:#06x}; falling back to default adapter priority",
                    device_id
                );
            }
        }

        for adapter in adapters {
            if let Some(surface) = compatible_surface {
                let info = adapter.get_info();
                if !adapter.is_surface_supported(surface) {
                    log::info!(
                        "Skipping adapter {} ({:?}): surface is not supported",
                        info.name,
                        info.backend
                    );
                    continue;
                }
            }

            let adapter = Self::prepare_adapter(instance, adapter);
            let info = adapter.get_info();
            log::info!("Testing adapter: {} ({:?})...", info.name, info.backend);

            let color_texture_format = match Self::select_color_texture_format(&adapter) {
                Ok(format) => format,
                Err(error) => {
                    log::warn!(
                        "Adapter {} ({:?}) has no usable color atlas format: {error:#}, trying next...",
                        info.name,
                        info.backend
                    );
                    continue;
                }
            };

            match Self::create_device(&adapter, required_features).await {
                Ok((device, queue)) => return Ok((adapter, device, queue, color_texture_format)),
                Err(error) => {
                    log::warn!(
                        "Adapter {} ({:?}) failed to create device: {error:#}, trying next...",
                        info.name,
                        info.backend
                    );
                }
            }
        }

        anyhow::bail!("No usable GPU adapter found")
    }

    /// Sort adapters using the same priority order as upstream `gpui_wgpu`:
    ///
    /// 1. `ZED_DEVICE_ID` match — explicit user override
    /// 2. Device type (Discrete > Integrated > Other > Virtual > Cpu)
    /// 3. Backend — prefer Vulkan/Metal/Dx12 over GL/etc.
    fn sort_adapters(adapters: &mut [wgpu::Adapter], device_id_filter: Option<u32>) {
        adapters.sort_by_key(|adapter| {
            let info = adapter.get_info();
            // Backends like OpenGL report device=0 for all adapters, so
            // device-based matching is only meaningful when non-zero.
            let device_known = info.device != 0;
            let user_override: u8 = match device_id_filter {
                Some(id) if device_known && info.device == id => 0,
                _ => 1,
            };
            let type_priority: u8 = match info.device_type {
                wgpu::DeviceType::DiscreteGpu => 0,
                wgpu::DeviceType::IntegratedGpu => 1,
                wgpu::DeviceType::Other => 2,
                wgpu::DeviceType::VirtualGpu => 3,
                wgpu::DeviceType::Cpu => 4,
            };
            let backend_priority: u8 = match info.backend {
                wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12 => 0,
                _ => 1,
            };

            (user_override, type_priority, backend_priority)
        });
    }

    fn prepare_adapter(instance: &wgpu::Instance, adapter: wgpu::Adapter) -> wgpu::Adapter {
        let webgl2_minimum =
            wgpu::Limits::downlevel_webgl2_defaults().max_inter_stage_shader_variables;
        let info = adapter.get_info();
        if info.backend != wgpu::Backend::Gl
            || adapter.limits().max_inter_stage_shader_variables >= webgl2_minimum
        {
            return adapter;
        }

        if let Some(hal_instance) = unsafe { instance.as_hal::<wgpu::hal::api::Gles>() } {
            // SAFETY: The exposed adapters are enumerated from the HAL instance owned by
            // this exact wgpu instance and are immediately imported back into it.
            let mut hal_adapters = unsafe { hal_instance.enumerate_adapters(None) };
            let selected_index = hal_adapters
                .iter()
                .position(|candidate| {
                    candidate.info.device == info.device && candidate.info.name == info.name
                })
                .or_else(|| (!hal_adapters.is_empty()).then_some(0));
            if let Some(index) = selected_index {
                let mut hal_adapter = hal_adapters.swap_remove(index);
                // OpenHarmony's GLES compatibility layer reports GL_MAX_VARYING_COMPONENTS
                // using a non-component unit. wgpu-hal divides that value by four and exposes
                // only 7 variables on the emulator, although GLES 3 guarantees at least 15.
                // Correct the imported adapter metadata in the platform adaptation layer.
                if hal_adapter
                    .capabilities
                    .limits
                    .max_inter_stage_shader_variables
                    < webgl2_minimum
                {
                    log::warn!(
                        "Correcting OpenHarmony GLES max_inter_stage_shader_variables from {} to {}",
                        hal_adapter.capabilities.limits.max_inter_stage_shader_variables,
                        webgl2_minimum
                    );
                    hal_adapter
                        .capabilities
                        .limits
                        .max_inter_stage_shader_variables = webgl2_minimum;
                }

                // SAFETY: `hal_adapter` was created by `hal_instance`, which is the internal
                // GLES instance backing `instance`.
                return unsafe { instance.create_adapter_from_hal(hal_adapter) };
            }
        }

        adapter
    }

    fn select_color_texture_format(adapter: &wgpu::Adapter) -> anyhow::Result<wgpu::TextureFormat> {
        let required_usages = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        let bgra_features = adapter.get_texture_format_features(wgpu::TextureFormat::Bgra8Unorm);
        let rgba_features = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm);
        if adapter.get_info().backend == wgpu::Backend::Gl
            && rgba_features.allowed_usages.contains(required_usages)
        {
            return Ok(wgpu::TextureFormat::Rgba8Unorm);
        }
        if bgra_features.allowed_usages.contains(required_usages) {
            return Ok(wgpu::TextureFormat::Bgra8Unorm);
        }
        if rgba_features.allowed_usages.contains(required_usages) {
            let info = adapter.get_info();
            log::warn!(
                "Adapter {} ({:?}) does not support Bgra8Unorm atlas textures with usages {:?}; \
                 falling back to Rgba8Unorm atlas textures.",
                info.name,
                info.backend,
                required_usages,
            );
            return Ok(wgpu::TextureFormat::Rgba8Unorm);
        }

        let info = adapter.get_info();
        Err(anyhow::anyhow!(
            "Adapter {} ({:?}, device={:#06x}) does not support a usable color atlas texture \
             format with usages {:?}. Bgra8Unorm allowed usages: {:?}; \
             Rgba8Unorm allowed usages: {:?}.",
            info.name,
            info.backend,
            info.device,
            required_usages,
            bgra_features.allowed_usages,
            rgba_features.allowed_usages,
        ))
    }

    async fn create_device(
        adapter: &wgpu::Adapter,
        required_features: wgpu::Features,
    ) -> anyhow::Result<(wgpu::Device, wgpu::Queue)> {
        let adapter_limits = adapter.limits();
        let required_limits = wgpu::Limits::downlevel_webgl2_defaults()
            .using_resolution(adapter_limits.clone())
            .using_alignment(adapter_limits);
        let desc = wgpu::DeviceDescriptor {
            label: Some("gpui_device"),
            required_features,
            required_limits,
            default_queue: wgpu::QueueDescriptor::default(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        };

        if adapter.get_info().backend == wgpu::Backend::Vulkan {
            if let Some(device_and_queue) = Self::create_ohos_vulkan_device(adapter, &desc)? {
                return Ok(device_and_queue);
            }
        }

        adapter
            .request_device(&desc)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create wgpu device: {e}"))
    }

    fn create_ohos_vulkan_device(
        adapter: &wgpu::Adapter,
        desc: &wgpu::DeviceDescriptor<'_>,
    ) -> anyhow::Result<Option<(wgpu::Device, wgpu::Queue)>> {
        let available_features = adapter.features();
        if !available_features.contains(desc.required_features) {
            anyhow::bail!(
                "Adapter does not support requested features: {:?}",
                desc.required_features - available_features
            );
        }

        let mut effective_features = desc.required_features;
        if available_features.contains(wgpu::Features::CORE_FEATURES_AND_LIMITS) {
            effective_features |= wgpu::Features::CORE_FEATURES_AND_LIMITS;
        }

        let adapter_info = adapter.get_info();

        // SAFETY: The HAL adapter guard is scoped to opening the raw Vulkan device and
        // dropped before handing ownership of `open_device` back to `adapter`.
        let open_device = unsafe {
            let Some(hal_adapter) = adapter.as_hal::<wgpu::hal::api::Vulkan>() else {
                return Ok(None);
            };
            let mut filtered_extensions =
                hal_adapter.required_device_extensions(effective_features);
            if !filter_ohos_vulkan_extensions(&adapter_info, &mut filtered_extensions) {
                return Ok(None);
            }
            let filtered_features =
                hal_adapter.physical_device_features(&filtered_extensions, effective_features);

            // On HarmonyOS Maleoon Vulkan drivers, enabling optional `VK_KHR_external_memory_fd`
            // (observed on Maleoon 910 / `vulkan.hvgr_v200.so`) or `VK_EXT_robustness2` (observed
            // on Maleoon 935) causes a SIGSEGV inside `vkCreateDescriptorSetLayout` when wgpu
            // creates its internal empty bind group layout. Omit those extensions and recompute
            // `device_features` so `VkDeviceCreateInfo.pNext` does not chain feature structs for
            // disabled extensions.
            hal_adapter
                .open_with_callback(
                    effective_features,
                    &desc.required_limits,
                    &desc.memory_hints,
                    Some(Box::new(move |args| {
                        *args.extensions = filtered_extensions;
                        *args.device_features = filtered_features;
                        log::info!(
                            "Opened OHOS Vulkan device with extensions: {:?}",
                            args.extensions
                        );
                    })),
                )
                .map_err(|e| anyhow::anyhow!("Failed to open OHOS Vulkan HAL device: {e}"))?
        };

        let effective_desc = wgpu::DeviceDescriptor {
            required_features: effective_features,
            ..desc.clone()
        };
        // SAFETY: `open_device` was created from `adapter`'s underlying HAL adapter using
        // `effective_features` and `effective_desc.required_limits`.
        let device_and_queue =
            unsafe { adapter.create_device_from_hal(open_device, &effective_desc) }
                .map_err(|e| anyhow::anyhow!("Failed to create wgpu device from HAL: {e}"))?;
        Ok(Some(device_and_queue))
    }

    pub fn supports_dual_source_blending(&self) -> bool {
        self.dual_source_blending
    }

    pub fn color_texture_format(&self) -> wgpu::TextureFormat {
        self.color_texture_format
    }

    #[allow(dead_code)]
    pub fn device_lost(&self) -> bool {
        self.errors.device_lost()
    }

    pub fn errors(&self) -> &Arc<DeviceErrorState> {
        &self.errors
    }
}

const HUAWEI_VENDOR_ID: u32 = 0x19e5;
const EXTERNAL_MEMORY_FD_EXT: &std::ffi::CStr = c"VK_KHR_external_memory_fd";
const ROBUSTNESS2_EXT: &std::ffi::CStr = c"VK_EXT_robustness2";

fn is_huawei_maleoon_adapter(info: &wgpu::AdapterInfo) -> bool {
    info.vendor == HUAWEI_VENDOR_ID
        || info.name.to_ascii_lowercase().contains("maleoon")
        || info.driver.to_ascii_lowercase().contains("maleoon")
}

fn filter_ohos_vulkan_extensions(
    info: &wgpu::AdapterInfo,
    extensions: &mut Vec<&'static std::ffi::CStr>,
) -> bool {
    let omit_robustness2 = is_huawei_maleoon_adapter(info);
    let original_len = extensions.len();
    extensions.retain(|ext| {
        *ext != EXTERNAL_MEMORY_FD_EXT && (!omit_robustness2 || *ext != ROBUSTNESS2_EXT)
    });
    extensions.len() != original_len
}

fn log_adapter_details(
    adapter: &wgpu::Adapter,
    color_texture_format: wgpu::TextureFormat,
    dual_source_blending: bool,
) {
    let info = adapter.get_info();
    let downlevel = adapter.get_downlevel_capabilities();
    let limits = adapter.limits();
    log::info!(
        "Selected GPU adapter: name={:?}, backend={:?}, type={:?}, driver={:?}, driver_info={:?}",
        info.name,
        info.backend,
        info.device_type,
        info.driver,
        info.driver_info,
    );
    log::info!(
        "GPU capabilities: color_texture_format={color_texture_format:?}, dual_source_blending={dual_source_blending}, downlevel_flags={:?}",
        downlevel.flags,
    );
    log::info!(
        "GPU limits: max_inter_stage_shader_variables={}, max_texture_dimension_2d={}, max_buffer_size={}",
        limits.max_inter_stage_shader_variables,
        limits.max_texture_dimension_2d,
        limits.max_buffer_size,
    );
}

fn parse_pci_id(id: &str) -> anyhow::Result<u32> {
    let mut id = id.trim();

    if id.starts_with("0x") || id.starts_with("0X") {
        id = &id[2..];
    }
    let is_hex_string = id.chars().all(|c| c.is_ascii_hexdigit());
    let is_4_chars = id.len() == 4;
    anyhow::ensure!(
        is_4_chars && is_hex_string,
        "Expected a 4 digit PCI ID in hexadecimal format"
    );

    u32::from_str_radix(id, 16).context("parsing PCI ID as hex")
}

#[cfg(test)]
mod tests {
    use super::{
        filter_ohos_vulkan_extensions, parse_pci_id, DeviceErrorState, EXTERNAL_MEMORY_FD_EXT,
        HUAWEI_VENDOR_ID, ROBUSTNESS2_EXT,
    };

    fn test_adapter_info(vendor: u32, name: &str, driver: &str) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: name.to_string(),
            vendor,
            device: 0,
            device_type: wgpu::DeviceType::IntegratedGpu,
            device_pci_bus_id: String::new(),
            driver: driver.to_string(),
            driver_info: String::new(),
            backend: wgpu::Backend::Vulkan,
            subgroup_min_size: 4,
            subgroup_max_size: 64,
            transient_saves_memory: None,
            limit_bucket: None,
        }
    }

    #[test]
    fn device_errors_are_observed_independently() {
        let errors = DeviceErrorState::default();
        let mut first = 0;
        let mut second = 0;

        assert_eq!(errors.observe_error(&mut first), None);
        errors.record("validation failed".to_string());
        assert_eq!(
            errors.observe_error(&mut first).as_deref(),
            Some("validation failed")
        );
        assert_eq!(errors.observe_error(&mut first), None);
        assert_eq!(
            errors.observe_error(&mut second).as_deref(),
            Some("validation failed")
        );
    }

    #[test]
    fn parse_pci_id_accepts_hex_formats() {
        assert_eq!(parse_pci_id("1234").unwrap(), 0x1234);
        assert_eq!(parse_pci_id("0xabcd").unwrap(), 0xabcd);
        assert_eq!(parse_pci_id("0XABCD").unwrap(), 0xabcd);
        assert!(parse_pci_id("123").is_err());
        assert!(parse_pci_id("zzzz").is_err());
    }

    #[test]
    fn maleoon_omits_external_memory_fd_and_robustness2() {
        let info = test_adapter_info(HUAWEI_VENDOR_ID, "Maleoon 935", "Maleoon 935");
        let mut extensions = vec![
            c"VK_KHR_swapchain",
            c"VK_KHR_incremental_present",
            ROBUSTNESS2_EXT,
            EXTERNAL_MEMORY_FD_EXT,
        ];

        assert!(filter_ohos_vulkan_extensions(&info, &mut extensions));
        assert_eq!(
            extensions,
            vec![c"VK_KHR_swapchain", c"VK_KHR_incremental_present"]
        );
    }

    #[test]
    fn maleoon_omits_robustness2_even_without_external_memory_fd() {
        let info = test_adapter_info(0, "Maleoon 935", "");
        let mut extensions = vec![c"VK_KHR_swapchain", ROBUSTNESS2_EXT];

        assert!(filter_ohos_vulkan_extensions(&info, &mut extensions));
        assert_eq!(extensions, vec![c"VK_KHR_swapchain"]);
    }

    #[test]
    fn non_maleoon_keeps_robustness2_and_only_omits_external_memory_fd() {
        let info = test_adapter_info(0x1ae0, "SwiftShader Device", "SwiftShader driver");
        let mut extensions = vec![c"VK_KHR_swapchain", ROBUSTNESS2_EXT, EXTERNAL_MEMORY_FD_EXT];

        assert!(filter_ohos_vulkan_extensions(&info, &mut extensions));
        assert_eq!(extensions, vec![c"VK_KHR_swapchain", ROBUSTNESS2_EXT]);

        let mut clean_extensions = vec![c"VK_KHR_swapchain", ROBUSTNESS2_EXT];
        assert!(!filter_ohos_vulkan_extensions(&info, &mut clean_extensions));
        assert_eq!(clean_extensions, vec![c"VK_KHR_swapchain", ROBUSTNESS2_EXT]);
    }
}
