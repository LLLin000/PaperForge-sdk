# PaperForge SDK

[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange.svg)](Cargo.toml)
[![Protocol](https://img.shields.io/badge/protocol-0.1.0-blue.svg)](docs/protocol.md)
[![SDK](https://img.shields.io/badge/sdk-0.3.1-green.svg)](Cargo.toml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

PaperForge 系列工具的**独立 Rust SDK**：统一的请求、事件、产物、错误与能力发现协议。

- SDK 版本：`0.3.1`（Cargo Workspace：`paperforge-protocol`、`paperforge-sdk` + `EmbedAdapter`、`paperforge-ground`、`paperforge-zotero`、`paperforge-formats`）
- 协议版本：`0.1.0`
- 工具版本独立：`ocr` / `trans` / `fetch` 各自上报自己的版本
- 不依赖 OCR、PDF、翻译、网络库；只依赖 `serde` / `serde_json` / `sha2` / `hex` / `thiserror`
- 现有工具**零改动**即可接入：通过它们的稳定 CLI/JSON 边界调用
- 支持流式事件回调、JSONL 事件文件、超时、取消、结构化错误、产物 SHA-256

## 安装

尚未发布 crates.io 前，使用 Git 依赖：

```toml
[dependencies]
paperforge-sdk = { git = "https://github.com/LLLin000/PaperForge-sdk", tag = "v0.3.1" }
```

本地开发：

```toml
paperforge-sdk = { path = "../PaperForge-sdk" }
```

## 工具要求

SDK 本身不打包工具；按需安装/配置：

| Tool | 默认命令 | 版本来源 | 覆盖环境变量 |
|---|---|---|---|
| OCR | `paperforge-ocr` | `paperforge-ocr --version` | `PAPERFORGE_OCR_BIN` |
| 翻译 | `paperforge-trans` | `paperforge-trans --version` | `PAPERFORGE_TRANS_BIN` |
| 文献获取 | `paperforge-fetch` | `paperforge-fetch --version` | `PAPERFORGE_FETCH_BIN` |

也可以完全绕过 PATH，通过 `ClientConfig` 指定路径或 `ToolCommand`（例如 `python -m`）：

```rust
use paperforge_sdk::{ClientConfig, PaperForgeClient, ToolCommand};

let config = ClientConfig::new()
    .with_ocr_binary("D:/tools/paperforge-ocr.exe")
    .with_trans_command(ToolCommand::new("paperforge-trans"))
    .with_fetch_binary("D:/tools/paperforge-fetch.exe");
let client = PaperForgeClient::with_config(config);
```

## 快速开始

```rust
use paperforge_sdk::{PaperForgeClient, RunOptions, ToolRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = PaperForgeClient::new();

    for (name, cap) in client.capabilities() {
        println!(
            "{name}: version={} available={} operations={:?}",
            cap.tool_version, cap.available, cap.operations
        );
    }

    let mut on_event = |event: &paperforge_sdk::Event| {
        eprintln!(
            "[{}:{:?}] {} {}",
            event.tool, event.state, event.stage, event.seq
        );
    };

    let ocr = client
        .run(
            &ToolRequest::ocr_parse("paper.pdf", "out/ocr_bundle")
                .option("provider", "paddleocr"),
            RunOptions::default().on_event(&mut on_event),
        )
        .raise_for_status()?;

    let bundle = ocr.artifact("document_bundle").unwrap();

    let translated = client
        .run(
            &ToolRequest::trans_translate("paper.pdf", "out/translated")
                .option("bundle_dir", bundle.path.to_string_lossy().into_owned())
                .option("source_lang", "en")
                .option("target_lang", "zh"),
            RunOptions::default().on_event(&mut on_event),
        )
        .raise_for_status()?;

    let pdf = translated.artifact("translated_pdf").unwrap();
    println!("translated: {}", pdf.path.display());
    Ok(())
}
```

失败不会通过 panic 隐藏：`client.run` 始终返回协议 `RunResult`；需要异常风格时调用 `.raise_for_status()?`（`partial` 视为成功返回）。

## 直接组合示例

```rust
use paperforge_sdk::{PaperForgeClient, RunOptions, ToolRequest};

let client = PaperForgeClient::new();

// 1) 获取论文
let fetched = client.run(
    &ToolRequest::fetch_fetch(&["10.1000/example".to_string()], "out/fetch"),
    RunOptions::default(),
).raise_for_status()?;

// 2) OCR 解析并复用 bundle
let ocr = client.run(
    &ToolRequest::ocr_parse("out/fetch/paper.pdf", "out/ocr"),
    RunOptions::default(),
).raise_for_status()?;
let bundle = ocr.artifact("document_bundle").unwrap();

// 3) 翻译（显式复用 OCR 产物）
let translated = client.run(
    &ToolRequest::trans_translate("out/fetch/paper.pdf", "out/translated")
        .option("bundle_dir", bundle.path.to_string_lossy().into_owned()),
    RunOptions::default(),
).raise_for_status()?;
```

## 事件、取消、超时

```rust
use paperforge_sdk::{PaperForgeClient, RunOptions, ToolRequest};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

let cancel = Arc::new(AtomicBool::new(false));
let flag = cancel.clone();
std::thread::spawn(move || {
    std::thread::sleep(Duration::from_secs(30));
    flag.store(true, Ordering::Relaxed);
});

let result = PaperForgeClient::new().run(
    &ToolRequest::trans_translate("paper.pdf", "out"),
    RunOptions::default()
        .cancel(cancel)
        .timeout(Duration::from_secs(600))
        .event_file("out/events.jsonl"),
);
```

事件顺序号单调递增；`event_file` 写 JSONL。`paperforge-trans` 以及支持 `--cancel-stdin` 的 `paperforge-ocr parse`、`paperforge-fetch`（`fetch.fetch`、`fetch.batch`、`fetch.search`、`fetch.render_pdf`、`fetch.export_paperforge`）均通过 `--cancel-stdin` 优雅取消（退码 `130`），其余操作在超时/取消时终止子进程。

从 `0.3.0` 升级至 `0.3.1`：保持协议版本 `0.1.0` 不变，为 `trans.translate` 新增可选 `cache_in` / `cache_out` 透传与 `translation_cache` 产物角色，新增零网络缓存渲染操作 `trans.render`（`ToolRequest::trans_render`），并在 `trans.translate` / `trans.render` 中透传可选 `font_preset` 参数。

从 `0.2.1` 升级至 `0.3.0`：保持协议版本 `0.1.0` 不变，新增零网络/零浏览器依赖的共享多格式学术文档归一化 crate **`paperforge-formats`**（支持 PDF/JATS XML/Publisher HTML/Markdown/PlainText 格式探测与 JATS XML、Publisher HTML、Markdown 统一归一化为 `NormalizedDocument` / `NormalizedBlock` / Clean Markdown，并提供 `to_document_ir` 桥接至 `paperforge-protocol::DocumentIR`）。

从 `0.1.4` 升级至 `0.2.0`：仓库升级为 Cargo Workspace（`resolver = "2"`），保持协议版本 `0.1.0` 与 `paperforge-sdk` 全部公开 API 100% 向后兼容；拆出仅依赖 `serde` / `serde_json` 的 `paperforge-protocol`（并新增共享 IR DTO：`DocumentIR`、`DocumentBlock`、`BibItem`、`GroundingAnchor`、`AnnotationSidecar`、`RetrievalUnit`），在 `paperforge-sdk` 中新增 `EmbedAdapter`（支持 `embed.index` / `embed.search` / `embed.relations` / `embed.models` / `embed.doctor`），并纳入 `paperforge-ground`（证据定位/标注锚点）与 `paperforge-zotero`（Zotero SQLite / BBT 集成）工作区成员 crate。

从 `0.1.3` 升级至 `0.1.4`：保持协议版本 `0.1.0` 不变，新增可插拔 `pub trait ToolAdapter`、`ClientConfig::with_enabled_tools` / `with_adapter` / `with_env`、按工具懒加载能力缓存与 `invalidate_capability` / `set_tool_command`、`probe_tool` 5 秒超时、跨平台进程树终止（process-tree kill）、`RunOptions` `envs` / `cwd` / `hash_mode`、`redact_secrets` 密钥脱敏，并放宽 schema operation 正则。

从 `0.1.2` 升级至 `0.1.3`：保持协议版本 `0.1.0` 不变，新增 `fetch.batch`、`fetch.jobs`、`fetch.sessions`、`fetch.unlock`、`fetch.schools`、`fetch.export_citations` 操作，支持按需探测 `--cancel-stdin` 与 `--no-config`（全 `fetch.*` 操作新增 `no_config` 选项），并补齐 `no_oa_version` / `blocked_by_host` 错误码文档。

从 `0.1.1` 升级至 `0.1.2`：`trans.translate` 已移除 `ocr_token` 选项；请通过 `paperforge-ocr` 自身环境变量或 `ocr_provider_config`（支持 `--ocr-config-file` 的 CLI 会经由临时 `0o600` 文件传递，不出现在 argv）配置 OCR 凭证。详见 [docs/protocol.md](docs/protocol.md)。

## 协议文档与 Schema

- [docs/protocol.md](docs/protocol.md) — 完整协议、操作、事件、错误、产物角色和兼容规则
- [protocol/paperforge-protocol-0.1.0.schema.json](protocol/paperforge-protocol-0.1.0.schema.json) — JSON Schema 2020-12
- 工具侧契约（后续开发必须遵守）：
  - [PaperForge-ocr/docs/SDK.md](https://github.com/LLLin000/PaperForge-ocr/blob/main/docs/SDK.md)
  - [PaperForge-trans/docs/SDK.md](https://github.com/LLLin000/PaperForge-trans/blob/main/docs/SDK.md)
  - [PaperForge-fetch/docs/SDK.md](https://github.com/LLLin000/paperforge-fetch/blob/main/docs/SDK.md)

## 为什么是 Rust + CLI 边界

PaperForge 系列已经跨语言：`fetch` / `trans` 是 Rust，`ocr` 是 Python（以冻结 sidecar 随发行包分发）。SDK 独立成 Rust crate，并通过 CLI/JSON 协议接入：

1. **兼容性最强**：不绑定 Python ABI，不要求重新编译工具；通过仓库外二进制即可组合。
2. **性能足够好**：SDK 只做流式 JSONL 解析和子进程编排；OCR/翻译/下载的时间几乎全在工具与模型上，避免额外复制大 IR/PDF 数据。
3. **改动最小**：不修改三个工具的核心代码与数据模型，只消费它们已经承诺的 CLI/JSON 输出。
4. **其他语言可用**：协议是语言无关的 JSON/JSONL；未来 Rust 之外的工具/宿主直接实现同一协议即可。

## 开发与验证

```bash
cargo fmt --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

测试中包含一个跨平台假工具（`crates/paperforge-sdk/tests/fixtures/fake_pfsdk_tool.py`）覆盖 OCR/翻译/获取的流式事件、产物、错误和取消；真实工具手动集成测试见验证记录。

真实 `paperforge-fetch` 二进制的契约测试可按需运行（未设置环境变量时自动跳过，因此普通 CI 不依赖本地构建产物）：

```bash
PAPERFORGE_FETCH_BIN=/path/to/paperforge-fetch cargo test --test real_fetch_contract
```

该测试在 fresh data directory 下验证 `--version`/capability、`fetch.doctor`、`fetch.render_pdf` 和产物提取。
