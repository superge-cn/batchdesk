# WebView2 安装模式对比（实测）

> 上游：产品方案 v1.24 §11.5、设计 11 §2/§3、ADR-0002 §4。
> 状态：**决策支持材料，不是决定**。数据为 2026-12-02 在本机实测；未测项已明确标注。
> 阈值口径：方案 §9.1 未对安装包体积设阈值，本文不作"达标/不达标"判定，只给体积与能力事实。

## 1. 为什么要看这个

当前 `bundle.windows.webviewInstallMode` 是 `downloadBootstrapper`（默认）。它在安装时联网下载 WebView2 引导器与运行时——对**内网/代理/离线**机器会直接失败，而这类环境正是批量桌面工具的常见部署场景。

Tauri 提供四种模式，体积差了几个数量级，必须用实测数据而不是印象来选。

## 2. 实测结果

| 模式 | 安装包字节 | 相对默认 | 安装时是否需要网络 | 说明 |
|---|---:|---:|---|---|
| `downloadBootstrapper`（当前） | 6,311,802 | — | **需要**：下载引导器＋运行时 | 默认；包最小 |
| `embedBootstrapper` | 8,047,441 | **+1.73 MiB** | **需要**：仍需下载运行时 | 把引导器嵌进安装包；解决"引导器 URL 不可达"但不解决完全离线 |
| `offlineInstaller` | 304,484,853 | **+298 MB（约 48 倍）** | **不需要** | 嵌入微软离线安装器（约 290 MiB） |
| `fixedRuntime` | 未测 | — | 不需要（固定版本运行时） | 需额外下载固定运行时包；本轮未测，不凭印象填数 |

测量条件：Windows 11 26200 / NVMe / `pnpm tauri bundle --ci --config <临时 json>`；每个模式只改 `bundle.windows.webviewInstallMode`，其余配置与代码不动。

## 3. 两个实测坑（下次别再踩）

1. **`TAURI_CONFIG` 环境变量不影响打包**：用它覆盖 `webviewInstallMode` 时，`tauri build` 只重新编译、安装包体积不变（实测仍 6.02 MiB）。必须用 CLI 的 `--config <json>`。
2. **改 `webviewInstallMode` 会触发 Rust 重编**（约 6 分钟）。若只想换安装包形态，用 `pnpm tauri bundle --ci --config …`——只跑打包，几十秒。

另：试构建**不带** `RUSTFLAGS="-C link-arg=/DEBUG:NONE"` 时，产物断言会因 CodeView 残留判红（`check_release_artifact.py` 退出码 1）。这说明断言有效，不是脚本 bug；恢复硬化构建后即回绿。

## 4. 建议（待产品裁决）

- **默认保持 `downloadBootstrapper`**：闭门测试与普通公网分发，6 MB 的包更易传播；290 MB 会让每次下载与 CI 产物上传都变重。
- **内网部署另出一个 offline 产物**，用 `tauri bundle --config` 按需生成，不把 290 MB 变成默认产物。是否在 release 工作流里加一个"offline 变体"开关（workflow_dispatch input）需产品定，属发布形态决策。
- **`embedBootstrapper` 不建议**：只多 1.73 MB 但**仍然要联网**，收益只覆盖"引导器域名被拦、运行时 CDN 可达"这一种窄场景；要么彻底离线（offline），要么就用默认省体积。
- `fixedRuntime` 在需要**锁定运行时版本**（规避系统 WebView2 自动升级带来的行为变化）时才考虑；本轮无数据，不表态度。

## 5. 复现命令

```bash
# 默认（downloadBootstrapper）
pnpm tauri bundle --ci

# 嵌入引导器
printf '%s' '{"bundle":{"windows":{"webviewInstallMode":{"type":"embedBootstrapper","silent":true}}}}' > /tmp/embed.json
pnpm tauri bundle --ci --config /tmp/embed.json

# 完全离线（会从 go.microsoft.com 下载约 290 MiB 的离线安装器）
printf '%s' '{"bundle":{"windows":{"webviewInstallMode":{"type":"offlineInstaller","silent":true}}}}' > /tmp/offline.json
pnpm tauri bundle --ci --config /tmp/offline.json

# 体积核对
ls -l src-tauri/target/release/bundle/nsis/*.exe
```
