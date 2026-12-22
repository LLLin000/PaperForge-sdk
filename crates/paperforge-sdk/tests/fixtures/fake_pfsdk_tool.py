#!/usr/bin/env python3
"""Deterministic fake PaperForge tools used by Rust SDK tests."""

from __future__ import annotations

import json
import os
import sys
import time
from pathlib import Path


def arg_value(args: list[str], flag: str, default: str | None = None) -> str | None:
    if flag in args:
        index = args.index(flag)
        if index + 1 < len(args):
            return args[index + 1]
    return default


def has_flag(args: list[str], flag: str) -> bool:
    return flag in args


def test_env_snapshot() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if k.startswith("PF_TEST_")}


def emit(payload: dict[str, object]) -> None:
    print(json.dumps(payload, ensure_ascii=False), flush=True)


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: fake_tool.py <tool> ...", file=sys.stderr)
        return 2
    tool = sys.argv[1]
    args = sys.argv[2:]

    if "--version" in args:
        print(f"paperforge-{tool} 0.1.0-fake")
        return 0

    if tool in {"ocr", "ocr-legacy", "ocr-bad-providers"}:
        return ocr(tool, args)
    if tool in {"trans", "trans-legacy", "trans-degraded"}:
        return trans(tool, args)
    if tool in {"fetch", "fetch-legacy"}:
        return fetch(tool, args)
    if tool in {"embed", "embed-legacy"}:
        return embed(tool, args)
    print(f"unknown fake tool: {tool}", file=sys.stderr)
    return 2


def ocr(tool: str, args: list[str]) -> int:
    command = args[0] if args else ""
    if command == "parse" and "--help" in args:
        if tool == "ocr-legacy":
            print("usage: paperforge-ocr parse SOURCE [--provider-config JSON]")
        else:
            print(
                "usage: paperforge-ocr parse SOURCE [--cancel-stdin] [--provider-config-file PATH]"
            )
        return 0
    if command == "providers":
        if tool == "ocr-bad-providers":
            print(json.dumps({"providers": "not-an-array"}), flush=True)
            return 0
        payload = {
            "providers": [
                {
                    "name": "paddleocr",
                    "state": "auth_required",
                    "ready": False,
                    "reason": "PaddleOCR API token is required to parse PDFs remotely",
                },
                {
                    "name": "mineru-api",
                    "state": "ready",
                    "ready": True,
                    "reason": "provider is ready",
                },
            ]
        }
        print(json.dumps(payload, ensure_ascii=False), flush=True)
        return 0
    if command == "doctor":
        payload = {
            "version": "0.1.0-fake",
            "status": "ok",
            "providers": ["paddleocr", "mineru-api"],
            "provider_status": [],
            "cwd": os.getcwd(),
            "env": test_env_snapshot(),
        }
        print(json.dumps(payload, ensure_ascii=False), flush=True)
        return 0
    if command not in {"parse", "rebuild"}:
        print(f"unknown ocr command: {command}", file=sys.stderr)
        return 2
    if command == "parse":
        source = Path(args[1])
        bundle_dir = Path(arg_value(args, "--bundle") or (source.parent / f"{source.stem}.ocr_bundle"))
        pdf_path = arg_value(args, "--pdf")
        bundle_dir.mkdir(parents=True, exist_ok=True)
        cfg_file = arg_value(args, "--provider-config-file")
        cfg_payload = None
        if cfg_file is not None:
            cfg_payload = json.loads(Path(cfg_file).read_text(encoding="utf-8"))
        (bundle_dir / "ocr_invocation.json").write_text(
            json.dumps(
                {
                    "argv": args,
                    "provider_config_file": cfg_file,
                    "provider_config_payload": cfg_payload,
                    "cwd": os.getcwd(),
                    "env": test_env_snapshot(),
                },
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        if has_flag(args, "--progress"):
            emit({"event": "ocr_progress", "provider": "fake", "state": "submitted"})
        if source.name == "wait_cancel.pdf" and has_flag(args, "--cancel-stdin"):
            line = sys.stdin.readline().strip()
            if line == "cancel":
                emit({"event": "ocr_cancelled", "reason": "cancel-stdin"})
                return 130
        if has_flag(args, "--progress"):
            emit({"event": "ocr_progress", "provider": "fake", "state": "done"})
        inconsistent = source.name == "inconsistent.json"
    else:
        bundle_dir = Path(args[1])
        pdf_path = arg_value(args, "--pdf")
        inconsistent = False
    bundle_dir.mkdir(parents=True, exist_ok=True)
    (bundle_dir / "raw").mkdir(parents=True, exist_ok=True)
    (bundle_dir / "derived").mkdir(parents=True, exist_ok=True)
    (bundle_dir / "exports").mkdir(parents=True, exist_ok=True)
    (bundle_dir / "raw" / "raw_document.json").write_text(
        json.dumps({"doc_id": "fake-doc", "pages": []}), encoding="utf-8"
    )
    (bundle_dir / "derived" / "resolved_document.json").write_text(
        json.dumps({"doc_id": "fake-doc", "blocks": []}), encoding="utf-8"
    )
    (bundle_dir / "exports" / "fulltext.md").write_text("# Fake\n", encoding="utf-8")
    (bundle_dir / "bundle.manifest.json").write_text(
        json.dumps({"result_hash": "abc123", "schema_version": "2.0.0"}), encoding="utf-8"
    )
    summary = {
        "doc_id": "fake-doc",
        "bundle_dir": str(bundle_dir),
        "result_hash": "abc123",
        "raw_hash": "raw123",
        "overall_health": "degraded" if inconsistent else "healthy",
        "figure_status": "ok",
        "table_status": "ok",
        "degradations": [],
        "consistency_passed": not inconsistent,
        "consistency_errors": ["block order mismatch on page 1"] if inconsistent else [],
        "page_count": 1,
        "block_count": 2,
        "figure_count": 0,
        "table_count": 0,
        "pdf": pdf_path,
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return 2 if inconsistent else 0


def trans(tool: str, args: list[str]) -> int:
    if args and args[0] == "translate" and "--help" in args:
        if tool == "trans-legacy":
            print("usage: paperforge-trans translate PDF [--ocr-config JSON]")
        else:
            print("usage: paperforge-trans translate PDF [--ocr-config-file PATH]")
        return 0
    if args and args[0] == "doctor":
        if tool == "trans-degraded":
            print(
                json.dumps(
                    {
                        "ok": False,
                        "version": "0.1.0-fake",
                        "issues": ["missing api key"],
                    }
                ),
                flush=True,
            )
            return 1
        print(
            json.dumps(
                {
                    "ok": True,
                    "version": "0.1.0-fake",
                    "config": arg_value(args, "--config"),
                    "base_url": arg_value(args, "--base-url"),
                    "model": arg_value(args, "--model"),
                    "output": arg_value(args, "--output"),
                    "cwd": os.getcwd(),
                    "env": test_env_snapshot(),
                }
            ),
            flush=True,
        )
        return 0
    if args and args[0] == "render":
        if has_flag(args, "--stdout") and has_flag(args, "--json"):
            print("error: the argument '--stdout' cannot be used with '--json'", file=sys.stderr)
            return 2
        pdf = Path(args[1])
        if not pdf.is_file():
            print(f"error: PDF file not found: {pdf}", file=sys.stderr)
            return 1
        cache_path = Path(arg_value(args, "--cache", "") or "")
        if not cache_path.is_file():
            print(f"error: cache file not found: {cache_path}", file=sys.stderr)
            return 1
        cache_missing = 1 if "missing" in cache_path.name else 0
        payload_bytes = b"%PDF-1.4 fake rendered\n%%EOF\n"
        if has_flag(args, "--stdout"):
            sys.stdout.buffer.write(payload_bytes)
            sys.stdout.buffer.flush()
            return 0
        out_pdf = Path(arg_value(args, "-o") or arg_value(args, "--output") or "rendered.pdf")
        out_pdf.parent.mkdir(parents=True, exist_ok=True)
        out_pdf.write_bytes(payload_bytes)
        if cache_missing:
            print(f"warning: render cache missed {cache_missing} unit(s)", file=sys.stderr)
        if has_flag(args, "--json"):
            print(
                json.dumps(
                    {
                        "ok": True,
                        "doc_id": "fake-doc",
                        "output_pdf": str(out_pdf),
                        "bytes": len(payload_bytes),
                        "pages": 1,
                        "units": 2,
                        "cache_hit": 2 - cache_missing,
                        "cache_missing": cache_missing,
                        "cache_misses": cache_missing,
                        "lines": 4,
                        "duration_ms": 7,
                        "font_preset": arg_value(args, "--font-preset"),
                        "warnings": ["synthetic render warning"] if cache_missing else [],
                    }
                ),
                flush=True,
            )
        else:
            print(f"doc=fake-doc pages=1 bytes={len(payload_bytes)} out={out_pdf}", flush=True)
        return 0
    if not args or args[0] != "translate":
        print("unknown trans command", file=sys.stderr)
        return 2
    pdf = Path(args[1])
    if arg_value(args, "--api-key") is not None:
        print("--api-key must not be passed in argv; use PAPERFORGE_TRANS_API_KEY", file=sys.stderr)
        return 2
    output_dir = Path(arg_value(args, "--output", ".") or ".")
    output_dir.mkdir(parents=True, exist_ok=True)
    bundle_dir = arg_value(args, "--bundle") or str(output_dir / "ocr_bundle")
    cfg_file = arg_value(args, "--ocr-config-file")
    cfg_payload = None
    if cfg_file is not None:
        cfg_payload = json.loads(Path(cfg_file).read_text(encoding="utf-8"))
    (output_dir / "trans_invocation.json").write_text(
        json.dumps(
            {
                "argv": args,
                "ocr_config_file": cfg_file,
                "ocr_config_payload": cfg_payload,
                "cwd": os.getcwd(),
                "env": test_env_snapshot(),
            },
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )
    (output_dir / "env_api_key.txt").write_text(
        os.environ.get("PAPERFORGE_TRANS_API_KEY", ""), encoding="utf-8"
    )
    layout_only = has_flag(args, "--layout-only")
    no_preview = has_flag(args, "--no-preview")
    cache_out = arg_value(args, "--cache-out")
    if cache_out is not None:
        cache_out_path = Path(cache_out)
        cache_out_path.parent.mkdir(parents=True, exist_ok=True)
        cache_out_path.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "source_lang": arg_value(args, "--from", "en"),
                    "target_lang": arg_value(args, "--to", "zh"),
                    "model": "mock",
                    "provider": "mock",
                    "source_pdf_sha256": "0" * 64,
                    "updated_at": 1700000000,
                    "entries": {"k1": "v1"},
                }
            ),
            encoding="utf-8",
        )
    emit({"event": "ocr_start", "provider": "fake", "bundle_dir": str(output_dir / "ocr_bundle")})
    emit({"event": "ocr_done", "provider": "fake", "pages": 1})
    emit({"event": "layout_done", "pages": 1, "frames": 1})
    emit({"event": "translate_start", "count": 1, "tasks": 1})
    emit({"event": "translate_progress", "done": 1, "tasks": 1, "units_done": 1, "units_total": 1})
    emit({"event": "translate_done", "count": 1})
    emit({"event": "translated", "units": 1, "provider": "mock"})
    emit({"event": "typeset_done", "scale": 1.0, "lines": 1, "extension_pages": 0, "overflow": False})
    if not layout_only:
        (output_dir / "translated.pdf").write_bytes(b"%PDF-1.4 fake translated")
        emit({"event": "composed", "pdf": str(output_dir / "translated.pdf")})
        if not no_preview:
            previews = output_dir / "previews"
            previews.mkdir(parents=True, exist_ok=True)
            (previews / "page_001.png").write_bytes(b"png")
            emit({"event": "previews_done", "previews": 1})
    (output_dir / "layout.json").write_text(json.dumps({"doc_id": "fake-doc", "frames": []}), encoding="utf-8")
    translation = {
        "schema_version": "0.1.0",
        "doc_id": "fake-doc",
        "source_pdf": str(pdf),
        "bundle_dir": bundle_dir,
        "source_lang": arg_value(args, "--from", "en"),
        "target_lang": arg_value(args, "--to", "zh"),
        "provider": "mock",
        "layout_scale": 1.0,
        "extension_pages": [],
        "overflow": False,
        "warnings": ["synthetic warning"],
        "performance": {
            "total_ms": 12,
            "stages": [{"stage": "translate", "duration_ms": 10, "effect": {}}],
        },
    }
    (output_dir / "translation.json").write_text(
        json.dumps(translation, ensure_ascii=False), encoding="utf-8"
    )
    emit({"event": "artifacts_written", "output_dir": str(output_dir)})
    return 0


def fetch(tool: str, args: list[str]) -> int:
    if not args:
        print("missing fetch command", file=sys.stderr)
        return 2
    if args[0] == "--help":
        if tool == "fetch-legacy":
            print("usage: paperforge-fetch <COMMAND>\nCommands: fetch, search, render-pdf, export-paperforge, doctor, config")
        else:
            print(
                "usage: paperforge-fetch [--no-config] <COMMAND>\n"
                "Commands: fetch, batch, search, jobs, sessions, unlock, schools, "
                "export-citations, render-pdf, export-paperforge, doctor, config"
            )
        return 0

    no_config = False
    if args[0] == "--no-config":
        if tool == "fetch-legacy":
            print("unexpected argument '--no-config'", file=sys.stderr)
            return 2
        no_config = True
        args = args[1:]
        if not args:
            print("missing fetch command after --no-config", file=sys.stderr)
            return 2

    command = args[0]
    if command == "fetch" and "--help" in args:
        if tool == "fetch-legacy":
            print("usage: paperforge-fetch fetch [IDENTIFIERS] [--jsonl]")
        else:
            print("usage: paperforge-fetch fetch [IDENTIFIERS] [--cancel-stdin] [--jsonl]")
        return 0
    if command == "schools" and "--help" in args:
        if tool == "fetch-legacy":
            print("error: unrecognized subcommand 'schools'", file=sys.stderr)
            return 2
        print("usage: paperforge-fetch schools [QUERY] [--json]")
        return 0

    if command == "search":
        query = args[1]
        if query == "wait_cancel" and has_flag(args, "--cancel-stdin"):
            line = sys.stdin.readline().strip()
            if line == "cancel":
                return 130
        payload = {
            "query": query,
            "total_estimated": 1,
            "elapsed_ms": 5,
            "source_stats": [{"source": "fake", "hits": 1, "no_config": no_config}],
            "hits": [{"doi": "10.1000/fake", "title": "Fake paper"}],
        }
        print(json.dumps(payload), flush=True)
        return 0

    if command == "fetch":
        identifiers = []
        index = 1
        while index < len(args) and not args[index].startswith("--"):
            identifiers.append(args[index])
            index += 1
        output_dir = Path(arg_value(args, "--output-dir", ".") or ".")
        output_dir.mkdir(parents=True, exist_ok=True)
        (output_dir / "fetch_invocation.json").write_text(
            json.dumps(
                {
                    "argv": args,
                    "no_config": no_config,
                    "cwd": os.getcwd(),
                    "env": test_env_snapshot(),
                },
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        dry_run = has_flag(args, "--dry-run")
        for identifier in identifiers:
            if identifier == "wait_cancel" and has_flag(args, "--cancel-stdin"):
                emit({"doi": "10.1000/wait", "status": "FETCHED_OA", "message": "waiting"})
                line = sys.stdin.readline().strip()
                if line == "cancel":
                    return 130
                continue
            if identifier == "sleep":
                time.sleep(30)
                continue
            if dry_run:
                emit({"input": identifier, "status": "ok"})
                continue
            if identifier == "fail":
                emit({
                    "schema": 1,
                    "doi": "10.1000/fail",
                    "status": "NOT_ENTITLED",
                    "message": "no subscription",
                })
                continue
            pdf = output_dir / "paper.pdf"
            canonical = output_dir / "canonical.json"
            markdown = output_dir / "fulltext.md"
            payload = output_dir / "blocks.raw.jsonl"
            pdf.write_bytes(b"%PDF-1.4 fake fetched")
            canonical.write_text(json.dumps({"title": "Fake"}), encoding="utf-8")
            markdown.write_text("# Fake\n", encoding="utf-8")
            payload.write_text('{"block_id":"p1"}\n', encoding="utf-8")
            emit({
                "schema": 1,
                "doi": "10.1000/ok",
                "status": "FETCHED_OA",
                "artifact": {
                    "path": str(pdf),
                    "sha256": "pdfsha",
                    "bytes": 19,
                    "format": "pdf",
                    "source": "openalex",
                    "verification": "verified",
                },
                "format_info": {
                    "synthesized_pdf_path": str(pdf),
                    "canonical_json_path": str(canonical),
                    "fulltext_md_path": str(markdown),
                    "si_paths": [],
                },
            })
        return 0

    if command == "batch":
        file_arg = args[1] if len(args) > 1 and not args[1].startswith("--") else None
        resume_id = arg_value(args, "--resume")
        output_dir = Path(arg_value(args, "--output-dir", ".") or ".")
        output_dir.mkdir(parents=True, exist_ok=True)
        (output_dir / "batch_invocation.json").write_text(
            json.dumps(
                {
                    "argv": args,
                    "no_config": no_config,
                    "file": file_arg,
                    "resume": resume_id,
                },
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        if resume_id == "wait_cancel" and has_flag(args, "--cancel-stdin"):
            emit({"doi": "10.1000/batch-wait", "status": "FETCHED_OA"})
            line = sys.stdin.readline().strip()
            if line == "cancel":
                return 130
            return 0
        items: list[str] = []
        if file_arg is not None:
            for raw_line in Path(file_arg).read_text(encoding="utf-8").splitlines():
                line = raw_line.strip()
                if line:
                    items.append(line)
        elif resume_id is not None:
            items.append(f"resumed:{resume_id}")
        for idx, item in enumerate(items, start=1):
            if item == "wait_cancel" and has_flag(args, "--cancel-stdin"):
                emit({"doi": "10.1000/batch-wait", "status": "FETCHED_OA"})
                line = sys.stdin.readline().strip()
                if line == "cancel":
                    return 130
                continue
            if item == "fail":
                emit({
                    "schema": 1,
                    "doi": "10.1000/batch-fail",
                    "status": "NO_OA_VERSION",
                    "message": "no open access copy",
                })
                continue
            pdf = output_dir / f"batch_{idx}.pdf"
            pdf.write_bytes(b"%PDF-1.4 fake batch")
            emit({
                "schema": 1,
                "doi": item if item.startswith("10.") else f"10.1000/batch-{idx}",
                "input": item,
                "status": "FETCHED_OA",
                "artifact": {
                    "path": str(pdf),
                    "sha256": f"batchsha{idx}",
                    "bytes": 19,
                    "format": "pdf",
                    "source": "openalex",
                    "verification": "verified",
                },
            })
        return 0

    if command == "jobs":
        action = args[1] if len(args) > 1 and not args[1].startswith("--") else "list"
        job_id = arg_value(args, "--job-id")
        if action == "list":
            print(
                json.dumps([
                    {
                        "job_id": "job-1",
                        "name": "demo-batch",
                        "state": "completed",
                        "total": 2,
                        "ready_count": 2,
                        "failed_count": 0,
                        "no_config": no_config,
                    }
                ]),
                flush=True,
            )
            return 0
        print(
            json.dumps({
                "job_id": job_id,
                "action": action,
                "state": action,
                "total": 2,
                "ready_count": 1,
                "failed_count": 1,
                "use_daemon": has_flag(args, "--use-daemon"),
                "daemon_addr": arg_value(args, "--daemon-addr"),
                "no_config": no_config,
            }),
            flush=True,
        )
        return 0

    if command == "sessions":
        print(
            json.dumps({
                "local": has_flag(args, "--local"),
                "daemon_addr": arg_value(args, "--daemon-addr"),
                "no_config": no_config,
                "vault_path": "/tmp/fake-vault.json",
                "campus_direct": False,
                "entries": [{"publisher": "elsevier", "valid": True}],
            }),
            flush=True,
        )
        return 0

    if command == "unlock":
        doi = arg_value(args, "--doi")
        if doi == "10.1000/not-entitled":
            print(
                json.dumps({
                    "ok": False,
                    "channel": arg_value(args, "--channel") or "browser",
                    "result": {
                        "doi": doi,
                        "status": "NOT_ENTITLED",
                        "message": "institution is not subscribed",
                    },
                }),
                flush=True,
            )
            return 0
        print(
            json.dumps({
                "ok": True,
                "action_id": arg_value(args, "--action-id"),
                "doi": doi,
                "url": arg_value(args, "--url"),
                "channel": arg_value(args, "--channel") or "browser",
                "timeout_secs": arg_value(args, "--timeout-secs"),
                "use_daemon": has_flag(args, "--use-daemon"),
                "daemon_addr": arg_value(args, "--daemon-addr"),
                "no_config": no_config,
            }),
            flush=True,
        )
        return 0

    if command == "schools":
        if tool == "fetch-legacy":
            print("error: unrecognized subcommand 'schools'", file=sys.stderr)
            return 2
        query = args[1] if len(args) > 1 and not args[1].startswith("--") else None
        presets = [
            {"id": "zju", "name": "Zhejiang University", "kind": "wrd", "source": "top-level", "no_config": no_config},
            {"id": "pku", "name": "Peking University", "kind": "carsi", "source": "top-level", "no_config": no_config},
            {"id": "ezproxy_generic", "name": "Generic EZproxy", "kind": "ezproxy", "source": "top-level", "no_config": no_config},
        ]
        if query:
            q = query.lower()
            presets = [
                p for p in presets
                if q in p["id"].lower() or q in p["name"].lower() or q in p["kind"].lower()
            ]
        print(json.dumps(presets), flush=True)
        return 0

    if command == "config" and len(args) > 1 and args[1] == "schools":
        query = args[2] if len(args) > 2 and not args[2].startswith("--") else None
        presets = [
            {"id": "zju", "name": "Zhejiang University", "kind": "wrd", "source": "config-fallback"},
            {"id": "pku", "name": "Peking University", "kind": "carsi", "source": "config-fallback"},
        ]
        if query:
            q = query.lower()
            presets = [
                p for p in presets
                if q in p["id"].lower() or q in p["name"].lower() or q in p["kind"].lower()
            ]
        print(json.dumps(presets), flush=True)
        return 0

    if command == "export-citations":
        fmt = arg_value(args, "--format", "bib") or "bib"
        out = arg_value(args, "--out")
        if fmt == "ris":
            content = "TY  - JOUR\nDO  - 10.1000/ok\nTI  - Fake paper\nER  - \n"
        elif fmt == "csl":
            content = json.dumps([{"id": "fake2026", "DOI": "10.1000/ok", "title": "Fake paper"}])
        elif fmt == "enw":
            content = "%0 Journal Article\n%R 10.1000/ok\n%T Fake paper\n"
        else:
            content = "@article{fake2026,\n  doi = {10.1000/ok},\n  title = {Fake paper}\n}\n"
        if out:
            out_path = Path(out)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(content, encoding="utf-8")
            print(str(out_path), flush=True)
        else:
            print(content, end="", flush=True)
        return 0

    if command == "render-pdf":
        target = args[1]
        out = arg_value(args, "--out") or str(Path(target).with_suffix(".journal.pdf"))
        out_path = Path(out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_bytes(b"%PDF-1.4 fake rendered")
        print(json.dumps({
            "path": str(out_path),
            "filename": out_path.name,
            "engine": "fake",
            "sha256": "rendersha",
            "bytes": 19,
            "verification": "verified",
            "no_config": no_config,
            "cancel_stdin": has_flag(args, "--cancel-stdin"),
        }), flush=True)
        return 0

    if command == "export-paperforge":
        out_dir = Path(arg_value(args, "--out-dir", ".") or ".")
        out_dir.mkdir(parents=True, exist_ok=True)
        manifest = out_dir / "paperforge-manifest.v2.json"
        manifest.write_text(json.dumps({"schema": "paperforge.v2"}), encoding="utf-8")
        pdf = out_dir / "paper.pdf"
        pdf.write_bytes(b"%PDF-1.4 fake bundle")
        canonical = out_dir / "canonical.json"
        canonical.write_text(json.dumps({"title": "Fake"}), encoding="utf-8")
        blocks = out_dir / "blocks.raw.jsonl"
        blocks.write_text('{"block_id":"p1"}\n', encoding="utf-8")
        payload = {
            "schema": "paperforge-bundle/2",
            "bundle_dir": str(out_dir),
            "manifest_path": str(manifest),
            "count": 1,
            "ready_count": 1,
            "synthesized_pdf_count": 0,
            "items": [{
                "key": "10.1000/ok",
                "doi": "10.1000/ok",
                "original_path": str(pdf),
                "pdf_path": str(pdf),
                "pdf_origin": "native_publisher_pdf",
                "pdf_sha256": "pdfsha",
                "canonical_json_path": str(canonical),
                "fulltext_md_path": None,
                "blocks_raw_jsonl_path": str(blocks),
                "supplementary_files": [],
            }],
            "skipped": [],
        }
        print(json.dumps(payload), flush=True)
        return 0

    if command == "doctor":
        print(
            json.dumps({
                "ok": True,
                "version": "0.1.0-fake",
                "browser_detected": True,
                "widget_available": True,
                "no_config": no_config,
                "cwd": os.getcwd(),
                "env": test_env_snapshot(),
            }),
            flush=True,
        )
        return 0

    print(f"unknown fetch command: {command}", file=sys.stderr)
    return 2


def embed(tool: str, args: list[str]) -> int:
    command = args[0] if args else ""
    if "--help" in args:
        if tool == "embed-legacy":
            print("paperforge-embed index <input.jsonl> --db <path> [--json] [--progress]")
        else:
            print(
                "paperforge-embed index <input.jsonl> --db <path> "
                "[--provider model2vec|hash|openai] [--json] [--progress] [--cancel-stdin]"
            )
        return 0

    job_id = arg_value(args, "--job-id", "fake-job") or "fake-job"

    def wrap_ok(artifacts: list[dict], metrics: dict, metadata: dict) -> dict:
        return {
            "protocol_version": "0.1.0",
            "tool": "embed",
            "tool_version": "0.1.0-fake",
            "job_id": job_id,
            "status": "succeeded",
            "artifacts": artifacts,
            "metrics": metrics,
            "warnings": [],
            "error": None,
            "metadata": metadata,
        }

    if command == "doctor":
        print(
            json.dumps(
                wrap_ok(
                    [],
                    {"duration_ms": 1},
                    {
                        "sqlite_version": "3.46.0",
                        "fts5_available": True,
                        "model_dir": arg_value(args, "--model-dir"),
                        "cwd": os.getcwd(),
                        "env": test_env_snapshot(),
                    },
                )
            ),
            flush=True,
        )
        return 0

    if command == "models":
        print(
            json.dumps(
                wrap_ok(
                    [],
                    {"duration_ms": 1, "model_count": 1},
                    {
                        "no_hash": has_flag(args, "--no-hash"),
                        "model_dir": arg_value(args, "--model-dir"),
                        "models": [{"model_id": "potion-multilingual-128M", "ready": True}],
                    },
                )
            ),
            flush=True,
        )
        return 0

    if command == "index":
        input_path = Path(args[1]) if len(args) > 1 else Path("missing.jsonl")
        db_path = Path(arg_value(args, "--db", "embed.sqlite") or "embed.sqlite")
        db_path.parent.mkdir(parents=True, exist_ok=True)
        if has_flag(args, "--progress"):
            print(
                json.dumps(
                    {
                        "event": "index_progress",
                        "protocol_version": "0.1.0",
                        "tool": "embed",
                        "job_id": job_id,
                        "seq": 1,
                        "timestamp": "2026-01-01T00:00:00.000Z",
                        "stage": "index",
                        "state": "progress",
                        "payload": {"done": 1, "total": 2},
                    }
                ),
                file=sys.stderr,
                flush=True,
            )
        if input_path.name == "wait_cancel.jsonl" and has_flag(args, "--cancel-stdin"):
            line = sys.stdin.readline().strip()
            if line == "cancel":
                return 130
        if input_path.name == "fail_secret.jsonl":
            print(
                json.dumps(
                    {
                        "protocol_version": "0.1.0",
                        "tool": "embed",
                        "tool_version": "0.1.0-fake",
                        "job_id": job_id,
                        "status": "failed",
                        "artifacts": [],
                        "metrics": {"duration_ms": 2},
                        "warnings": [],
                        "error": {
                            "code": "auth_missing",
                            "message": "HTTP 401 Bearer secret_embed_token_9999",
                            "stage": "index",
                            "retryable": False,
                        },
                        "metadata": {},
                    }
                ),
                flush=True,
            )
            return 1
        db_path.write_bytes(b"SQLite format 3\x00fake-embed-db")
        inv = {
            "argv": args,
            "api_key_env": os.environ.get("PAPERFORGE_EMBED_API_KEY", ""),
            "cwd": os.getcwd(),
            "env": test_env_snapshot(),
        }
        (db_path.parent / "embed_invocation.json").write_text(
            json.dumps(inv, ensure_ascii=False), encoding="utf-8"
        )
        print(
            json.dumps(
                wrap_ok(
                    [
                        {
                            "role": "embed_index_db",
                            "path": str(db_path),
                            "media_type": "application/x-sqlite3",
                            "bytes": db_path.stat().st_size,
                            "metadata": {
                                "provider": arg_value(args, "--provider", "hash"),
                                "model": arg_value(args, "--model", "hash-256"),
                            },
                        }
                    ],
                    {"duration_ms": 3, "docs_total": 1, "units_inserted": 2},
                    {"argv": args, "has_api_key_env": bool(inv["api_key_env"])},
                )
            ),
            flush=True,
        )
        return 0

    if command == "search":
        query = args[1] if len(args) > 1 else ""
        print(
            json.dumps(
                wrap_ok(
                    [],
                    {"duration_ms": 1, "hit_count": 1, "mode_effective": arg_value(args, "--mode", "hybrid")},
                    {
                        "query": query,
                        "mode": arg_value(args, "--mode", "hybrid"),
                        "rewrite": has_flag(args, "--rewrite"),
                        "rerank": has_flag(args, "--rerank"),
                        "has_api_key_env": bool(os.environ.get("PAPERFORGE_EMBED_API_KEY")),
                        "api_key_in_argv": any("secret" in a for a in args),
                        "hits": [{"doc_id": "d1", "unit_id": "u1", "score": 0.91}],
                    },
                )
            ),
            flush=True,
        )
        return 0

    if command == "relations":
        doc_id = args[1] if len(args) > 1 else ""
        print(
            json.dumps(
                wrap_ok(
                    [],
                    {"duration_ms": 1, "relation_count": 1},
                    {
                        "doc_id": doc_id,
                        "limit": arg_value(args, "--limit"),
                        "relations": [{"doc_id": "d2", "score": 0.87, "unit_count": 4}],
                    },
                )
            ),
            flush=True,
        )
        return 0

    print(f"unknown embed command: {command}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
