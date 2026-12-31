import { AbilityConstant, Want } from "@kit.AbilityKit";
import { window } from "@kit.ArkUI";
import { LazyPlugin, NativeAbility, registerWindowKeyPreImeInterceptor } from "@ohos-rs/ability";
import { AppControlPlugin } from "@ohos-rs/ability-plugin-app-control";
import { ClipboardPlugin } from "@ohos-rs/ability-plugin-clipboard";
import { FilesPlugin } from "@ohos-rs/ability-plugin-files";
import { HmsFilesProvider } from "@ohos-rs/ability-plugin-files-hms";
import { AcceleratorMatcher, MenuPlugin } from "@ohos-rs/ability-plugin-menu";
import { NotificationPlugin } from "@ohos-rs/ability-plugin-notification";
import { PermissionPlugin } from "@ohos-rs/ability-plugin-permission";
import { SystemStatePlugin } from "@ohos-rs/ability-plugin-system-state";
import { UrlPlugin } from "@ohos-rs/ability-plugin-url";
import { WindowPlugin } from "@ohos-rs/ability-plugin-window";
import * as nativeModule from "libgpui_demo.so";

export default class EntryAbility extends NativeAbility {
  public moduleName: string = "gpui_demo";
  public defaultPage: boolean = true;
  public bridgePlugins = [
    new LazyPlugin(() => new AppControlPlugin()),
    new LazyPlugin(() => new ClipboardPlugin()),
    new LazyPlugin(() => new FilesPlugin(new HmsFilesProvider())),
    new LazyPlugin(() => new MenuPlugin()),
    // Keep the response scheme aligned with OhosPlatform.queue_notification_uri.
    new LazyPlugin(() => new NotificationPlugin({ scheme: "gpui-notification" })),
    new LazyPlugin(() => new PermissionPlugin()),
    new LazyPlugin(() => new SystemStatePlugin()),
    new LazyPlugin(() => new UrlPlugin()),
    new LazyPlugin(() => new WindowPlugin()),
  ];

  override onCreate(want: Want, launchParam: AbilityConstant.LaunchParam): void {
    if (typeof nativeModule.init !== "function") {
      throw new Error("GPUI example native module is unavailable");
    }
    super.onCreate(want, launchParam);
  }

  private releaseShortcut?: () => void;

  // The system IME can claim Ctrl-Shift-M before GPUI gets a key event.
  // Reserve only the demo chord, after the native menu's own shortcuts.
  override onWindowStageCreate(stage: window.WindowStage): void {
    super.onWindowStageCreate(stage);
    let win: window.Window;
    try {
      win = stage.getMainWindowSync();
    } catch (error) {
      console.warn("GPUI demo shortcut unavailable", error);
      return;
    }
    const matcher = new AcceleratorMatcher();
    matcher.buildFromItems([{ id: "count", type: "item", accelerator: "Ctrl+Shift+M" }]);
    let heldKey: number | undefined;
    const release = (): void => {
      if (heldKey !== undefined) {
        heldKey = undefined;
        nativeModule.setCountShortcutPressed(false);
      }
    };
    const reset = (event: window.WindowEventType): void => {
      if (event === window.WindowEventType.WINDOW_INACTIVE ||
          event === window.WindowEventType.WINDOW_HIDDEN) {
        release();
        matcher.resetModifiers();
      }
    };
    win.on("windowEvent", reset);
    const unregister = registerWindowKeyPreImeInterceptor(win, 0, (event: KeyEvent): boolean => {
      matcher.trackModifiers(event);
      if (event.keyCode === heldKey) {
        if (event.type === KeyType.Down) {
          return true;
        }
        release();
      }
      if (matcher.matches(event) && nativeModule.setCountShortcutPressed(true)) {
        heldKey = event.keyCode;
        return true;
      }
      return false;
    });
    this.releaseShortcut = () => {
      release();
      unregister();
      win.off("windowEvent", reset);
    };
  }

  override onWindowStageDestroy(): void {
    try {
      this.releaseShortcut?.();
    } finally {
      this.releaseShortcut = undefined;
      super.onWindowStageDestroy();
    }
  }
}
