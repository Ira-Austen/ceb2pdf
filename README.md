# ceb2pdf

跨平台（Windows / macOS / Linux，含 **UOS 20** 与 **银河麒麟 V10 SP1**）的纯 Rust 工具集，用于将非 DRM 的方正 CEB（`.ceb`）与 CEBX（`.cebx`）公文/文档转换为**标准 PDF**、**可编辑 Word（`.docx`）** 与 **Markdown（`.md`）**，主程序 `ceb2pdf` 为现代 Slint 桌面 GUI，配套轻量命令行工具 `ceb2pdf-cli`。

## 特性

- **纯 Rust 跨平台引擎（零 C / Qt / Skia 原生依赖）**：
  - 核心库 `ceb2pdf-core` 完全独立，支持 Windows / macOS / Linux (`x86_64` & `aarch64`)。
  - **完整支持非 DRM CEB 容器（2.x / 3.x）**：解析 `Founder CEB` 头、17 字节段表、元数据（Section 7 / 16）。
  - **完整支持非 DRM CEBX 文档（`@XDA` / ZIP）**：纯 Rust 解析 `@XDA` 容器（`C.En` / `C.BS`，支持多级过滤器链）与 ZIP 包、明文 XML 及 `??SXC` 二进制 XML（基于内嵌 `@CEBX` `.bsg` Schema）、`!IFC` 图像簇（1/8/24/32-bpp）、`!EFC` 内嵌子集字体簇、JPEG/BMP/PNG 图片、矢量路径与 `CompositeGraphicUnit`、页面模板及 `<Outlines>` 目录书签，重建为标准 PDF 1.5 并支持继续导出 DOCX/Markdown（支持 `<LocalSecurity>` 口令保护文档解密；拒绝 `<DRMSecurity>` 商业加密文档）。
  - **解密还原**：Section 1 变体 RC4（64 KiB 分块）、Section 4 / 5 密钥解包及全部 9 种 Crypto++ 流算法（3DES / IDEA / RC5-32/12 × OFB / CFB / CBC-CTS），按 256 字节独立分块还原内嵌 PDF。
  - **电子签章合成（Section 255）**：解析 TLV 与 1/4/8/24/32-bpp BMP 印章图像，自动将白底转化为透明通道（Alpha），以 `/SMask` 蒙版精准叠加到 PDF 原页坐标，并在 Word 中以浮动图层（浮于文字上方）精准定位，同时支持 GUI 实时预览。
  - **目录书签保留（Section 8）**：支持 v1 / v1+v2 / v2 / v3 三代目录结构，写入标准 PDF `/Outlines` 书签树并挂接 `/Catalog`。
  - **高还原可编辑 Word（`.docx`）与 Markdown 导出**：纯 Rust 解析 PDF 内容流与坐标几何，精确还原原页四周边距、段前垂直间距与行高、居中/右对齐/左对齐、悬挂缩进（如主送/抄送）、右对齐制表位（如发文机关与印发日期同行分列）、全角空格、水平分隔线、动态 Word 页脚页码、嵌入红头图与按原页坐标悬浮的透明红章，可在 Word / WPS（含 UOS/麒麟版）/ LibreOffice 中直接编辑。
  - **跨平台中文字体名规范化**：将 GBK 十六进制字体名（如 `/#cb#ce#cc#e5`、`/#b7#c2#cb#ce_GB2312`）规范化为标准 PostScript CJK 名称（`SimSun`、`FangSong`、`SimHei`、`KaiTi`、`FZXiaoBiaoSong-B05S` 等）。
  - **用户授权口令解密**：支持提供打开口令或权限口令解锁 `/Filter /SECURITY_CEB`（方正 `Base64(MD5(password))` 校验）、`/Filter /Standard`（ISO 32000-1/2 `R=2..6`，RC4-40/128、AES-128/256）以及 CEBX `<LocalSecurity>`（v1.0/v1.1/v1.2+，AES-128-CTR/CBC、分段密钥 `MD5`/`SHA-1`/`SHA-256`）；商业 Section 10 / `<DRMSecurity>`（Apabi Rights DRM）继续拒绝。
- **现代 Slint 桌面主程序（`ceb2pdf`）**：
  - **跟随系统 / 亮色 / 暗色**三模式 macOS Studio 外观（原生窗口标题栏同步切换），纯矢量 SVG Path 图标，支持**直接拖拽 `.ceb` 文件或文件夹到窗口导入**（含全窗拖拽遮罩）、文件筛选（含渐进显示的「已失败」筛选）、批量并发转换、单任务失败重试、暂停/取消、双格式快捷分别打开 PDF/Word、实时电子签章预览与目录书签树预览。
  - **便携配置记忆**：自动在程序所在目录保存 `ceb2pdf.ini`（macOS 保存于 `ceb2pdf.app` 同级目录），记忆主题、输出格式、导出目录、开关与并发线程数，**绝不保存打开口令**。
  - **信创系统深度适配**：Slint 采用纯 Rust `Winit + Software CPU / FemtoVG GPU` 栈（Windows 与 Linux 默认直接使用纯 CPU 软件渲染，零 OpenGL/GPU 驱动依赖；支持 `--gpu-render` 显式启用 GPU），Linux 下 `rfd` 使用纯 Rust `xdg-portal` 并自动降级 `kdialog` / `zenity`，文件管理器定位兼容 `dde-file-manager`（UOS 20）、`peony`（麒麟 V10 SP1）与 `xdg-open`。
- **编译时间优化**：
  - Workspace 三 crate 隔离（`ceb2pdf-core` / `ceb2pdf-cli` / `ceb2pdf-gui`），彻底剔除 Skia C++ 与 Qt。
  - Dev Profile 使用 `debug = "line-tables-only"` 并预优化第三方依赖（`opt-level = 2`），Release 使用 `lto = "thin"` 与 `codegen-units = 16`。

## 技术文档

- [CEB 文件逆向分析与解析实战指南](docs/ceb-format-and-parsing-guide.md)：涵盖 Apabi Reader 逆向定位、容器二进制结构、双层解密算法（变体 RC4 + 3DES/IDEA/RC5 × OFB/CFB/CBC-CTS）、电子签章/目录书签解析、字体与转曲踩坑及通用 DOCX 布局重建经验。
- [CEBX 文件逆向分析与解析实战指南](docs/cebx-format-and-parsing-guide.md)：涵盖 `XEKrnl.dll` 逆向分析、`@XDA` / ZIP 物理容器与多级过滤器链、`@CEBX` `.bsg` Schema 与 `??SXC` 二进制 XML、`!IFC`/`!EFC` 资源簇、`<LocalSecurity>` 口令保护解密（v1.0/v1.1/v1.2+ 与分段密钥）及 PDF 1.5 重建经验。
- [国产 Linux 桌面（银河麒麟 / 统信 UOS）适配实战经验指南](docs/domestic-linux-adaptation-guide.md)：涵盖 `winit 0.30` X11/XWayland 拖拽修复、任务栏/窗口图标、运行时 `dlopen` GTK3 与 6 级文件选择器回退、`ukui-kwin` 暗色一体式标题栏与 Slint `no-frame` 双标题栏修复、切回窗口主题热同步、诊断日志与 `GLIBC <= 2.28` 便携打包经验。

## 工作空间结构

```text
crates/
├── ceb2pdf-core   # 纯 Rust CEB 解析、解密、签章/书签、PDF 合成与 DOCX/MD 导出库
├── ceb2pdf-gui    # 跨平台 Slint 桌面主程序 (输出二进制: ceb2pdf)
└── ceb2pdf-cli    # 轻量命令行工具 (输出二进制: ceb2pdf-cli)
.github/workflows/
└── ci-release.yml # 多平台测试与打包（Windows / macOS / Linux glibc 2.28 x86_64 & aarch64）
```

## 编译

```bash
# 运行全部单元测试与集成测试
cargo test --workspace

# 编译桌面 GUI (target/release/ceb2pdf)
cargo build --release -p ceb2pdf-gui

# 编译命令行工具 (target/release/ceb2pdf-cli)
cargo build --release -p ceb2pdf-cli
```

## 桌面 GUI (`ceb2pdf`) 启动参数

```bash
# 直接启动图形界面（Linux 与 Windows 默认纯 CPU 软件渲染，支持拖拽 .ceb 文件或文件夹）
ceb2pdf

# 强制纯 CPU 软件渲染
ceb2pdf --software-render

# 显式启用 GPU (FemtoVG) 渲染
ceb2pdf --gpu-render

# 启动时直接加载指定 CEB 文件
ceb2pdf sample.ceb
```

## 命令行 (`ceb2pdf-cli`) 使用示例

```bash
# 查看 CEB 结构、加密算法、电子签章、目录书签与字体信息
ceb2pdf-cli --info input.ceb

# 转换为标准 PDF（默认自动合成红章、保留目录书签、规范化中文字体）
ceb2pdf-cli --verify input.ceb -o output.pdf

# 转换为高还原可编辑 Word (.docx)
ceb2pdf-cli -f docx input.ceb -o output.docx

# 同时导出 PDF + DOCX + Markdown
ceb2pdf-cli -f all input.ceb -o ./out_dir

# 使用口令转换受保护的 CEB/CEBX/PDF 文档（支持 SECURITY_CEB、Standard 与 CEBX LocalSecurity）
ceb2pdf-cli -p "your_password" input.ceb -o output.pdf

# 禁用签章合成或目录书签
ceb2pdf-cli --no-stamps --no-toc input.ceb -o output.pdf

# 批量递归转换目录
ceb2pdf-cli -r -f pdf-docx ./ceb_dir -o ./out_dir
```

## 多平台 CI 与绿色便携版打包

跨平台测试与发布构建由 [ci-release.yml](.github/workflows/ci-release.yml) 自动完成，**所有平台均采用解压即用的绿色便携版**（附 `SHA256SUMS.txt`）：
- **Test Matrix**：`ubuntu-latest`、`windows-latest`、`macos-15-intel`（执行 `cargo test -p ceb2pdf-core`）
- **Windows（`x86_64`）**：`ceb2pdf-windows-x86_64.zip`（静态链接 CRT `+crt-static`，无需安装 VC++ 运行库，含 `ceb2pdf.exe`、`ceb2pdf-cli.exe`、`PORTABLE.txt`、`README.md`）
- **macOS（`aarch64` / `x86_64`）**：`ceb2pdf-macos-aarch64.zip` / `ceb2pdf-macos-x86_64.zip`（含 ad-hoc 签名 `ceb2pdf.app` 便携包、`ceb2pdf-cli`、`PORTABLE.txt`、`README.md`，无需 `.dmg` 安装）
- **Linux（UOS 20 / 银河麒麟 V10 SP1，`glibc 2.28`）**：`ceb2pdf-linux-x86_64.tar.gz` / `ceb2pdf-linux-aarch64.tar.gz`（含 `ceb2pdf`、`ceb2pdf-cli`、便携启动脚本 `run.sh`（程序本身默认纯 CPU 软件渲染，支持 `--gpu-render`）、`PORTABLE.txt`、`README.md`，并通过 `readelf --dyn-syms -W` 校验所有符号 `<= GLIBC_2.28`）
- Actions Artifacts 直接上传未二次压缩的便携目录，下载后只需解压一次；推送 `v*` 标签时自动打包为单层 `.zip` / `.tar.gz` 并发布 GitHub Release（附 `SHA256SUMS.txt`）。
