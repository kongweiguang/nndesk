# macOS 代码签名证书与发布流程

本文说明如何生成并配置 nnDesk 使用的固定 macOS 自签代码签名证书，以及为什么这样能解决升级后系统权限（屏幕录制、辅助功能等）失效的问题。

## 背景

ad-hoc 签名的 designated requirement 会退化为单次构建的 `cdhash`；每次发布二进制变化后，macOS 旧的 TCC 授权记录无法匹配新版本。改用长期固定的自签证书后，指定要求固定为：

```text
identifier "<bundle id>" and certificate leaf = H"<证书叶子 SHA-1>"
```

升级后只要 bundle id 和证书不变，macOS 就能沿用之前的系统权限授权。

## 1. 生成证书（一次性）

提供两套等价脚本，任选其一：

- **macOS / Linux / Windows Git Bash（OpenSSL）**

  ```bash
  bash scripts/generate-macos-signing-cert.sh --out-dir macos-signing
  ```

  仅依赖 `openssl`；脚本使用了 macOS `security import` 可解析的 `PBE-SHA1-3DES + SHA-1 MAC` PKCS#12 算法，兼容 OpenSSL 3/4 与 LibreSSL。

- **Windows PowerShell（原生 .NET，不依赖 OpenSSL / Git Bash）**

  ```powershell
  powershell -ExecutionPolicy Bypass -File scripts\generate-macos-signing-cert.ps1 -OutputDir macos-signing
  ```

  需要 PowerShell 5.1（.NET Framework 4.7.2+）或 PowerShell 7+；使用 `CertificateRequest` 直接生成带 Code Signing EKU 的自签证书与 P12。

脚本会在输出目录生成：

- `nndesk-macos-signing.crt` / `.p12`：公钥证书与包含私钥的 PKCS#12 包（Bash 版本另存 `.key` PEM 私钥）；
- `p12-base64.txt`：单行 base64，用作 GitHub Secret `MACOS_SIGNING_P12_BASE64`；
- `p12-password.txt`：P12 密码，用作 GitHub Secret `MACOS_SIGNING_P12_PASSWORD`；
- `cert-info.txt`：CN、SHA-1 指纹与到期时间（非敏感）。

默认证书 CN 为 `nnDesk Release Signing`，**默认有效期 36500 天（约 100 年）**。**请勿使用 `--force` / `-Force` 重新生成**：更换证书会改变签名身份，用户将需要重新授权并下载新包。请将 `macos-signing/` 目录离线备份，且不要提交到仓库。注意 `.gitignore` 只忽略了仓库根目录下的 `/macos-signing/`；如果自定义了 `--out-dir` / `-OutputDir` 到其他路径，需自行确认该目录未被 Git 跟踪。

## 2. 配置 GitHub Actions Secrets

进入主仓库配置页（菜单路径：`Settings` → 左侧 `Security` → `Secrets and variables` → `Actions`，需仓库管理员权限）：

- **Secrets 页**：<https://github.com/kongweiguang/nndesk/settings/secrets/actions>（在 `Repository secrets` 下点 `New repository secret`）
- **Variables 页**：<https://github.com/kongweiguang/nndesk/settings/variables/actions>（切到顶部 `Variables` 标签页，在 `Repository variables` 下点 `New repository variable`）

按下表填写（Name 严格区分大小写）：

| 参数 Name | 存放位置 | 填什么 | 是否必填 |
| --- | --- | --- | --- |
| `MACOS_SIGNING_P12_BASE64` | Secret | `macos-signing/p12-base64.txt` 的全部内容（几千字符的单行 base64，不是 `.crt`） | 必须 |
| `MACOS_SIGNING_P12_PASSWORD` | Secret | 同一目录下 `macos-signing/p12-password.txt` 的内容（约 48 位密码） | 必须 |
| `NNDESK_UPDATE_PRIVATE_KEY` | Secret | 更新清单 Ed25519 私钥 PEM 全文（含 `BEGIN/END PRIVATE KEY` 共 3 行） | 跑 `release.yml` 必须 |
| `NNDESK_UPDATE_PUBLIC_KEY_BASE64` | Variable | 对应 Ed25519 **32 字节公钥**的 base64（约 44 字符短串） | 跑 `release.yml` 必须 |
| `MACOS_SIGNING_CERT_CN` | Variable | 证书 CN，默认 `nnDesk Release Signing` | 可选，仅自定义 `--cn` / `-CommonName` 时需填且保持一致 |

保存前核对 4 点（踩坑都出在这里）：

1. **Secrets 和 Variables 别放反**：工作流分别用 `secrets.*` 和 `vars.*` 读取，放错位置读到的就是空值。
2. **只认 `Repository` 区域**：不要填进上方的 `Environment secrets`（`release.yml` 没有声明 `environment:`，读不到环境级配置）。
3. **P12 和密码必须配套**：`MACOS_SIGNING_P12_BASE64` 与 `MACOS_SIGNING_P12_PASSWORD` 必须来自同一个 `macos-signing/` 目录，混用会报 `MAC verification failed`；更新公钥别贴成 P12 base64，否则报 `must decode to exactly 32 bytes`。
4. **填错 Secret 只能覆盖**：Secrets 保存后看不到明文，只能点该行铅笔图标清空重贴、点 `Update secret`；Variables 是明文可直接核对。

也可以用 `gh` 命令直接写入（对应自定义 CN 时再执行最后一条）：

```bash
gh secret set MACOS_SIGNING_P12_BASE64 --repo kongweiguang/nndesk < macos-signing/p12-base64.txt
gh secret set MACOS_SIGNING_P12_PASSWORD --repo kongweiguang/nndesk < macos-signing/p12-password.txt
gh variable set MACOS_SIGNING_CERT_CN --repo kongweiguang/nndesk --body "nnDesk Release Signing"
```

## 3. 发布打包流程

发布触发方式与原来相同：推版本 tag，或在 Actions 手动触发 `workflow_dispatch` 填写已有 tag；`release.yml` 会 checkout 该 tag 执行打包与发布。

只有 macOS 签名环节由 ad-hoc 改为稳定证书签名：

1. `prepare-macos-signing-keychain.sh` 从 Secrets 恢复 P12 到独立临时 keychain，导出证书 SHA-1；
2. `package-macos-dmg.sh` 用该证书按 inside-out 顺序签名 `nndesk-host` 和 `nnDesk.app`（CI 打包前会把临时 keychain 加入一次性 runner 的用户搜索列表）；
3. `smoke-macos-dmg.sh` 在 DMG 与更新归档两条路径上校验原有结构，并额外校验 designated requirement 精确等于 `identifier + certificate leaf`（拒绝退化为 `cdhash`）；
4. 无论成功失败，最后删除临时 keychain。

若通过 `workflow_dispatch` 重建不含稳定签名脚本的旧 tag，会自动跳过证书导入，沿用该 tag 原有的 ad-hoc 打包与校验（产物不获得稳定证书身份）。

## 4. 证书过期与限制

- **证书过期后无法原地“续签”而不改变身份**：重新签发的新证书证书 DER 变化，SHA-1 叶子哈希随之变化；`designated requirement` 里的 `certificate leaf = H"..."` 就变了，用户升级到新证书签名的版本时需要重新授权一次。因此默认直接生成 100 年有效期，避免这一成本。
- 若未来确实必须轮换证书（到期、私钥泄露、CN 变更）：使用 `--force` / `-Force` 生成新证书 → 更新两个 Secrets → 发布新版本，并在 Release Notes 提前说明“本次升级需重新授予系统权限一次”；旧版本用户不会自动迁移授权。
- 自签证书无法通过 Apple 公证，首次从浏览器下载安装时仍可能出现 Gatekeeper 提示；但后续应用内升级不再丢失 TCC 授权。
- 不要在任何提交、Issue、日志或聊天中泄露 `*.key`、`*.p12`、`p12-password.txt` 或 `p12-base64.txt`。
