# 国产 Linux 桌面（银河麒麟 / 统信 UOS）适配实战经验指南

本文基于 `ceb2pdf`（Rust + Slint + `winit 0.30`）在 **银河麒麟 V10 SP1（UKUI / `ukui-wayland` / `ukui-kwin` / `aarch64`）** 与 **统信 UOS 20（DDE / `deepin-kwin` / X11）** 上的真实踩坑与逐轮验证整理，完整沉淀显示后端与拖拽、任务栏与窗口图标、多级文件选择器、一体式暗色标题栏、主题热同步、可观测日志以及 `GLIBC <= 2.28` 便携打包等核心经验，可作为同类 Rust / Slint 跨平台桌面应用适配国产信创系统的实战手册。

---

## 一、适配目标与核心架构原则

国产信创桌面（银河麒麟 V10 SP1、统信 UOS 20、openKylin）的兼容难点，来自**显示协议分裂**、**桌面组件深度定制**与**运行环境精简/老旧**三者叠加：

1. **协议与架构多变**：X11（UOS、旧版麒麟）与 Wayland（麒麟 V10 SP1 `ukui-wayland`）并存；同时覆盖 `x86_64` 与 `aarch64`。
2. **工具链与系统服务精简**：目标机可能未安装 `kdialog` / `zenity` / `qarma` / `yad`，也可能未运行 `xdg-desktop-portal` 服务。
3. **窗口管理器私有逻辑**：`ukui-kwin`、`ukui-panel` 对 `.desktop` 图标缓存、`_NET_WM_ICON` 尺寸与标题栏绘制颜色/按钮图标有大量定制行为。
4. **低版本 `glibc` 与老旧显卡驱动**：必须避免不必要的 C 动态库依赖与 OpenGL/EGL 驱动坑。

`ceb2pdf` 在 Linux 端遵循五条原则：**零编译期 C/Qt/Skia/GTK 依赖**、**`GLIBC <= 2.28`**、**默认纯 CPU 软件渲染**、**解压即用的绿色便携包**、**可观测日志优先**。

```mermaid
flowchart TD
    A["启动 ceb2pdf"] --> B{"参数是否为 --internal-gtk-dialog?"}
    B -- "是" --> C["运行时 dlopen libgtk-3.so.0 弹窗并输出路径后退出"]
    B -- "否" --> D["读取便携 ceb2pdf.ini + 初始化 logger 与 panic hook"]
    D --> E["写入多尺寸 PNG 图标 / .desktop / KWin .colors"]
    E --> F{"DISPLAY 可通过 x11rb 连接?"}
    F -- "是 (默认 X11/XWayland)" --> G["EventLoopBuilderExtX11::with_x11() 启用 XDND 与 X11 属性"]
    F -- "否 / --wayland" --> H["使用 Wayland + set_xdg_app_id('ceb2pdf')"]
    G --> I["国产桌面默认 no-frame + 36px 一体式 Slint 标题栏"]
    H --> I
    I --> J["窗口就绪: 写入 _NET_WM_ICON / WM_HINTS / 探测系统深浅色"]
    J --> K["运行期: Focused(true) 热同步主题 + 6 级文件选择器回退链"]
```

---

## 二、显示协议与文件拖拽失效：`winit 0.30` 移除 `WINIT_UNIX_BACKEND`

### 1. 现象与真机日志铁证

即使在启动阶段设置了 `WINIT_UNIX_BACKEND=x11`，银河麒麟 `ukui-wayland` 下依然**无法拖拽文件到窗口**，且日志直接暴露底层仍运行在 Wayland：

```text
linux env: XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=UKUI DISPLAY=:0 WAYLAND_DISPLAY=wayland-0 WINIT_UNIX_BACKEND=x11
[window] underlying x11_window_id=0x0
```

### 2. 根因（`winit 0.30.13` 源码核实）

- **`winit 0.30` 已彻底移除 `WINIT_UNIX_BACKEND` 环境变量**：在 `winit-0.30.13/src/platform_impl/linux/mod.rs` 中，后端选择只检查 `attributes.forced_backend`；只要 `WAYLAND_DISPLAY` 非空且未显式强制，就会优先走 Wayland。
- **`winit 0.30` 在 Wayland 下未实现 `WindowEvent::DroppedFile` / `HoveredFile`**，同时 `x11_window_id` 为 `0x0`，导致 `_NET_WM_ICON`、`_KDE_NET_WM_DESKTOP_FILE` 与 X11 标题栏属性全部被跳过。

### 3. 解法

对应实现：[`linux_desktop.rs::configure_unix_event_loop`](../crates/ceb2pdf-gui/src/linux_desktop.rs)、[`main.rs`](../crates/ceb2pdf-gui/src/main.rs)。

1. 先用纯 Rust `x11rb::connect(None)` 探测 `DISPLAY` 是否真正可连接（避免 XWayland 异常时直接启动失败）。
2. 通过 `EventLoop::<SlintEvent>::with_user_event()` 构造 `EventLoopBuilder`，显式调用 `EventLoopBuilderExtX11::with_x11()`，再交给 `BackendSelector::new().with_winit_event_loop_builder(ev_builder)`。
3. 保留 `--wayland` 启动参数和显式 `WINIT_UNIX_BACKEND=wayland` 覆盖入口，方便对比调试。
4. 仅在真正走 Wayland 时调用 `slint::set_xdg_app_id("ceb2pdf")`，避免 Slint 在 X11 下清空 `WM_CLASS` 的 instance 字段。

---

## 三、任务栏与窗口图标缺失

### 1. 现象与根因

| 场景 | 根因 |
| :--- | :--- |
| X11 下任务栏显示默认齿轮图标，或切换窗口后图标丢失 | 1. Slint 默认 `with_transparent(true)`，32-bit 透明窗口可能被国产 WM 误判为特效窗；<br>2. Slint 在 `show()` 时会覆盖 `_NET_WM_ICON` 为单尺寸；<br>3. UKUI 4.x 会精确查询 `22x22` 图标；<br>4. 缺失 `WM_HINTS`、`WM_CLIENT_LEADER` 或残留 `_NET_WM_STATE_SKIP_TASKBAR`。 |
| Wayland 下任务栏无软件图标 | Wayland 协议不传输窗口像素图标，面板完全依靠 `app_id` 查找 `.desktop` 中的 `Icon=`；便携解压运行没有 `.desktop` 文件，且运行中的 `ukui-panel` 内存图标主题缓存不会立刻刷新。 |

### 2. 解法

对应实现：[`icon.rs`](../crates/ceb2pdf-gui/src/icon.rs)、[`linux_desktop.rs`](../crates/ceb2pdf-gui/src/linux_desktop.rs)、[`main.rs`](../crates/ceb2pdf-gui/src/main.rs)。

1. **窗口创建属性**：在 `with_winit_window_attributes_hook` 中强制 `.with_transparent(false)`、`.with_x11_window_type(vec![WindowType::Normal])` 并设置 X11/Wayland 名称均为 `"ceb2pdf"`。
2. **多尺寸 `_NET_WM_ICON`**：纯 Rust 实时生成 `[16, 22, 24, 32, 48, 64, 128]` 七档非预乘 ARGB32（显式包含 `22x22`）。首次拿到 `x11_window_id` 时写全量属性（`_NET_WM_ICON`、`WM_HINTS`、`WM_CLIENT_LEADER`、`_GTK_APPLICATION_ID`、`_KDE_NET_WM_DESKTOP_FILE`，并向根窗口发送 `_NET_WM_STATE` 移除 `SKIP_TASKBAR` / `SKIP_PAGER`）；在前 2 次 `RedrawRequested` 与 `Focused(true)` 时补写 `_NET_WM_ICON`。
3. **自动维护便携 `.desktop` 与绝对 PNG 路径**：启动前写入 `~/.local/share/icons/hicolor/{64x64,128x128}/apps/ceb2pdf.png`、`~/.local/share/icons/ceb2pdf.png` 和 `~/.local/share/applications/ceb2pdf.desktop`，**`Icon=` 直接指向 `128x128/apps/ceb2pdf.png` 绝对路径**，彻底绕过运行中 `ukui-panel` 未刷新的主题缓存。

---

## 四、文件与文件夹选择器无反应 & 取消后连环弹窗

这一块在银河麒麟 `aarch64` 上连续踩中 **三个真实坑**：

### 1. 三个坑的根因

1. **`rfd 0.15` + Zenity 3.32 兼容性坑**：`rfd` 内置的 zenity 回退会给 `zenity --file-selection` 传入 `--no-markup`，在 Zenity 3.32 上直接报错退出。
2. **目标机精简，外部命令与 Portal 均缺失**：真机日志直接显示 4 个 CLI 工具全未安装，且 `rfd`（`xdg-desktop-portal`）在 11ms 内返回空：
   ```text
   picker=kdialog(files) unavailable (No such file or directory (os error 2))
   picker=zenity(files) unavailable (No such file or directory (os error 2))
   picker=qarma(files) unavailable (No such file or directory (os error 2))
   picker=yad(files) unavailable (No such file or directory (os error 2))
   picker=rfd(files) elapsed=11ms outcome=Cancelled
   ```
3. **点击「取消」后连环弹出多个文件选择器**：早期 `run_picker_cmd` 要求 `exit == 1 && stderr.is_empty()` 才判定为用户取消。但在麒麟 / UKUI 上，GTK3 与 Qt5 即使正常工作也会往 `stderr` 打印大量无害警告（`Gtk-WARNING`、`Gtk-Message`、`dbind-WARNING`、`Failed to load module`、`QSocketNotifier`），导致点击「取消」被误判为 `Unavailable`，于是逐级继续弹出 `python3` → `rfd` → 内置浏览器。

### 2. 完整解决方案

对应实现：[`linux_gtk_dialog.rs`](../crates/ceb2pdf-gui/src/linux_gtk_dialog.rs)、[`dialog.rs`](../crates/ceb2pdf-gui/src/dialog.rs)、[`app.slint`](../crates/ceb2pdf-gui/ui/app.slint)、[`main.rs`](../crates/ceb2pdf-gui/src/main.rs)。

#### （1）6 级文件/文件夹选择回退链

按可靠性与原生体验排序（所有调用都在后台线程执行，配合 `dialog_busy` 防连点，绝不卡住 UI）：

1. **`kdialog`**：Qt5 原生，与 UKUI / DDE 风格最一致。
2. **自启动 `--internal-gtk-dialog`（运行时 `dlopen("libgtk-3.so.0")`）**：`ceb2pdf` 自身以独立子进程启动并设置 `GTK_USE_PORTAL=0`，**无需安装任何外部 CLI 工具，且主二进制零 GTK/GLib 动态链接依赖**。
3. **`zenity` / `qarma` / `yad`**：显式省略 `--no-markup`，兼容老版本 Zenity 3.32。
4. **`python3` 原生 GUI 回退**：依次尝试 `PyQt5` → `PySide2` → `gi.Gtk` → `tkinter`（同样强制 `GTK_USE_PORTAL=0`）。
5. **`rfd`（`xdg-desktop-portal`）**：耗时 `< 500ms` 且返回空视为 `Unavailable` 而非 `Cancelled`。
6. **内置纯 Slint 文件/文件夹浏览器弹窗**：前 5 级全部不可用时自动弹出（含主目录/桌面/下载/文档快捷跳转、上级目录、多选 `.ceb`/`.cebx`、全选本目录、亮/暗主题同步），确保点击按钮**永远不会无响应**。

同时，定位导出文件兼容 UOS `dde-file-manager --show-item`、麒麟 `peony --show-items` 与 `xdg-open` 父目录。

#### （2）`dlopen` GTK3 在 `aarch64` 上的两条 FFI 铁律

- **严禁写死 `*const i8`**：在 `aarch64-unknown-linux-gnu` 上 `c_char` 是 `u8`，在 `x86_64-unknown-linux-gnu` 上才是 `i8`。所有 FFI 签名必须统一使用 `std::ffi::c_char` 与 `CString` / `CStr`。
- **严禁向 `gtk_file_chooser_dialog_new` 传可变参数按钮列表**：函数指针类型保留 C-variadic 签名以确保 System V AMD64（`al=0`）与 AAPCS64 调用约定严格一致，但调用时只传 4 个固定参数并在第 4 个参数传入 `ptr::null()` 立即结束变参列表，再改用非变参的 `gtk_dialog_add_button` 添加「取消」（`-6`）和「打开/选择」（`-3`）按钮。

#### （3）杜绝「取消后连环弹窗」的退出码判定规则

- **自带严格退出码契约的助手**（`gtk3-dlopen`、`python3`，约定 `0=选中 / 1=取消 / 2=不可用`）：传入 `strict_exit_codes = true`，只要退出码为 `1`，无论 `stderr` 是否有警告，一律立即返回 `PickOutcome::Cancelled` 并终止回退。
- **外部 CLI 工具**（`kdialog` / `zenity` / `qarma` / `yad`）：当退出码为 `1` 且满足 **`stderr` 为空**、**耗时 `>= 250ms`** 或 **`is_benign_gui_stderr(&stderr)` 为真**（每行均为已知无害 GTK/GLib/Gdk/Qt/Fontconfig/libpng 警告）时，直接视为 `Cancelled`；仅在瞬间（`< 250ms`）报错退出时才判定为 `Unavailable` 继续回退。

---

## 五、暗色模式标题栏发白、黑字黑底与双标题栏

### 1. 三层根因（`ukui-kwin` 与 Slint 源码实锤）

1. **为什么只写 `[Colors:Window]` 和 `[WM]` 后标题栏依然纯白？**
   核查 `ukui/ukui-kwin` 的 `plugins/kdecorations/ukui/ukui-decoration.cpp` 与 `decorations/decorationpalette.cpp` 发现：`UKUI::Decoration::paint` 绘制标题栏背景读取的是 `QPalette::Base`——即 KWin `.colors` 文件里的 **`[Colors:View] BackgroundNormal`**，而不是 `[Colors:Window]` 或 `[WM]`。缺少 `[Colors:View]` 时会直接回落成 `#FFFFFF`。
2. **为什么补齐 `[Colors:View]` 仍不能解决单应用暗色标题栏？**
   在 `ukui-decoration.cpp` 与 `button.cpp` 中，标题文字颜色（`m_fontActiveColor = QColor(0, 0, 0)`）和窗口按钮图标（`common-minimize-black.svg` 等）**写死跟随全局 `m_themeId`（`org.ukui.style`）**。因此当系统处于亮色（`ukui-default`）而应用切到暗色时，只改背景色会出现**黑字黑图标盖在黑底上**。
3. **为什么启用 `with_decorations(false)` 后出现了「双标题栏」？**
   核查 `i-slint-backend-winit-1.19.1/winitwindowadapter.rs` 发现：Slint 的 `update_window_properties` 会无条件执行：
   ```rust
   winit_window_or_none.set_decorations(!window_item.no_frame());
   ```
   未在 Slint 根窗口上绑定 `no-frame` 时，默认值 `false` 会把 winit hook 里设置的 `with_decorations(false)` 重新覆盖回 `true`，导致同时画出 `ukui-kwin` 原生标题栏和自绘标题栏。

### 2. 方案选型对比

| 对比维度 | 方案 A：一体式自绘标题栏（CSD，**`ceb2pdf` 默认**） | 方案 B：系统原生标题栏（SSD，`--native-titlebar`） |
| :--- | :--- | :--- |
| 系统亮色 + 应用切暗色 | ✅ 背景、图标、文字、`— □ ×` 全同步变暗 | ❌ 标题栏随全局主题保持白色 |
| 系统暗色 + 跟随系统 | ✅ 同步变暗 | ✅ 同步变暗 |
| 拖拽 / 任务栏图标 | ✅ 正常 | ✅ 正常 |
| 系统原生圆角/阴影/右键菜单 | ⚠️ 自绘 1px 细边框与 8 向缩放 | ✅ 100% 原生 |

### 3. 完整解法

对应实现：[`app.slint`](../crates/ceb2pdf-gui/ui/app.slint)、[`icons.slint`](../crates/ceb2pdf-gui/ui/components/icons.slint)、[`main.rs`](../crates/ceb2pdf-gui/src/main.rs)、[`linux_desktop.rs`](../crates/ceb2pdf-gui/src/linux_desktop.rs)。

1. **绑定 `no-frame` + 保留不透明**：在 `AppWindow` 上声明 `no-frame: root.use-custom-titlebar;`，同时在 Linux winit hook 中保留 `.with_transparent(false)`（防止 Slint 因 `no_frame` 默认启用透明窗口影响任务栏条目）。
2. **一体式 36px 标题栏细节**：
   - 背景跟随 `Theme.sidebar-bg`，搭配纯矢量 `IconWinMinimize` / `IconWinMaximize` / `IconWinRestore` / `IconClose`。
   - **拖动与双击不冲突**：不要在 `PointerEventKind.down` 上立刻调用 `drag_window()`，而是在 `moved` 且位移 `>= 3px` 时触发一次，保证双击标题栏可以稳定切换最大化/还原。
   - **8 向缩放手柄**：非最大化态下在四边（`4–5px`）与四角（`10×10px`）放置透明 `TouchArea`，左键按下调用 `win.drag_resize_window(ResizeDirection::...)`；顶部手柄高度仅 `4px`，不遮挡标题栏按钮。
   - 在 `WindowEvent::Resized` 中同步 `ui.set_is_maximized(win.is_maximized())`，保证快捷键或系统贴靠后图标状态一致。
   - 保留 `--native-titlebar` 与 `--custom-titlebar` 启动参数；同时为 `ceb2pdf-dark.colors` / `ceb2pdf-light.colors` 补全 `[Colors:View]` 字段，照顾 KDE 与 `--native-titlebar` 场景。
3. **6 级深浅色探测 + 切回窗口热同步**：
   - 探测顺序：`org.ukui.style` (`style-name`) → UOS/Deepin `com.deepin.daemon.Appearance.GtkTheme`（零依赖调用 `dbus-send`） → `org.gnome.desktop.interface` (`color-scheme`) → `gtk-theme` → `~/.config/kdeglobals` (`ColorScheme=`) → `GTK_THEME` 环境变量。
   - 在「跟随系统」模式下，每次 `WindowEvent::Focused(true)` 异步探测一次（带 `theme_probe_busy` 防重入，不阻塞 UI），检测到变化立即调用 `apply_theme` 热更新。

---

## 六、诊断日志、日志等级与崩溃捕获

切忌脱离目标机真实日志盲改。国产桌面适配过程中，上述所有根因都是由便携日志一次性精准定位出来的。

对应实现：[`logger.rs`](../crates/ceb2pdf-gui/src/logger.rs)、[`config.rs`](../crates/ceb2pdf-gui/src/config.rs)、[`main.rs`](../crates/ceb2pdf-gui/src/main.rs)、[`app.slint`](../crates/ceb2pdf-gui/ui/app.slint)。

1. **零新增依赖纯 Rust 日志**：
   - UTC 时间戳采用 Howard Hinnant civil-from-days 算法，零外部时间 crate。
   - 便携目录优先与 `run.sh` / `ceb2pdf.ini` 同级（自动识别 `<pkg>/bin/ceb2pdf` 结构），不可写时依次回退 `$XDG_STATE_HOME/ceb2pdf` → `~/.local/state/ceb2pdf` → 临时目录。
   - 单个 `ceb2pdf.log` 超过 `2 MiB` 自动轮转为 `ceb2pdf.log.1`。
2. **panic hook 与致命错误落盘**：捕获线程名、位置、panic 信息与 `Backtrace::force_capture()`，写入 `ceb2pdf.log` 并覆盖 `ceb2pdf-last-error.log`，避免 GUI 闪退变成黑盒。
3. **可持久化 4 级日志开关**：「性能设置」中提供 **错误 / 警告 / 信息 / 调试** 四段选择器（写入 `ceb2pdf.ini` 的 `log_level=`），宏在调用 `format!()` 前先判断 `AtomicU8` 等级实现零开销过滤；启动优先级为 `--debug`/`--verbose`/`-v` → `CEB2PDF_LOG`/`RUST_LOG` → `ceb2pdf.ini` → 默认 `info`（`error` 与 panic 始终记录）。
4. **一键查看与脱敏**：设置页直接展示日志路径并提供「打开日志」「所在目录」按钮；**绝不记录任何用户打开口令明文**（仅记录 `has_password=true/false`）。

---

## 七、纯 CPU 渲染、`GLIBC <= 2.28` 门禁与便携交付

1. **默认纯 CPU 软件渲染**：Windows 与 Linux 默认启用 `winit + software`（零 OpenGL/Vulkan/EGL 驱动依赖），彻底规避飞腾/兆芯/景嘉微集显驱动花屏与段错误；保留 `--gpu-render` 显式尝鲜。
2. **零外部编译期 C 库 + `GLIBC <= 2.28` 校验**：
   - X11 使用纯 Rust `x11rb`；字体通过 `fontique` 的 `fontconfig-dlopen` 运行时加载 `libfontconfig.so.1`；GTK3 选择框通过 `libc::dlopen("libgtk-3.so.0")` 在子进程加载。
   - CI（[`.github/workflows/ci-release.yml`](../.github/workflows/ci-release.yml)）使用 `cargo-zigbuild` 锁定 `x86_64` 与 `aarch64` 为 `glibc 2.28`，并通过 `readelf --dyn-syms -W` 自动校验所有符号 `<= GLIBC_2.28`。
3. **带版本号的单层便携包**：Release 压缩包与解压目录统一包含版本号（如 `ceb2pdf-v0.3.6-linux-aarch64.tar.gz`），附 `run.sh`、`PORTABLE.txt` 与 `SHA256SUMS.txt`，避免多版本并存测试时混淆。

---

## 八、快速取证命令与发布前必检清单

### 10 秒取证命令（遇国产系统问题先跑一遍）

```bash
# 1. 发行版、架构、显示协议与桌面组件版本
cat /etc/os-release | head -n 6
echo "SESSION=$XDG_SESSION_TYPE DESKTOP=$XDG_CURRENT_DESKTOP/$DESKTOP_SESSION DISPLAY=$DISPLAY WAYLAND=$WAYLAND_DISPLAY ARCH=$(uname -m)"
dpkg -l | grep -E 'ukui-panel|ukui-kwin|kylin-wlcom|dde-dock|deepin-kwin|zenity|kdialog|xdg-desktop-portal'

# 2. 检查当前应用的图标/桌面文件与日志
ls -la ~/.local/share/applications/ceb2pdf.desktop ~/.local/share/icons/hicolor/128x128/apps/ceb2pdf.png ./ceb2pdf.log ./ceb2pdf-last-error.log 2>&1

# 3. 启用调试级别前台复现
CEB2PDF_LOG=debug ./run.sh
echo "EXIT_CODE=$?"
```

### 发布前必检清单

- [ ] **窗口与图标**：单标题栏（无双标题栏）、任务栏与标题栏均有清晰品牌图标、启动日志确认 `underlying x11_window_id != 0x0`。
- [ ] **文件拖拽**：从文件管理器拖入单个/多个 `.ceb`/`.cebx` 文件及文件夹均可正常导入。
- [ ] **文件/文件夹选择器**：点击「添加文件」「文件夹」「浏览导出目录」均能弹出对话框；**点击「取消」一次即可立即返回，不连环弹窗**；若无系统对话框也能自动进入内置 Slint 浏览器。
- [ ] **亮暗色与热同步**：系统亮色时软件切暗色，标题栏背景/文字/最小化/最大化/关闭按钮全部同步变暗且清晰可读；在「跟随系统」模式下切换系统深浅色，切回窗口后自动同步。
- [ ] **日志与诊断**：设置页切换日志等级后立即生效并写入 `ceb2pdf.ini`；「打开日志」「所在目录」可用且日志中无口令明文。
- [ ] **兼容性门禁**：`x86_64` 与 `aarch64` 产物通过 `readelf` 校验全部 `GLIBC <= 2.28`，无多余 GTK/Qt/X11 编译期动态库依赖。
