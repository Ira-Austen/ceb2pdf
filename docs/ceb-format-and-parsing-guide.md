# CEB 文件逆向分析与解析实战指南

本文总结了 `ceb2pdf` 项目在逆向分析、解析、解密、扩展段提取及转换方正 CEB（`.ceb`）文件过程中的核心结构、关键算法、工程踩坑与验证方法，便于后续维护、复现或在其他语言/平台中重新实现。

> **注**：文中所有二进制偏移、函数地址、加密流程与边界规则均已在 [`crates/ceb2pdf-core/src/`](../crates/ceb2pdf-core/src/) 的 Rust 实现及 10+ 份真实跨领域公开样本中验证通过。
>
> **配套文档**：关于 `.cebx` 原生 XML 版式容器、`??SXC` 二进制 XML、`!IFC`/`!EFC` 资源簇与 `<LocalSecurity>` 口令解密，请参阅 [CEBX 文件逆向分析与解析实战指南](cebx-format-and-parsing-guide.md)。

---

## 1. 文档定位与安全/合规边界

**CEB（Chinese E-Book）的本质**不是一种全新的页面描述语言，而是**方正基于 PDF 的双层加密容器 + 扩展业务段**：

- **外层**：`Founder CEB` 容器头 + 17 字节段表，封装正文（Section 1）、外层密钥（Section 3）、内容密钥与算法 ID（Section 4/5）、元数据（Section 7/16）、目录书签（Section 8）、电子签章等插件数据（Section 255）。
- **内层**：解混淆后的 Section 1 是一个标准结构的 `%PDF-` 文档，但其内部 `stream` 对象（页面内容流、字体流、图片流等）被 Crypto++ 风格对称流密码按 256 字节分块二次加密，并通过 `/Encrypt`（通常为 `/Filter /EBX_FOUNDER`）标记。

### 支持与拒绝边界

| 保护特征 | 判定位置 | 处理策略 |
| --- | --- | --- |
| 含 Section 4 + Section 5 的公开 CEB（`/Filter /EBX_FOUNDER`） | `CebFile::has_drm_rights()` | 直接解密转换 |
| 内嵌 PDF `/Filter /SECURITY_CEB`（方正口令保护） | `pdf::transform_pdf()` | **提供正确口令时支持**（见 §4.3） |
| 内嵌 PDF `/Filter /Standard`（ISO 32000 标准口令保护，R=2..6） | `pdf::transform_pdf()` | **提供正确口令（或空口令）时支持**（见 §4.3） |
| 含 Section 10（`Apabi Rights`）且缺失 Section 4 或 Section 5 | `CebFile::has_drm_rights()`（对应 `CEBFileEngine.dll` `sub_100028B0`） | **直接拒绝**（商业在线/设备授权 DRM） |
| 所谓“证书保护”（`.pfx`/`.p12`/X.509 `/Adobe.PubSec`） | 逆向 `CEBFileEngine.dll` / `CEBWrapper.dll` / `DFEParserKernel.dll` | Apabi Reader 4.0 **未实现**标准 PDF 公钥证书加密处理器（详见 §4.3） |

---

## 2. 逆向分析思路（以 Apabi Reader 4.0 + IDA Pro 为例）

### 2.1 核心 DLL 模块与关键函数

分析 Apabi Reader 4.0 安装目录时，与 CEB 容器、加密、书签和 PDF 解析最相关的 3 个核心模块如下：

| 模块 | 职责 | 关键函数地址 / 符号 |
| --- | --- | --- |
| `CEBFileEngine.dll` | 容器头部与段表解析、DRM 判定、Section 8 目录读取 | `sub_100028B0`（`CCEBFileEngine::IsDRM`）<br>`sub_10008780` / `sub_10008BB0` / `sub_10008C10`（Section 8 v1/v2/v3 解析） |
| `CEBWrapper.dll` | Section 1 外层解混淆、Section 4/5 密钥解包、对称密码实现 | `sub_10003920` / `sub_10001480` / `sub_100013B0`（Section 1 变体 RC4）<br>`sub_10002F90` / `sub_1012D800` / `sub_10123310`（Section 4/5 与 512-bit 公开 RSA 解包）<br>`sub_10123920`（OFB）/ `sub_10123870`（CFB）<br>`sub_1012B560` + `sub_1012B4D0`（CBC-CTS）<br>`sub_101266B0`（RC5-32/12/16） |
| `DFEParserKernel.dll` | 内嵌 `%PDF-` 定位、PDF 内容流分块解密 | `sub_1025D470`（在前 1024 字节内检索 `%PDF-`）<br>`sub_102338E0` / `sub_10233AD0`（256 字节独立分块解密 PDF 流） |

### 2.2 推荐逆向工作流

1. **先测绘容器，再盯密码学**：用十六进制查看器确认文件头 `Founder CEB`、段数量 `entry_count`、每个段的 `type / sub_id / offset / size`，把 Section 1/3/4/5/7/8/16/255 切片分离。
2. **先找“判定与入口”，避免盲看大库**：从 `IsDRM` 和 `%PDF-` 魔数定位引用入手，顺着调用链即可快速锁定外层流读取函数（`CEBWrapper.dll`）与内层流解密入口（`DFEParserKernel.dll`）。
3. **重点核对两个“非标准细节”**：
   - **分块边界**：外层 RC4 每 `64 KiB` 重置 S-box；内层 PDF 流每 `256 B` 重置 IV。如果忽略重置，前一块能解密出 `%PDF-1.5` 或合法 zlib 头，后面就会立刻乱码。
   - **算法微变体**：方正 RC4 的 PRGA 与标准 RC4 有 1 行关键差异（见 §4.1）；密钥在 KSA 前逐字节 OR `0xAA`。
4. **用真实流解压结果做端到端验收**：不要只看前 16 字节像不像 PDF，必须对**每一个** `/FlateDecode` 流完整做 zlib 解压、对**每一个** `/DCTDecode` 流校验 JPEG 头尾（`FF D8`），才能证明算法与分块边界 100% 正确。

---

## 3. CEB 容器二进制格式规范

### 3.1 文件头（22 字节）

| 偏移 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 11 | ASCII | 固定魔数 `Founder CEB` |
| `0x0B` | 5 | 版本字段 | **2.x / 3.x 两种写法**：<br>- 若 `raw[11..14] == [0, 0, 0]`：`raw[14]` 为主版本，`raw[15]` 为次版本（如 `[3, 0]` -> `3.00`）<br>- 否则：`raw[12..16]` 为 ASCII 版本串（如 `"2.50"`，解析时若 `maj >= 3` 按兼容逻辑归为 `2`） |
| `0x10` | 4 | `u32 LE` | 索引表总字节大小 `index_table_size` |
| `0x14` | 2 | `u16 LE` | 段索引项数量 `entry_count` |

### 3.2 段索引表（每项 17 字节，从 `0x16` 开始）

| 项内偏移 | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 1 | `u8` | `section_type`（段类型；`type == 0 && size == 0` 为空槽，跳过） |
| `0x01` | 8 | `[u8; 8]` | `sub_id`（主要在 `section_type == 255` 插件段中用于区分插件种类） |
| `0x09` | 4 | `u32 LE` | `offset`（相对文件头 `0x00` 的字节偏移） |
| `0x0D` | 4 | `u32 LE` | `size`（段字节长度，须校验 `offset + size <= file_len`） |

### 3.3 常见 Section Type 速查表

| Type | 名称 | 说明 |
| ---: | --- | --- |
| `1` | `DocumentBody (PDF)` | 外层解混淆后即为内嵌 PDF 主体 |
| `2` | `Thumbnail/Auxiliary` | 缩略图或辅助数据（常见 `size == 0`） |
| `3` | `OuterStreamKey` | Section 1 外层变体 RC4 的密钥（常见 16 字节） |
| `4` | `ContentCipherKey` | 内嵌 PDF 流密钥（明文，或经 512-bit 公开 RSA 包装的 64 字节块） |
| `5` | `ContentCipherAlg` | 4 字节 `i32 LE`，bit 31 表示是否 RSA 包装，低 31 位为算法 ID（1–9） |
| `7` | `Metadata` | 文档元数据（`>= 0x704` 字节） |
| `8` | `Catalog/TOC` | 目录书签（支持 v1 / v1+v2 / v2 / v3） |
| `9` | `Links` | 内部链接 |
| `10` | `DRMRights` | Apabi Rights DRM 授权段（若缺失 S4/S5 则拒绝） |
| `12` | `ExtendedSecurity` | 扩展安全段 |
| `14` | `MultimediaLinks` | 多媒体链接 |
| `15` | `Annotations` | 批注 |
| `16` | `DocInfoV3` | V3 文档信息（偏移 `68..70` `u16 LE` 为字符集代码） |
| `255` | `PluginData` | 插件扩展数据，电子签章位于 `sub_id = ac a0 15 84 09 00 00 00` |

### 3.4 元数据与字符集（Section 7 / Section 16）

- **字符集检测（Section 16 `DocInfoV3`）**：若存在 Section 16 且长度 `>= 70`，读取 `buf[68..70]`（`u16 LE`）：
  - `0`（默认）：GBK
  - `2`：Big5
  - `3`：UTF-16LE（以双字节 `0x0000` 结尾）
- **元数据（Section 7）**：长度 `>= 0x704` 字节时，包含 7 个各 256 字节的定长 C 字符串 + 1 个 `u32 LE` flag（位于偏移 `768..772`）：
  - `flag`：`768..772`（`u32 LE`）
  - 7 个字符串偏移：`0`, `256`, `512`, `772`, `1028`, `1284`, `1540`

---

## 4. 双层解密链路详解

```mermaid
flowchart TD
    A["读取 .ceb 文件"] --> B["解析 22B 文件头与 17B 段表"]
    B --> C{"含 Section 10<br/>且缺 S4/S5?"}
    C -- "是" --> X["拒绝: DRM 文档不支持"]
    C -- "否" --> D["取出 Section 1 / 3 / 4 / 5"]
    D --> E["Layer 1: key = S3 | 0xAA<br/>64 KiB 分块 + 方正 RC4 变体"]
    E --> F["在前 1024 B 内定位 %PDF-"]
    F --> G{"/Encrypt Filter<br/>种类判定"}
    G -- "SECURITY_CEB" --> G1["校验用户口令<br/>Base64(MD5(pwd)) 对比 /U,/O"]
    G -- "Standard (R=2..6)" --> G2["ISO 32000 认证<br/>RC4-40/128 或 AES-128/256"]
    G -- "EBX_FOUNDER / 无" --> H["解包 S4/S5 得到 alg_id + key"]
    G1 -- "通过" --> H
    G2 -- "通过" --> I2["逐对象解密流与字典字符串<br/>(并更新 /Length)"]
    H --> I["Layer 2: 逐个非 XRef stream<br/>按 256 B 分块对称解密 (IV = key[0..8])"]
    I2 --> J
    I --> J["可选: 校验所有 FlateDecode / DCTDecode 流"]
    J --> K["可选: 修复 EU-* 字体 / 规范化 CJK 字体名"]
    K --> L["可选: 合成 Section 255 电子签章 (/SMask)"]
    L --> M["可选: 注入 Section 8 /Outlines 目录书签"]
    M --> N["移除 /Encrypt, 重建 xref 与 trailer, 输出 PDF"]
```

### 4.1 Layer 1：Section 1 外层流解混淆（Section 3）

对应 `CEBWrapper.dll` `sub_10003920` / `sub_10001480` / `sub_100013B0`（实现见 [`crypto.rs::decode_section1`](../crates/ceb2pdf-core/src/crypto.rs)）：

1. **密钥预处理**：对 Section 3 的每个字节执行 `key[i] = section3[i] | 0xAA`。
2. **RC4 KSA**：用预处理后的 `key` 生成基础 S-box `base_s[0..256]`。
3. **分块重置**：将 Section 1 按 **`0x10000`（64 KiB）** 切分为独立块，每块开始时重置 `s = base_s`、`x = 0`、`y = 0`。
4. **方正 PRGA 变体**（注意与标准 RC4 的差异）：

```rust
x = x.wrapping_add(1);
let v10 = s[x as usize];
y = y.wrapping_add(v10);
s[x as usize] = s[y as usize];
let v9 = s[v10 as usize]; // <-- 关键差异：标准 RC4 这里是 let v9 = v10
s[y as usize] = v9;
let k = s[s[x as usize].wrapping_add(v9) as usize];
*dst = b ^ k;
```

### 4.2 Layer 2：密钥解包与 PDF 内容流解密（Section 4 + Section 5）

对应 `CEBWrapper.dll` `sub_10002F90` + `sub_1012D800` + `sub_10123310`（实现见 [`crypto.rs::unwrap_content_key`](../crates/ceb2pdf-core/src/crypto.rs)）：

1. **读取 Section 5**：按小端有符号整数 `raw_alg: i32` 解析：
   - **非负（`raw_alg >= 0`）**：`alg_id = raw_alg as u32`，Section 4 本身即为明文密钥（校验长度 `<= 32`）。
   - **负值（bit 31 为 1）**：`alg_id = (raw_alg as u32) & 0x7FFF_FFFF`，Section 4 需用公开 CEB 512-bit RSA 私钥参数 `(PUBLIC_CEB_RSA_N, PUBLIC_CEB_RSA_D)`（均以 **小端 64 字节** 表示，见 `crypto.rs`）解包：
     - 每 64 字节密文块执行 `m = c.modpow(d, n)`，结果按小端截/补齐为 **63 字节** 明文块并拼接；
     - 前 4 字节 `unwrapped[0..4]` 为 `key_len: u32 LE`（需满足 `0 < key_len < 32` 且 `4 + key_len <= unwrapped.len()`）；
     - 最终密钥为 `unwrapped[4..4 + key_len]`（要求 `key.len() >= 16`）。

2. **算法 ID 映射表**（IV 固定为 `key[0..8]`）：

| `alg_id` | 分组密码 | 模式 | 说明 |
| ---: | --- | --- | --- |
| `1` | 3DES-EDE3（24B，不足补 0） | OFB-64 | 最常见于 CEB 2.50 / 3.00 公开文件 |
| `2` | 3DES-EDE3 | CFB-64 | 见于部分 2.50 政务文件 |
| `3` | 3DES-EDE3 | CBC-CTS | Crypto++ 密文窃取模式 |
| `4` | IDEA（16B） | OFB-64 | — |
| `5` | IDEA | CFB-64 | — |
| `6` | IDEA | CBC-CTS | — |
| `7` | RC5-32/12/16（16B） | OFB-64 | `P=0xB7E15163`, `Q=0x9E3779B9` |
| `8` | RC5-32/12/16 | CFB-64 | — |
| `9` | RC5-32/12/16 | CBC-CTS | — |

3. **逐流 256 字节独立分块解密**（对应 `DFEParserKernel.dll` `sub_102338E0` / `sub_10233AD0`）：
   - 跳过 `/Type /XRef` 交叉引用流和空流。
   - 每个 `stream` 的原始字节按 **256 字节** 切块，每块独立用 `IV = key[0..8]` 解密。
   - **CBC-CTS 边界细节**：分块长度 `<= 8` 时直接原样返回；`rem > 8` 时最后两块为 `Cn-1`（8 字节）和 `Cn`（`tail_len = 1..=8` 字节），按 Crypto++ `CBC_CTS_Decryption` 规则恢复。
4. **PDF 重建策略**：
   - **经典 `xref` 表**：剔除 `/Encrypt` 间接对象与 trailer 中的 `/Encrypt` 键，解密所有 stream，可选执行字体规范化、`EU-*` 修复、签章叠加与 `/Outlines` 注入，重新计算所有对象偏移并写出干净的 `xref` + `trailer`。
   - **PDF 1.5+ 交叉引用流（fallback）**：就地解密各非 XRef 对象 stream 字节，并将 XRef 字典中的 `/Encrypt` 原地抹除（保持偏移不变）。

### 4.3 口令保护（`/SECURITY_CEB` 与 `/Standard`）与证书说明

通过继续反编译 `CEBWrapper.dll` 与 `DFEParserKernel.dll` 中与 `DPK_SetCheckSecurityCEBPwdCallbackFunc` 相关的实现，明确了方正口令与“证书保护”的真实机制：

1. **`/Filter /SECURITY_CEB`（方正口令保护 CEB）**：
   - 在 `DFEParserKernel.dll` `sub_1024B5E0` 中，`/SECURITY_CEB` 读取与标准 PDF 完全相同的 `/Encrypt` 字典键：`/Filter`、`/V`、`/R`、`/O`、`/U`、`/OE`、`/UE`、`/P`、`/ID`、`/Length`、`/CF`、`/StmF`、`/StrF`、`/EncryptMetadata`。
   - 在 `CEBWrapper.dll` `sub_1010F740`（注册给 `DPK_SetCheckSecurityCEBPwdCallbackFunc`）中，用户输入口令后只做了一次固定变换：
     - `sub_101230E0(..., 0x100)`：`0x100` 实例化 `CMD5Hash`（16 字节原始 MD5 摘要）；
     - `sub_10123560(..., 0, ...)`：`CBase64Encoder`（**不换行** Base64，如 `"123456"` -> `"4QrcOUm6Wau+VuBX8g+IPg=="`）。
   - `DFEParserKernel.dll` `sub_10245CD0` 将变换后的结果与 `/Encrypt` 字典中的 `/U`、`/O` 比对；验证通过后，底层流解密仍使用 CEB Section 4 / Section 5 的 `ContentCipher`（不走 RC4/AES）。
   - 实现见 [`pdf_crypto.rs::security_ceb_password_hash`](../crates/ceb2pdf-core/src/pdf_crypto.rs) 与 [`pdf.rs::verify_security_ceb_password`](../crates/ceb2pdf-core/src/pdf.rs)。

2. **`/Filter /Standard`（ISO 32000-1/2 标准 PDF 口令保护）**：
   - 纯 Rust 零依赖实现 RFC 1321 MD5、FIPS 180-4 SHA-256/384/512、RC4、FIPS-197 AES-128/256-CBC（含 PKCS#7 与 Algorithm 2.B）：
     - `V=1, R=2`（40-bit RC4）
     - `V=2, R=3`（40..128-bit RC4）
     - `V=4, R=4`（`/CF` 指定的 `V2` RC4 或 `AESV2` AES-128-CBC，支持 `/EncryptMetadata`）
     - `V=5, R=5/6`（`AESV3` AES-256-CBC，`/OE`/`/UE` 密钥解包）
   - 先自动尝试空口令（兼容仅设权限口令/无打开口令的 PDF），否则使用用户提供的 `-p / --password`（支持 UTF-8 与 `R<=4` 下的 GBK 候选，兼容打开口令与权限口令）。
   - 解密对象流时跳过 `/Type /XRef` 并在长度变化（AES 去 IV 与 PKCS#7 填充）时同步更新 `/Length`；非流字典/数组中的字符串同步解密为 `<HEX>`。

3. **关于证书保护（`.pfx` / `.p12` / X.509）与商业 DRM**：
   - 经对 Apabi Reader 4.0 的 `CEBFileEngine.dll`、`CEBWrapper.dll`、`DFEParserKernel.dll` 全局检索与反编译确认：**Apabi Reader 4.0 内核并不包含标准 PDF 公钥证书安全处理器（`/Adobe.PubSec` / `/PPKLite` / `.pfx` / `.p12`）**（`sub_100036B0` 实际构造的是网络 CEB 读取器 `CNetCEBFileOP`；DLL 中出现的 VeriSign/Thawte 字符串仅来自可执行文件自身的 Authenticode 签名）。
   - 商业方正 DRM 电子书使用的是 **Section 10（`Apabi Rights`）** 在线/设备绑定授权体系，不属于用户本地 `.pfx`/`.p12` 证书，因此本项目继续拒绝 Section 10 DRM。

---

## 5. 扩展段解析：电子签章与目录书签

### 5.1 电子签章（Section 255）

对应实现：[`crates/ceb2pdf-core/src/stamp.rs`](../crates/ceb2pdf-core/src/stamp.rs)。

- 已知 `sub_id`：`ac a0 15 84 09 00 00 00`（若出现其他 `PluginData`，也尝试按签章头部特征校验解析）。
- **分块帧布局**（多签章连续存放，每块头 `16` 字节 + `rec_len` 字节记录载荷）：

| 偏移（相对块头） | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 4 | `u32 LE` | 版本号（如 `2`） |
| `0x04` | 4 | `u32 LE` | `block_id`（如 `0xf200`、`0xf201`） |
| `0x08` | 4 | `u32 LE` | `stamp_count`（合法范围 `1..=64`） |
| `0x0C` | 4 | `u32 LE` | `rec_len`（紧随其后的记录载荷长度） |

- **单条签章记录布局**（偏移相对记录起始 `block + 0x10`，最小 `0x36` 字节）：

| 偏移（相对记录） | 长度 | 类型 | 说明 |
| --- | ---: | --- | --- |
| `0x06` | 4 | `u32 LE` | `page`（1-based 目标页码） |
| `0x12` | 32 | `4 × f64 LE` | 签章放置矩形 **`[left, right, top, bottom]`**（左上原点 PDF pt 坐标，注意顺序是先 `left/right` 再 `top/bottom`！） |
| `0x32` | 4 | `u32 LE` | `tlv_count`（合法范围 `1..=128`） |
| `0x36` | … | TLV 序列 | 每项：`tag: u8` + `len: u32 LE` + `val: [u8; len]` |

- **已知 TLV Tag**：
  - `0x02`：BMP 印章图像二进制载荷
  - `0x03`：签章主 UUID 字符串
  - `0x09`：签章人姓名（GBK 编码）
- **图像与透明处理**：
  - 实现纯 Rust 无压缩 BMP 解码器，支持 `1 / 4 / 8 / 24 / 32-bpp` 及正负高度（bottom-up / top-down）。
  - 电子签章通常以白底表示透明，因此将 `R >= 248 && G >= 248 && B >= 248` 的像素置 `Alpha = 0`。
- **合成方式**：
  - **PDF**：拆分为 `DeviceRGB` 图像流与 `DeviceGray` `/SMask` 软蒙版流，坐标由左上原点转换为 PDF 左下原点：`y = page_h - bottom`、`w = right - left`、`h = bottom - top`，以 `q w 0 0 h x y cm /CebSealN Do Q` 叠加到目标页 `/Contents` 末尾。
  - **DOCX**：编码为 RGBA PNG，通过 `<wp:anchor>`（浮于文字上方，相对页面左上角 EMU 偏移）精确定位。

### 5.2 目录书签（Section 8）

对应 `CEBFileEngine.dll` `sub_10008780` / `sub_10008BB0` / `sub_10008C10`（实现见 [`crates/ceb2pdf-core/src/toc.rs`](../crates/ceb2pdf-core/src/toc.rs)）。

头部固定 6 字节：`version: u16 LE` + `count: u32 LE`。

| 版本 | 单条长度 | 关键字段偏移（相对单条记录起始） |
| --- | ---: | --- |
| `v1` | `81 B` | `level: u16 [0..2]`、`title: [2..66]`（64B C 串）、`flags: u16 [66..68]`、`link_type: u8 [68]`、`page: u32 [69..73]` |
| `v1 + v2` 复合 | — | 若 `v1` 结尾（`6 + count * 81`）后紧跟 `ver2 == 2` 的块头，则优先解析后面的 `v2` 记录 |
| `v2` | `273 B` | `level: u16 [0..2]`、`title: [2..258]`（256B C 串）、`flags: u16 [258..260]`、`link_type: u8 [260]`、`page: u32 [261..265]` |
| `v3` | `298 B` | 同 `v2`，额外在 `[265]` 增加 `fit_mode: u8`（`1=XYZ`, `3=FitH`, `4=FitV`, `5=FitR`, 其余 `Fit`），`[266..298]` 为 `4 × f64 LE` 坐标参数 |

构建 PDF `/Outlines` 时：
- 按 `level` 用栈把扁平列表还原为层级树。
- 书签标题统一编码为带 BOM 的 UTF-16BE 十六进制字符串 `<FEFF...>`，避免跨平台中文书签乱码。
- 垂直坐标同样做 `page_h - y` 翻转后挂接进 `/Catalog` 的 `/Outlines` 键。

---

## 6. 字体、编码与真实样本踩坑总结

在验证 10 份来自政务、教育、卫生、统计、农业、法律、海洋、环保、国土、疾控等领域的真实 CEB 2.50 / 3.00 样本后，总结出以下最容易踩的 6 个坑及通用解决方案：

### 坑 1：GBK 十六进制转义的字体名
- **现象**：部分 CEB 内嵌 PDF 的 `/BaseFont` / `/FontName` 使用 GBK `#XX` 转义（如 `/#cb#ce#cc#e5`、/`#b7#c2#cb#ce_GB2312`），在 Linux / macOS PDF 阅读器中无法匹配系统字体。
- **方案**（[`fonts.rs`](../crates/ceb2pdf-core/src/fonts.rs)）：解码 `#XX` -> GBK 转 UTF-8（保留 `ABCDEF+` 子集前缀和 `,Bold` 样式后缀）-> 映射为标准 PostScript 名称（`SimSun`、`FangSong`、`KaiTi`、`SimHei`、`FZXiaoBiaoSong-B05S` 等）。

### 坑 2：无嵌入方正 `EU-*` 私有西文字体导致数字变中文乱码（“圆园员缘”）
- **现象**：统计报表等 CEB 3.0 文件中的 `EU-BZ` 等 Type0 字体没有嵌入 `FontFile`，且把 ASCII 数字/字母编码在 `0xD4 0xA0..0xFE` 区间（例如把 `2015` 编成 `0xD4B2 0xD4B0 0xD4B1 0xD4B5`，按 GBK 解出“圆园员缘”）。
- **方案**（[`pdf.rs::rewrite_founder_eu_fonts`](../crates/ceb2pdf-core/src/pdf.rs)）：
  - 检测无嵌入 `FontFile*` 且 `/BaseFont` 以 `EU-` 开头的 Type0 字体。
  - 在对应页面的内容流中，仅对该字体生效区间内的字符串做转换：`0xD4 0xA0..0xFE -> lo - 0x80`、`0xD2 0xA1 -> ' '`、`0xDB 0xB1 -> '.'`。
  - 将字体对象重写为标准 Type1 `/Times-Roman`（`EU-H*` 映射为 `/Helvetica`）+ `/WinAnsiEncoding`，同时修复 PDF 和 DOCX。

### 坑 3：`/ToUnicode` CMap 流使用裸 `\r`（CR）换行
- **现象**：某些 CEB 2.50 文档的 `/ToUnicode` CMap 流只用 `\r` 分隔行，用 Rust 标准 `.lines()` 解析会导致多行 `beginbfrange` 被合并成一行，只解析出第一条映射。
- **方案**（[`layout.rs::parse_tounicode_cmap`](../crates/ceb2pdf-core/src/layout.rs)）：统一使用 `.split(|c| c == '\r' || c == '\n')`，并完整支持 `beginbfchar`、`beginbfrange` 连续区间与 `[...]` 数组形式。修复后教育/卫生/法律等样本的正文召回率从 `93%–95%` 提升到 `98.9%–99.7%`。

### 坑 4：私有子集字体与 GDI 临时字体名泄漏到 Word/WPS
- **现象**：直接把 `TT3F6o00+ZBSAjh-12`、`KTJ+ZIFD5W-1`、`仿宋_GB2312+ZBQDNp-1`、`FzBookMaker0DlFont00+ZGVBFA-1` 写入 `<w:rFonts>` 会让 Word/WPS 字体栏显示系统不存在的乱码字体名。
- **方案**（[`layout.rs::map_to_word_font_name`](../crates/ceb2pdf-core/src/layout.rs)）：剥离 `ABCDEF+` 与 `+suffix`、剥离 `,Bold` 等样式后缀，映射常见别名；`EU-*` 和 `TT<hex>*` 回退为 `Times New Roman`，`FzBookMaker*` / `BookMaker*` / `CIDFont*` / 空串回退为 `宋体`。

### 坑 5：扫描型 CEB 的 1-bpp / 4-bpp `/DeviceGray` 位图与反色 `/Decode`
- **现象**：翻印/扫描类 CEB 内嵌的是 1-bpp 或 4-bpp `/FlateDecode` 黑白扫描图，有时带 `/Decode [1 0]` 反色；若只支持 JPEG 或 8-bpp RGB/Gray，导出 DOCX 时扫描页会全部丢失。
- **方案**（[`layout.rs::decode_flate_image_to_png`](../crates/ceb2pdf-core/src/layout.rs)）：补齐 `DeviceRGB (8-bpp)` 与 `DeviceGray (1/4/8-bpp)` 解码，检测 `/Decode [a b]` 且 `a > b` 时翻转灰度值，编码为标准 PNG 嵌入 DOCX。

### 坑 6：全中文“矢量转曲” CEB 3.0 与评测盲区
- **现象**：大量公开 CEB 3.0 规划/标准文件在导出时把**全部中文字转换成了矢量贝塞尔轮廓路径**（首页甚至没有 `/Font` 对象，每页 200–1400 条 `m/c/l/f` 路径），只留下少量英文/数字为文本对象。
- **评测盲区教训**：早期用 `DOCX 提取字符数 / PyMuPDF 提取字符数` 计算召回率时，因为 PyMuPDF 对转曲中文同样提取出 `0` 个汉字，导致 `947 / 947` 算出了极具误导性的 `99.2%`！
- **正确做法**：
  - 评测脚本必须同时统计 **CJK 汉字数**（`pdf_cjk` / `docx_cjk`）、文档类型分类（`text` / `vector_outline` / `scanned`）及字体泄漏检查（`subset_fonts`）。
  - 引擎侧通过 `compute_layout_diagnostics` 自动识别 `ScannedImages` / `VectorOutlines` / `MostlyEmpty`，在 CLI 输出 `WARN:`，在 GUI 任务卡片、详情页与底部汇总栏明确提示用户“无文本层，建议优先转 PDF，转 Word 需借助 OCR”。

---

## 7. 通用 PDF → 可编辑 DOCX 布局重建经验

核心原则：**杜绝针对某类公文关键词（如特定字样/条号/红头字）的特化规则**，全部依赖纯几何坐标与文档级统计特征：

1. **路径过滤（防字形笔划污染表格）**：
   - 在 `interpret_content_stream` 中追踪每条路径的 `path_has_curve`（`c`/`v`/`y`）、`path_has_diagonal`、`path_subpaths`、`path_vertices` 与 `path_bbox`。
   - 仅保留**纯直线描边**及**单子路径细长填充矩形**（`re f` 或 `m` + `<= 4 l` + `h` + `f`）作为表格框线。转曲文档的伪列跨列（`gridSpan`）因此从 `119 -> 10`（`05_env_livestock`）、`114 -> 0`（`09_marine_plan`）。
2. **`TJ` 大负字距拆列**：
   - `TJ` 数组中遇到 `kern <= -2000`（>= 2 em 水平跳移）时立即切分为独立定位的 `RawSpan`，避免多列表格数值被错误合并成单个带 `<w:tab/>` 的单元格。
3. **2D 网格表重建**：
   - 对水平/垂直线段做连通分量聚类，恢复 `col_widths_pt`、水平跨列（`gridSpan`）、垂直合并（`vMerge`）与四边独立边框（`<w:tcBorders>`）。
   - 收敛表格左右内边距为 `56 twips`，并按缩放后实际列宽传入 `right_tab_override_pt`（`(cell_w / 20.0 - 6.0).max(10.0)`），防止单元格内制表位越界裁剪。
   - **先提取表格，再统计正文基准字号/字体/页边距**，避免密集小字号表格拉偏文档 `styles.xml`。
4. **阅读序与版式细节**：
   - **XY-Cut 多栏分割**：无横跨垂直空白带的左右多栏按“先左栏后右栏”输出。
   - **动态字宽缩放 `<w:w>`**：根据全宽正文行的实测宽度与名义字宽比值推断 `95..=100%` 缩放，减少因字体度量差异引起的意外换行。
   - **动态标题 / 悬挂缩进 / 奇偶页脚 / 横竖混排 / 底部框线**：全部基于相对字号、几何对齐、页眉页脚区域坐标聚类、相邻页尺寸变化自动推导（`<w:evenAndOddHeaders/>`、`<w:sectPr w:orient="landscape"/>`、`<w:tblpPr w:vertAnchor="margin" w:tblpYSpec="bottom"/>`）。

---

## 8. 调试、验证清单与源码索引

### 8.1 常用验证命令

```bash
# 1. 查看 CEB 容器段表、加密算法、电子签章、目录书签与字体
ceb2pdf-cli --info sample.ceb

# 2. 全量转换并逐流校验所有 FlateDecode / DCTDecode 流
ceb2pdf-cli --verify -f all sample.ceb -o ./out_dir

# 3. 运行单元测试与集成测试（覆盖 RC5、CBC-CTS、ToUnicode、EU-*、1-bpp 扫描、转曲预警等）
cargo test --workspace
```

### 8.2 验收检查清单

- **容器与解密**：`--verify` 返回码为 `0`，所有 `FlateDecode`（zlib 解压无误）与 `DCTDecode`（JPEG 头有效）计数与 PDF 内流总数一致。
- **PDF 视觉与结构**：用 PyMuPDF 或阅读器打开无报错、页面尺寸/横竖方向正确、红章位置与透明底正常、书签树可跳转、无 `圆园员缘` 类 `EU-*` 乱码。
- **DOCX 结构与内容**：ZIP 内全部 XML/rels 良构；文本型文档 CJK 召回率 `>= 97%`；无 `+` 私有子集字体名泄漏到 `<w:rFonts>`；表格无伪列与右截断；转曲/扫描/空文本层文档能触发 `WARN:` 与 GUI 提示。

### 8.3 源码模块索引

| 文件 | 对应章节 | 核心职责 |
| --- | --- | --- |
| [`crates/ceb2pdf-core/src/ceb.rs`](../crates/ceb2pdf-core/src/ceb.rs) | §1, §3 | 文件头、17B 段表、DRM 判定、Section 7/16 元数据与字符集 |
| [`crates/ceb2pdf-core/src/crypto.rs`](../crates/ceb2pdf-core/src/crypto.rs) | §4.1–4.2 | Section 1 变体 RC4、Section 4/5 RSA 解包、3DES/IDEA/RC5 × OFB/CFB/CBC-CTS |
| [`crates/ceb2pdf-core/src/pdf_crypto.rs`](../crates/ceb2pdf-core/src/pdf_crypto.rs) | §4.3 | 纯 Rust 零依赖 MD5/SHA-2/Base64/RC4/AES、`SECURITY_CEB` 口令哈希与 ISO 32000 `R=2..6` |
| [`crates/ceb2pdf-core/src/stamp.rs`](../crates/ceb2pdf-core/src/stamp.rs) | §5.1 | Section 255 TLV 解析、BMP 解码、白底透明化与 PNG 编码 |
| [`crates/ceb2pdf-core/src/toc.rs`](../crates/ceb2pdf-core/src/toc.rs) | §5.2 | Section 8 v1/v1+v2/v2/v3 目录解析与 PDF `/Outlines` 序列化 |
| [`crates/ceb2pdf-core/src/fonts.rs`](../crates/ceb2pdf-core/src/fonts.rs) | §6.1 | PDF 字体名 `#XX` 解码与 GBK -> 标准 PostScript 名映射 |
| [`crates/ceb2pdf-core/src/pdf.rs`](../crates/ceb2pdf-core/src/pdf.rs) | §4.2, §5, §6.2 | PDF 对象解析、流解密校验、`EU-*` 修复、签章/书签注入与 `xref` 重建 |
| [`crates/ceb2pdf-core/src/layout.rs`](../crates/ceb2pdf-core/src/layout.rs) | §6.3–6.6, §7 | 内容流解释、CMap 解码、扫描图 PNG 解码、路径过滤、`TJ` 拆列、表格/多栏重建与内容诊断 |
| [`crates/ceb2pdf-core/src/docx.rs`](../crates/ceb2pdf-core/src/docx.rs) | §7 | OOXML `.docx` 与 Markdown 导出、多节横竖混排、奇偶页脚、表格样式与浮动签章 |
| [`crates/ceb2pdf-core/src/lib.rs`](../crates/ceb2pdf-core/src/lib.rs) | §1, §8 | 高层转换管线封装（`inspect_bytes`、`convert_file_with_options`、`warnings` 透传） |
