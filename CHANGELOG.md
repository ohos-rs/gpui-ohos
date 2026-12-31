# Changelog

## Unreleased

### Added

- Add cumulative OpenHarmony API tier Cargo features (`api-20`, `api-23`, `api-26`, keeping `api-19 = ["api-20"]` as a compatibility alias) aligned with HarmonyOS `compatibleSdkVersion` values `"6.0.0(20)"`, `"6.1.0(23)"`, and `"26.0.0"`.
- Export `MIN_API`, `ApiCapabilities`, and `api_capabilities()` at the crate root, expose `"api"` in `OhosPlatform::debug_state()`, and log/display effective API capabilities in the example app.
- Add API 23 runtime fast paths: cache each window's real OHOS window ID on `OhosWindow` with surface-lifecycle invalidation, apply cursor styles synchronously via `openharmony_ability::set_pointer_style` with a race-free serialized ArkTS fallback, and apply cursor visibility synchronously via `openharmony_ability::set_pointer_visible` with ArkTS fallback.

### Changed

- Update Rust Ability to `1.0.0-beta.11` and its plugin crates. The HarmonyOS example uses the `1.0.0-beta.13` ArkTS bridge and injects the separate HMS Files provider.
- Align default OHOS native binding and plugin dependencies (`accesskit_ohos`, `ohos-*-binding`, `openharmony-ability`, `openharmony-ability-plugin-window`) to an API 20 baseline (`MIN_API = 20`) while keeping API 24 accessibility `componentIdentifier` strictly inside `api-26` (never `api-23`).
- Require the optional `ime-consume-key-events` feature and runtime API 26 for editor-side hardware key consumption. The default lets the IME deliver Enter actions.

### Fixed

- Route the example's Ctrl-Shift-M chord through the focused GPUI keymap before the IME can take it. Ignore repeated delivery of that press until release or focus loss.
- Align the Rust and ArkTS Ability menu packages with the beta.9 bridge contract so native menu items appear in the example. Keep explicit child window geometry and leave main window decorations to the system.
- Remove the misplaced `#[cfg(feature = "api-26")]` gate on `query_native_available_area` in `src/ohos/display.rs` so `PlatformDisplay::visible_bounds()` populates synchronously from `OH_NativeDisplayManager_CreateAvailableArea` (`@since 20`) on the API 20 baseline.

## 0.0.1-beta.3

### Fixed

- Omit the optional `VK_EXT_robustness2` device extension on Huawei Maleoon Vulkan adapters (`vendor=0x19e5` or adapter/driver name matching `maleoon`) alongside `VK_KHR_external_memory_fd`, and recompute `device_features` from the filtered extension list so `VkDeviceCreateInfo.pNext` stays spec-compliant, preventing a `vkCreateDescriptorSetLayout` SIGSEGV on Maleoon 935 devices (#30).

## 0.0.1-beta.2

### Changed

- Upgrade `openharmony-ability` (`1.0.0-beta.6`), ability plugin crates (`1.0.0-beta.5`–`1.0.0-beta.8`), `ohos-*-binding` native bindings, and example `@ohos-rs/ability*` HAR packages (`1.0.0-beta.8`) to latest crates.io and OHPM releases (#29).
- Adapt `WindowPromptRequest` and `ShowNotificationRequest` call sites in `src/ohos/window.rs` and `src/ohos/platform.rs` to the `openharmony-ability-plugin-window 1.0.0-beta.8` and `openharmony-ability-plugin-notification 1.0.0-beta.8` APIs (#29).

### Fixed

- Prevent startup crashes on HarmonyOS extra/virtual displays reporting `DISPLAY_MANAGER_UNKNOWN` orientation or unknown rotation values by upgrading to `ohos-display-binding 0.2.1` (#29).

## 0.0.1-beta.1

### Added

- Add optional `fast` Cargo feature supporting the official `gpui-fast` core
  (`=0.1.16`) with scroll-layer tile caching, analytic rounded overflow
  clipping, Fast dynamic textures (BGRA uploads, partial updates, and owned GPU
  render targets via `PlatformServices`), and platform/window `debug_state`
  diagnostics (#19, #20).

### Changed

- Upgrade `wgpu` to `31.0.0`, enabling native OpenHarmony Vulkan surface
  creation (`VK_OHOS_surface`) alongside automatic runtime backend selection
  (Vulkan / GLES) aligned with upstream `gpui-wgpu` (#25, #26).
- Upgrade pinned GPUI cores to align with GPUI Kit 0.10.0 (`gpui-pre =0.3.12`,
  `gpui-fast =0.1.16`) (#20).
- Bump example `@ohos-rs/ability*` HAR dependencies to `1.0.0-beta.5` and add a
  renderer diagnostics card to the demo view (#18, #25).

### Fixed

- Omit the unused optional `VK_KHR_external_memory_fd` device extension when
  opening OHOS Vulkan devices to avoid a `vkCreateDescriptorSetLayout` SIGSEGV
  in HarmonyOS Maleoon Vulkan drivers (`vulkan.hvgr_v200.so`) (#26).
- Restore persistent file grants in the background during platform
  initialization before invoking the launch callback (bounded by a 2s startup
  wait), process new grants immediately before the first frame, and never block
  GPU initialization failure reporting on file grant restoration (#22).
- Keep confirmed file grants when FileShare reports individual failures in a
  persistence batch (`ohos-fileshare-binding 0.3.0`), so approved folders stay
  available after restart (#23).

## 0.0.1-beta.0

### Breaking

- Audio playback is now behind the nondefault `audio` Cargo feature.
  `AudioBridgePlugin`, `NativeAudioService`, `NativeAudioPlayer`,
  `NativeAudioPlayerOptions` and `NativeAudioError` are unavailable without it.
  Existing audio consumers must enable `audio` and continue registering the Rust
  facade and matching ArkTS `AudioPlugin` explicitly. Owned-file acknowledgement
  and command ordering are unchanged.
- `NativePointerPosition` and `NativeScrollDelta` now require the nondefault
  `native-input` Cargo feature. Their modules and thread-local recording are
  excluded from default builds. Ordinary GPUI input is unchanged by this gate.
- Unknown or nonpositive wheel `scroll_step` no longer fabricates unscaled
  detents: `NativeScrollDelta::get` returns `None`. Generic GPUI line deltas
  remain available.

- `PremultipliedImage::new`, `RasterImage::straight`, and
  `RasterImage::premultiplied` now return `Result<Self, ImageRegistrationError>`.
  Handle the result (for example, with `?`) instead of assuming registration
  succeeds. Conflicts identify the image and both `ImagePolicy` values; the
  existing registration remains unchanged.

- Fixed-cell terminal shaping now requires the nondefault `grid` Cargo feature.
  This includes `FontCatalog::layout_grid`, `GridLayoutRequest`,
  `GridLayoutError`, and `GridTextCell`. Enable `gpui-ohos/grid` in terminal
  consumers; ordinary GPUI text layout is unchanged.
- `FontCatalog`, `PlatformServices`, `FontFaceData`, `FontDesignCoordinate`, and
  `SyntheticFontStyle` are explicitly experimental APIs whose signatures may
  change between releases. Runtime face identities and registered bytes remain
  immutable.
- Align with the native-only clipboard facade: remove HAR constructor options
  and implicit authorization reads; applications must arrange paste access or
  explicitly request `READ_PASTEBOARD` before native reads. Configure the existing
  GPUI metadata MIME in Rust. Clipboard failures are typed, native data IPC runs
  on the background executor, and there is no ArkTS data/observer transport.
- Plain text/HTML cannot contain embedded NUL; empty opaque values, including
  empty custom metadata, are unsupported. Do not replace them with absent values
  or private encodings. API-18 clipboard revisions are pull queries; zero/errors
  invalidate the cache and service restart can decrease the counter.
- Consume Ability's single `ArkUiInputEvent::Key` stream and `ime_consumed`
  disposition. Remove pre/post-IME receipts, timestamp deduplication, Escape
  replay, the Ctrl-Space interception policy and input-callback foreground-task
  pumping. IME attachment transfer now uses Ability's UI-thread owner APIs.
- Add opt-in `api-19` and `api-26` features; the example enables `api-26`.
  Native key consumption is configured explicitly before attachment. Linked
  API-19/API-26 symbols may raise the application's minimum runtime requirement.
- File grant persistence is now disabled by default, including through
  `current_platform`. Applications that need cross-restart file access must use
  `try_current_platform` with `PlatformOptions::persist_file_access = true` and
  declare `ohos.permission.FILE_ACCESS_PERSIST`. Struct literals for
  `PlatformOptions` need the new field or `..Default::default()`.
- Restoration starts in the background during platform initialization in
  parallel with GPU setup and waits briefly (bounded) before invoking the launch
  callback, logging errors or timeouts so startup still continues.

### Fixed

- Restore the pre-pointer-scroll native wheel and touchpad signs. Discrete
  wheels continue to use GPUI line units with the system scroll-step coefficient;
  touchpads retain device-pixel scaling. Zero-delta axis updates are ignored
  except for gesture start and end.
- Scroll direction has not been verified on hardware. Mouse-wheel and touchpad
  acceptance, including natural scrolling on and off, remains required.
- Empty image-policy atlas metadata skips GPU sprite copies and per-sprite hash
  lookups. Uploaded tiles retain their policy until removal even after their
  registration's final owner is dropped.
- Matching registrations and clones share lifetime-bound cleanup. Registry locks
  are released before upgraded owners can be dropped.
- Retain clipboard serialization until native completion even if a caller drops
  its write/read task. Invalidate cache after writes instead of attributing a
  potentially interleaved external write's counter to our old item. Preserve
  encoded image bytes and identify their format instead of labeling every image
  PNG; the existing demo now checks exact entries and stops on permission denial.
- Keep native menubar accelerator labels display-only so focused GPUI keymaps
  retain precedence. Existing focus-restoring window-command popups carry no
  accelerator. The IME demo counts an explicit Ctrl-Shift-M context override of
  the same shortcut displayed on the existing Count menu action.
- Bound file-access history and early selections to 256 grants, history reads to
  2 MiB, URI length to 4096 bytes and permission IPC to batches of 64. Report
  malformed, oversized and full histories without discarding selected paths.
- Request read-only grants for open pickers, incoming file URIs and accepted drops;
  only save pickers request read/write. Preserve successful persistence and report
  partial provider, activation and storage failures.
- Remove Rust dependencies into `example/` and align Rust/HAR source to the
  explicitly authorized combined Ability #98 revision
  `0e41a3141d1053e9a5172738538d725b050e2d36` (with `ohos-native-bindings` unified
  at `43aec6c125503a47f7e875c793aaf2462e91ad19`). Ability #93-#98 and GPUI core #3
  remain unmerged release blockers.

The private GPU padding-field encoding remains a bounded workaround pending an
upstream `RenderImage` alpha/sampling API; alpha math and default linear filtering
are unchanged.
