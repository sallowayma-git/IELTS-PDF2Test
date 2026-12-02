# 双协议网关与 ChatGPT 登录验收（2026-12-02）

## 交付行为

- 模型连接独立保存 `protocol`（`chat_completions` / `responses`）和 `authMode`（`api_key` / `chatgpt_oauth`）。旧配置默认使用 Chat Completions + API Key；更新旧调用方未提供的新字段时保留已保存值。
- API Key 支持两种协议。Responses 转换文字、图片、文件和 JSON 输出格式，解析 JSON 或 SSE，归一用量与完成状态；中断、拒绝、失败和截断不作为有效题稿返回。
- ChatGPT 使用官方动态注册流程和公开 Responses API，固定 `store:false`、`stream:true`，遵守订阅通道参数限制。旧 Codex 后端与凭据发现逻辑未引入。
- 登录由 Rust 后端完成 PKCE、state、nonce、JWKS 签名、issuer、audience、expiry 校验；支持取消、注册重试、模型获取、刷新、退出和用量入口。缺少额度授权的连接不能启用。
- Windows 凭据使用系统凭据库分块存储，并以 generation manifest 切换整套令牌；进程内和跨进程锁串行化同一连接的刷新/退出。令牌不进入前端、任务缓存或日志，无明文 OAuth fallback。
- 设置页保留一个活动模型连接。ChatGPT 采用软预算，达到预算后停止后续调用，最后一次调用可能超出剩余额度；不会自动切换 API Key 计费。
- Magpie 参考版本为 `caae3c14a286d6f325cfe424eabd6c85125d375b`，版权说明随 Tauri resources 提供。

## 真实产品证据

最终内嵌前端的 Windows Tauri debug EXE：`src-tauri/target/debug/ielts-author-studio.exe`。

SHA256：`05df209f02a2dc900fe7c085c7d2e2c7dc74a83e56cbdc54e2fd2952adae8d07`。

构建清单：`artifacts/build-manifests/05df209f02a2dc900fe7c085c7d2e2c7dc74a83e56cbdc54e2fd2952adae8d07.json`，前后端源码及 dist 内容哈希一致。

| 路径 | 结论 | 证据 |
| --- | --- | --- |
| 设置页保存测试 → Chat Completions → 文字 PDF | 通过 | `artifacts/e2e-cdp/dual-protocol-2026-12-02T17-17-12-735Z/report.json` |
| 设置页保存测试 → Chat Completions → 扫描 PDF | 通过，确认图像实际进入网关 | 同上 |
| 设置页保存测试 → Responses → 文字 PDF | 通过 | 同上 |
| 设置页保存测试 → Responses → 扫描 PDF | 通过，确认 input_image 及实际输入/输出/cache 用量 | 同上 |
| Responses JSON 响应、SSE 完整响应及中断 | JSON/SSE 成功，中断正确失败 | 同上 |
| 上述四条路径的持久化题稿、学生预览、页面重开 | 通过 | 同上，含截图 |
| 既有组卷发布、重复发布、改名后发布及 NAS 磁盘契约 | 15 项断言通过 | `artifacts/e2e-cdp/paper-publish-2026-12-02T17-17-38-233Z/report.json` |

双协议验收通过真实 WebView2/CDP、真实 Rust 命令、调度器、SQLite 和文件系统执行；模型响应由受控 HTTP 服务提供。因此证明协议与产品集成，不证明外部模型识别准确率。未关闭沙箱或 GPU。组卷发布回归使用独立的既有合成题稿，不宣称它与上述导入是同一条全链。学生预览是作者端预览，未额外运行独立学生端应用。

重跑命令：`node scripts/e2e/tauri-cdp-dual-protocol.mjs`。

## 服务层与回归

- 前端完整回归：83 文件、792 测试通过（`npx vitest run --maxWorkers=2`）。
- TypeScript 检查、生产前端构建和可归因 Tauri debug 构建通过。
- Rust `llm_` 回归：101 通过、3 忽略，覆盖现有网关、预算、profile、原图回退及新 Responses 行为。
- Rust `cloud_direct::tests`：39 通过。
- Rust OAuth：3 测试通过，覆盖签名/issuer/audience/expiry/nonce、回调 state、端口回退、注册重试、取消、scope 与刷新令牌更新。
- 单独运行系统凭据库测试：约 20KB 的虚构令牌保存、轮换、读取、清理通过。没有使用真实账号令牌。
- 首次全量前端运行有并行负载导致的超时；限制 worker 后完整 792 测试通过。测试二进制需显式设置 `EPIC8_PDFIUM_LIB`，否则一项原有原图回退测试无法绑定 PDFium；设置后 101 项全部通过。
- 一次更大范围 Rust 测试运行被会话中断，没有最终汇总；不将它计为全量 Rust 通过。

## 真实 ChatGPT 授权阻断

用户同意后，已通过真实 Tauri 设置页打开系统浏览器执行授权。OpenAI 授权页面返回：

```text
error_code: 3p_delegated_access_policy_denied
request_id: 7dcd7313-8d1c-48ac-a971-5dcb5f9483b5
```

授权页面未返回本地回调，因此应用最终显示登录等待超时。此次没有取得真实账号授权令牌，也没有完成真实 ChatGPT 额度推理或导入。自动化结果位于 `artifacts/e2e-cdp/live-chatgpt-2026-12-02T17-15-30-521Z/report.json`；浏览器错误码与 request ID 来自用户提供的错误详情。

公开文档说明该能力受账号、工作区及接入资格约束，但未找到上述具体错误码的公开定义；目前不能仅凭错误码判定具体限制来源。需确认所选账号/工作区的接入资格，必要时携 request ID 联系 OpenAI 支持。未用其他应用的 client ID 或旧 Codex 通道替代这一授权。

官方参考：

- <https://developers.openai.com/siwc/quickstart>
- <https://developers.openai.com/siwc/token-sharing-open-source/sign-in>
- <https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery>

## DOCX 补充检查

既有 `tauri-cdp-local-chain.mjs` 使用诊断参数运行 DOCX：真实 UI 导入成功，任务为 `ready_for_review`，权威稿包含 2 题组、5 答案位，无任务错误。

该脚本后续的“四链必须运行”断言未通过。持久化 `source-verification.json` 明确记录 `status:not_run`、`reasonCode:EVIDENCE_MISSING`、`pageCount:0`；各答案为 `NO_SOURCE_EVIDENCE` / `notverifiable`。本轮未修改这一核验逻辑，也未将其失败隐藏为通过。

证据：`artifacts/e2e-cdp/run-local-chain-2026-12-02T17-17-46-592Z/report.json`。此项仍是未解决的核验覆盖缺口，不影响已通过的四条 PDF 双协议验收结论。
