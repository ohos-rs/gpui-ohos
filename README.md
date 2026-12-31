# gpui-ohos

OpenHarmony platform backend for GPUI, with native windows, GPU rendering,
touch and mouse input, keyboard and IME support, and system integrations.

## Usage

Create the GPUI application with the OpenHarmony platform:

```rust
let application = gpui::Application::with_platform(
    gpui_ohos::current_platform(openharmony_app, false),
);
```

Pass the Ability's `OpenHarmonyApp` as `openharmony_app`. To configure platform
options (such as persistent file access or explicit headless mode) or access
shared platform services (such as `FontCatalog`), use `try_current_platform` or
`PlatformServices::try_new`:

```rust
let platform = gpui_ohos::try_current_platform(
    openharmony_app,
    gpui_ohos::PlatformOptions {
        persist_file_access: true,
        ..Default::default()
    },
)?;
```

Configure the Ability and its ArkTS plugins as shown in the
[example entry Ability](./example/ohos/entry/src/main/ets/entryability/EntryAbility.ets).
Use `openharmony-ability` `1.0.0-beta.11` with the ArkTS Ability and base HARs
in the [sample manifest](./example/ohos/entry/oh-package.json5). The HarmonyOS
example adds `@ohos-rs/ability-plugin-files-hms` `1.0.0-beta.12` for trash and
file icons. For OpenHarmony, omit that HAR and its import. Use `new FilesPlugin()`
for standard file operations or pass a custom `FilesPlatformProvider`.

To load bundled HAP `resources/rawfile` assets or fonts without intermediate FFI
buffer copies, register `ResourcePlugin` on the ArkTS Ability and attach
`RawFileAssets`:

```rust
let assets = gpui_ohos::RawFileAssets::from_app(openharmony_app.clone());
let application = gpui::Application::with_platform(
    gpui_ohos::current_platform(openharmony_app, false),
)
.with_assets(assets);
```

## Features

Both Vulkan and OpenGL ES backends are compiled into `wgpu` by default; `wgpu` selects the backend automatically at runtime (aligned with upstream `gpui-wgpu`).

| Cargo feature | Purpose |
| --- | --- |
| `fast` | Official `gpui-fast` core with scroll tiles and analytic rounded clipping; see [Fast rendering](docs/fast.md). |
| `native-vsync` | Use NativeVSync frame callbacks instead of XComponent callbacks. |
| `audio` | Opt-in owned-file audio playback (`NativeAudioService` / `AudioBridgePlugin`). |
| `grid` | Experimental fixed-cell terminal shaping (`FontCatalog::layout_grid`). |
| `native-input` | Opt-in native pointer coordinates (`NativePointerPosition`) and wheel metadata (`NativeScrollDelta`). |
| `api-20` | Explicit alias for the default API 20 (`HarmonyOS 6.0.0(20)`) baseline (`MIN_API = 20`), including API 19 keyboard lock snapshots, API 20 multi-display geometry, synchronous usable display area, and global pointer location. |
| `api-19` | Backwards-compatible alias for `api-20`. |
| `api-23` | Implies `api-20` (`MIN_API = 23`, `HarmonyOS 6.1.0(23)`). Enables native API 22/23 bindings including synchronous pointer style (`OH_Input_SetPointerStyle`) and visibility (`OH_Input_SetPointerVisible`) fast paths, ArkUI axis availability, and API 23 accessibility bindings. |
| `api-26` | Implies `api-23` (`MIN_API = 26`, `HarmonyOS 26.0.0`). Enables API 24 accessibility `componentIdentifier` export and configures IME key delivery before attachment. |
| `ime-consume-key-events` | Implies `api-26`. Advertises editor-side handling of hardware keys to the IME (`OH_TextConfig_SetConsumeKeyEvents`). Leave this off for normal text input. Some IMEs suppress both the hardware Enter event and the confirm callback when enabled. |

### OpenHarmony API tiers and runtime capabilities

`gpui-ohos` defaults to an **API 20 (`HarmonyOS 6.0.0(20)`)** baseline and
exposes a cumulative Cargo feature ladder (`api-20` -> `api-23` -> `api-26`,
with `api-19` retained as an alias for `api-20`). Because OpenHarmony's `musl`
dynamic loader resolves undefined symbols eagerly on `dlopen`, set your HAP's
`compatibleSdkVersion` in `build-profile.json5` to match the compiled tier:

| Cargo feature tier | `MIN_API` | HarmonyOS `compatibleSdkVersion` |
| --- | --- | --- |
| default / `api-20` (or `api-19`) | `20` | `"6.0.0(20)"` |
| `api-23` | `23` | `"6.1.0(23)"` |
| `api-26` | `26` | `"26.0.0"` |

At runtime, compiled enhancements are intersected with `OH_GetSdkApiVersion()`
and fall back cleanly where needed. Inspect the compiled floor and effective
runtime capabilities with `gpui_ohos::MIN_API`, `gpui_ohos::ApiCapabilities`,
and `gpui_ohos::api_capabilities()` (also surfaced under `"api"` in
`Platform::debug_state()`).

### Optional NativeVSync delivery

Touch scrolling uses native gesture recognition and supports momentum scrolling.
Frames are requested on demand through XComponent callbacks by default. Enable
`native-vsync` to select NativeVSync for all windows at build time:

```sh
cargo build --target aarch64-unknown-linux-ohos --features native-vsync
```

NativeVSync uses the display refresh rate reported by the system. Both modes
register callbacks on demand and release them when windows become hidden or idle.

## Example

The [example app](./example/README.md) demonstrates windows, text input,
scrolling, menus, file pickers, clipboard, credentials, screen capture,
notifications, and application lifecycle.

```bash
cd example
sh scripts/build-native.sh --release
```

For desktop or 2in1 targets, prefix the build command with
`OHOS_DEVICE_TYPE=desktop`. See the [example README](./example/README.md) for
signing and building the HAP.

## Platform notes

- Declare app identity and URL schemes in `app.json5` and `module.json5`.
  `register_url_scheme()` validates the installed declaration.
- Clipboard reads require `ohos.permission.READ_PASTEBOARD`, an ACL-enabled
  signing profile, and runtime permission. Persistent file access requires
  `ohos.permission.FILE_ACCESS_PERSIST`; transparent main windows may require
  `ohos.permission.SET_WINDOW_TRANSPARENT`.
- Hiding other applications, dock menus, and recent-document lists are
  unavailable through the application SDK.
- Native IME configuration does not expose autocorrection, capitalization,
  or suggestion controls. Missing hardware key mappings use a US layout.

For implementation details, see [touch input and frame scheduling](./docs/touch-input.md)
and [OHOS adaptation performance](./docs/ohos-performance.md).

## License

[Apache-2.0](./LICENSE-APACHE) or [MIT](./LICENSE-MIT)
