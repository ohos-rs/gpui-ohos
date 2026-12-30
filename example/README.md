# gpui-ohos example

An OpenHarmony app demonstrating GPUI windows, scrolling, text input, menus,
clipboard, file pickers, credentials, screen capture, notifications, and
application lifecycle.

## Build the native module

Run from the `example` directory with Rust, `ohrs`, and the OpenHarmony SDK
configured:

```sh
sh scripts/build-native.sh --release
```

The script copies the native library and declarations into the HAP project.
The example defaults to the `api-26` feature tier (requiring an API 26 SDK and
runtime) and also exposes `api-20` and `api-23` (plus the `api-19`
compatibility alias) to match `gpui-ohos`'s API tiers. The app logs
`gpui_ohos::api_capabilities()` at startup and displays the compiled minimum
and runtime API tier in the diagnostics card.

Phone targets use the default configuration. For desktop or 2in1 targets:

```sh
OHOS_DEVICE_TYPE=desktop sh scripts/build-native.sh --release
```

To build the example for a lower OpenHarmony API tier:

```sh
sh scripts/build-native.sh --release -- --locked --no-default-features --features api-20
sh scripts/build-native.sh --release -- --locked --no-default-features --features api-23
```

To build with NativeVSync instead of XComponent callbacks:

```sh
sh scripts/build-native.sh --release -- --locked --features native-vsync
```

The app displays the frame source selected at build time. See
[NativeVSync delivery](../README.md#optional-nativevsync-delivery) for details.

## IME confirmation check

Focus the IME field, type `ab`, and press Enter. Expect one Search confirmation
and unchanged text. Use **Cycle IME confirm key** and press Enter once per
action. Send, Next, Previous, Done, Go, Enter, Unspecified, and Search should
bring the total to nine, with one `GPUI IME confirm` log per press. The demo
handles Enter itself, including in multiline mode.

Run this check with the standard tier features. The optional
`ime-consume-key-events` feature selects the API 26 editor-side hardware key
path, which can suppress IME confirmations on some devices.

## Contextual menu shortcut check

The main window registers **Ctrl-Shift-M** before IME dispatch. GPUI resolves
the binding against the focused view. The native menu label stays display-only
and clicks dispatch the menu action directly.

1. Before focusing the input, press and release the chord. Expect
   `GPUI menu action count: 1`.
2. Focus the IME input and press and release the chord twice. Expect
   `GPUI focused menu chord count` to reach two while the menu count stays at one.
3. Open **Demo** and click **Count menu action**. Expect the menu count to
   reach two and the focused count to stay at two.

## Build the HAP

From the `example` directory, copy the local project templates if they do not
already exist. Both destination files are ignored by Git:

```sh
cd ohos
cp -n AppScope/app.template.json5 AppScope/app.json5
cp -n build-profile.template.json5 build-profile.json5
```

For an existing local profile, update both `targetSdkVersion` and
`compatibleSdkVersion` in `build-profile.json5` so `compatibleSdkVersion`
matches the compiled native tier (`"6.0.0(20)"` for `api-20`, `"6.1.0(23)"` for
`api-23`, or `"26.0.0"` for the default `api-26` build) and `targetSdkVersion`
is at least `compatibleSdkVersion` (for example `"26.0.0"`; copying with `-n`
does not update an older profile). Never package a higher-tier native module
with a lower `compatibleSdkVersion` declaration.

Configure signing for the bundle name in `AppScope/app.json5` through DevEco
Studio, or set `signingConfigs` and the product's `signingConfig` in
`build-profile.json5`. Then build with DevEco Studio or its command-line tools:

```sh
ohpm install --all
hvigorw assembleHap --mode module -p product=default
```

The signed package is `entry/build/default/outputs/default/entry-default-signed.hap`
relative to the `ohos` directory.

## Permissions

Clipboard reads require `ohos.permission.READ_PASTEBOARD` in the module manifest,
a signing profile whose ACL grants it, and runtime permission. The example
declares and requests the permission; the local signing profile must provide
the matching ACL. Notifications and screen capture may also prompt for system
authorization.

The clipboard HAR factory takes no constructor options. The GPUI backend
configures its metadata MIME in Rust. Clipboard buttons explicitly request read
permission and report denial without continuing with an own-write fallback.
The existing mixed check compares exact text, nonempty metadata, PNG bytes and
file paths. Empty metadata is an unsupported empty binary representation;
embedded-NUL plain text is rejected rather than lossy-converted. This demo is
not a terminal or arbitrary binary-MIME acceptance fixture.
