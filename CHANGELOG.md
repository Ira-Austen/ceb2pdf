# 更新日志

本项目的所有重要变更都将记录在此文件中。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

## [v0.4.5] - 2026-12-31

### 🖥️ 窗口体验
- 修复统信 UOS（`deepin-kwin`）开启无边框自绘标题栏时，第 2/3 次启动因 X11 边框启发式估算异常导致窗口被压窄并顶到屏幕上边缘（`y=0, height=1`）的问题。
- Linux 自绘标题栏窗口不再调用 `outer_size()` / `outer_position()`，并对异常 `frame_pad` 增加安全过滤，同时仅在 Wayland 下保留预映射尺寸设置以兼顾旧版合成器 HiDPI。
- 无显示器信息时保留已保存的非默认尺寸，并补齐异常 `frame_pad` 与 HiDPI 正常边框的单元测试。

---

## [v0.4.4] - 2026-12-30

### 🖥️ 窗口体验
- 首次启动或原显示器断开时，窗口自动在当前显示器工作区居中（Linux X11 读取 `_NET_WORKAREA` 避开任务栏且不跨双屏中缝）。
- 复用现有 `ceb2pdf.ini` 持久化上次关闭的窗口位置、尺寸与最大化状态（`window_x`、`window_y`、`window_width`、`window_height`、`window_maximized`），修复银河麒麟 `ukui-kwin` 双击打开文件时窗口落点随机漂移的问题。
- 针对混合 DPI 多屏、Wayland 仅尺寸记录、最大化/最小化切换及自绘标题栏关闭路径补齐状态保护与校验。

---

## [v0.4.3] - 2026-12-29

### 📖 阅读器
- 修复护眼模式（暖纸色 `#F9F3E3`）在扫描版或带不透明白色底图的 CEB/CEBX 文档上短暂闪烁后恢复白纸的问题。页面正文与缩略图均改为在光栅化后执行纸色染色，保留黑字清晰度与红色公章观感。

---

## [v0.4.2] - 2026-12-29

### ⚠️ 升级须知
- 桌面端更新了单实例通信协议，文件路径统一使用百分号转义。升级前请退出所有旧版窗口，避免新旧版本之间传递文件路径时出错。
- `ceb2pdf-core` 的部分元数据和排版类型有不兼容变更。`CebFile::plugin_sections()` 现在返回迭代器，需要列表的调用方可使用 `.collect::<Vec<_>>()`。

### 📄 文档转换
- 修复 PDF 嵌入签章时可能丢失继承的字体和图像资源的问题，并修正部分中英文混排文档的文字提取错位。
- 单独导出 Markdown 时保留电子签章标记。启用数据流校验后，PDF、Word 和 Markdown 导出都会检查损坏的数据流。
- 批量转换在写入前检查输出路径冲突，避免同名文件相互覆盖。导出时先写入临时文件，替换失败时保留原文件。

### 📖 阅读器
- 修复快速切换标签页时正文可能短暂消失的问题。切回原标签时可复用已显示的页面，高清缓存上限仍为 64 MiB。
- 修复打开部分中文路径时程序可能崩溃的问题。向已有窗口传递文件时，文件名中的 `%20` 等字符会原样保留。

---

## [v0.4.1] - 2026-12-29

### ⚡ 阅读器性能优化
- 阅读器与缓存共享页面图像，并根据可用缓存空间限制高清页面预加载，降低翻页时的内存占用。
- 侧栏按需加载可见区域及附近的缩略图，打开长文档时无需一次排队渲染所有页面。
- 「复制本页」仅对当前页进行文字排版，加快长文档中的复制操作。部分段落的换行可能与全文导出时略有不同。

### 🐛 阅读器修复
- 修复快速切换标签页时阅读位置跳动，以及缩放后缩略图消失的问题。
- 修复复制、导出结果提示一直停留在底部的问题。普通提示在 3.2 秒后消失，带「打开」和「目录」按钮的导出提示保留 8 秒。连续操作会重新计时，也可点击关闭按钮或按 Esc 提前关闭。

---

## [v0.4.0] - 2026-12-28

### ✨ 内置多标签 CEB / CEBX 阅读器
- **WPS PDF 风格双视图切换**：支持批量转换工作台与多标签文档阅读器无缝切换，文件列表卡片支持一键「预览」。
- **纯 Rust 高清渲染与交互**：基于 `hayro` 实现页面按需渲染与 LRU 缓存；左侧可折叠面板提供缩略图（支持随主画布滚动自动跟随）、目录大纲与电子签章预览；配备可拖动悬浮滚动条、WPS 风格缩放比例预设下拉框、白纸 / 护眼 / 夜间模式、复制本页文本、口令解锁及一键「转 PDF」（主操作）/「转 Word」。

### 🔗 跨平台右键「打开方式」与单实例多标签
- **用户级文件关联**：Windows（`HKCU`，无需管理员权限）、Linux（用户级 `shared-mime-info` 魔数与后缀定义 + `mimeapps.list` + `.desktop` + `file://` URI 解码）、macOS（`.app` `CFBundleDocumentTypes` + `lsregister`）均支持右键直接用 `ceb2pdf` 打开 `.ceb` / `.cebx` 至阅读器。
- **单实例 IPC 合并标签**：通过 Windows Named Pipe / Unix Domain Socket 将后续打开的文件合并至同一窗口新标签页（保留 `--new-window` 与 `--convert` 参数）。

### 🐧 银河麒麟 / 统信 UOS 桌面适配与视觉打磨
- **未激活窗口悬停与滚轮修复**：通过纯 Rust `x11rb` XInput2 桥接规避 KWin / `ukui-kwin` / `deepin-kwin` 被动抓取下丢弃未聚焦滚轮与移动事件的问题。
- **未激活状态实时跟随系统深浅色**：新增后台事件驱动监听（`gsettings monitor` / `dbus-monitor` + 兜底轮询），退出时自动清理子进程。
- **自绘标题栏精修与 10px 窗口圆角**：重绘标题栏右上角三件套细线矢量图标并改为整数像素居中；在保持窗口不透明的前提下补齐 Slint 圆角裁剪外壳、细线边框与 X11 `SHAPE` / `_NET_WM_WINDOW_RADIUS` 圆角支持（最大化自动恢复直角）。
- **银河麒麟 Peony 打开方式修复**：为 `application/x-ceb` 补齐 `Founder CEB` 魔数与 `application/octet-stream` 子类声明，规范 `.desktop` `Exec=`/`TryExec=`/`%U` 与 `mimeapps.list` 默认关联，避免误拉起 `pluma`。

---

## [v0.3.6] - 2026-12-27

### 🐛 修复
- **银河麒麟 / UOS 双标题栏修复**：在 `AppWindow` 上显式绑定 `no-frame: root.use-custom-titlebar;`，防止 Slint `update_window_properties` 以 `!window_item.no_frame()` 覆盖 `with_decorations(false)` 而重复显示系统原生标题栏。

---

## [v0.3.5] - 2026-12-27

### 🐛 修复
- **银河麒麟 / UOS 暗色模式一体式标题栏**：针对 `ukui-kwin` 标题栏背景读取 `QPalette::Base` 且标题文字与按钮图标写死跟随全局 `org.ukui.style` 的限制，在国产 Linux 桌面默认启用一体式主题同步标题栏（支持拖动、双击最大化/还原及 8 向边缘缩放），亮暗色模式下标题栏文字、背景与窗口按钮始终一致；同时补全 KWin `.colors` 的 `[Colors:View]` 字段，并保留 `--native-titlebar` 启动参数。

### ✨ 增强
- **切回窗口热同步系统深浅色**：在「跟随系统」模式下，窗口重新获得焦点时异步复查系统主题（补齐 UOS/Deepin `com.deepin.daemon.Appearance` 与 `GTK_THEME` 兜底），系统切换深浅色后切回应用即可即时同步。
- **日志等级选择器**：在「性能设置」中新增四段式「日志等级」选择项（错误 / 警告 / 信息 / 调试），支持运行时即时生效并持久化至 `ceb2pdf.ini`（被过滤的日志零 `format!()` 开销，`--debug` 与 `CEB2PDF_LOG` 仍优先覆盖）。

---

## [v0.3.4] - 2026-12-27

### 🐛 修复
- **Linux 文件选择器取消后连环弹窗修复**：`run_picker_cmd` 新增 `strict_exit_codes` 参数与无害 GTK/GLib/Qt/Fontconfig 警告识别（`is_benign_gui_stderr`）。自带严格退出码契约的 `gtk3-dlopen` / `python3` 助手只要退出码为 `1` 即视为用户取消（忽略无害 `stderr` 警告）；外部 CLI 选择器（`kdialog` / `zenity` / `qarma` / `yad`）在退出码为 `1` 且 `stderr` 为空、耗时 `>= 250ms` 或均为无害警告时也直接终止回退，不再连续弹出多个文件选择器。

---

## [v0.3.3] - 2026-12-27

### 🐛 修复
- **银河麒麟 `ukui-wayland` 拖拽与 X11 身份恢复**：`winit 0.30` 已移除 `WINIT_UNIX_BACKEND` 环境变量，在存在 `WAYLAND_DISPLAY` 时默认仍走 Wayland（导致 `x11_window_id=0x0`，拖拽、`_NET_WM_ICON` 及暗色标题栏均失效）。改为在 `DISPLAY` 可通过 `x11rb` 连接时显式调用 `EventLoopBuilderExtX11::with_x11()` 并传给 `BackendSelector::with_winit_event_loop_builder`（仍保留 `--wayland` 与显式 `WINIT_UNIX_BACKEND=wayland` 覆盖）。
- **Linux 无 `kdialog`/`zenity`/portal 时文件与文件夹选择无反应修复**：新增自启动子进程模式 `--internal-gtk-dialog`，通过运行时 `libc::dlopen("libgtk-3.so.0")` 调用原生 GTK3 文件/文件夹选择框（`GTK_USE_PORTAL=0`，零 GTK/GLib 链接依赖，`GLIBC <= 2.28` 兼容，遵守 `aarch64` ABI），并补充 `python3`（`PyQt5` / `PySide2` / `gi.Gtk` / `tkinter`）回退链。
- **内置纯 Slint 文件/文件夹浏览器兜底**：当所有系统对话框后端都不可用时，点击「添加文件」「文件夹」或「浏览导出目录」自动弹出内置文件浏览器（含主目录/桌面/下载/文档快捷跳转、上级目录、多选 `.ceb`/`.cebx`、全选本目录及主题同步）。

### 📦 构建与发布
- **Release 产物增加版本号**：所有平台压缩包文件名与解压目录名统一包含版本号（如 `ceb2pdf-v0.3.3-linux-aarch64.tar.gz`、`ceb2pdf-v0.3.3-windows-x86_64.zip`），同步更新 Release 下载说明表。

---

## [v0.3.2] - 2026-12-27

### 🐛 修复
- **银河麒麟 V10 SP1 / 统信 UOS 桌面兼容性修复**：补齐多尺寸任务栏/标题栏应用图标与 `.desktop` 绝对 PNG 路径（绕过运行中 `ukui-panel` 缓存）；在存在 `DISPLAY` 时默认启用 X11/XWayland 以恢复 `winit` 文件拖拽与 `_NET_WM_ICON`；修复 `zenity` 3.32 因 `--no-markup` 导致文件/文件夹选择按钮无反应的问题，优先调用 `kdialog` / `zenity`；补齐 KWin `_KDE_NET_WM_COLOR_SCHEME` 与 `_GTK_THEME_VARIANT` 实现暗色模式标题栏同步变暗。
- **电子签章异常偏大与多章遗漏修复**：修正 Section 255 签章矩形字段顺序为 `[left, right, top, bottom]`，按 `[version, block_id, stamp_count, rec_len]` 帧循环解析全部签章；PDF 叠加签章前以 `q ... Q` 包裹原页面 `/Contents` 隔离残余 CTM/裁剪状态，并沿 `/Parent` 链路继承 `/MediaBox`（兼容非零原点）。同步更新 CEB 解析指南 §5.1。

### ✨ 增强
- **跨平台诊断日志与崩溃捕获**：新增纯 Rust 便携日志（`ceb2pdf.log`，2 MiB 自动轮转，Linux 便携包与 `run.sh` 同级）与 panic/致命错误记录（`ceb2pdf-last-error.log`），绝不记录口令明文；记录桌面环境、X11 属性、主题切换、文件选择器退出码/`stderr` 及签章绘制坐标。GUI 支持 `--debug` / `CEB2PDF_LOG=debug` 并在「性能设置」页提供「打开日志」「所在目录」按钮；CLI 新增 `-v / --verbose` 输出耗时与签章坐标详情，`--info` 展示签章物理尺寸。

---

## [v0.3.1] - 2026-12-26

### 🖥️ 桌面主程序（`ceb2pdf`）
- **窗口标题规范化**：原生窗口标题栏与 macOS `CFBundleDisplayName` 统一改为 `ceb2pdf`，消除与侧边栏顶部主标题的文字重复。

### 📚 技术文档
- 新增 [CEBX 文件逆向分析与解析实战指南](docs/cebx-format-and-parsing-guide.md)，完整整理 `XEKrnl.dll` 逆向分析、`@XDA` / ZIP 多级过滤器链、`.bsg` / `??SXC` 二进制 XML、`!IFC` / `!EFC` 资源簇、`<LocalSecurity>` 口令保护解密（v1.0/v1.1/v1.2+ 与分段密钥）、PDF 1.5 重建要点及踩坑经验，并在 `README.md` 与 CEB 指南中互链。

---

## [v0.3.0] - 2026-12-26

新增方正 CEBX（`.cebx`）全链路转换与 `<LocalSecurity>` 口令解密支持，并全面优化桌面端视觉细节与交互体验。

### ✨ 核心引擎（`ceb2pdf-core`）
- **CEBX 文档转换支持**：纯 Rust 解析 `@XDA`（`C.En` / `C.BS`，支持多级过滤器链）与 ZIP 容器，支持明文 UTF-8 XML 与 `??SXC` 二进制 XML（基于内嵌 `.bsg` Schema）、`!IFC` 图像簇、`!EFC` 内嵌字体簇、矢量路径、页面模板及 `<Outlines>` 目录书签，重建为标准 PDF 1.5 并支持导出可编辑 Word（`.docx`）与 Markdown（`.md`）。
- **CEBX `<LocalSecurity>` 口令解密**：新增纯 Rust `SHA-1`、`Base64` 解码与 `AES-128-CTR`，支持 CEBX v1.0 / v1.1 / v1.2+（16 字节 IV 前缀）、规范化 `<RightsObject>`、`AES-128-CTR/CBC`、分段密钥（`MD5` / `SHA-1` / `SHA-256`）及空用户口令自动解锁；商业 `<DRMSecurity>` 文档继续拒绝。
- **测试覆盖**：新增密码学向量测试与合成加密 CEBX（XDA/ZIP、v1.0/v1.1/v1.2+、分段密钥、空口令自动解锁、DRM 检视/拒绝）端到端测试。

### 🖥️ 桌面主程序（`ceb2pdf`）
- **官方纯矢量 Logo**：侧边栏底部状态栏将单闪电图标替换为各自的纯矢量 `IconRust` 与 `IconSlint` 徽标，适配亮色/暗色模式与任意 DPI。
- **CEB / CEBX 视觉区分**：任务卡片与拖拽区/全窗拖拽遮罩区分灰色 `CEB` 与靛蓝色 `CEBX` 折角图标，拖拽区采用 `CEB` 压在 `CEBX` 前方的叠放设计（完整露出 `CEB` 与 `X`）。
- **口令交互优化**：队列存在待转换/失败的口令保护文档且口令为空时，侧边栏显示琥珀色「待填写」标签并轻高亮输入框边框，对应卡片提供一键「填口令」聚焦按钮。
- **布局与文案修正**：加宽侧边栏并调整标题字号消除截断、左上角改为 `CEB · CEBX` 并自动同步 `Cargo.toml` 版本号、锁定 `vertical-stretch` 修复口令框上方空白拉伸、居中顶部三段导航、底栏状态文案防溢出，并将「文档详情」适配 CEBX 与锁定态页数展示。

---

## [v0.2.0] - 2026-12-26

首个跨平台纯 Rust 公开版本，支持将非 DRM 方正 CEB（`.ceb`）文件转换为标准 PDF、可编辑 Word（`.docx`）与 Markdown（`.md`），零 C / Qt / Skia 原生依赖。

### ✨ 核心引擎（`ceb2pdf-core`）
- **CEB 容器解析**：完整支持 2.x / 3.x 容器头、17 字节段表与 Section 7 / 16 元数据解析。
- **双层解密还原**：实现 Section 1 变体 RC4（64 KiB 分块）、Section 4 / 5 密钥解包及全部 9 种 Crypto++ 流算法（3DES / IDEA / RC5-32/12 × OFB / CFB / CBC-CTS），按 256 字节分块还原内嵌 PDF。
- **电子签章合成（Section 255）**：解析 TLV 与 1/4/8/24/32-bpp BMP 印章图像，自动白底转透明通道，以 `/SMask` 蒙版精准叠加至 PDF 原页坐标，并在 Word 中作为浮动图层保留。
- **目录书签保留（Section 8）**：支持 v1 / v1+v2 / v2 / v3 多代目录结构，写入标准 PDF `/Outlines` 书签树。
- **通用几何驱动 Word（`.docx`）与 Markdown 导出**：基于坐标几何还原四周边距、行高、对齐、悬挂缩进、制表位分列、表格（含合并单元格）、页脚页码及多栏阅读顺序；对无文本层的扫描/转曲文档输出友好提示。
- **字体与编码修复**：自动规范化 GBK 十六进制字体名为标准 CJK PostScript 名称，修复方正 `EU-*` 字体数字偏移与 `/ToUnicode` CMap。
- **用户授权口令解锁**：支持打开口令 / 权限口令解锁 `/Filter /SECURITY_CEB` 与 `/Filter /Standard`（ISO 32000-1/2 `R=2..6`，RC4-40/128、AES-128/256）；继续拒绝商业 Section 10（Apabi Rights DRM）。

### 🖥️ 桌面主程序（`ceb2pdf`）
- **现代 Slint macOS Studio 界面**：支持 **跟随系统 / 亮色 / 暗色** 三模式切换（Windows / macOS 原生窗口标题栏同步切换），全套纯矢量 SVG 图标，任务列表四列像素级对齐。
- **便携配置持久化**：自动在程序所在目录保存 `ceb2pdf.ini`（macOS 保存于 `ceb2pdf.app` 同级目录），记忆外观、格式、导出目录、开关与并发线程数，**绝不保存打开口令**。
- **高效交互体验**：支持拖拽 `.ceb` 文件或文件夹（含全窗拖拽遮罩）、超长文件名优雅省略且标签完整可见、口令输入框眼睛图标与回车即转、双格式一键分别打开 PDF / Word、单任务失败重试与渐进式「已失败」筛选。
- **信创与 Windows 深度适配**：Windows 与 Linux（UOS 20 / 银河麒麟 V10 SP1）默认使用纯 CPU 软件渲染（零 OpenGL/GPU 驱动依赖，可通过 `--gpu-render` 显式启用 GPU）；Windows `ceb2pdf.exe` 内嵌多尺寸应用图标，无黑框直接打开文件并精准定位含空格/中文路径；Linux 文件对话框取消不再二次弹窗。

### ⌨️ 命令行工具（`ceb2pdf-cli`）
- 支持 `--info`（结构、加密算法、口令保护状态、红章、目录与字体检查）、`--verify`（Flate / JPEG 流完整性校验）、`-f pdf|docx|md|pdf-docx|all`、`-p/--password` 与 `-r` 递归批量转换。

### 📦 跨平台绿色便携版
- **Windows（`x86_64`）**：静态链接 CRT（`+crt-static`），无需安装 VC++ 运行库，解压即用。
- **macOS（`aarch64` / `x86_64`）**：ad-hoc 签名 `ceb2pdf.app` 便携包 + `ceb2pdf-cli`，无需 `.dmg` 安装。
- **Linux（`x86_64` / `aarch64`）**：基于 `cargo-zigbuild` 锁定依赖符号版本 `<= GLIBC_2.28`，支持 `glibc >= 2.28` 系统（UOS 20 / 银河麒麟 V10 SP1 及主流发行版），附 `run.sh` 启动脚本与 `PORTABLE.txt`。
