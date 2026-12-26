# CEBX 文件逆向分析与解析实战指南

本文总结了 `ceb2pdf` 项目在逆向分析、解析、解密及转换方正 CEBX（`.cebx`）文件过程中的物理容器结构、二进制 XML（`.bsg` + `??SXC`）、资源簇（`!IFC` / `!EFC`）、`<LocalSecurity>` 口令解密算法、PDF 1.5 版式重建、工程踩坑与验证方法，便于后续维护、复现或在其他语言/平台中重新实现。

> **配套文档**：关于旧版方正 CEB（`.ceb`）双层加密 PDF 容器与通用 DOCX 布局重建经验，请参阅 [CEB 文件逆向分析与解析实战指南](ceb-format-and-parsing-guide.md)。
>
> **验证说明**：非 DRM 容器、`.bsg`/`??SXC`、`!IFC`/`!EFC` 与 PDF 1.5 重建已在真实公开样本 `ApaReaderHelp.cebx`（53 页、186 对象、55 条目录书签）及合成样本上验证通过；`<LocalSecurity>` 口令解密算法 100% 依据 Apabi Reader 4.0 `XEKrnl.dll` 反汇编还原，并经合成加密样本（v1.0/v1.1/v1.2+、XDA/ZIP、分段密钥、空口令自动解锁）端到端测试通过，**待后续获取真实加密 `.cebx` 样本时进一步实测核对边界差异**。

---

## 1. 文档定位与安全/合规边界

与旧版 CEB（双层加密的 PDF 容器）不同，**CEBX 是方正原生 XML 版式文档包**（类似早期 OFD 的前身）：

- **物理容器层**：`@XDA` 自定义块流归档（`C.En` / `C.BS`）或标准 `ZIP` 包（`PhysicalModel="ZIP"`）。
- **结构与内容层**：入口 `/__main.xml` 指向文档根 `Document.xml`、公共资源 `PublicRes.xml`、模板页、逐页内容 `Page_N/Content.xml` 与页级资源 `PageRes_N.xml`，既可以是明文 UTF-8 XML，也可以是基于内嵌 `@CEBX` `.bsg` Schema 的 `??SXC` 列式二进制 XML。
- **二进制资源簇**：多图打包在 `!IFC`（Image File Cluster，Windows DIB 位图），内嵌子集字体打包在 `!EFC`（Embedded Font Cluster，TTF + Unicode→GID 映射）。
- **安全与权限层**：可选 `Security.xml`（由 `<SecDescription><SecurityLoc>` 引用），包含 `<LocalSecurity>` 口令保护或 `<DRMSecurity>` 商业授权 DRM。

### 支持与拒绝边界

| 保护特征 | 判定位置 | 处理策略 |
| --- | --- | --- |
| 无 `Security.xml` 的公开 CEBX（`@XDA` / `ZIP`） | `cebx::inspect_security()` | 直接解析并重建为标准 PDF 1.5，支持继续导出 DOCX / Markdown |
| 含 `<LocalSecurity>` 的口令保护 CEBX（v1.0 / v1.1 / v1.2+） | `CebxLocalSecurity::unlock()` | **提供正确口令（或空用户口令）时支持**，检视阶段无报错返回元数据与 `CEBX_LOCAL_SECURITY` |
| 含 `<DRMSecurity>` 的商业 DRM CEBX | `cebx::convert_cebx_to_pdf_bytes()` | **直接拒绝**（商业在线/设备授权 DRM），`inspect_cebx` 仍可无报错返回基础信息与 `CEBX_DRM` |

---

## 2. 逆向分析思路（以 Apabi Reader 4.0 `XEKrnl.dll` 为例）

CEBX 的核心解析、容器读写、过滤器管线与 `<LocalSecurity>` 安全处理器集中在 Apabi Reader 4.0 安装目录的 **`XEKrnl.dll`** 中。

### 2.1 关键函数地址速查表

| 模块/子系统 | 函数地址（`XEKrnl.dll`） | 职责说明 |
| --- | --- | --- |
| XDA 块写入与过滤器链 | `1005D0DE..1005D16A` | 写入 `C.BS` 块头：可变长过滤器字节数组（最多 8 字节），以 `0xFF` 终止 |
| XDA 块读取与逆序解码 | `10056B2B..10056D16` | 按**逆序**打开过滤器（`0x01`/`0x02`/`0x80`）；`10056B89` 检查 `[edx+0BCh] >= 0x102` 决定是否含 16 字节 IV 前缀 |
| XDA 加密流过滤器 | `10064870` / `100649F0` / `10065000` | `0x80` 对应 AES-128-CTR；`100649F0` 将密钥截断或零填充至 16 字节；`10065000` 执行 128-bit 大端计数器加法 |
| OpenSSL AES-CTR 实现 | `101BB1D0` / `101D0E80` | 标准 `AES_ctr128_encrypt`（无方正魔改） |
| 明文元数据白名单 | `10350CF0..10350F9C` | 加密包内保持明文的元数据项（`/__main.xml`、`/__ECSEnv/*`、`Security.xml` 等） |
| `<DocID>` 解析 | `102D5450..102D5691` | 从 32 位十六进制字符串解析 16 字节文档 ID |
| 口令填充与密钥派生 | `10112E00` / `10112A20` | UTF-16LE 口令按 `<DocID>` 循环填充至 `0x40`（64）字节，再取 `MD5` |
| 角色校验入口 | `102D4FF0` / `1032AFE0` / `1032B420` / `1032B4B0` | 先校验 AdminPassword（`role = 0x63`），再校验 UserPassword（`role = 0x0A`） |
| `<RightsObject>` 规范化 | `102D5860` → `102AA430` → `101112C0` | 按属性名排序、**属性间零空格**序列化后转 UTF-16LE（无 BOM、无 NUL） |
| `<ECK>` 解包与主密钥 `CK` | `10112F00..10113EB0` / `10113810` / `10113930` | `Admin\|User` 拆分 Base64 → AES-128-CTR 零 IV 解出 `R` → 计算 `H_ctx` → `CK = MD5(H_ctx \|\| R)` |
| 分段密钥派生 | `1029EC10` / `10113FC0..101141D3` / `1010D790` | `SegmentMethod="Standard"`（vtable `0x103DDEAC`）：`Digest(Base64(CK) \|\| decimal(SegID))` |

### 2.2 逆向排查经验

1. **没有真实加密样本时，从 XML Schema 字符串和过滤器 ID 切入**：在 `.rdata` 定位 `LocalSecurity`、`PwdMethod`、`RightsObject`、`CKEncryptMethod`、`ECK`、`SegmentMethod`、`AES-128-CTR` 等宽字符串引用，能快速直达安全处理器与 XDA 过滤器注册表。
2. **注意字符串常量揭示的隐藏规则**：`<RightsObject>` 规范化的“零空格”细节正是通过 `101112C0` 引用的字面量 `"<"`、`"=\""`、`"\""`、`">"`、`"</"`（其中不含任何空格）确认的。
3. **区分“写入编码”和“哈希编码”**：v1.1+ 的 `H_ctx` 混合了两种编码——`<AdminPassword>` 与 `<UserPassword>` 的文本值是 ASCII/UTF-8 字节，而 `<RightsObject>` 是 UTF-16LE 字节（`102AA4EE: add eax, eax`）。
4. **用 `dumpbin.exe` 批量离线反汇编**：在没有可用的交互式反编译插件时，直接用 MSVC `dumpbin /disasm /range:0x...,0x...` 将关键区间导出为 `.asm` 文本并用脚本交叉引用偏移与字符串常量，同样高效且可追溯。

---

## 3. 物理容器格式：`@XDA` 与 `ZIP`

### 3.1 `@XDA` 文件头（26 字节，`0x00..0x1A`）

以下为典型样本头（`ApaReaderHelp.cebx`）实测布局：

```text
40 58 44 41  00 00 00 00  00 00 00 00  00 00  01 00  01 00  00 00 00  04  1a 00 00 00
```

| 偏移 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 4 | ASCII | 固定魔数 `@XDA` |
| `0x04` | 10 | 保留 | 通常为 `0` |
| `0x0E` | 2 | `u16 LE` | 主/次版本字段（常见 `1`） |
| `0x10` | 2 | `u16 LE` | 子版本/标志字段（常见 `1`） |
| `0x12` | 3 | 保留 | 通常为 `0` |
| `0x15` | 1 | `u8` | 块长度字段宽度（常见 `4`，对应 `u32 LE`） |
| `0x16` | 4 | `u32 LE` | `cen_off`：`C.En` 中央目录区的文件绝对偏移 |

### 3.2 `C.En` 中央目录区（位于 `cen_off`）

| 相对偏移 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `+0x00` | 4 | ASCII | 固定签名 `C.En` |
| `+0x04` | 4 | `u32 LE` | 中央目录至 `C.BS` 的字节跨度（`cbs_off - cen_off`） |
| `+0x08` | 4 | `u32 LE` | `cbs_off`：`C.BS` 数据块流的绝对偏移 |
| `+0x0C` | 4 | `u32 LE` | 保留 / 扩展字段（常见 `0`） |
| `+0x10` | 1 | `u8` | 目录编码标志（常见 `3`） |
| `+0x11` | 16 | `[u8; 16]` | 保留 / 校验字段 |
| `+0x21` (33) | 4 | `u32 LE` | `len1`：紧随其后的 zlib 压缩条目名表长度 |
| `+0x25` (37) | `len1` | zlib 流 | 解压后的条目名表 |

条目名表解压后格式：

- 前 4 字节：`count: u32 LE`（条目总数）
- 随后连续 `count` 条变长记录，每条为：
  - `id: u32 LE`（4 字节）
  - `reserved: [u8; 12]`（12 字节）
  - `path`: 以 `\0` 结尾的 UTF-8 路径字符串（规范化时统一将 `\` 替换为 `/` 并补前导 `/`）

### 3.3 `C.BS` 数据块流（位于 `cbs_off`）

前 4 字节为固定签名 `C.BS`，随后按条目名表顺序依次存放 `count` 个数据块。每个块头结构如下：

| 块内字段 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `flag` | 1 | `u8` | 块标志位（常见 `0`） |
| `blen` | 4 | `u32 LE` | 后续 `payload` 的实际字节长度 |
| `filters` | `0..=8` | `[u8]` | 可变长过滤器 ID 列表 |
| `term` | 1 | `u8` | 固定终止符 `0xFF` |
| `payload` | `blen` | `[u8]` | 经过滤器链处理后的块数据 |

常见过滤器 ID：

| Filter ID | 含义 | 说明 |
| ---: | --- | --- |
| `0x01` | Raw / Stored | 原始未压缩字节 |
| `0x02` | Zlib | 标准 zlib 流（`FlateDecode`） |
| `0x80` | Encrypted | 加密层（`<LocalSecurity>` 下为 AES-128-CTR / CBC） |

> **关键规则（LIFO 逆序执行）**：读取时必须**从右向左逆序**应用 `filters`。例如 `[0x02, 0x80, 0xFF]` 表示写入时先 zlib 压缩再加密，因此读取时必须**先执行 `0x80` 解密，再执行 `0x02` zlib 解压**。

### 3.4 `ZIP` 物理容器与明文元数据白名单

除 `@XDA` 外，CEBX 也支持 `PhysicalModel="ZIP"`（标准 PKZIP 归档，根目录含 `/__main.xml`）。由于 ZIP 条目没有 `0x80` 过滤器标记，在启用 `<LocalSecurity>` 时按如下白名单跳过解密、保持明文读取：

- `/__main.xml`
- `/__ECSEnv/*` 与任意 `*.bsg`（Schema 文件）
- `<SecDescription><SecurityLoc>` 指向的安全描述文件，以及 `/Security.xml` / `*SecurityDescription.xml`

---

## 4. 二进制 XML：`@CEBX` `.bsg` Schema 与 `??SXC` 列式编码

为了压缩大量重复标签与坐标数值，实际 CEBX 文件常把 XML 编译为 `??SXC` 列式二进制流，并随包附带 `.bsg` Schema 定义。

### 4.1 `.bsg` Schema 二进制格式

| 偏移 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 5 | ASCII | 固定魔数 `@CEBX` |
| `0x05` | 17 | 保留/版本 | 头部元信息 |
| `0x16` | 16 | `[u8; 16]` | Schema `GUID`（与 `??SXC` 头的 `9..25` 匹配） |
| `0x26` | 4 | `u32 LE` | `count`：Schema 节点总数 |
| `0x2A` | 变长 | 节点表 | 连续 `count` 个节点定义（见下） |
| 尾部 | 变长 | 根索引表 | `tcount: u32 LE` + `tcount` 个根节点 ID（`u32 LE`），**解析后按节点名升序排序得到 `roots_sorted`** |

4 种节点类型（`kind: u8`）：

- `1` = `Attr`：`name`（`u32` 字节长度 + UTF-16LE）+ `dtype: u8` + `required: u8`
- `2` = `Elem`：`name` + `dtype: u8` + `min_occ: u32` + `max_occ: u32` + `flag: u8` + `attrs: [u32]`（数量 + ID 列表）+ `children: [u32]`
- `3` = `Seq`：`min_occ: u32` + `max_occ: u32` + `children: [u32]`
- `4` = `Choice`：`min_occ: u32` + `max_occ: u32` + `children: [u32]`

### 4.2 `??SXC` 二进制 XML 结构

| 偏移 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 5 | ASCII | 固定魔数 `??SXC` |
| `0x05` | 4 | 版本/标志 | 头部保留字段 |
| `0x09` | 16 | `[u8; 16]` | 匹配的 `.bsg` Schema `GUID` |
| `0x19` | 2 | 保留 | — |
| `0x1B` (27) | 8 | `u32 + u32` | `s0`（结构流）的偏移 `so0` 与长度 `sl0`（zlib 压缩） |
| `0x23` (35) | 8 | `u32 + u32` | `s1`（列数据区）的偏移 `so1` 与长度 `sl1` |
| `0x2B` (43) | 8 | `u32 + u32` | `s2`（列目录元数据）的偏移 `so2` 与长度 `sl2`（**跳过前 2 字节**后再 zlib 解压） |

列目录（`s2` 解压后为 `u32 LE` 数组）：

- `vals[0] = n_single`（独立压缩列数量）
- `vals[1] = n_grouped`（合并压缩列组数量）
- 随后 `n_single` 对 `(nid, clen)`：依次从 `s1` 切出 `clen` 字节 zlib 解压为节点 `nid` 的列缓冲。
- 随后 `n_grouped` 组 `(ncols, clen)` + `ncols` 对 `(nid, blen)`：从 `s1` 切出 `clen` 字节 zlib 解压后，再按 `blen` 切分给组内各节点 `nid`。

结构流（`s0`）解码规则：

- 首字节 `root_idx` 为 `schema.roots_sorted` 的 0-based 下标。
- 可选属性/子节点存在性位图：MSB 优先（每字节从 bit 7 到 bit 0）。
- 重复次数与选择索引采用**高前缀 varint**：
  - `< 0x80`：1 字节值
  - `0x80..0xBF`：2 字节（`(b & 0x3F) << 8 | b2`）
  - `0xC0..0xDF`：3 字节（`(b & 0x1F) << 16 | b2 << 8 | b3`）
  - `0xE0..0xEF`：4 字节（`(b & 0x0F) << 24 | ...`）
  - `>= 0xF0`：5 字节（后 4 字节为大端 `u32`）
- `Choice` 索引为 **1-based**（`children[choice_idx - 1]`）。
- 列数据类型（`dtype`）：`0=bool(1B)`、`1=i32 LE(4B)`、`2=f32 LE(4B)`、`3=f64 LE(8B)`、`4=NUL 结尾 UTF-8 字符串`。

---

## 5. 二进制资源簇：`!IFC` 图像簇与 `!EFC` 字体簇

### 5.1 `!IFC` 图像簇（Image File Cluster）

`!IFC` 采用**文件尾索引**结构，将多张位图按分块（chunk）打包为 1-based 索引表：

- 文件头（`0x00..0x10`）：`!IFC` 魔数（4B），偏移 `0x08` 为压缩类型 `comp`（`2` 表示各图单独 zlib 压缩）。
- 文件尾（最后 6 字节）：`last_cnt: u16 LE`（最后一个 chunk 的图像数）+ `tbl_off: u32 LE`（chunk 表偏移）。
- chunk 表（`tbl_off` 处）：`num_chunks: u32 LE` + `flag: u8` + `num_chunks` 条 6 字节记录（其中 `+2..+6` 为 `c_off: u32 LE`）。
- 每个 chunk（`c_off` 处）：`base_off: u32 LE` + 连续 10 字节图像记录（`(rel: u32, clen: u16, w: u16, h: u16)`）。非末 chunk 的条数由 `(next_base_off - (c_off + 4)) / 10` 计算，末 chunk 条数取 `last_cnt`。
- 图像像素格式为 **Windows DIB 自底向上行序、4 字节对齐**：
  - 1-bpp / 8-bpp 灰度：`((w * bpp + 31) / 32) * 4`
  - 24-bpp BGR：`((w * 24 + 31) / 32) * 4`（需交换为 RGB）
  - 32-bpp BGRA：`w * 4`（含有效透明通道时拆分为 RGB + `/SMask` Alpha）

### 5.2 `!EFC` 内嵌字体簇（Embedded Font Cluster）

- 文件头（`0x00..0x0E`）：`!EFC` 魔数（4B），偏移 `0x0A..0x0E` 为 `idx_off: u32 LE`。
- 索引表（`idx_off` 处）：`num_fonts: u32 LE` + `num_fonts` 条 12 字节记录：
  - `cmap_off: u32 LE`（Unicode→GID 映射表偏移）
  - `font_off: u32 LE`（原始 TTF 子集流偏移）
  - `font_size: u32 LE`（TTF 流字节长度）
- 映射表（`cmap_off` 处）：`cnt: u32 LE` + `flags: u8` + `num_glyphs: u8` + `cnt` 对 `(unicode: u32 LE, gid: u32 LE)`。
- 转换 PDF 时可直接嵌入该 TTF 子集并利用 `unicode_to_gid` 构造 `/CIDToGIDMap` 与 `/ToUnicode` CMap。

---

## 6. `<LocalSecurity>` 口令保护解密全链路

```mermaid
flowchart TD
    A["读取 .cebx 文件"] --> B["解析容器 (@XDA / ZIP)<br/>仅解压未加密元数据块"]
    B --> C["加载 .bsg Schema<br/>解析 /__main.xml 与 DocID"]
    C --> D{"检查 Security.xml"}
    D -- "DRMSecurity" --> X["拒绝转换 (商业 DRM)<br/>inspect 仍返回基础信息"]
    D -- "无安全段" --> G["直接进入版式解析"]
    D -- "LocalSecurity" --> E["校验口令 (先 Admin 后 User)<br/>空用户口令自动尝试解锁"]
    E -- "失败" --> X2["返回口令缺失/错误提示"]
    E -- "成功" --> F["AES-128-CTR 解包 ECK 得 R<br/>计算 H_ctx 与主密钥 CK"]
    F --> P1["Pass 1: 解密 DocRoot (Document.xml)<br/>解析 Pages 构建页码映射"]
    P1 --> P2["Pass 2: 逆序过滤器解密全部剩余块<br/>(分段条目派生 SegmentKey)"]
    P2 --> G
    G --> H["重建标准 PDF 1.5<br/>并复用下游 DOCX / Markdown 管线"]
```

### 6.1 `Security.xml` 核心结构

```xml
<Security ID="1">
  <DigestMethod>SHA-256</DigestMethod>      <!-- MD5 / SHA-1 / SHA-256 -->
  <EncryptMethod>AES-128-CTR</EncryptMethod>  <!-- AES-128-CTR / AES-128-CBC -->
  <EncryptMode>1</EncryptMode>
  <SegmentDescription>                        <!-- 可选：分段加密 -->
    <SegmentMethod>Standard</SegmentMethod>
    <SegmentTable>
      <Segment SegID="1" PageRange="1-2" EncryptMethod="AES-128-CBC">
        <Component>Doc_1/PublicRes.xml</Component>
      </Segment>
    </SegmentTable>
  </SegmentDescription>
  <LocalSecurity>
    <PwdMethod>Standard</PwdMethod>
    <AdminPassword>Base64(...)</AdminPassword>
    <UserPassword>Base64(...)</UserPassword>
    <RightsObject ...>...</RightsObject>
    <CKEncryptMethod>Standard</CKEncryptMethod>
    <ECK>Base64(ECK_admin)|Base64(ECK_user)</ECK>
  </LocalSecurity>
</Security>
```

### 6.2 口令派生与校验公式

1. **`doc_id`（16 字节）**：解析 `<DocBody><DocInfo><DocID>`（回退 `<DocBody><DocID>`）的 32 位十六进制字符串。
2. **UTF-16LE 编码**：将口令编码为无 BOM、无 NUL 结尾的 UTF-16LE 字节串 `pwd_u16`。
3. **64 字节循环填充（`pad_password_64`）**：
   - 若 `len(pwd_u16) >= 64`，截取前 64 字节；
   - 否则先拷贝 `pwd_u16`，剩余位置循环填入 `doc_id[(i - copy_len) % 16]` 直至 64 字节。
4. **口令密钥**：`pwd_key = MD5(padded_64_bytes)`（16 字节）。
5. **权限对象规范化（`RO`）**：按 `XEKrnl.dll` `101112C0` 规则递归序列化 `<RightsObject>` 后转 UTF-16LE（无 BOM、无 NUL）：
   - 写入 `"<"` + `tag_name`；
   - 属性按**属性名辞典序升序**排列，依次拼接 `attr_name + "=\"" + attr_val + "\""`（**标签名与属性之间、属性与属性之间绝对不能有空格**！）；
   - 写入 `">"`；若元素含非空文本则写入文本，否则递归序列化子节点；
   - 写入 `"</"` + `tag_name + ">"`。
   - 示例：`<RightsObject z="2" a="1"><Perm Type="Print">1</Perm></RightsObject>` 规范化后为：
     `<RightsObjecta="1"z="2"><PermType="Print">1</Perm></RightsObject>`
6. **口令校验（先 Admin 后 User）**：
   - `<AdminPassword>`（所有版本一致）：`Base64(SHA-256(admin_pwd_key)) == AdminPassword`
   - `<UserPassword>`：见下表版本差异。未传口令时自动尝试 `""`，允许空用户口令文档免密打开。

### 6.3 `<ECK>` 解包、主密钥 `CK` 与版本差异矩阵

将 `<ECK>` 按 `'|'` 拆分为 `ECK_admin | ECK_user`（Admin 取左半、User 取右半；若无 `'|'` 则取整串），Base64 解码后用 `AES-128-CTR(key = pwd_key, iv = [0; 16])` 解密得到随机秘密 `R`，再计算 `CK = MD5(H_ctx || R)`（16 字节）：

| 特性 | CEBX v1.0（`0x0100`） | CEBX v1.1（`0x0101`） | CEBX v1.2+（`>= 0x0102`） |
| --- | --- | --- | --- |
| `<UserPassword>` 校验 | `Base64(SHA-256(user_pwd_key))` | `Base64(SHA-256(user_pwd_key \|\| RO))` | `Base64(SHA-256(user_pwd_key \|\| RO))` |
| `H_ctx` 计算 | `MD5(RO)` | `MD5(admin_str_utf8 \|\| user_str_utf8 \|\| RO)` | `MD5(admin_str_utf8 \|\| user_str_utf8 \|\| RO)` |
| 加密流 IV 前缀 | 无（固定全零 IV） | 无（固定全零 IV） | **前 16 字节为流 IV**，密文从 `data[16..]` 开始 |

> **混合编码注意**：v1.1+ 的 `H_ctx` 中，`admin_str_utf8` 和 `user_str_utf8` 是 `<AdminPassword>`/`<UserPassword>` 标签文本本身的 ASCII/UTF-8 字节，而 `RO` 是规范化后的 **UTF-16LE** 字节。

### 6.4 分段密钥（`SegmentMethod = "Standard"`）

若 `<SegmentDescription>` 的某条 `<Segment>` 命中当前条目（`<Component>` 精确/目录前缀匹配，或条目所属 1-based 页码落在 `PageRange` 内）：

```text
seg_key = Digest(Base64(CK) || decimal_ascii(SegID))[0..16]
```

- `Digest` 由 `<DigestMethod>` 指定（`MD5` 16B / `SHA-1` 20B 截断 / `SHA-256` 32B 截断）。
- 若 `<Segment>` 自带 `EncryptMethod` 属性则覆盖文档级加密算法（如文档默认 `AES-128-CTR`，某段指定 `AES-128-CBC`）。
- 为准确获取分段页码，加载器采用**两阶段解密**：Pass 1 先解密 `DocRoot`（`Document.xml`）并解析 `<Pages>` 构造路径→页码映射；Pass 2 再解密其余全部资源与页面。

---

## 7. 版式对象与 PDF 1.5 重建要点

- **逻辑文档树**：`/__main.xml` → `<DocRoot>`（`Document.xml`）→ `<CommonData>`（`DefaultUnit`、`PageArea/PhysicalBox`、`PublicRes`、`Template`）+ `<Pages>`（`PageSet`/`Page`）+ `<Outlines>`。
- **单位与坐标系**：默认单位 `0.1mm`（`72 / 254 pt`），同时兼容 `mm`/`0.01mm`/`cm`/`pt`/`inch`；CEBX 原点在左上角、Y 轴向下，写入 PDF 时翻转为 `y_pdf = page_h_pt - y_cebx * scale`，并通过 `self * parent` 组合嵌套 `CTM`。
- **颜色与绘制参数**：支持 `[R/AR/G/AG/C/AC ...]`（十六进制 `#XX`/`#XXXX` 或十进制/浮点），透明度统一注册 `/ExtGState`；支持 `Layer`、`PageBlock`、`CompositeGraphicUnit` 与 `DrawParam` 继承。
- **矢量路径（`AbbreviatedData`）**：支持 `S`/`M`/`L`/`B`/`Q`/`A`/`C` 缩写命令，其中二次贝塞尔曲线（`Q`）升阶为三次贝塞尔（`c`），椭圆弧（`A`）拆分为多段三次贝塞尔；支持 `Clips` 裁剪路径（`W n` / `W* n`）。
- **字体与图像**：支持 `!EFC` 内嵌子集 TTF、独立字体文件与常见中文系统字体名规范化；支持 `!IFC` DIB（1/8/24/32-bpp）、JPEG（`DCTDecode`）、PNG 与 BMP 图像嵌入。
- **书签与下游复用**：`<Outlines>` 树（`XYZ` / `FitH` / `FitV` / `FitR` / `Fit`）复用现有 `toc.rs` 输出为标准 PDF `/Outlines`；生成的 PDF 1.5 字节流直接复用既有 `layout.rs` + `docx.rs` 导出可编辑 DOCX 与 Markdown，实现零重复开发。

---

## 8. 关键工程踩坑、验证清单与源码索引

### 8.1 踩坑总结

1. **`C.BS` 块头不能写死 7 字节**：未加密块看似固定为 `flag(1) + blen(4) + comp(1) + 0xFF`，但加密块拥有多字节过滤器链（如 `[0x02, 0x80, 0xFF]`），必须动态扫描到 `0xFF`（最多 8 字节）才能正确定位 `payload`。
2. **过滤器链读取必须逆序**：忽略逆序会导致拿压缩密文直接做 zlib 解压报错。
3. **`<RightsObject>` 规范化严禁插空格**：如果按普通 XML 格式化器在标签名和属性之间插入空格，v1.1+ 的 `<UserPassword>` 校验与 `H_ctx` 会全部失配。
4. **v1.2+ 才带 16 字节 IV 前缀**：若对 v1.0/v1.1 误切前 16 字节会直接损坏数据；若对 v1.2+ 未切前 16 字节则首块全部乱码。
5. **分段解密需要两阶段**：在 `Document.xml` 未解密前无法得知 `<Page ID="..." BaseLoc="..."/>` 映射，因此必须在 Pass 1 先解 `DocRoot`，再在 Pass 2 结合 `page_map` 与目录名回退（`/page_<N>/`）推导页码。
6. **`inspect_cebx` 对加密文档要优雅降级**：若 `DocRoot` 加密且未提供口令，检查接口不应 panic 或报错退出，而应基于明文 `/__main.xml` + `Security.xml` 返回元数据、`encrypt_filter` 和 `page_count: 0`（GUI 侧据此显示「页数待解锁」与「填口令」快捷操作）；空用户口令文档则自动解锁并展示完整页数。

### 8.2 验证命令与清单

```bash
# 1. 查看 CEBX 结构、版本、保护状态、目录书签与字体
ceb2pdf-cli --info sample.cebx

# 2. 全量转换并逐流校验所有 FlateDecode / DCTDecode 流
ceb2pdf-cli --verify -f all sample.cebx -o ./out_dir

# 3. 使用口令转换 <LocalSecurity> 保护的 CEBX
ceb2pdf-cli -p "your_password" encrypted.cebx -o output.pdf

# 4. 运行全部单元测试与集成测试（含 SHA-1/Base64/AES-CTR 向量与合成加密 CEBX 端到端测试）
cargo test --workspace
```

### 8.3 源码模块索引

| 文件 | 对应章节 | 核心职责 |
| --- | --- | --- |
| [`crates/ceb2pdf-core/src/cebx/xda.rs`](../crates/ceb2pdf-core/src/cebx/xda.rs) | §3 | `@XDA`（`C.En` / `C.BS` 多级过滤器链）与 `ZIP` 解析、延迟解密与路径规范化 |
| [`crates/ceb2pdf-core/src/cebx/xml.rs`](../crates/ceb2pdf-core/src/cebx/xml.rs) | §4 | 明文 UTF-8 XML 解析、`@CEBX` `.bsg` Schema 解析与 `??SXC` 列式二进制 XML 解码 |
| [`crates/ceb2pdf-core/src/cebx/clusters.rs`](../crates/ceb2pdf-core/src/cebx/clusters.rs) | §5 | `!IFC` 图像簇 DIB 解码、`!EFC` 字体簇解析、JPEG/PNG 辅助函数 |
| [`crates/ceb2pdf-core/src/pdf_crypto.rs`](../crates/ceb2pdf-core/src/pdf_crypto.rs) | §6 | 纯 Rust 零依赖 `md5` / `sha1` / `sha256` / `base64_encode` / `base64_decode` / `aes_128_ctr_crypt` / `aes_cbc_*` |
| [`crates/ceb2pdf-core/src/cebx/crypto.rs`](../crates/ceb2pdf-core/src/cebx/crypto.rs) | §6 | `<LocalSecurity>` 口令填充与校验、`<RightsObject>` 规范化、`<ECK>` 解包、分段密钥与流解密 |
| [`crates/ceb2pdf-core/src/cebx/pdf_writer.rs`](../crates/ceb2pdf-core/src/cebx/pdf_writer.rs) | §7 | 坐标系/颜色/矢量路径/图像/内嵌字体/书签重建为标准 PDF 1.5 |
| [`crates/ceb2pdf-core/src/cebx/mod.rs`](../crates/ceb2pdf-core/src/cebx/mod.rs) | §1, §6–8 | 两阶段加载、`inspect_cebx` 优雅降级、DRM 拒绝、合成加密 CEBX 端到端测试 |
