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
    if tool == "fetch":
        return fetch(args)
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
                }
            ),
            flush=True,
        )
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


def fetch(args: list[str]) -> int:
    if not args:
        print("missing fetch command", file=sys.stderr)
        return 2
    command = args[0]
    if command == "search":
        query = args[1]
        payload = {
            "query": query,
            "total_estimated": 1,
            "elapsed_ms": 5,
            "source_stats": [{"source": "fake", "hits": 1}],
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
        dry_run = has_flag(args, "--dry-run")
        for identifier in identifiers:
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
        print(json.dumps({"ok": True, "version": "0.1.0-fake"}), flush=True)
        return 0
    print(f"unknown fetch command: {command}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
