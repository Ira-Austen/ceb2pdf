# `data/` 测试样本目录

本目录收录 10 份覆盖不同 CEB 版本、加密算法、字体编码、版式结构与口令保护机制的测试样本，总大小约 3.4 MB，用于回归测试与手动体验（`ceb2pdf` / `ceb2pdf-cli`）。

## 样本清单

| 文件名 | CEB 版本 | 加密 / Filter | 页数 | 核心测试覆盖点 | 打开口令 |
| --- | --- | --- | ---: | --- | --- |
| `苏州市人民政府令137号（苏州市生活垃圾分类促进办法）.ceb` | 2.50 | 3DES-OFB / `EBX_FOUNDER` | 10 | 原始真实公文、红头 JPEG、Section 255 透明红章（周乃翔）、奇偶页码、底部版记框 | 无 |
| `01_tax_dutyfree.ceb` | 3.00 | 3DES-OFB / `EBX_FOUNDER` | 9 | 1-bpp 黑白扫描图（`/FlateDecode` `/DeviceGray`），触发 `ScannedImages` 预警 | 无 |
| `03_edu_canteen.ceb` | 2.50 | 3DES-OFB / `EBX_FOUNDER` | 10 | 红章（丽水市教育局）、裸 `\r` 换行 `/ToUnicode` CMap、竖排+横排附表混排 | 无 |
| `04_health_county.ceb` | 2.50 | 3DES-CFB / `EBX_FOUNDER` | 18 | 3DES-CFB 解密、10 张横向跨页合并单元格大表 | 无 |
| `05_env_livestock.ceb` | 3.00 | 3DES-OFB / `EBX_FOUNDER` | 11 | 中文全矢量转曲、`TJ` 大负字距拆列、`TT*+*` 私有字体清洗、触发 `VectorOutlines` 预警 | 无 |
| `06_stat_forms.ceb` | 3.00 | 3DES-OFB / `EBX_FOUNDER` | 49 | 49 页 19 张统计报表、未嵌入方正 `EU-BZ` 数字乱码修复 | 无 |
| `pwd_security_ceb_123456.ceb` | 2.50 | 3DES-OFB / `SECURITY_CEB` | 10 | 保留原 CEB 真实 3DES-OFB 流与红章，`/Encrypt` 改为方正 `SECURITY_CEB` | `123456` |
| `pwd_standard_rc4_128_123456.ceb` | 2.50 | `Standard` RC4-128 (`R=3`) | 10 | PyMuPDF 加密后封装进 CEB 2.50（含 Section 1 变体 RC4） | 用户 `123456` / 权限 `owner789` |
| `pwd_standard_aes_128_123456.ceb` | 2.50 | `Standard` AES-128 (`R=4`) | 10 | PyMuPDF 加密后封装进 CEB 2.50（AES-128-CBC + PKCS#7） | 用户 `123456` / 权限 `owner789` |
| `pwd_standard_aes_256_123456.ceb` | 2.50 | `Standard` AES-256 (`R=6`) | 10 | PyMuPDF 加密后封装进 CEB 2.50（ISO 32000-2 Alg 2.B） | 用户 `123456` / 权限 `owner789` |

> **说明**：`01_tax_dutyfree.ceb`、`03_edu_canteen.ceb`、`04_health_county.ceb`、`05_env_livestock.ceb`、`06_stat_forms.ceb` 为公开政务 CEB 文档；`pwd_*.ceb` 由上述公开公文样本 + PyMuPDF / 方正 `SECURITY_CEB` 规范生成，仅用于口令解锁功能测试。

## 快速测试命令

```bash
# 查看任意样本结构
target/release/ceb2pdf-cli --info data/03_edu_canteen.ceb

# 解锁并校验带口令样本（输出到临时目录）
target/release/ceb2pdf-cli --verify -p 123456 -f pdf-docx data/pwd_security_ceb_123456.ceb -o ./tmp_out
target/release/ceb2pdf-cli --verify -p 123456 -f pdf-docx data/pwd_standard_aes_256_123456.ceb -o ./tmp_out
```
