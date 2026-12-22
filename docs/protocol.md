# PaperForge SDK Protocol 0.1.0

This document is the language-neutral contract implemented by `paperforge-sdk` 0.2.0.
The SDK version (`0.2.0`) and the protocol version (`0.1.0`) are separate from each
tool's version (`ocr`, `trans`, `fetch`, `embed`).

## 1. Design goals

- **Independent tools**: OCR, translation, and fetch keep their own versions, config,
  and release cycles.
- **Stable boundary**: requests, events, artifacts, errors, and capabilities use plain
  JSON / JSONL.
- **Streaming and low-copy**: events are streamed line-by-line; large IR/PDF payloads
  stay on disk and are referenced by paths and optional SHA-256.
- **Honest failures**: tool failures are structured `RunResult` envelopes with a stable
  error code and optional remediation hint.

## 2. Common envelope

All protocol values use `protocol_version: "0.1.0"`.

### 2.1 ToolRequest

```json
{
  "protocol_version": "0.1.0",
  "operation": "trans.translate",
  "input": {"path": "paper.pdf"},
  "output_dir": "out",
  "options": {"source_lang": "en", "target_lang": "zh"},
  "metadata": {},
  "job_id": "optional-client-job-id"
}
```

- `operation` is `<tool>.<verb>`, e.g. `ocr.parse`, `trans.translate`, `fetch.fetch`.
- `input` is a JSON object whose keys are operation-specific.
- `output_dir` is optional; operations that create files document whether they require
  or default it.
- `options` is operation-specific and validated by the adapter. Unknown options fail with
  `invalid_input` rather than being silently ignored.
- `job_id` is optional; if omitted the SDK generates one.

### 2.2 RunResult

```json
{
  "protocol_version": "0.1.0",
  "tool": "trans",
  "tool_version": "0.1.2",
  "job_id": "65...",
  "status": "succeeded",
  "artifacts": [],
  "metrics": {"duration_ms": 2307},
  "warnings": [],
  "error": null,
  "metadata": {}
}
```

`status` is one of:

| status | Meaning |
|---|---|
| `succeeded` | Operation completed; requested outputs were produced. |
| `partial` | Operation returned some usable results/artifacts, but some items failed or an optional deliverable is missing. |
| `failed` | Operation failed; inspect `error`. |
| `cancelled` | Caller cancellation was observed; `error.code = "cancelled"`. |

`metrics.duration_ms` is always present on results produced by the SDK. Tool-specific
metrics (for example `metrics.stages` for translation) may be added.

### 2.3 Artifact

```json
{
  "role": "translated_pdf",
  "path": "D:/out/translated.pdf",
  "media_type": "application/pdf",
  "bytes": 3430344,
  "sha256": "...",
  "metadata": {}
}
```

- Paths are absolute local paths.
- Directories use `media_type: "inode/directory"`.
- `bytes` / `sha256` are omitted for directories.
- Files produced by upstream tools that already provide a hash keep that hash; other
  files are hashed by the SDK.

Standard roles:

| Role | Meaning |
|---|---|
| `source_pdf` | Verified/downloaded PDF from fetch (or input PDF artifact) |
| `source_document` | Non-PDF source (JATS XML/HTML/etc.) |
| `generated_pdf` | PDF synthesized/rendered by fetch |
| `document_bundle` | PaperForge-ocr `DocumentBundle` directory |
| `ocr_raw` | `raw/raw_document.json` |
| `ocr_ir` | `derived/resolved_document.json` |
| `ocr_manifest` | `bundle.manifest.json` |
| `markdown` | Exported `fulltext.md` |
| `layout_json` | Translation layout skeleton JSON |
| `translation_json` | Translation units/typesetting output JSON |
| `translation_cache` | Canonical compact translation cache envelope (`schema_version = 1`, zero secrets) |
| `translated_pdf` | Final translated PDF |
| `preview_png` | Rendered preview image (one artifact per page) |
| `paperforge_bundle` | Exported fetch PaperForge bundle directory |
| `paperforge_manifest` | Exported bundle manifest |
| `canonical_json` | Fetch canonical article JSON |
| `ocr_payload` | `blocks.raw.jsonl` for OCR bypass/PreParsedProvider |
| `search_results_json` | Search results JSON written by the SDK |
| `identifier_queue` | Search identifier queue file |
| `citations` | Exported citation file (`.bib`, `.ris`, `.json`, `.enw`) from fetch |
| `supplementary` | Supplementary files discovered by fetch |

Tools may add tool-specific roles; consumers should not assume an exhaustive list.

### 2.4 ErrorInfo

```json
{
  "code": "invalid_input",
  "message": "unknown option(s) for trans.translate: bogus",
  "stage": "trans",
  "retryable": false,
  "remediation": "Remove or correct the unknown option.",
  "details": {}
}
```

Standard codes:

`invalid_input`, `unsupported`, `not_installed`, `not_found`, `permission_denied`,
`auth_missing`, `config_error`, `provider_error`, `rate_limited`, `timeout`,
`network_error`, `verification_failed`, `not_entitled`, `manual_required`,
`no_oa_version`, `blocked_by_host`, `cancelled`, `internal`.

## 3. Operations

### 3.1 Capability discovery

`PaperForgeClient::capabilities()` returns one `ToolCapability` per tool:

```json
{
  "protocol_version": "0.1.0",
  "tool": "ocr",
  "tool_version": "0.1.5",
  "operations": ["ocr.parse", "ocr.derive", "ocr.providers", "ocr.doctor"],
  "available": true,
  "supports_progress": true,
  "supports_cancel": true,
  "details": {"program": "paperforge-ocr"}
}
```

`tool_version` comes from the tool executable's `--version`; it is independent from
`protocol_version` and SDK version. Capabilities are cached per client after first
discovery.

### 3.2 PaperForge-ocr

#### `ocr.parse`

Invokes `paperforge-ocr parse <source> --bundle <dir> --json --progress [--cancel-stdin]`.

The SDK lazily probes `paperforge-ocr parse --help` on the first `ocr.parse` call
(keeping `capabilities()` fast with `--version` only):
- When `--provider-config-file` is advertised and `provider_config` is non-empty, the
  SDK writes the JSON object to a temporary file (`0o600` on Unix, removed on exit) and
  passes `--provider-config-file <path>` so secrets never appear in `argv`. Older CLIs
  fall back to `--provider-config <json>`.
- When `--cancel-stdin` is advertised, the SDK passes `--cancel-stdin` and sends
  `cancel\n` on stdin for graceful cancellation (exit code `130` maps to `cancelled`).
  Older CLIs are terminated directly.

Input:
- `input.path` (or `input.source`): PDF or prepared OCR payload (`ocr_payload.json`,
  `blocks.raw.jsonl`, `raw_document.json`).

Output:
- `output_dir` is the bundle directory. If omitted, `<source parent>/<stem>.ocr_bundle`.

Options:
- `provider` (default: `paddleocr` for `.pdf`, otherwise `preparsed`)
- `provider_config` (JSON object)
- `doc_id`
- `pdf_path`
- `arbiter_mode`: `hybrid` | `geom_only` | `off`
- `uncaged_seam1`: boolean
- `pdf_backend`: `pdfium` | `pymupdf`
- `materialize_assets`: boolean
- `export_markdown`: boolean

Artifacts: `document_bundle`, `ocr_ir`, `ocr_raw`, `markdown`, `ocr_manifest`.
Warnings come from `degradations`; consistency failure (including exit code `2` with a
JSON summary object) returns `status: "failed"` with `error.code: "verification_failed"`
and `consistency_errors` in `error.details`, `warnings`, and `metadata`.

#### `ocr.derive`

Invokes `paperforge-ocr rebuild <bundle> --json [--pdf ...]`.

Input: `input.bundle` (or `input.path`), can be an existing bundle directory.
Options: `pdf_path` plus the engine options above.
Artifacts: same roles as `ocr.parse` (as files exist).

#### `ocr.providers`

Invokes `paperforge-ocr providers --json`.

Input: none. Options: none.
Metadata: `providers` array (validated to be a JSON array when present); each item reports the OCR library's canonical
capabilities and readiness using one shared schema:
`name`, `aliases`, `provider_name`, `provider_version`, `execution_mode`,
`coordinate_space`, `supports_tables`, `supports_formulas`,
`supports_reading_order`, `max_batch_pages`, `state` (`ready`, `auth_required`,
or `dependency_missing`), `ready`, `reason`, `credential_env` (environment
variable names only, never values), and `help_url`.

#### `ocr.doctor`

Invokes `paperforge-ocr doctor --json`.

Input: none. Options: none. Metadata is the doctor report, including
`version`, `status` (`ok` or `degraded`), `dependencies`, `models`,
`providers` (canonical names), and `provider_status` (the same status objects
as `ocr.providers`). A degraded report returns `status: "failed"` with
`error.code: "config_error"` and the report in `metadata`.

### 3.3 PaperForge-trans

#### `trans.translate`

Invokes `paperforge-trans translate <pdf> --output <dir> --events --cancel-stdin`.

Input: `input.path` (or `input.pdf`) PDF.
Output: `output_dir` (required).

Options:
- `provider`: `openai` | `ollama` | `mock` (passed to CLI)
- `base_url`, `model`, `config_path`
- `api_key` (injected into child environment `PAPERFORGE_TRANS_API_KEY`, never placed in argv or persisted by SDK)
- `ocr_provider`, `ocr_provider_config` (JSON object): opaque pass-through to
  PaperForge-ocr. The SDK lazily probes `paperforge-trans translate --help` on the
  first `trans.translate` call; when `--ocr-config-file` is advertised and
  `ocr_provider_config` is non-empty, the JSON object is written to a temporary file
  (`0o600` on Unix, removed on exit) and passed via `--ocr-config-file <path>` so
  secrets never appear in `argv`. Older CLIs fall back to `--ocr-config <json>`.
  OCR providers, credentials, readiness, and status belong to PaperForge-ocr
  (`ocr.providers` / `ocr.doctor`), not to trans; configure OCR credentials in the
  environment expected by the OCR library.
- `source_lang`, `target_lang`
- `bundle_dir` (reuse OCR bundle)
- `glossary`: path string or JSON object (object is written to a temporary file and removed)
- `font_path` (alias `font`)
- `font_preset`: optional Chinese typography preset (`medium_serif` default, `editorial_serif`, `classic_song`, `modern_sans`)
- `cache_in`: optional existing translation cache JSON path (canonical envelope or legacy flat `.translation_cache.json`) pre-loaded for crash-safe resume
- `cache_out`: optional path for canonical compact translation cache JSON (`schema_version = 1`, zero secrets); when set, skips writing duplicate `.translation_cache.json`
- `layout_only`, `preview`, `preview_pages`

Artifacts: `translated_pdf`, `layout_json`, `translation_json`, `translation_cache`
(when `cache_out` is requested and produced), `preview_png` (per page),
`document_bundle` when a bundle is present. `metadata.bundle_dir` comes from the actual
`bundle_dir` field in `translation.json` when present (auto-OCR may rename the default
bundle directory to `ocr_bundle_<hash>`), falling back to the requested bundle/output path.
When `cache_out` is produced, `metadata.cache_out` holds its absolute path.
Warnings come from `translation.json` and `overflow`. If `translated.pdf` is missing
while not in `layout_only`, status is `partial`.

Progress is mapped to stages:
`ocr`, `layout`, `translate`, `typeset`, `compose`, `preview`, `artifacts`.

#### `trans.render`

Pure in-memory PDF render from an existing PaperForge-ocr bundle and translation cache
JSON. Performs zero network calls, zero LLM calls, and zero extra disk writes.

Invokes `paperforge-trans render <pdf> -b <bundle> --cache <cache> -o <output_pdf> --json [--from ...] [--to ...] [--font ...] [--font-preset ...] [--glossary ...] [--provider ...] [--model ...]`.

Input: `input.path` (or `input.pdf`) source PDF.
Output: `output_dir` (defaults target PDF to `<output_dir>/rendered.pdf`) or option `output_pdf` (alias `output`).

Options:
- `bundle_dir` (alias `bundle`, also accepted in `input`): existing OCR bundle directory (required)
- `cache` (alias `cache_path`, also accepted in `input`): canonical or legacy flat translation cache JSON path (required)
- `output_pdf` (alias `output`): target PDF path (optional when `output_dir` is set)
- `source_lang`, `target_lang`
- `font_path` (alias `font`)
- `font_preset`: optional Chinese typography preset (`medium_serif` default, `editorial_serif`, `classic_song`, `modern_sans`)
- `glossary`: path string or JSON object (object is written to a temporary file and removed)
- `provider`, `model`: optional hints for resolving legacy flat cache keys

Artifacts: `translated_pdf` (`application/pdf`).
Metadata contains the CLI JSON summary (`ok`, `doc_id`, `output_pdf`, `bytes`, `pages`,
`units`, `cache_hit`, `cache_missing`, `cache_misses`, `lines`, `duration_ms`,
`warnings`) plus `bundle_dir` and `cache`.
Metrics contain `duration_ms`, `tool_total_ms`, `bytes`, `pages`, `cache_hit`, and
`cache_missing`.
If `cache_missing > 0`, a warning is added noting fallback to source text. If the CLI
exits 0 without creating the target PDF, status is `partial`.

Progress events use stage `render` (`started`, `done`, or `failed`).

Direct CLI callers may pass `--stdout` instead of `-o <output_pdf> --json` to stream
raw `%PDF-` bytes strictly on stdout with warnings/errors strictly on stderr. Passing
`--stdout` and `--json` together fails cleanly with exit code `2`.

#### `trans.doctor`

Invokes `paperforge-trans doctor --json [--config ...] [--base-url ...] [--model ...] [--output ...]`.

Input: none.
Output: optional `output_dir` (used as `--output` when option `output` is omitted).
Options: `config_path`, `base_url`, `model`, `output`.
Metadata is the doctor report. Returns `status: "succeeded"` when `ok == true`, or
`status: "failed"` with `error.code: "config_error"` and the report in `metadata` and
`error.details` when `ok == false` (including non-zero exit `1` when stdout is valid
JSON).

### 3.4 PaperForge-fetch

The SDK lazily probes the installed `paperforge-fetch` CLI on demand (keeping
`capabilities()` fast with `--version` only):
- `paperforge-fetch fetch --help` is probed for `--cancel-stdin`. When advertised,
  `fetch.fetch`, `fetch.batch`, `fetch.search`, `fetch.render_pdf`, and
  `fetch.export_paperforge` pass `--cancel-stdin` and send `cancel\n` on stdin for
  graceful shutdown (exit code `130` maps to `cancelled`). Older CLIs are terminated
  directly.
- `paperforge-fetch --help` is probed for `--no-config`. Every `fetch.*` operation
  accepts an optional boolean `no_config` option; when `no_config: true` and the CLI
  advertises `--no-config`, `--no-config` is passed before the subcommand to isolate
  the run from host `~/.paperforge-fetch/config.env`.
- `paperforge-fetch schools --help` is probed for top-level `schools --json`, falling
  back cleanly to `config schools [query]` on older CLIs.

#### `fetch.search`

Invokes `paperforge-fetch [--no-config] search <query> --json [--cancel-stdin]`.

Input: `input.query` or option `query`.
Options: `query`, `year_from`, `year_to`, `oa`, `journal`, `author`, `sources`, `sort`,
`limit`, `out`, `no_config`.
Artifacts: `search_results_json` when `output_dir` is set; `identifier_queue` when `out`
is set. Metadata contains `hits`, `total_estimated`, `elapsed_ms`, `source_stats`.

#### `fetch.fetch`

Invokes `paperforge-fetch [--no-config] fetch <identifiers> ... [--cancel-stdin] --jsonl`.

Input: `input.identifiers` array and/or `input.path` (`--input`).
Output: optional `output_dir` (`--output-dir`).
Options: `dry_run`, `browser`, `interactive`, `manual_timeout_secs`, `ensure_pdf`,
`filename_template`, `report_dir`, `zotero_attach`, `collection`, `institution`,
`use_daemon`, `daemon_addr`, `no_config`.

Each stdout JSON line emits a `fetch` progress event and is collected into
`metadata.results`. Artifacts are extracted from result `artifact` and `format_info`
(`source_pdf`/`source_document`, `generated_pdf`, `canonical_json`, `markdown`,
`supplementary`).

Result fields carried into `metadata.results` / error `details` include:
`doi`, `pmid`, `pmcid`, `arxiv_id`, `input`, `status`, `message`, `source`,
`attempts`, `telemetry`, `manual_action`, `manual_download`, `source_failures`,
`agent_hint`, and `format_info` (`original_format`, `pdf_origin`, `synthesized_pdf_path`,
`canonical_json_path`, `fulltext_md_path`, `si_paths`, `paperforge_ready`).

Status:
- all results in success statuses → `succeeded`
- mix of success/failure → `partial`
- no success → `failed` (error mapped from fetch status; see below)
- no results → `failed` (`provider_error`)

Success statuses: `FOUND_LOCAL`, `FETCHED_OA`, `FETCHED_TDM`, `FETCHED_INSTITUTION`,
`FETCHED_BROWSER`.

Failure mapping for the first failed result:
- `NOT_ENTITLED` → `not_entitled`
- `NEEDS_LOGIN`, `MANUAL_REQUIRED`, `MANUAL_TIMEOUT`, `CHALLENGE` → `manual_required`
- `NO_OA_VERSION` → `no_oa_version`
- `BLOCKED_BY_HOST` → `blocked_by_host` (retryable)
- `RATE_LIMITED` → `rate_limited` (retryable)
- `TIMEOUT` → `timeout` (retryable)
- `NETWORK_ERROR` → `network_error` (retryable)
- `VERIFY_REJECTED` → `verification_failed`
- `UNSUPPORTED` → `unsupported`
- any other status → `provider_error`
When present, `manual_download.summary` is also exposed as `error.remediation`.
`manual_download` is intentionally retained even for failed results so a host/agent can
show the user the exact next step.

#### `fetch.batch`

Invokes `paperforge-fetch [--no-config] batch [<file>] [--resume <job_id>] [--job-id ...] [--name ...] [--output-dir ...] [--report-dir ...] [--browser] [--interactive] [--institution] [--ensure-pdf] [--use-daemon] [--daemon-addr ...] [--cancel-stdin] --jsonl`.

Input: `input.path` (or `input.file` / `input.input`) and/or option `resume` (or `input.resume`).
Output: optional `output_dir` (`--output-dir`).
Options: `resume`, `job_id`, `name`, `report_dir`, `browser`, `interactive`,
`institution`, `ensure_pdf`, `use_daemon`, `daemon_addr`, `no_config`.

Streams per-paper `batch` progress events as stdout JSONL lines arrive, collects the
same artifact roles as `fetch.fetch`, and applies the same `succeeded` / `partial` /
`failed` status and error mapping.

#### `fetch.render_pdf`

Invokes `paperforge-fetch [--no-config] render-pdf <target> --json [--cancel-stdin]`.
Input: `input.target` (DOI/path) or `input.path`; options `out`, `browser_pdf`, `no_config`.
If `output_dir` is provided and `out` is omitted, output is `<output_dir>/rendered.pdf`.
Artifact: `generated_pdf`. Metadata is the fetch render JSON payload.

#### `fetch.export_paperforge`

Invokes `paperforge-fetch [--no-config] export-paperforge ... [--cancel-stdin] --json`.
Input: `identifiers`, `path`, or option/input `job_id`. Output: optional directory bundle.
Options: `job_id`, `no_copy`, `no_md`, `browser_pdf`, `no_config`.
Artifacts: `paperforge_bundle`, `paperforge_manifest`, and per-item `source_document`,
`source_pdf`/`generated_pdf`, `canonical_json`, `markdown`, `ocr_payload`,
`supplementary`.
Status fails with `provider_error` if zero items were exported.

#### `fetch.doctor`

Invokes `paperforge-fetch [--no-config] doctor --json`.
Options: `no_config`.
Metadata is the doctor report (including `ok`, `data_dir_ok`, `ledger_ok`, and on
supporting CLIs `browser_detected`, `browser_executable`, `widget_available`,
`widget_path`). `ok: false` returns `failed` with `config_error` and the report details.

#### `fetch.jobs`

Invokes `paperforge-fetch [--no-config] jobs <action> [--job-id ...] [--use-daemon] [--daemon-addr ...] --json`.

Input/Options:
- `action` (default `"list"`): `list` | `status` | `pause` | `resume` | `cancel` | `retry-failed` (`retry_failed` alias accepted).
- `job_id` (required for actions other than `list`).
- `use_daemon`, `daemon_addr`, `no_config`.

Metadata contains `action` plus either `jobs` and `count` (for `list`) or the job
summary object fields (for single-job actions).

#### `fetch.sessions`

Invokes `paperforge-fetch [--no-config] sessions [--local] [--daemon-addr ...] --json`.

Options: `local`, `daemon_addr`, `no_config`.
Metadata is the session vault / institutional readiness report JSON object (never
contains raw cookies or passwords).

#### `fetch.unlock`

Invokes `paperforge-fetch [--no-config] unlock [--action-id ...] [--doi ...] [--url ...] [--channel ...] [--timeout-secs ...] [--use-daemon] [--daemon-addr ...] --json`.

Input/Options: at least one of `action_id`, `doi`, `url`, or `channel`; plus optional
`timeout_secs`, `use_daemon`, `daemon_addr`, `no_config`.
Metadata is the unlock result JSON object. Any fetched paper artifacts in `result` are
collected into `artifacts`. If `ok: false`, returns `status: "failed"` with a mapped
error (`manual_required` or the underlying fetch failure status).

#### `fetch.schools`

Invokes `paperforge-fetch [--no-config] schools [query] --json` (falling back to
`paperforge-fetch [--no-config] config schools [query]` on older CLIs).

Input/Options: optional `query`, `no_config`.
Metadata contains `schools` (array of matching school preset objects), `count`, and
optional `query`.

#### `fetch.export_citations`

Invokes `paperforge-fetch [--no-config] export-citations <identifiers...> [--input ...] [--job-id ...] [--format bib|ris|csl|enw] [--out ...]`.

Input: `input.identifiers`, `input.path` (`--input`), and/or `job_id`.
Output: optional `output_dir` (defaults `--out` to `<output_dir>/citations.<ext>` when
option `out` is omitted).
Options: `job_id`, `format` (`bib` | `ris` | `csl` | `enw`; aliases `bibtex`,
`csl-json`, `endnote` accepted; default `bib`), `out`, `no_config`.
Artifacts: `citations` when written to a file (`out` or `output_dir` set); otherwise
the exported citation text is returned in `metadata.content`.

## 4. Events

Events are JSON objects (one per line in `event_file`):

```json
{
  "protocol_version": "0.1.0",
  "tool": "trans",
  "job_id": "65...",
  "seq": 1,
  "timestamp": "2026-12-19T12:00:00.000Z",
  "stage": "translate",
  "state": "started",
  "payload": {"operation": "trans.translate"}
}
```

- `seq` starts at 1 per run and is monotonically increasing.
- `state`: `started`, `progress`, `done`, `failed`, `cancelled`.
- The SDK emits a final terminal event with `stage: "run"` and state `done`, `failed`, or
  `cancelled`; payload includes `status` and artifact count (plus `error` if present).
- Tool-specific stage names are allowed; known stages are documented per operation.
- `payload` contains tool event fields; raw legacy event names are preserved as payload
  fields where applicable.

## 5. Cancellation and timeouts

- `RunOptions.cancel`: `Arc<AtomicBool>`. When set:
  - `paperforge-trans` receives `cancel\n` via stdin (`--cancel-stdin`) and gets a 3 s
    grace period before termination.
  - `paperforge-ocr parse` receives `cancel\n` via stdin (`--cancel-stdin`) when the
    installed CLI advertises `--cancel-stdin`, with the same 3 s grace period; older
    CLIs are terminated directly.
  - `paperforge-fetch` (`fetch.fetch`, `fetch.batch`, `fetch.search`,
    `fetch.render_pdf`, `fetch.export_paperforge`) receives `cancel\n` via stdin
    (`--cancel-stdin`) when the installed CLI advertises `--cancel-stdin`, with the
    same 3 s grace period before termination; older CLIs are terminated directly.
  - Exit code `130` maps to `cancelled` across `ocr`, `trans`, and `fetch` operations.
  - Other operations are terminated directly.
- `RunOptions.timeout`: overall process timeout; maps to `error.code = "timeout"`,
  `retryable = true`.
- Final status for cancellation is `cancelled`, `error.code = "cancelled"`.

## 6. Configuration and independence

The SDK never stores credentials and does not impose a global config file:

- Each tool resolves its own config/env as before (`paperforge-trans setup` config,
  PaddleOCR/MinerU tokens, fetch config/session vault).
- SDK options explicitly passed in `ToolRequest.options` override tool defaults where the
  CLI supports a flag.
- Executable overrides: `PAPERFORGE_OCR_BIN`, `PAPERFORGE_TRANS_BIN`,
  `PAPERFORGE_FETCH_BIN`, or `ClientConfig`.
- Secrets passed as options (`api_key`, `provider_config`, `ocr_provider_config`) are
  only forwarded to the child process (via env var `PAPERFORGE_TRANS_API_KEY` or
  temporary `0o600` JSON files deleted on exit when supported by the CLI); they are not
  written to event files, `argv` (on supporting CLIs), or result metadata by the SDK.

## 7. Versioning, compatibility, and migration

### Release `0.3.0+` (additive, protocol `0.1.0` unchanged)

- **Scheme A `trans` surface**: added optional `cache_in` / `cache_out` forwarding and
  the `translation_cache` artifact role on `trans.translate`, plus the additive
  `trans.render` operation (`ToolRequest::trans_render`) for zero-network,
  cache-backed PDF rendering via `paperforge-trans render -o <out_pdf> --json`.

### Release `0.2.0` (Cargo workspace split, protocol `0.1.0` unchanged)

- **Cargo workspace layout** (`resolver = "2"`):
  - `crates/paperforge-protocol` — pure `serde` + `serde_json` crate owning the protocol
    envelope types (`Artifact`, `ErrorInfo`, `PaperForgeError`, `RunResult`,
    `ToolRequest`, `Event`, `ToolCapability`, constants) plus additive shared IR DTOs
    (`DocumentIR`, `DocumentBlock`, `BibItem`, `GroundingAnchor`, `AnnotationSidecar`,
    `RetrievalUnit`).
  - `crates/paperforge-sdk` — existing SDK client crate re-exporting
    `paperforge-protocol::*` via `models` with 100% backward-compatible public API,
    plus `EmbedAdapter` (`embed.index`, `embed.search`, `embed.relations`,
    `embed.models`, `embed.doctor`).
  - `crates/paperforge-ground` and `crates/paperforge-zotero` — workspace member crates
    providing evidence grounding/annotation anchors and Zotero SQLite/BBT integration.

### Release `0.1.4` (additive, protocol `0.1.0` unchanged)

- **Pluggable adapters & client configuration**: exported `pub trait ToolAdapter` and
  added `ClientConfig::with_enabled_tools`, `ClientConfig::with_adapter`, and
  `ClientConfig::with_env` so hosts can register custom adapters, restrict enabled
  tools (e.g., OCR-only mode), and configure per-client environment variables.
- **Lazy per-tool capability cache & command updates**: replaced eager probing with
  lazy per-tool capability caching, plus `PaperForgeClient::invalidate_capability` and
  `PaperForgeClient::set_tool_command`.
- **Bounded probe & cross-platform process-tree kill**: added a 5 s timeout to
  `probe_tool` and cross-platform process-tree termination on timeout/cancellation.
- **Execution options, redaction, and schema generalization**: added `envs`, `cwd`, and
  `hash_mode` (`ArtifactHashMode`) to `RunOptions`, exported `redact_secrets`, and
  generalized the JSON Schema `operation` regex.

### Release `0.1.3` (additive, protocol `0.1.0` unchanged)

- **Expanded `fetch` operations**: added `fetch.batch`, `fetch.jobs`, `fetch.sessions`,
  `fetch.unlock`, `fetch.schools` (with fallback to `config schools`), and
  `fetch.export_citations` (with new artifact role `citations`).
- **Graceful cancellation & config isolation for `fetch`**: lazily probes
  `fetch --help` for `--cancel-stdin` (exit code `130` maps to `cancelled` on
  `fetch.fetch`, `fetch.batch`, `fetch.search`, `fetch.render_pdf`, and
  `fetch.export_paperforge`) and root `--help` for `--no-config` (opt-in `no_config`
  boolean option on all `fetch.*` operations).
- **Protocol docs consistency**: added `no_oa_version` and `blocked_by_host` to
  Section 2.4 standard error codes and documented `paperforge-fetch --cancel-stdin` in
  Section 5.

### Migration from `0.1.1` to `0.1.2`

- **Breaking change**: the `ocr_token` option has been removed from `trans.translate`.
  OCR credentials and readiness belong strictly to `paperforge-ocr`
  (`ocr.providers` / `ocr.doctor`). Configure OCR tokens via the environment variables
  expected by `paperforge-ocr` or via `ocr_provider_config` (which is now passed via
  `--ocr-config-file` when supported by the CLI so secrets stay out of `argv`).
- **New operation**: `trans.doctor` has been added to `trans` capabilities.
- **Hardening**: `ocr.parse` now probes for `--cancel-stdin` and
  `--provider-config-file`, and `trans.translate` probes for `--ocr-config-file`.
  `ocr.parse` exit code `2` with a JSON summary maps to `status: "failed"`,
  `error.code: "verification_failed"`, with `consistency_errors` populated in
  `error.details`, `warnings`, and `metadata`.

- Protocol `0.x`: additive fields are allowed; removing/renaming fields or changing
  meanings requires a new minor version and a migration note.
- Tool and protocol versions are independent: `RunResult.tool_version` reports the
  actual tool binary version.
- Unknown tools/operations return `unsupported`; unknown options return `invalid_input`
  with the option names listed.
- JSON Schema: [protocol/paperforge-protocol-0.1.0.schema.json](../protocol/paperforge-protocol-0.1.0.schema.json).
