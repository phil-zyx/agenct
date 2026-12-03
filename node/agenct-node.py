#!/usr/bin/env python3
"""Unified Agenct Execution Node (PC Node & Cloud Container Node).

Polls Agenct Hub using exclusive lease protocol 2, executes assigned jobs using
local coding agent CLIs (claude / codex / agy / opencode / custom --cmd),
renews leases with live progress, journals results for
crash-safe replay, and submits results + evidence attachments back to Hub.

Security defaults:
  - Sandbox defaults to 'workspace-write' (never full home-directory access).
  - Full host access requires explicitly passing --unsafe-full-access.
  - Zero hardcoded user/org directories.
"""
from __future__ import annotations

from collections import Counter, deque
import argparse
import base64
import fnmatch
import hashlib
import importlib
import ipaddress
import json
import locale
import ntpath
import os
import platform
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from typing import Callable
import urllib.error
import urllib.parse
import urllib.request
import uuid

PROTOCOL_VERSION = "2"
CLI_AGENTS = ("claude", "codex", "agy", "opencode")
VALID_AGENTS = ("auto", *CLI_AGENTS)
VALID_EFFORTS = ("minimal", "low", "medium", "high", "xhigh", "max")
VALID_EXEC_BACKENDS = ("auto", "tmux", "conpty", "wt-tail", "pipe")
VALID_SANDBOX_BACKENDS = ("auto", "bwrap", "seatbelt", "cli-native")
EXEC_BACKEND_ENV = "AGENCT_EXEC_BACKEND"
SANDBOX_BACKEND_ENV = "AGENCT_SANDBOX_BACKEND"
_DEFAULT_MASKED_SECRET_NAMES = (
    ".ssh",
    ".agenct",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".docker",
    os.path.join(".config", "gh"),
    os.path.join(".config", "glab-cli"),
    os.path.join(".config", "git", "credentials"),
    os.path.join(".config", "gcloud"),
    os.path.join(".cargo", "credentials"),
    os.path.join(".cargo", "credentials.toml"),
)
MAX_RESULT_BYTES = 16_000
DEFAULT_NODE_TIMEOUT = 3600
NODE_TIMEOUT_ENV = "AGENCT_NODE_TIMEOUT"
DEFAULT_IDLE_TIMEOUT = 300
NODE_IDLE_TIMEOUT_ENV = "AGENCT_NODE_IDLE_TIMEOUT"
NODE_ALLOW_ELEVATED_ENV = "AGENCT_ALLOW_ELEVATED"
IDLE_WARN_SECS = 60
NODE_STUCK_DETECTION_ENV = "AGENCT_STUCK_DETECTION"
NODE_PROTECT_CONTROL_PATHS_ENV = "AGENCT_PROTECT_CONTROL_PATHS"
NODE_WORKTREE_ISOLATE_ENV = "AGENCT_WORKTREE_ISOLATE"
NODE_VERIFY_CMD_ENV = "AGENCT_VERIFY_CMD"
NODE_VERIFY_RETRIES_ENV = "AGENCT_VERIFY_RETRIES"
NODE_AGY_DEFAULT_MODEL_ENV = "AGENCT_AGY_DEFAULT_MODEL"
DEFAULT_VERIFY_TIMEOUT = 900
DEFAULT_VERIFY_RETRIES = 2
_WORKSPACE_CONTROL_SUBPATHS = (
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    ".agents",
    ".agent",
    ".opencode",
    os.path.join(".cargo", "config.toml"),
    os.path.join(".cargo", "config"),
)
_GIT_CONTROL_SUBPATHS = (
    "hooks",
    "config",
)
STUCK_WINDOW_SIZE = 12
STUCK_REPEAT_THRESHOLD = 5
STUCK_ACTION_ERROR_THRESHOLD = 5
STUCK_PLAIN_REPEAT_THRESHOLD = 8
STUCK_NO_PROGRESS_MIN_STEPS = 20
DEFAULT_STUCK_NO_PROGRESS_SECS = 600
MAX_EVIDENCE_BYTES = 5 * 1024 * 1024
MAX_EVIDENCE_COUNT = 4
_SAFE_MODEL_RE = re.compile(r"^[A-Za-z0-9._:/@][A-Za-z0-9._:/@-]{0,127}$")
_SANDBOX_RANK = {"readonly": 0, "workspace-write": 1, "unsafe-full": 2}
_AGY_READONLY_DENY_RULES = [
    "write_file(*)",
    "unsandboxed(*)",
    "command(git commit)",
    "command(git push)",
    "command(git add)",
    "command(git checkout)",
    "command(git reset)",
    "command(git clean)",
    "command(rm)",
    "command(mv)",
    "command(sed -i)",
]


def _build_agy_readonly_settings(workdir: str, in_dir: str | None = None) -> str:
    allow = [f"read_file({workdir})"]
    if in_dir:
        allow.append(f"read_file({in_dir})")
    return json.dumps(
        {
            "enableTerminalSandbox": True,
            "toolPermission": "proceed-in-sandbox",
            "permissions": {
                "allow": allow,
                "deny": _AGY_READONLY_DENY_RULES,
            },
        },
        separators=(",", ":"),
    )


_AGY_WORKSPACE_SETTINGS = json.dumps(
    {
        "enableTerminalSandbox": True,
        "toolPermission": "proceed-in-sandbox",
    },
    separators=(",", ":"),
)
_OPENCODE_READONLY_PERMISSION = json.dumps(
    {"edit": "deny", "bash": "deny", "external_directory": "deny"},
    separators=(",", ":"),
)
_OPENCODE_WORKSPACE_PERMISSION = json.dumps({"external_directory": "deny"}, separators=(",", ":"))
_OPENCODE_DENIAL_LINE_RE = re.compile(
    r"^\s*!\s*permission requested:.*auto-rejecting",
    re.IGNORECASE | re.MULTILINE,
)

_ANSI_OSC_RE = re.compile(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
_ANSI_CSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
_ANSI_ESC_RE = re.compile(r"\x1b[@-Z\\-_]")
_CTRL_CHARS_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")


def strip_ansi(text: str) -> str:
    """Remove ANSI/VT100 terminal escape codes and stray non-printable control chars."""
    if not text:
        return ""
    cleaned = _ANSI_OSC_RE.sub("", text)
    cleaned = _ANSI_CSI_RE.sub("", cleaned)
    cleaned = _ANSI_ESC_RE.sub("", cleaned)
    cleaned = cleaned.replace("\r\n", "\n").replace("\r", "")
    return _CTRL_CHARS_RE.sub("", cleaned)


_SAFE_SESSION_RE = re.compile(r"^[A-Za-z0-9._-]{4,128}$")


def _valid_session_id(val: object) -> str | None:
    if isinstance(val, str):
        s = val.strip()
        if _SAFE_SESSION_RE.match(s):
            return s
    return None


def _iter_json_events(raw: str):
    for line in raw.splitlines():
        line = line.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(ev, dict) and ("type" in ev or "event" in ev):
            yield ev


def _extract_error_message(err_obj: object, fallback_msg: object = None) -> str:
    if isinstance(err_obj, dict):
        data = err_obj.get("data") if isinstance(err_obj.get("data"), dict) else {}
        msg = data.get("message") or err_obj.get("message") or err_obj.get("name")
        if msg:
            return str(msg)
    elif err_obj:
        return str(err_obj)
    if fallback_msg:
        return str(fallback_msg)
    return ""


def _format_denied_actions(denied: object, prefix: str = "Action denied in headless mode") -> str:
    if not isinstance(denied, list) or not denied:
        return ""
    labels = [
        str(d.get("display_name") or d.get("tool_name") or d.get("tool") or d.get("action") or d)
        if isinstance(d, dict)
        else str(d)
        for d in denied
    ]
    return f"{prefix}: {', '.join(labels)}"


def _combine_stream_body_and_errors(body: str | None, errors: list[str]) -> str:
    clean_body = strip_ansi(body).strip() if body else ""
    clean_err = strip_ansi("\n".join(errors)).strip()
    if clean_body and clean_err:
        return f"{clean_body}\n\n{clean_err}"
    return clean_body or clean_err


def _parse_opencode_stream(raw: str) -> tuple[str | None, str | None, bool]:
    """Extract (final_text, session_id, has_error) from `opencode run --format json`."""
    parsed_any = False
    msg_order: list[str] = []
    msg_texts: dict[str, list[str]] = {}
    errors: list[str] = []
    session_id: str | None = None

    for ev in _iter_json_events(raw):
        parsed_any = True
        part_obj = ev.get("part") if isinstance(ev.get("part"), dict) else {}
        session_id = _valid_session_id(ev.get("sessionID")) or _valid_session_id(part_obj.get("sessionID")) or session_id

        ev_type = ev.get("type")
        if ev_type == "text":
            txt = part_obj.get("text") if isinstance(part_obj.get("text"), str) else ev.get("text")
            if isinstance(txt, str) and txt.strip():
                mid = str(part_obj.get("messageID") or "")
                if mid not in msg_texts:
                    msg_order.append(mid)
                    msg_texts[mid] = []
                msg_texts[mid].append(txt)
        elif ev_type == "error":
            msg = _extract_error_message(ev.get("error"), ev.get("message"))
            if msg:
                errors.append(msg)

    if not parsed_any:
        return None, None, False
    body = "".join(msg_texts[msg_order[-1]]) if msg_order else None
    return _combine_stream_body_and_errors(body, errors), session_id, bool(errors)


def _parse_claude_stream(raw: str) -> tuple[str | None, str | None, bool]:
    """Extract (final_text, session_id, has_error) from `claude -p --output-format stream-json --verbose`."""
    parsed_any = False
    session_id: str | None = None
    result_text: str | None = None
    last_assistant_text: str | None = None
    errors: list[str] = []
    has_err = False

    for ev in _iter_json_events(raw):
        parsed_any = True
        session_id = _valid_session_id(ev.get("session_id")) or session_id
        ev_type = ev.get("type")
        if ev_type == "assistant":
            msg = ev.get("message") if isinstance(ev.get("message"), dict) else {}
            content = msg.get("content") if isinstance(msg.get("content"), list) else []
            texts = [
                blk["text"]
                for blk in content
                if isinstance(blk, dict) and blk.get("type") == "text" and isinstance(blk.get("text"), str)
            ]
            joined = "".join(texts).strip()
            if joined:
                last_assistant_text = joined
        elif ev_type == "result":
            res = ev.get("result")
            if isinstance(res, str) and res.strip():
                result_text = res
            is_error = bool(ev.get("is_error"))
            subtype = str(ev.get("subtype") or "").strip().lower()
            if is_error or subtype.startswith("error"):
                has_err = True
            errs = ev.get("errors")
            if isinstance(errs, list):
                for item in errs:
                    msg = _extract_error_message(item)
                    if msg:
                        errors.append(msg)
            elif ev.get("error"):
                msg = _extract_error_message(ev.get("error"))
                if msg:
                    errors.append(msg)
            denied_msg = _format_denied_actions(ev.get("permission_denials"))
            if denied_msg:
                errors.append(denied_msg)
        elif ev_type == "error":
            has_err = True
            msg = _extract_error_message(ev.get("error"), ev.get("message"))
            if msg:
                errors.append(msg)

    if not parsed_any:
        return None, None, False
    body = result_text if result_text is not None else last_assistant_text
    if errors:
        has_err = True
    return _combine_stream_body_and_errors(body, errors), session_id, has_err


def _parse_codex_stream(raw: str) -> tuple[str | None, str | None, bool]:
    """Extract (final_text, thread_id, has_error) from `codex exec --json` JSONL output."""
    parsed_any = False
    session_id: str | None = None
    last_agent_msg: str | None = None
    errors: list[str] = []
    has_err = False

    for ev in _iter_json_events(raw):
        parsed_any = True
        session_id = _valid_session_id(ev.get("thread_id")) or _valid_session_id(ev.get("session_id")) or session_id
        ev_type = ev.get("type")
        if ev_type == "item.completed":
            item = ev.get("item") if isinstance(ev.get("item"), dict) else {}
            if item.get("type") == "agent_message" and isinstance(item.get("text"), str) and item["text"].strip():
                last_agent_msg = item["text"]
        elif ev_type in ("error", "turn.failed"):
            has_err = True
            msg = _extract_error_message(ev.get("error"), ev.get("message"))
            if msg:
                errors.append(msg)

    if not parsed_any:
        return None, None, False
    return _combine_stream_body_and_errors(last_agent_msg, errors), session_id, has_err or bool(errors)


def _parse_agy_stream(raw: str) -> tuple[str | None, str | None, bool]:
    """Extract (final_text, conversation_id, has_error) from `agy -p ... --output-format stream-json` JSONL."""
    parsed_any = False
    session_id: str | None = None
    chunks: list[str] = []
    saw_tool = False
    result_fallback: str | None = None
    errors: list[str] = []

    for ev in _iter_json_events(raw):
        parsed_any = True
        ev_name = ev.get("event")
        su = ev.get("step_update") if isinstance(ev.get("step_update"), dict) else {}
        res = ev.get("result") if isinstance(ev.get("result"), dict) else {}
        session_id = (
            _valid_session_id(ev.get("conversation_id"))
            or _valid_session_id(su.get("conversation_id"))
            or _valid_session_id(res.get("conversation_id"))
            or session_id
        )
        if ev_name == "step_update":
            stype = su.get("step_type")
            if stype == "tool":
                saw_tool = True
            elif stype == "agent_response":
                txt = su.get("text_delta")
                if isinstance(txt, str) and txt:
                    if saw_tool:
                        chunks = [txt]
                        saw_tool = False
                    else:
                        chunks.append(txt)
        elif ev_name == "result":
            resp_txt = res.get("response")
            if isinstance(resp_txt, str) and resp_txt.strip():
                result_fallback = resp_txt
            res_status = str(res.get("status") or "").strip().upper()
            msg = _extract_error_message(res.get("error"))
            if msg:
                errors.append(msg)
            elif res_status and res_status != "SUCCESS":
                errors.append(f"agy finished with status {res_status}")
            denied_msg = _format_denied_actions(res.get("denied_actions"))
            if denied_msg:
                errors.append(denied_msg)
        elif ev_name == "error" or ev.get("error"):
            msg = _extract_error_message(ev.get("error"), ev.get("message"))
            if msg:
                errors.append(msg)

    if not parsed_any:
        return None, None, False
    body = result_fallback if result_fallback is not None else "".join(chunks)
    return _combine_stream_body_and_errors(body, errors), session_id, bool(errors)


def parse_cli_output(agent: str, raw: str) -> tuple[str | None, str | None]:
    adapter = CLI_ADAPTERS.get(agent)
    if adapter:
        text, sid, _ = adapter.parse_stream(raw)
        return text, sid
    return None, None


def detect_cli_stream_error(agent: str, raw: str, raw_err: str = "") -> bool:
    """Detect stream-reported errors/denials even when CLI exits with code 0."""
    adapter = CLI_ADAPTERS.get(agent)
    parsed_text: str | None = None
    if adapter:
        parsed_text, _, has_err = adapter.parse_stream(raw)
        if has_err:
            return True
    if _OPENCODE_DENIAL_LINE_RE.search(strip_ansi(raw_err)):
        return True
    if parsed_text is None and _OPENCODE_DENIAL_LINE_RE.search(strip_ansi(raw)):
        return True
    return False


_SANDBOX_BLOCK_PATTERNS = (
    re.compile(r"^\s*!\s*(permission requested:.*auto-rejecting.*)$", re.IGNORECASE | re.MULTILINE),
    re.compile(r"(Action denied(?:\s+in\s+headless\s+mode)?\s*:[^\r\n]+)", re.IGNORECASE),
    re.compile(r"(Sandbox blocked[^\r\n]+)", re.IGNORECASE),
    re.compile(r"(Read-only file system[^\r\n]*|Operation not permitted[^\r\n]*|Permission denied[^\r\n]*|Host key verification failed[^\r\n]*|Could not read from remote repository[^\r\n]*)", re.IGNORECASE),
    re.compile(r"([^\r\n]*(?:network_access|outside the workspace|sandbox restriction)[^\r\n]*)", re.IGNORECASE),
)

def _clean_blocked_reason(msg: str) -> str:
    cleaned = " ".join(msg.replace("`", "'").split()).lstrip("! ").rstrip("。.）) ").strip()
    return cleaned[:160]


def detect_sandbox_block(agent: str, raw_out: str, raw_err: str = "", text: str = "") -> str:
    """Return a concise 1-line sandbox/permission block reason when a job failed due to isolation."""
    haystacks = (
        strip_ansi(raw_err),
        text,
        strip_ansi(raw_out),
    )
    for hay in haystacks:
        if not hay:
            continue
        for pat in _SANDBOX_BLOCK_PATTERNS:
            m = pat.search(hay)
            if m:
                msg = _clean_blocked_reason(m.group(1))
                if msg:
                    return msg
        if agent == "opencode" and "rule which prevents you from using this specific tool call" in hay:
            return "OpenCode tool permission blocked directory or command access"
    return ""


def _summarize_opencode_event(ev: dict) -> str:
    ev_type = ev.get("type")
    if ev_type == "tool_use":
        part = ev.get("part") if isinstance(ev.get("part"), dict) else {}
        tool = str(part.get("tool") or "tool")
        state = part.get("state") if isinstance(part.get("state"), dict) else {}
        inp = state.get("input") if isinstance(state.get("input"), dict) else {}
        detail = state.get("title") or inp.get("command") or inp.get("path") or ""
        summary = f"{tool}: {detail}" if detail else tool
        return strip_ansi(str(summary)).strip()
    if ev_type == "text":
        part = ev.get("part") if isinstance(ev.get("part"), dict) else {}
        txt = part.get("text") or ev.get("text") or ""
        return strip_ansi(str(txt)).strip()
    if ev_type == "error":
        return strip_ansi(_extract_error_message(ev.get("error"), ev.get("message")) or "error").strip()
    return ""


def _summarize_claude_event(ev: dict) -> str:
    ev_type = ev.get("type")
    if ev_type == "assistant":
        msg = ev.get("message") if isinstance(ev.get("message"), dict) else {}
        content = msg.get("content") if isinstance(msg.get("content"), list) else []
        for blk in content:
            if not isinstance(blk, dict):
                continue
            if blk.get("type") == "tool_use":
                name = str(blk.get("name") or "tool")
                inp = blk.get("input") if isinstance(blk.get("input"), dict) else {}
                detail = (
                    inp.get("command")
                    or inp.get("file_path")
                    or inp.get("path")
                    or inp.get("pattern")
                    or inp.get("query")
                    or ""
                )
                return strip_ansi(f"{name}: {detail}" if detail else name).strip()
        for blk in content:
            if isinstance(blk, dict) and blk.get("type") == "text" and blk.get("text"):
                return strip_ansi(str(blk["text"])).strip()
        return ""
    if ev_type == "result":
        if ev.get("is_error"):
            return strip_ansi(str(ev.get("result") or ev.get("error") or "error")).strip()
        denied = _format_denied_actions(ev.get("permission_denials"), prefix="Action denied")
        if denied:
            return strip_ansi(denied).strip()
        if isinstance(ev.get("result"), str):
            return strip_ansi(ev["result"]).strip()
        return ""
    if ev_type == "error":
        return strip_ansi(_extract_error_message(ev.get("error"), ev.get("message")) or "error").strip()
    return ""


def _summarize_codex_event(ev: dict) -> str:
    ev_type = ev.get("type")
    if ev_type in ("item.started", "item.completed"):
        item = ev.get("item") if isinstance(ev.get("item"), dict) else {}
        itype = item.get("type")
        if itype == "command_execution":
            cmd = item.get("command") or ""
            return strip_ansi(f"bash: {cmd}" if cmd else "bash").strip()
        if itype == "file_change":
            changes = item.get("changes") if isinstance(item.get("changes"), list) else []
            first_path = ""
            if changes and isinstance(changes[0], dict):
                first_path = str(changes[0].get("path") or "")
            return strip_ansi(f"edit: {first_path}" if first_path else "file_change").strip()
        if itype == "mcp_tool_call":
            tool = item.get("tool") or item.get("server") or "mcp"
            return strip_ansi(str(tool)).strip()
        if itype == "agent_message" and isinstance(item.get("text"), str):
            return strip_ansi(item["text"]).strip()
        return ""
    if ev_type in ("error", "turn.failed"):
        return strip_ansi(_extract_error_message(ev.get("error"), ev.get("message")) or "error").strip()
    return ""


def _summarize_agy_event(ev: dict) -> str:
    ev_name = ev.get("event")
    if ev_name == "step_update":
        su = ev.get("step_update") if isinstance(ev.get("step_update"), dict) else {}
        stype = su.get("step_type")
        if stype == "tool":
            state = str(su.get("state") or "").upper()
            if state == "DONE":
                return ""
            info = su.get("tool_info") if isinstance(su.get("tool_info"), dict) else {}
            name = str(su.get("tool_name") or info.get("name") or "tool")
            parms = info.get("parameters") if isinstance(info.get("parameters"), dict) else {}
            summary = parms.get("toolSummary")
            if isinstance(summary, str) and summary.strip():
                return strip_ansi(summary).strip()
            detail = (
                parms.get("CommandLine")
                or parms.get("Path")
                or parms.get("Query")
                or parms.get("command")
                or parms.get("file_path")
                or parms.get("path")
                or parms.get("query")
                or ""
            )
            return strip_ansi(f"{name}: {detail}" if detail else name).strip()
        return ""
    if ev_name == "result":
        res = ev.get("result") if isinstance(ev.get("result"), dict) else {}
        if res.get("error"):
            return strip_ansi(str(res["error"])).strip()
        denied = _format_denied_actions(res.get("denied_actions"), prefix="Action denied")
        if denied:
            return strip_ansi(denied).strip()
        if isinstance(res.get("response"), str) and res["response"].strip():
            return strip_ansi(res["response"]).strip()
        return ""
    if ev_name == "error" or ev.get("error"):
        return strip_ansi(_extract_error_message(ev.get("error"), ev.get("message")) or "error").strip()
    return ""


_PROGRESS_TOOL_LABELS = {
    "read_file": "查看",
    "view_file": "查看",
    "read": "查看",
    "edit_file": "修改",
    "write_file": "修改",
    "write_to_file": "修改",
    "replace_file_content": "修改",
    "multi_replace_file_content": "修改",
    "edit": "修改",
    "write": "修改",
    "grep_search": "检索",
    "grep": "检索",
    "find_by_name": "检索",
    "glob": "检索",
    "list_dir": "检索",
    "run_command": "执行",
    "bash": "执行",
}


def format_progress_entry(text: str, workdir: str = "", max_chars: int = 84) -> str:
    """Format a raw progress line into a concise, human-readable step without mid-line left clipping."""
    collapsed = " ".join(strip_ansi(text).split())
    if not collapsed:
        return ""

    prefixes: list[str] = []
    if workdir:
        for base in dict.fromkeys((os.path.abspath(workdir), os.path.realpath(workdir))):
            clean_base = base.rstrip("/")
            if clean_base and clean_base != "/":
                prefixes.append(clean_base + "/")

    def _shorten(val: str) -> str:
        out_val = val
        for pfx in prefixes:
            out_val = out_val.replace(pfx, "")
        return out_val

    if ": " in collapsed:
        tool_raw, detail = collapsed.split(": ", 1)
    else:
        tool_raw, detail = collapsed, ""
    tool_key = tool_raw.strip().lower()
    if tool_key == "update_steps":
        return ""
    if tool_key == "exit_plan_mode":
        return "规划完成，开始执行"

    cn_action = _PROGRESS_TOOL_LABELS.get(tool_key)
    if cn_action:
        body = _shorten(detail.strip())
        if cn_action == "执行" and body:
            body = re.sub(r"^cd\s+\S+\s*(?:&&|;)\s*", "", body).strip()
        out = f"{cn_action} {body}".strip() if body else cn_action
    else:
        out = _shorten(collapsed)

    if max_chars >= 4 and len(out) > max_chars:
        out = out[: max_chars - 1].rstrip() + "…"
    return out


def summarize_progress_line(agent: str, raw_line: str) -> str:
    """Turn a raw stdout/stderr line into clean human-readable progress text."""
    stripped = raw_line.strip()
    adapter = CLI_ADAPTERS.get(agent)
    if adapter and stripped.startswith("{"):
        try:
            ev = json.loads(stripped)
        except json.JSONDecodeError:
            ev = None
        if isinstance(ev, dict) and ("type" in ev or "event" in ev):
            return adapter.summarize_event(ev)
    return strip_ansi(raw_line).strip()

EVIDENCE_MIME = {
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".webp": "image/webp",
    ".gif": "image/gif",
    ".pdf": "application/pdf",
    ".txt": "text/plain",
    ".log": "text/plain",
    ".md": "text/markdown",
    ".csv": "text/csv",
    ".json": "application/json",
}


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            try:
                stream.reconfigure(encoding="utf-8", errors="replace")
            except Exception:
                pass


def decode_bytes(raw: bytes | None) -> str:
    if not raw:
        return ""
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        enc = locale.getpreferredencoding(False) or "utf-8"
        return raw.decode(enc, errors="replace")


def truncate_utf8(text: str, max_bytes: int = MAX_RESULT_BYTES) -> str:
    encoded = text.encode("utf-8")
    if len(encoded) <= max_bytes:
        return text
    suffix = "\n\n...(output truncated)"
    budget = max(0, max_bytes - len(suffix.encode("utf-8")))
    return encoded[:budget].decode("utf-8", errors="ignore") + suffix


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse HTTP 3xx redirects so Bearer tokens never leak or downgrade."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_HTTP_OPENER = urllib.request.build_opener(_NoRedirectHandler())
_DIRECT_HTTP_OPENER = urllib.request.build_opener(
    urllib.request.ProxyHandler({}),
    _NoRedirectHandler(),
)


def _host_matches_no_proxy(host: str, port: int | None, no_proxy_raw: str) -> bool:
    if not host or not no_proxy_raw:
        return False
    try:
        ip_obj = ipaddress.ip_address(host)
    except ValueError:
        ip_obj = None

    for raw_entry in no_proxy_raw.split(","):
        entry = raw_entry.strip().lower()
        if not entry:
            continue
        if entry == "*":
            return True
        target = entry
        entry_port: int | None = None
        if entry.startswith("["):
            end = entry.find("]")
            if end != -1:
                inner = entry[1:end]
                rest = entry[end + 1:]
                if rest.startswith(":") and rest[1:].isdigit():
                    entry_port = int(rest[1:])
                target = inner
        elif "/" not in entry and entry.count(":") == 1:
            h_part, p_part = entry.rsplit(":", 1)
            if p_part.isdigit():
                target = h_part
                entry_port = int(p_part)
        if entry_port is not None and port is not None and entry_port != port:
            continue
        if ip_obj is not None and "/" in target:
            try:
                if ip_obj in ipaddress.ip_network(target, strict=False):
                    return True
            except ValueError:
                pass
        if target.startswith("."):
            if host == target[1:] or host.endswith(target):
                return True
        elif "*" in target or "?" in target:
            if fnmatch.fnmatchcase(host, target):
                return True
        elif host == target or host.endswith("." + target):
            return True
    return False


def _should_bypass_proxy(url: str, env: dict[str, str] | None = None) -> bool:
    """Bypass HTTP(S) proxy for private/loopback Hub URLs and NO_PROXY glob/CIDR rules."""
    parsed = urllib.parse.urlparse(url)
    host = (parsed.hostname or "").strip().lower()
    if not host:
        return False
    if host == "localhost" or host.endswith(".localhost"):
        return True
    try:
        ip_obj = ipaddress.ip_address(host)
        if ip_obj.is_private or ip_obj.is_loopback or ip_obj.is_link_local or ip_obj.is_unspecified:
            return True
    except ValueError:
        pass
    eff_env = os.environ if env is None else env
    no_proxy_val = ",".join(v for v in (eff_env.get("no_proxy"), eff_env.get("NO_PROXY")) if v)
    return _host_matches_no_proxy(host, parsed.port, no_proxy_val)

_SCRUBBED_CHILD_ENV_KEYS = (
    "AGENCT_NODE_TOKEN",
    "AGENCT_CLOUD_NODE_TOKEN",
    "AGENCT_MASTER_KEY",
    "AGENCT_MASTER_KEY_FILE",
    "AGENCT_MASTER_KEY_OLD",
    "AGENCT_MASTER_KEY_OLD_FILE",
    "AGENCT_LOGIN_TOKEN",
    "AGENCT_GITLAB_CLIENT_SECRET",
    "AGENCT_GITLAB_CLIENT_SECRET_FILE",
    "AGENCT_GITLAB_WEBHOOK_SECRET",
)

_SANDBOX_SCRUBBED_ENV_KEYS = (
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_PARAMETERS",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "GITLAB_PRIVATE_TOKEN",
    "GLAB_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "NPM_TOKEN",
    "DOCKER_CONFIG",
    "KUBECONFIG",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GPG_AGENT_INFO", "GNUPGHOME", "GIT_CONFIG_COUNT", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM",
    "GIT_EXEC_PATH", "GIT_TEMPLATE_DIR", "GH_CONFIG_DIR", "CI_JOB_TOKEN", "GITEA_TOKEN", "BITBUCKET_TOKEN",
    "AWS_PROFILE", "AWS_SHARED_CREDENTIALS_FILE", "AWS_CONFIG_FILE", "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AZURE_CLIENT_SECRET", "AZURE_ACCESS_TOKEN", "CLOUDSDK_CONFIG", "CLOUDSDK_AUTH_ACCESS_TOKEN",
    "GOOGLE_OAUTH_ACCESS_TOKEN", "NPM_CONFIG_TOKEN", "NODE_AUTH_TOKEN", "YARN_NPM_AUTH_TOKEN",
    "CARGO_REGISTRY_TOKEN", "PYPI_API_TOKEN", "TWINE_PASSWORD", "VAULT_TOKEN", "HF_TOKEN",
    "HUGGING_FACE_HUB_TOKEN", "DOCKER_AUTH_CONFIG",
)
_SCRUBBED_CHILD_UPPER: frozenset[str] = frozenset(k.upper() for k in _SCRUBBED_CHILD_ENV_KEYS)
_SANDBOX_SCRUBBED_UPPER: frozenset[str] = frozenset(k.upper() for k in _SANDBOX_SCRUBBED_ENV_KEYS)


def _should_scrub_sandbox_env_key(upper_key: str) -> bool:
    return (
        upper_key in _SANDBOX_SCRUBBED_UPPER
        or upper_key.startswith(("GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"))
        or (upper_key.startswith("CARGO_REGISTRIES_") and upper_key.endswith("_TOKEN"))
    )


def _build_child_base_env(
    base_env: dict[str, str] | None = None,
    *,
    sandbox: str = "workspace-write",
) -> dict[str, str]:
    env = dict(os.environ if base_env is None else base_env)
    for key in list(env):
        uk = key.upper()
        if uk in _SCRUBBED_CHILD_UPPER or (sandbox != "unsafe-full" and _should_scrub_sandbox_env_key(uk)):
            env.pop(key, None)
    return env


def http_json(
    url: str,
    token: str,
    method: str = "GET",
    body: dict | None = None,
    extra_headers: dict[str, str] | None = None,
    timeout: int = 20,
) -> dict:
    data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
    headers = {
        "Accept": "application/json",
        "Authorization": f"Bearer {token}",
        "X-Agenct-Node-Protocol": PROTOCOL_VERSION,
    }
    if data is not None:
        headers["Content-Type"] = "application/json"
    if extra_headers:
        headers.update(extra_headers)
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = _DIRECT_HTTP_OPENER if _should_bypass_proxy(url) else _HTTP_OPENER
    with opener.open(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def discover_available_agents() -> list[str]:
    """Return all locally available CLI engines in priority order."""
    return [tool for tool in CLI_AGENTS if shutil.which(tool)]


def resolve_node_agents(
    preferred: str = "auto",
    allowed_spec: str = "",
    cmd: str | None = None,
) -> tuple[str, list[str]]:
    """Resolve (default_agent, allowed_agents) for this host.

    - Custom --cmd runs exclusively as 'custom:<cmd>'.
    - Without --agents, an explicit --agent stays pinned to that single engine (safe default),
      while '--agent auto' uses '--agents' if provided or all discovered CLI engines.
    - With '--agents auto' or '--agents claude,codex,...', all listed/discovered engines are enabled.
    """
    if cmd:
        custom = f"custom:{cmd}"
        return custom, [custom]

    pref = (preferred or "auto").strip().lower()
    spec = (allowed_spec or "").strip().lower()
    explicit_pref = pref != "auto" and pref in VALID_AGENTS

    if spec in ("auto", "all"):
        allowed = discover_available_agents()
    elif spec:
        allowed = []
        for item in spec.split(","):
            name = item.strip().lower()
            if name and name != "auto" and name in VALID_AGENTS and name not in allowed:
                allowed.append(name)
        if not allowed:
            allowed = discover_available_agents()
    elif explicit_pref:
        allowed = [pref]
    else:
        allowed = discover_available_agents()

    if explicit_pref:
        if pref not in allowed:
            allowed = [pref, *allowed]
        default_agent = pref
    elif allowed:
        default_agent = allowed[0]
    else:
        default_agent = ""
    return default_agent, allowed


def detect_agent(preferred: str = "auto", cmd: str | None = None) -> str:
    agent, _ = resolve_node_agents(preferred, "", cmd)
    return agent


def select_job_agent(
    requested: object,
    default_agent: str,
    allowed_agents: list[str],
) -> tuple[str | None, str]:
    """Validate Hub-requested engine against this node's local allowlist."""
    raw = str(requested or "").strip().lower()
    if not raw:
        return default_agent, ""
    if raw in allowed_agents:
        return raw, ""
    if raw == "custom" and any(a.startswith("custom:") for a in allowed_agents):
        return next(a for a in allowed_agents if a.startswith("custom:")), ""
    allowed_labels = ", ".join("custom" if a.startswith("custom:") else a for a in allowed_agents)
    return None, f"Requested engine '{raw}' is not enabled on this node (allowed: {allowed_labels})."


def build_env_header(
    kind: str,
    agent: str,
    workdir: str,
    agents: list[str] | None = None,
    *,
    sandbox: str = "workspace-write",
    isolation: str = "",
    allow_elevated: bool = False,
    codex_tmux: bool = False,
    worktree_isolate: bool = False,
) -> str:
    host = re.sub(r"[^A-Za-z0-9._-]", "_", socket.gethostname())[:48]
    os_name = platform.system().lower()
    repos = []
    if os.path.isdir(workdir):
        real_wd = os.path.realpath(os.path.abspath(workdir))
        allow_out = sandbox == "unsafe-full"
        try:
            for name in sorted(os.listdir(real_wd)):
                if name.startswith(".") or not re.fullmatch(r"[A-Za-z0-9._-]+", name):
                    continue
                cand_dir = os.path.join(real_wd, name)
                cand_real = os.path.realpath(cand_dir)
                if not allow_out and not _is_same_or_parent_dir(real_wd, cand_real):
                    continue
                dot_git = os.path.join(cand_real, ".git")
                if os.path.exists(dot_git):
                    if not allow_out and not _is_same_or_parent_dir(real_wd, os.path.realpath(dot_git)):
                        continue
                    repos.append(name)
                if len(repos) >= 20:
                    break
        except OSError:
            pass
    default_label = "custom" if agent.startswith("custom:") else agent
    agent_labels: list[str] = []
    for item in (agents or [agent]):
        lbl = "custom" if item.startswith("custom:") else item
        if lbl and lbl not in agent_labels:
            agent_labels.append(lbl)
    if default_label and default_label not in agent_labels:
        agent_labels.insert(0, default_label)
    sb_clean = sandbox if sandbox in _SANDBOX_RANK else "workspace-write"
    iso_clean = "direct" if sb_clean == "unsafe-full" else isolation.strip().lower()
    extra_flags = []
    if iso_clean:
        extra_flags.append(f"isolation:{iso_clean}")
    if allow_elevated:
        extra_flags.append("elevated:1")
    if codex_tmux and sb_clean == "workspace-write" and iso_clean not in ("bwrap", "seatbelt"):
        extra_flags.append("codex_net:1")
    if worktree_isolate:
        extra_flags.append("worktree:1")
    flag_part = f" | {' | '.join(extra_flags)}" if extra_flags else ""
    repo_part = f" | repos:{','.join(repos)}" if repos else ""
    summary = (
        f"kind:{kind} | os:{os_name} | host:{host} | agent:{default_label}"
        f" | agents:{','.join(agent_labels)} | sandbox:{sb_clean}{flag_part}{repo_part}"
    )
    return summary[:560]


class ExecutionJournal:
    """Crash-safe per-task journal: replays completed submissions, never auto-reruns uncertain jobs."""

    def __init__(self, state_dir: str) -> None:
        self.dir = os.path.join(state_dir, "journal")
        os.makedirs(self.dir, mode=0o700, exist_ok=True)

    def _path(self, task_id: str, rev: int) -> str:
        safe = hashlib.sha256(f"{task_id}:{rev}".encode("utf-8")).hexdigest()[:32]
        return os.path.join(self.dir, f"{safe}.json")

    def write(self, task_id: str, rev: int, record: dict) -> None:
        path = self._path(task_id, rev)
        tmp = f"{path}.tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(record, fh, ensure_ascii=False)
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
        os.replace(tmp, path)

    def remove(self, task_id: str, rev: int) -> None:
        try:
            os.unlink(self._path(task_id, rev))
        except FileNotFoundError:
            pass

    def pending_submissions(self) -> list[dict]:
        out: list[dict] = []
        for name in sorted(os.listdir(self.dir)):
            if not name.endswith(".json"):
                continue
            path = os.path.join(self.dir, name)
            try:
                with open(path, "r", encoding="utf-8") as fh:
                    rec = json.load(fh)
                if rec.get("state") == "ready_to_submit":
                    out.append(rec)
            except Exception:
                continue
        return out


def make_scoped_tempdir(prefix: str, workdir: str | None = None, sandbox: str = "workspace-write") -> str:
    """Create a private temp dir inside workdir when writable to avoid CLI external_directory rejections."""
    if workdir and sandbox != "readonly" and os.path.isdir(workdir):
        try:
            path = tempfile.mkdtemp(prefix=f".{prefix}", dir=workdir)
            os.chmod(path, 0o700)
            return path
        except OSError:
            pass
    path = tempfile.mkdtemp(prefix=prefix)
    os.chmod(path, 0o700)
    return path


def materialize_attachments(
    attachments: list[dict],
    workdir: str | None = None,
    sandbox: str = "workspace-write",
) -> tuple[list[str], str | None]:
    if not attachments:
        return [], None
    temp_dir = make_scoped_tempdir("agenct-in-", workdir, sandbox)
    paths: list[str] = []
    for idx, att in enumerate(attachments[:4]):
        b64 = att.get("data_base64") or ""
        try:
            raw = base64.b64decode(b64, validate=True)
        except Exception:
            continue
        if not raw or len(raw) > MAX_EVIDENCE_BYTES:
            continue
        raw_name = str(att.get("name") or f"file_{idx}")
        safe = re.sub(r"[^A-Za-z0-9._-]", "_", raw_name)[:48].strip("._") or f"file_{idx}"
        target = os.path.join(temp_dir, f"{idx}_{safe}")
        with open(target, "wb") as fh:
            fh.write(raw)
        try:
            os.chmod(target, 0o600)
        except OSError:
            pass
        paths.append(target)
    if not paths:
        shutil.rmtree(temp_dir, ignore_errors=True)
        return [], None
    return paths, temp_dir


def collect_evidence(evidence_dir: str) -> list[dict]:
    if not os.path.isdir(evidence_dir) or os.path.islink(evidence_dir):
        return []
    base_real = os.path.realpath(evidence_dir)
    no_follow = getattr(os, "O_NOFOLLOW", None)
    out: list[dict] = []
    for name in sorted(os.listdir(evidence_dir)):
        ext = os.path.splitext(name)[1].lower()
        mime = EVIDENCE_MIME.get(ext)
        if not mime:
            continue
        full = os.path.join(evidence_dir, name)
        if os.path.islink(full):
            continue
        try:
            real = os.path.realpath(full)
            if os.path.commonpath([base_real, real]) != base_real or real == base_real:
                continue
            if no_follow is not None:
                fd = os.open(full, os.O_RDONLY | no_follow)
                try:
                    st = os.fstat(fd)
                    if not stat.S_ISREG(st.st_mode) or st.st_size <= 0 or st.st_size > MAX_EVIDENCE_BYTES:
                        continue
                    with os.fdopen(fd, "rb") as fh:
                        fd = -1
                        raw = fh.read(MAX_EVIDENCE_BYTES + 1)
                finally:
                    if fd >= 0:
                        os.close(fd)
            else:
                if not os.path.isfile(full) or os.path.getsize(full) > MAX_EVIDENCE_BYTES:
                    continue
                with open(full, "rb") as fh:
                    raw = fh.read(MAX_EVIDENCE_BYTES + 1)
            if not raw or len(raw) > MAX_EVIDENCE_BYTES:
                continue
            out.append({
                "name": name,
                "mime_type": mime,
                "data_base64": base64.b64encode(raw).decode("ascii"),
            })
        except OSError:
            continue
        if len(out) >= MAX_EVIDENCE_COUNT:
            break
    return out


def format_session_title(job: dict) -> str:
    """Build a concise human-readable line-1 session title for headless CLI histories."""
    raw = str(job.get("title") or "").strip()
    if not raw:
        for line in str(job.get("instruction") or "").splitlines():
            cand = line.strip()
            if cand:
                raw = cand
                break
    if not raw:
        raw = str(job.get("task_id") or "Task").strip() or "Task"
    cleaned = " ".join(raw.split()).lstrip("#").strip() or "Task"
    if len(cleaned) > 72:
        cleaned = cleaned[:71].rstrip() + "…"
    role = " ".join(str(job.get("role") or "").split())[:32]
    return f"[Agenct · {role}] {cleaned}" if role else f"[Agenct] {cleaned}"


def build_prompt(
    job: dict,
    input_files: list[str],
    evidence_dir: str,
    workdir: str,
    *,
    sandbox: str = "",
    agent: str = "",
    os_isolated: bool = False,
) -> str:
    parts = [
        format_session_title(job),
        "You are an Agenct execution node handling an assigned task.",
        "Complete the request concisely using available tools and write naturally in concise Markdown (≤10 lines unless detailed output is requested). By default, act within existing authorization and give the conclusion without asking a clarifying question. Only when there are at least two active threads or node receipts that can be followed up on and you cannot uniquely determine which one the user means, ask one clarifying question as the first sentence (e.g. 'Do you mean A or B?') and do not call `dispatch_node` or any other state-changing tool in that turn. Follow the default rule for routine dispatch or when missing details can be reasonably assumed. State the key facts concisely, and include concrete file:line, commits, or links briefly at the end when applicable. Do NOT wrap paragraphs in rigid form labels like 'Approval:'/'Conclusion:'/'Sources:', and avoid bloated essays or large tables unless explicitly requested.",
        "Stay strictly scoped to the instruction; do not inspect unrelated directories or sensitive files (such as ~/.ssh, credentials, or secrets) unless explicitly requested.",
        f"Working directory: {workdir}",
        f"Title: {job.get('title') or ''}",
        f"Instruction:\n{job.get('instruction') or ''}",
    ]
    if job.get("context"):
        parts.append(f"Context:\n{job['context']}")
    if input_files:
        parts.append("Input attachments saved locally:\n" + "\n".join(f"- {p}" for p in input_files))
    adapter = CLI_ADAPTERS.get(agent)
    if sandbox == "readonly":
        if os_isolated:
            parts.append(
                "Read-only OS sandbox is active: the filesystem outside /tmp is mounted read-only; "
                "read-only inspection commands (such as git status/log/diff/show, ls, rg, cat) work normally, "
                "while any file write or modification is blocked by the OS."
            )
        elif adapter and adapter.readonly_disables_shell:
            parts.append(
                "Read-only sandbox is active: file writes and shell commands are disabled; "
                "use built-in read, list, and search tools directly."
            )
        elif agent == "agy":
            parts.append(
                f"Read-only sandbox is active: {workdir} is mounted read-only "
                f"(use absolute paths or 'cd {workdir}' before read-only shell commands like git log/status)."
            )
    if sandbox != "unsafe-full":
        parts.append(
            "Host credentials (~/.ssh, ~/.config/gh, SSH_AUTH_SOCK, git/cloud tokens) are intentionally isolated in this sandbox; "
            "if an action requires host credentials (such as git push or remote SSH), report that clearly instead of probing alternative tokens or credential helpers."
        )
    parts.append(
        f"For text queries, output the final Markdown answer directly without creating files. "
        f"Only save screenshots or downloadable artifact files to {evidence_dir} if explicitly requested."
    )
    return "\n\n".join(parts)


class IdleTimeoutExpired(subprocess.TimeoutExpired):
    """Raised when a child process produces no stdout/stderr output for `idle_timeout` seconds."""


class StuckLoopDetected(Exception):
    """Raised when a child process enters an active repetitive or consecutive-error loop."""

    def __init__(
        self,
        cmd: list[str] | str,
        elapsed: float,
        stdout: bytes | None = None,
        stderr: bytes | None = None,
        *,
        kind: str = "repeated_action",
        reason: str = "",
        sample: str = "",
        count: int = 0,
        window_size: int = STUCK_WINDOW_SIZE,
    ) -> None:
        self.cmd = cmd
        self.elapsed = elapsed
        self.stdout = stdout or b""
        self.stderr = stderr or b""
        self.kind = kind
        self.reason = reason or f"active stuck loop ({kind})"
        self.sample = sample
        self.count = count
        self.window_size = window_size
        super().__init__(self.reason)

    def to_dict(self, *, nudge_attempted: bool = False) -> dict:
        return {
            "kind": self.kind,
            "reason": self.reason,
            "sample": self.sample,
            "count": self.count,
            "window_size": self.window_size,
            "nudge_attempted": bool(nudge_attempted),
        }


def is_stuck_detection_enabled(env: dict[str, str] | None = None) -> bool:
    """Return True unless AGENCT_STUCK_DETECTION explicitly disables loop detection."""
    eff_env = os.environ if env is None else env
    raw = (eff_env.get(NODE_STUCK_DETECTION_ENV) or "").strip().lower()
    return raw not in ("0", "false", "no", "off")


def is_protect_control_paths_enabled(env: dict[str, str] | None = None) -> bool:
    """Return True unless AGENCT_PROTECT_CONTROL_PATHS explicitly disables control-path ro overlays."""
    eff_env = os.environ if env is None else env
    raw = (eff_env.get(NODE_PROTECT_CONTROL_PATHS_ENV) or "").strip().lower()
    return raw not in ("0", "false", "no", "off")


_WRITE_TOOL_NAMES = frozenset({
    "edit_file",
    "write_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
    "edit",
    "write",
    "notebookedit",
    "file_change",
    "apply_patch",
})
_STUCK_RANGE_KEYS = ("StartLine", "EndLine", "ByteOffset", "offset", "limit", "start_line", "end_line")
_STUCK_CONTENT_KEYS = (
    "Target",
    "Replacement",
    "Content",
    "content",
    "old_string",
    "new_string",
    "oldString",
    "newString",
    "TargetContent",
    "ReplacementContent",
    "ReplacementChunks",
    "patch",
)
_HEX_ADDR_RE = re.compile(r"\b0x[0-9a-fA-F]{6,}\b")
_ISO_TS_RE = re.compile(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b")
_PLAIN_TOOL_RE = re.compile(
    r"^(read_file|view_file|read|edit_file|write_file|write_to_file|replace_file_content|"
    r"multi_replace_file_content|edit|write|grep_search|grep|find_by_name|glob|list_dir|"
    r"run_command|bash)\s*:\s*(.+)$",
    re.IGNORECASE,
)
_PLAIN_ERROR_RE = re.compile(
    r"(?:^(?:error(?:\[[A-Z0-9]+\])?|fatal|panic|traceback|exception|err!|failed|"
    r"permission denied|operation not permitted|command not found)\b[:\s]|"
    r"traceback \(most recent call last\):|"
    r"\b(?:permission denied|operation not permitted|read-only file system|action denied|"
    r"no such file or directory|command not found|eacces|enoent|econnrefused)\b|"
    r"(?:syntaxerror|typeerror|valueerror|runtimeerror|assertionerror):|"
    r"\bexit(?:ed with)? code [1-9]\d*)",
    re.IGNORECASE,
)
_PLAIN_OK_SUFFIX_RE = re.compile(r"(?:\.\.\.\s*ok$|\b0\s+(?:errors?|failed)\b)", re.IGNORECASE)


def _normalize_stuck_text(text: str) -> str:
    collapsed = " ".join(strip_ansi(text).split())
    if not collapsed:
        return ""
    masked = _ISO_TS_RE.sub("<TS>", collapsed)
    return _HEX_ADDR_RE.sub("<HEX>", masked)


def _build_tool_signature(tool_name: str, params: dict | None = None) -> tuple[str, str, bool]:
    """Build (signature, display_sample, is_write) preserving range/edit diffs so sequential work stays distinct."""
    norm_tool = tool_name.strip().lower() or "tool"
    is_write = norm_tool in _WRITE_TOOL_NAMES
    p = params if isinstance(params, dict) else {}
    cmd_val = p.get("CommandLine") or p.get("command") or p.get("cmd") or ""
    path_val = p.get("Path") or p.get("file_path") or p.get("path") or p.get("TargetFile") or ""
    query_val = p.get("Query") or p.get("query") or p.get("pattern") or ""
    primary = " ".join(strip_ansi(str(cmd_val or path_val or query_val or p.get("toolSummary") or "")).split())

    extras: list[str] = []
    for k in _STUCK_RANGE_KEYS:
        if k in p and p[k] is not None and p[k] != "":
            extras.append(f"{k}={p[k]}")
    content_parts: list[str] = []
    for k in _STUCK_CONTENT_KEYS:
        if k in p and p[k] is not None and p[k] != "":
            val = p[k]
            raw_val = val if isinstance(val, str) else json.dumps(val, sort_keys=True, ensure_ascii=False)
            if raw_val:
                content_parts.append(f"{k}={raw_val}")
    if content_parts:
        digest = hashlib.sha1("\n".join(content_parts).encode("utf-8", errors="ignore")).hexdigest()[:10]
        extras.append(f"c={digest}")
    elif not primary and p:
        digest = hashlib.sha1(
            json.dumps(p, sort_keys=True, ensure_ascii=False, default=str).encode("utf-8", errors="ignore")
        ).hexdigest()[:10]
        extras.append(f"p={digest}")

    sig = f"{norm_tool}|{primary[:200]}|{','.join(extras)}"
    sample_body = primary[:140]
    sample = f"{tool_name}: {sample_body}" if sample_body else tool_name
    return sig, sample[:160], is_write


def _extract_claude_tool_result_text(content_obj: object) -> str:
    if isinstance(content_obj, str):
        return content_obj
    if isinstance(content_obj, list):
        parts: list[str] = []
        for item in content_obj:
            if isinstance(item, dict) and isinstance(item.get("text"), str):
                parts.append(item["text"])
            elif isinstance(item, str):
                parts.append(item)
        return " ".join(parts)
    return ""


class StuckLoopDetector:
    """Sliding-window detector for active repetitive tool calls, errors, and zero-progress loops."""

    def __init__(
        self,
        *,
        agent: str = "",
        window_size: int = STUCK_WINDOW_SIZE,
        repeat_threshold: int = STUCK_REPEAT_THRESHOLD,
        action_error_threshold: int = STUCK_ACTION_ERROR_THRESHOLD,
        plain_repeat_threshold: int = STUCK_PLAIN_REPEAT_THRESHOLD,
        no_progress_secs: float = DEFAULT_STUCK_NO_PROGRESS_SECS,
        no_progress_min_steps: int = STUCK_NO_PROGRESS_MIN_STEPS,
        started_at: float | None = None,
    ) -> None:
        self.agent = agent.strip().lower()
        self.window_size = max(2, int(window_size))
        self.repeat_threshold = max(2, int(repeat_threshold))
        self.action_error_threshold = max(2, int(action_error_threshold))
        self.plain_repeat_threshold = max(2, int(plain_repeat_threshold))
        self.no_progress_secs = max(0.0, float(no_progress_secs))
        self.no_progress_min_steps = max(1, int(no_progress_min_steps))
        self._window: deque[tuple[str, str, str]] = deque(maxlen=self.window_size)
        self._seen_dedup_ids: set[str] = set()
        self._seen_targets: set[str] = set()
        self._pending_action: tuple[str, str, bool] | None = None
        self._pending_action_errored = False
        self._action_error_streak = 0
        self._steps_since_progress = 0
        self._last_effective_progress = time.monotonic() if started_at is None else started_at
        self._last_plain_sig = ""
        self._plain_repeat_streak = 0
        self._last_sample = ""

    def reset_for_recovery(self, now: float | None = None) -> None:
        """Reset sliding window and streaks after an in-band corrective prompt is injected."""
        self._window.clear()
        self._pending_action = None
        self._pending_action_errored = False
        self._action_error_streak = 0
        self._steps_since_progress = 0
        self._last_plain_sig = ""
        self._plain_repeat_streak = 0
        self._last_effective_progress = time.monotonic() if now is None else now

    def _claim_dedup(self, dedup_id: str | None) -> bool:
        if not dedup_id:
            return True
        if dedup_id in self._seen_dedup_ids:
            return False
        if len(self._seen_dedup_ids) >= 5000:
            self._seen_dedup_ids.clear()
        self._seen_dedup_ids.add(dedup_id)
        return True

    def _extract_json_observations(self, ev: dict) -> list[dict]:
        obs: list[dict] = []
        ev_name = ev.get("event")
        ev_type = ev.get("type")

        # 1. agy stream-json
        if ev_name is not None:
            if ev_name == "step_update":
                su = ev.get("step_update") if isinstance(ev.get("step_update"), dict) else {}
                if su.get("step_type") == "tool":
                    state = str(su.get("state") or "").upper()
                    info = su.get("tool_info") if isinstance(su.get("tool_info"), dict) else {}
                    name = str(su.get("tool_name") or info.get("name") or "tool")
                    parms = info.get("parameters") if isinstance(info.get("parameters"), dict) else {}
                    step_idx = su.get("step_index")
                    err_msg = _extract_error_message(su.get("error"), info.get("error"))
                    is_err_state = state in ("ERROR", "FAILED") or bool(err_msg)
                    if state != "DONE" or is_err_state:
                        act_id = f"agy-act:{step_idx}" if step_idx is not None else None
                        if self._claim_dedup(act_id):
                            sig, sample, is_write = _build_tool_signature(name, parms)
                            obs.append({"kind": "action", "sig": sig, "sample": sample, "is_write": is_write})
                    if is_err_state:
                        err_id = f"agy-err:{step_idx}" if step_idx is not None else None
                        if self._claim_dedup(err_id):
                            raw_err = err_msg or f"{name} {state.lower()}"
                            norm_err = _normalize_stuck_text(raw_err)
                            obs.append({
                                "kind": "error",
                                "sig": f"err|{norm_err[:200]}",
                                "sample": raw_err[:160],
                                "structured_err": True,
                            })
            elif ev_name == "result":
                res = ev.get("result") if isinstance(ev.get("result"), dict) else {}
                res_status = str(res.get("status") or "").strip().upper()
                err_msg = _extract_error_message(res.get("error")) or _format_denied_actions(res.get("denied_actions"))
                if not err_msg and res_status and res_status != "SUCCESS":
                    err_msg = f"agy finished with status {res_status}"
                if err_msg:
                    norm_err = _normalize_stuck_text(err_msg)
                    obs.append({
                        "kind": "error",
                        "sig": f"err|{norm_err[:200]}",
                        "sample": err_msg[:160],
                        "structured_err": True,
                    })
            elif ev_name == "error" or ev.get("error"):
                err_msg = _extract_error_message(ev.get("error"), ev.get("message")) or "error"
                norm_err = _normalize_stuck_text(err_msg)
                obs.append({
                    "kind": "error",
                    "sig": f"err|{norm_err[:200]}",
                    "sample": err_msg[:160],
                    "structured_err": True,
                })
            return obs

        # 2. claude / codex / opencode stream-json
        if ev_type == "assistant":
            msg = ev.get("message") if isinstance(ev.get("message"), dict) else {}
            content = msg.get("content") if isinstance(msg.get("content"), list) else []
            for blk in content:
                if not isinstance(blk, dict) or blk.get("type") != "tool_use":
                    continue
                cid = blk.get("id")
                act_id = f"cl-act:{cid}" if cid else None
                if not self._claim_dedup(act_id):
                    continue
                name = str(blk.get("name") or "tool")
                inp = blk.get("input") if isinstance(blk.get("input"), dict) else {}
                sig, sample, is_write = _build_tool_signature(name, inp)
                obs.append({"kind": "action", "sig": sig, "sample": sample, "is_write": is_write})
        elif ev_type == "user":
            msg = ev.get("message") if isinstance(ev.get("message"), dict) else {}
            content = msg.get("content") if isinstance(msg.get("content"), list) else []
            for blk in content:
                if not isinstance(blk, dict) or blk.get("type") != "tool_result" or not blk.get("is_error"):
                    continue
                cid = blk.get("tool_use_id")
                err_id = f"cl-err:{cid}" if cid else None
                if not self._claim_dedup(err_id):
                    continue
                err_msg = _extract_claude_tool_result_text(blk.get("content")) or "tool error"
                norm_err = _normalize_stuck_text(err_msg)
                obs.append({
                    "kind": "error",
                    "sig": f"err|{norm_err[:200]}",
                    "sample": strip_ansi(err_msg).strip()[:160],
                    "structured_err": True,
                })
        elif ev_type == "result":
            is_err = bool(ev.get("is_error")) or str(ev.get("subtype") or "").strip().lower().startswith("error")
            err_msg = ""
            if isinstance(ev.get("errors"), list) and ev["errors"]:
                err_msg = _extract_error_message(ev["errors"][0])
            elif ev.get("error"):
                err_msg = _extract_error_message(ev.get("error"))
            elif ev.get("permission_denials"):
                err_msg = _format_denied_actions(ev.get("permission_denials"))
            elif is_err:
                err_msg = str(ev.get("result") or "result error")
            if err_msg:
                norm_err = _normalize_stuck_text(err_msg)
                obs.append({
                    "kind": "error",
                    "sig": f"err|{norm_err[:200]}",
                    "sample": strip_ansi(err_msg).strip()[:160],
                    "structured_err": True,
                })
        elif ev_type in ("item.started", "item.completed"):
            item = ev.get("item") if isinstance(ev.get("item"), dict) else {}
            itype = item.get("type")
            item_id = item.get("id")
            if itype == "command_execution":
                cmd = str(item.get("command") or "")
                act_id = f"cx-act:{item_id}" if item_id else None
                if self._claim_dedup(act_id):
                    sig, sample, is_write = _build_tool_signature("bash", {"command": cmd})
                    obs.append({"kind": "action", "sig": sig, "sample": sample, "is_write": is_write})
                if ev_type == "item.completed":
                    exit_code = item.get("exit_code")
                    status = str(item.get("status") or "").strip().lower()
                    item_err = _extract_error_message(item.get("error"))
                    if (isinstance(exit_code, int) and exit_code != 0) or status in ("failed", "error") or item_err:
                        err_id = f"cx-err:{item_id}" if item_id else None
                        if self._claim_dedup(err_id):
                            raw_err = item_err or str(item.get("aggregated_output") or "").strip() or (
                                f"command failed (exit={exit_code}): {cmd}"
                            )
                            norm_err = _normalize_stuck_text(raw_err)
                            obs.append({
                                "kind": "error",
                                "sig": f"err|{norm_err[:200]}",
                                "sample": strip_ansi(raw_err).strip()[:160],
                                "structured_err": True,
                            })
            elif itype == "mcp_tool_call":
                tool = str(item.get("tool") or item.get("server") or "mcp")
                args_obj = item.get("arguments") if isinstance(item.get("arguments"), dict) else {}
                act_id = f"cx-act:{item_id}" if item_id else None
                if self._claim_dedup(act_id):
                    sig, sample, is_write = _build_tool_signature(tool, args_obj)
                    obs.append({"kind": "action", "sig": sig, "sample": sample, "is_write": is_write})
                if ev_type == "item.completed":
                    status = str(item.get("status") or "").strip().lower()
                    item_err = _extract_error_message(item.get("error"))
                    if status in ("failed", "error") or item_err:
                        err_id = f"cx-err:{item_id}" if item_id else None
                        if self._claim_dedup(err_id):
                            raw_err = item_err or f"{tool} failed"
                            norm_err = _normalize_stuck_text(raw_err)
                            obs.append({
                                "kind": "error",
                                "sig": f"err|{norm_err[:200]}",
                                "sample": strip_ansi(raw_err).strip()[:160],
                                "structured_err": True,
                            })
            elif itype == "file_change" and ev_type == "item.completed":
                act_id = f"cx-act:{item_id}" if item_id else None
                if self._claim_dedup(act_id):
                    changes = item.get("changes") if isinstance(item.get("changes"), list) else []
                    paths = [str(c.get("path") or "") for c in changes if isinstance(c, dict) and c.get("path")]
                    sig, sample, _ = _build_tool_signature(
                        "file_change", {"path": ", ".join(paths), "Content": json.dumps(changes, sort_keys=True)}
                    )
                    obs.append({"kind": "action", "sig": sig, "sample": sample, "is_write": True})
        elif ev_type == "tool_use":
            part = ev.get("part") if isinstance(ev.get("part"), dict) else {}
            tool = str(part.get("tool") or "tool")
            state = part.get("state") if isinstance(part.get("state"), dict) else {}
            inp = state.get("input") if isinstance(state.get("input"), dict) else {}
            call_id = part.get("callID") or part.get("id")
            act_id = f"oc-act:{call_id}" if call_id else None
            if self._claim_dedup(act_id):
                sig, sample, is_write = _build_tool_signature(tool, inp)
                obs.append({"kind": "action", "sig": sig, "sample": sample, "is_write": is_write})
            st_status = str(state.get("status") or "").strip().lower()
            st_err = _extract_error_message(state.get("error"))
            if st_status in ("error", "failed") or st_err:
                err_id = f"oc-err:{call_id}" if call_id else None
                if self._claim_dedup(err_id):
                    raw_err = st_err or f"{tool} {st_status}"
                    norm_err = _normalize_stuck_text(raw_err)
                    obs.append({
                        "kind": "error",
                        "sig": f"err|{norm_err[:200]}",
                        "sample": strip_ansi(raw_err).strip()[:160],
                        "structured_err": True,
                    })
        elif ev_type in ("error", "turn.failed"):
            err_msg = _extract_error_message(ev.get("error"), ev.get("message")) or "error"
            norm_err = _normalize_stuck_text(err_msg)
            obs.append({
                "kind": "error",
                "sig": f"err|{norm_err[:200]}",
                "sample": strip_ansi(err_msg).strip()[:160],
                "structured_err": True,
            })
        return obs

    def _record_observation(self, obs: dict, now: float) -> dict | None:
        kind = obs["kind"]
        sig = obs["sig"]
        sample = obs["sample"]
        if sample:
            self._last_sample = sample

        if kind == "action":
            self._last_plain_sig = ""
            self._plain_repeat_streak = 0
            if self._pending_action is not None and not self._pending_action_errored:
                self._action_error_streak = 0
                if self._pending_action[2]:
                    kept = [item for item in self._window if item[0] != "action"]
                    self._window.clear()
                    self._window.extend(kept)
            is_novel = sig not in self._seen_targets
            if is_novel:
                if len(self._seen_targets) >= 10_000:
                    self._seen_targets.clear()
                self._seen_targets.add(sig)
                self._steps_since_progress = 0
                self._last_effective_progress = now
            else:
                self._steps_since_progress += 1
            is_novel_write = bool(obs.get("is_write")) and is_novel
            self._pending_action = (sig, sample, is_novel_write)
            self._pending_action_errored = False
            self._window.append(("action", sig, sample))
        else:
            if obs.get("structured_err"):
                self._pending_action_errored = True
                self._action_error_streak += 1
            elif not self._pending_action_errored:
                self._pending_action_errored = True
                self._action_error_streak += 1
            self._steps_since_progress += 1
            self._window.append(("error", sig, sample))

        return self._evaluate_window(now)

    def _evaluate_window(self, now: float) -> dict | None:
        action_counts = Counter(sig for kind, sig, _ in self._window if kind == "action")
        if action_counts:
            top_sig, top_count = action_counts.most_common(1)[0]
            if top_count >= self.repeat_threshold:
                top_sample = next((s for k, sg, s in reversed(self._window) if k == "action" and sg == top_sig), "")
                return {
                    "kind": "repeated_action",
                    "reason": f"same tool/command repeated {top_count} times within last {self.window_size} events",
                    "sample": top_sample,
                    "count": top_count,
                    "window_size": self.window_size,
                }

        error_counts = Counter(sig for kind, sig, _ in self._window if kind == "error")
        if error_counts:
            top_sig, top_count = error_counts.most_common(1)[0]
            if top_count >= self.repeat_threshold:
                top_sample = next((s for k, sg, s in reversed(self._window) if k == "error" and sg == top_sig), "")
                return {
                    "kind": "repeated_error",
                    "reason": f"same error repeated {top_count} times within last {self.window_size} events",
                    "sample": top_sample,
                    "count": top_count,
                    "window_size": self.window_size,
                }

        if self._action_error_streak >= self.action_error_threshold:
            return {
                "kind": "consecutive_action_error",
                "reason": f"{self._action_error_streak} consecutive failing actions/errors without recovery",
                "sample": self._last_sample,
                "count": self._action_error_streak,
                "window_size": self.window_size,
            }

        return self.check_time(now)

    def check_time(self, now: float | None = None) -> dict | None:
        if self.no_progress_secs <= 0 or self._steps_since_progress < self.no_progress_min_steps:
            return None
        ts = time.monotonic() if now is None else now
        stalled_for = ts - self._last_effective_progress
        if stalled_for >= self.no_progress_secs:
            return {
                "kind": "no_progress",
                "reason": (
                    f"no effective progress across {self._steps_since_progress} steps "
                    f"for {int(stalled_for)}s"
                ),
                "sample": self._last_sample,
                "count": self._steps_since_progress,
                "window_size": self.window_size,
            }
        return None

    def feed_line(self, raw_line: str, *, is_stderr: bool = False, now: float | None = None) -> dict | None:
        """Ingest one stdout/stderr line and return stuck metadata dict when a loop threshold triggers."""
        ts = time.monotonic() if now is None else now
        stripped = raw_line.strip()
        if not stripped:
            return self.check_time(ts)

        if stripped.startswith("{"):
            try:
                ev = json.loads(stripped)
            except json.JSONDecodeError:
                ev = None
            if isinstance(ev, dict) and ("type" in ev or "event" in ev):
                for item in self._extract_json_observations(ev):
                    hit = self._record_observation(item, ts)
                    if hit is not None:
                        return hit
                return self.check_time(ts)

        plain_clean = " ".join(strip_ansi(raw_line).split())
        if not plain_clean:
            return self.check_time(ts)

        m_tool = _PLAIN_TOOL_RE.match(plain_clean)
        if m_tool:
            tool_name, detail = m_tool.group(1), m_tool.group(2).strip()
            sig, sample, is_write = _build_tool_signature(tool_name, {"command": detail})
            return self._record_observation({"kind": "action", "sig": sig, "sample": sample, "is_write": is_write}, ts)

        if _PLAIN_ERROR_RE.search(plain_clean) and not _PLAIN_OK_SUFFIX_RE.search(plain_clean):
            norm_err = _normalize_stuck_text(plain_clean)
            return self._record_observation(
                {
                    "kind": "error",
                    "sig": f"err|{norm_err[:200]}",
                    "sample": plain_clean[:160],
                    "structured_err": False,
                },
                ts,
            )

        _ = is_stderr
        if len(plain_clean) > 4:
            norm_plain = _normalize_stuck_text(plain_clean)
            if norm_plain and norm_plain == self._last_plain_sig:
                self._plain_repeat_streak += 1
            else:
                self._last_plain_sig = norm_plain
                self._plain_repeat_streak = 1 if norm_plain else 0
            if self._plain_repeat_streak >= self.plain_repeat_threshold:
                self._last_sample = plain_clean[:160]
                return {
                    "kind": "repeated_action",
                    "reason": f"identical output line repeated {self._plain_repeat_streak} times",
                    "sample": plain_clean[:160],
                    "count": self._plain_repeat_streak,
                    "window_size": self.window_size,
                }
        return self.check_time(ts)


def _kill_process_group(pid: int, sig: int) -> None:
    if hasattr(os, "killpg"):
        try:
            os.killpg(pid, sig)
        except ProcessLookupError:
            pass
        except PermissionError:
            pass
    else:
        try:
            os.kill(pid, sig)
        except OSError:
            pass


def is_windows(system: str | None = None) -> bool:
    """Return True only on native Windows (never on Linux, macOS, or WSL2)."""
    sys_name = (platform.system() if system is None else system).strip().lower()
    return sys_name.startswith("win")


def is_wsl2(
    system: str | None = None,
    release: str | None = None,
    env: dict[str, str] | None = None,
) -> bool:
    """Return True when running inside WSL2 on Linux."""
    if is_windows(system):
        return False
    sys_name = (platform.system() if system is None else system).strip().lower()
    if sys_name != "linux":
        return False
    rel = (platform.release() if release is None else release).lower()
    eff_env = os.environ if env is None else env
    return "microsoft" in rel or bool(eff_env.get("WSL_DISTRO_NAME")) or bool(eff_env.get("WSL_INTEROP"))


def get_runs_dir(system: str | None = None, env: dict[str, str] | None = None) -> str:
    """Return execution log directory: %USERPROFILE%\\.agenct\\runs on Windows, /tmp/agenct-runs on POSIX."""
    eff_env = os.environ if env is None else env
    if is_windows(system):
        profile = (eff_env.get("USERPROFILE") or "").strip() or os.path.expanduser("~")
        if "\\" in profile or (len(profile) >= 2 and profile[1] == ":"):
            return ntpath.join(profile, ".agenct", "runs")
        return os.path.join(profile, ".agenct", "runs")
    return os.path.join(tempfile.gettempdir(), "agenct-runs")


def _sanitize_task_label(task_id: str) -> str:
    cleaned = re.sub(r"[^A-Za-z0-9._-]", "_", str(task_id or "").strip()).strip("._-")
    return (cleaned or "task")[:40]


_WT_ALLOWED_SHELLS = ("pwsh", "powershell.exe")


def resolve_wt_shell(*, which: Callable[[str], str | None] | None = None) -> str:
    """Prefer PowerShell 7 (`pwsh`) when available, otherwise fall back to Windows `powershell.exe`."""
    which_fn = which or shutil.which
    if which_fn("pwsh") or which_fn("pwsh.exe"):
        return "pwsh"
    return "powershell.exe"


def build_wt_tail_argv(
    wt_bin: str,
    task_id: str,
    log_path: str,
    *,
    shell_bin: str | None = None,
) -> list[str]:
    """Build strictly whitelisted Windows Terminal tail command argv."""
    if not wt_bin or "\n" in log_path or "\r" in log_path or "\x00" in log_path:
        raise ValueError("Invalid wt-tail arguments")
    eff_shell = resolve_wt_shell() if shell_bin is None else shell_bin.strip()
    if eff_shell not in _WT_ALLOWED_SHELLS:
        raise ValueError(f"Unsupported wt-tail shell: {eff_shell}")
    safe_task = _sanitize_task_label(task_id)
    if any(ch in log_path for ch in (" ", "\t", "'", '"', ";", "|", "&", "$", "`", "(", ")")):
        escaped = log_path.replace("'", "''")
        ps_cmd = f"Get-Content -Wait '{escaped}'"
    else:
        ps_cmd = f"Get-Content -Wait {log_path}"
    return [
        wt_bin,
        "-w",
        "0",
        "new-tab",
        "--title",
        f"agenct:{safe_task}",
        eff_shell,
        "-NoExit",
        "-Command",
        ps_cmd,
    ]


def probe_tmux(
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
    socket_path: str | None = None,
) -> bool:
    """Probe whether tmux is installed and its server socket is usable on POSIX/WSL2."""
    if is_windows(system):
        return False
    which_fn = which or shutil.which
    tmux_bin = which_fn("tmux")
    if not tmux_bin:
        return False
    run_fn = runner or subprocess.run
    try:
        ver = run_fn([tmux_bin, "-V"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3)
        if ver.returncode != 0:
            return False
        ls_cmd = [tmux_bin, "-S", socket_path, "list-sessions"] if socket_path else [tmux_bin, "list-sessions"]
        ls_res = run_fn(ls_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3)
        if ls_res.returncode == 0:
            return True
        combined = (decode_bytes(ls_res.stdout) + "\n" + decode_bytes(ls_res.stderr)).lower()
        for err_marker in (
            "unsafe permissions",
            "operation not permitted",
            "permission denied",
            "can't create socket",
            "cannot create socket",
        ):
            if err_marker in combined:
                return False
        return True
    except Exception:
        return False


def probe_conpty(
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    import_module: Callable[[str], object] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
) -> str | None:
    """Probe Windows ConPTY provider ('pywinpty' or 'node-pty'); returns None on non-Windows or failure."""
    if not is_windows(system):
        return None
    imp = import_module or importlib.import_module
    try:
        mod = imp("winpty")
        if hasattr(mod, "PtyProcess") or hasattr(mod, "PTY"):
            return "pywinpty"
    except Exception:
        pass
    which_fn = which or shutil.which
    node_bin = which_fn("node")
    if node_bin:
        run_fn = runner or subprocess.run
        try:
            res = run_fn(
                [node_bin, "-e", "require.resolve('node-pty')"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=3,
            )
            if res.returncode == 0:
                return "node-pty"
        except Exception:
            pass
    return None


def probe_wt_exe(
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
) -> str | None:
    """Probe native Windows wt.exe availability (rejects non-Windows/WSL2 /mnt/ paths and broken Store aliases)."""
    if not is_windows(system):
        return None
    which_fn = which or shutil.which
    wt_bin = which_fn("wt.exe") or which_fn("wt")
    if not wt_bin:
        return None
    if wt_bin.replace("\\", "/").lower().startswith("/mnt/"):
        return None
    run_fn = runner or subprocess.run
    try:
        res = run_fn([wt_bin, "--version"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3)
        if res.returncode != 0:
            return None
        return wt_bin
    except Exception:
        return None


_WRAPPER_SCRIPT = r"""
import json, os, subprocess, sys, threading

run_dir = sys.argv[1]
spec_path = os.path.join(run_dir, "spec.json")
with open(spec_path, "r", encoding="utf-8") as fh:
    spec = json.load(fh)
try:
    os.unlink(spec_path)
except OSError:
    pass

stdout_path = os.path.join(run_dir, "stdout.log")
stderr_path = os.path.join(run_dir, "stderr.log")
pid_path = os.path.join(run_dir, "child.pid")
exit_path = os.path.join(run_dir, "exit.code")

popen_kwargs = dict(
    shell=bool(spec.get("shell")),
    cwd=spec["cwd"],
    env=spec["env"],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
)
if os.name != "nt":
    popen_kwargs["start_new_session"] = True
else:
    popen_kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)

proc = subprocess.Popen(spec["argv"], **popen_kwargs)
pid_tmp = pid_path + ".tmp"
with open(pid_tmp, "w", encoding="utf-8") as fh:
    fh.write(str(proc.pid))
os.replace(pid_tmp, pid_path)

def pump(stream, log_path, mirror):
    if stream is None:
        return
    fd = stream.fileno()
    with open(log_path, "ab", buffering=0) as log_fh:
        while True:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            log_fh.write(chunk)
            if mirror is not None:
                try:
                    mirror.write(chunk)
                    mirror.flush()
                except Exception:
                    pass

t_out = threading.Thread(
    target=pump, args=(proc.stdout, stdout_path, getattr(sys.stdout, "buffer", None)), daemon=True
)
t_err = threading.Thread(
    target=pump, args=(proc.stderr, stderr_path, getattr(sys.stderr, "buffer", None)), daemon=True
)
t_out.start()
t_err.start()
rc = proc.wait()
t_out.join(timeout=2)
t_err.join(timeout=2)

exit_tmp = exit_path + ".tmp"
with open(exit_tmp, "w", encoding="utf-8") as fh:
    fh.write(str(rc))
os.replace(exit_tmp, exit_path)
sys.exit(rc)
"""

_NODE_PTY_HOST_SCRIPT = r"""
const pty = require("node-pty");
const pyExe = process.argv[2];
const wrapperPath = process.argv[3];
const runDir = process.argv[4];
const cwd = process.argv[5] || process.cwd();
const term = pty.spawn(pyExe, [wrapperPath, runDir], {
  name: "xterm-color",
  cols: 120,
  rows: 30,
  cwd,
  env: process.env,
});
term.onData(() => {});
term.onExit(({ exitCode }) => {
  process.exit(typeof exitCode === "number" ? exitCode : 0);
});
"""


def _prepare_wrapper_run_dir(
    runs_dir: str,
    prefix: str,
    argv: list[str] | str,
    *,
    shell: bool,
    cwd: str,
    env: dict[str, str],
) -> tuple[str, str, str, str]:
    os.makedirs(runs_dir, exist_ok=True)
    run_dir = tempfile.mkdtemp(prefix=f"{prefix}-", dir=runs_dir)
    try:
        os.chmod(run_dir, 0o700)
    except OSError:
        pass
    spec_path = os.path.join(run_dir, "spec.json")
    wrapper_path = os.path.join(run_dir, "wrapper.py")
    stdout_path = os.path.join(run_dir, "stdout.log")
    stderr_path = os.path.join(run_dir, "stderr.log")
    with open(spec_path, "w", encoding="utf-8") as fh:
        json.dump({"argv": argv, "shell": shell, "cwd": cwd, "env": env}, fh)
    with open(wrapper_path, "w", encoding="utf-8") as fh:
        fh.write(_WRAPPER_SCRIPT)
    for path in (spec_path, wrapper_path, stdout_path, stderr_path):
        if not os.path.exists(path):
            open(path, "wb").close()
        try:
            os.chmod(path, 0o600)
        except OSError:
            pass
    return run_dir, wrapper_path, stdout_path, stderr_path


def _read_int_file(path: str) -> int | None:
    try:
        with open(path, "r", encoding="utf-8") as fh:
            raw = fh.read().strip()
        return int(raw) if raw else None
    except (OSError, ValueError):
        return None


def _terminate_proc_or_pg(proc: subprocess.Popen | None, pid: int | None, *, force: bool) -> None:
    if not is_windows() and hasattr(os, "killpg"):
        target_pid = pid if pid is not None else (proc.pid if proc is not None else None)
        if target_pid is None:
            return
        if force:
            _kill_process_group(target_pid, signal.SIGKILL)
            if proc is not None:
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    pass
            return
        _kill_process_group(target_pid, signal.SIGTERM)
        if proc is not None:
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                _kill_process_group(target_pid, signal.SIGKILL)
                proc.wait()
        else:
            deadline = time.monotonic() + 3.0
            while time.monotonic() < deadline:
                try:
                    os.kill(target_pid, 0)
                except OSError:
                    return
                time.sleep(0.05)
            _kill_process_group(target_pid, signal.SIGKILL)
        return

    if proc is not None:
        if force:
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pass
        else:
            try:
                proc.terminate()
            except OSError:
                pass
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    proc.kill()
                except OSError:
                    pass
                proc.wait()
    elif pid is not None:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass


class ExecHandle:
    """Opaque handle returned by ExecBackend.spawn()."""

    def __init__(
        self,
        *,
        backend: str,
        session_id: str,
        argv: list[str] | str,
        log_path: str = "",
        stdout_path: str = "",
        stderr_path: str = "",
        pid: int | None = None,
        proc: subprocess.Popen | None = None,
        run_dir: str = "",
        meta: dict | None = None,
    ) -> None:
        self.backend = backend
        self.session_id = session_id
        self.argv = argv
        self.log_path = log_path
        self.stdout_path = stdout_path
        self.stderr_path = stderr_path
        self.pid = pid
        self.proc = proc
        self.run_dir = run_dir
        self.meta: dict = dict(meta or {})
        self.returncode: int | None = None


class BackendLogStream:
    """Minimal streaming log interface returned by ExecBackend.log(handle)."""

    path: str = ""

    def read_chunks(self) -> tuple[bytes, bytes]:
        raise NotImplementedError

    def is_done(self) -> bool:
        raise NotImplementedError

    def returncode(self) -> int | None:
        raise NotImplementedError

    def wait_event(self, timeout: float = 0.05) -> None:
        time.sleep(timeout)

    def wait_drain(self, timeout: float = 2.0) -> tuple[bytes, bytes]:
        return self.read_chunks()


class PipeLogStream(BackendLogStream):
    """Thread-backed non-blocking chunk stream over subprocess stdout/stderr pipes."""

    def __init__(
        self,
        proc: subprocess.Popen,
        *,
        tee_path: str = "",
    ) -> None:
        self.proc = proc
        self.path = tee_path
        self._lock = threading.Lock()
        self._event = threading.Event()
        self._out_buf: list[bytes] = []
        self._err_buf: list[bytes] = []
        self._tee_lock = threading.Lock()
        self._tee_fh = open(tee_path, "ab", buffering=0) if tee_path else None
        self._t_out = threading.Thread(target=self._pump, args=(proc.stdout, self._out_buf), daemon=True)
        self._t_err = threading.Thread(target=self._pump, args=(proc.stderr, self._err_buf), daemon=True)
        self._t_out.start()
        self._t_err.start()

    def _pump(self, stream, sink: list[bytes]) -> None:
        if stream is None:
            return
        try:
            fd = stream.fileno()
            while True:
                chunk = os.read(fd, 4096)
                if not chunk:
                    break
                with self._lock:
                    sink.append(chunk)
                if self._tee_fh is not None:
                    with self._tee_lock:
                        try:
                            self._tee_fh.write(chunk)
                        except OSError:
                            pass
                self._event.set()
        except Exception:
            pass
        finally:
            try:
                stream.close()
            except Exception:
                pass
            self._event.set()

    def read_chunks(self) -> tuple[bytes, bytes]:
        with self._lock:
            out = b"".join(self._out_buf)
            err = b"".join(self._err_buf)
            self._out_buf.clear()
            self._err_buf.clear()
            self._event.clear()
        return out, err

    def is_done(self) -> bool:
        return self.proc.poll() is not None and not self._t_out.is_alive() and not self._t_err.is_alive()

    def returncode(self) -> int | None:
        return self.proc.poll()

    def wait_event(self, timeout: float = 0.05) -> None:
        self._event.wait(timeout)

    def wait_drain(self, timeout: float = 2.0) -> tuple[bytes, bytes]:
        self._t_out.join(timeout=timeout)
        self._t_err.join(timeout=timeout)
        out, err = self.read_chunks()
        self.close()
        return out, err

    def close(self) -> None:
        with self._tee_lock:
            if self._tee_fh is not None:
                try:
                    self._tee_fh.close()
                except OSError:
                    pass
                self._tee_fh = None


class FileLogStream(BackendLogStream):
    """Offset-based incremental reader over wrapper stdout.log / stderr.log + exit.code."""

    def __init__(
        self,
        stdout_path: str,
        stderr_path: str,
        exit_path: str,
        *,
        is_alive_cb: Callable[[], bool] | None = None,
    ) -> None:
        self.path = stdout_path
        self._stdout_path = stdout_path
        self._stderr_path = stderr_path
        self._exit_path = exit_path
        self._is_alive_cb = is_alive_cb
        self._out_pos = 0
        self._err_pos = 0
        self._rc: int | None = None
        self._last_alive_check = time.monotonic()

    def _read_new(self, path: str, pos: int) -> tuple[bytes, int]:
        try:
            with open(path, "rb") as fh:
                fh.seek(pos)
                data = fh.read()
                return data, pos + len(data)
        except OSError:
            return b"", pos

    def read_chunks(self) -> tuple[bytes, bytes]:
        out, self._out_pos = self._read_new(self._stdout_path, self._out_pos)
        err, self._err_pos = self._read_new(self._stderr_path, self._err_pos)
        return out, err

    def is_done(self) -> bool:
        if self._rc is not None:
            return True
        rc = _read_int_file(self._exit_path)
        if rc is not None:
            self._rc = rc
            return True
        if self._is_alive_cb is not None:
            now = time.monotonic()
            if now - self._last_alive_check >= 0.3:
                self._last_alive_check = now
                if not self._is_alive_cb():
                    rc_retry = _read_int_file(self._exit_path)
                    self._rc = rc_retry if rc_retry is not None else -1
                    return True
        return False

    def returncode(self) -> int | None:
        if self._rc is None:
            rc = _read_int_file(self._exit_path)
            if rc is not None:
                self._rc = rc
        return self._rc

    def wait_drain(self, timeout: float = 2.0) -> tuple[bytes, bytes]:
        deadline = time.monotonic() + min(timeout, 0.5)
        while self._rc is None and time.monotonic() < deadline:
            if self.is_done():
                break
            time.sleep(0.02)
        return self.read_chunks()


class ExecBackend:
    """Minimal cross-platform execution backend contract: spawn / log / attach / cleanup / list."""

    name: str = "pipe"

    def spawn(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        task_id: str = "",
    ) -> ExecHandle:
        raise NotImplementedError

    def log(self, handle: ExecHandle) -> BackendLogStream:
        raise NotImplementedError

    def attach(self, handle: ExecHandle) -> list[str] | None:
        raise NotImplementedError

    def cleanup(self, handle: ExecHandle, *, terminate: bool = False, force: bool = False) -> None:
        raise NotImplementedError

    def list(self) -> list[dict[str, str]]:
        raise NotImplementedError


class PipeBackend(ExecBackend):
    """Fallback direct-pipe backend matching original subprocess behavior."""

    name = "pipe"

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._active: dict[str, ExecHandle] = {}

    def spawn(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        task_id: str = "",
    ) -> ExecHandle:
        popen_kwargs: dict = {
            "shell": shell,
            "cwd": cwd,
            "env": env,
            "stdin": subprocess.DEVNULL,
            "stdout": subprocess.PIPE,
            "stderr": subprocess.PIPE,
        }
        if not is_windows():
            popen_kwargs["start_new_session"] = True
        else:
            popen_kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        proc = subprocess.Popen(argv, **popen_kwargs)
        sid = f"pipe-{_sanitize_task_label(task_id)}-{uuid.uuid4().hex[:6]}"
        stream = PipeLogStream(proc)
        handle = ExecHandle(
            backend=self.name,
            session_id=sid,
            argv=argv,
            pid=proc.pid,
            proc=proc,
            meta={"stream": stream},
        )
        with self._lock:
            self._active[sid] = handle
        return handle

    def log(self, handle: ExecHandle) -> BackendLogStream:
        return handle.meta["stream"]

    def attach(self, handle: ExecHandle) -> list[str] | None:
        return None

    def cleanup(self, handle: ExecHandle, *, terminate: bool = False, force: bool = False) -> None:
        proc = handle.proc
        if terminate and proc is not None and proc.poll() is None:
            _terminate_proc_or_pg(proc, proc.pid, force=force)
        if proc is not None:
            handle.returncode = proc.poll()
        stream = handle.meta.get("stream")
        if isinstance(stream, PipeLogStream) and not terminate:
            stream.close()
        with self._lock:
            self._active.pop(handle.session_id, None)

    def list(self) -> list[dict[str, str]]:
        with self._lock:
            items = list(self._active.values())
        return [
            {
                "backend": self.name,
                "session_id": h.session_id,
                "pid": str(h.pid or ""),
                "status": "running" if h.proc and h.proc.poll() is None else "exited",
            }
            for h in items
        ]


class TmuxBackend(ExecBackend):
    """POSIX/WSL2 named tmux session backend with raw wrapper capture and attach support."""

    name = "tmux"

    def __init__(
        self,
        *,
        tmux_bin: str | None = None,
        runs_dir: str | None = None,
        socket_path: str | None = None,
    ) -> None:
        self.tmux_bin = tmux_bin or shutil.which("tmux") or "tmux"
        self.runs_dir = runs_dir
        self.socket_path = socket_path

    def _tmux_cmd(self, *args: str) -> list[str]:
        if self.socket_path:
            return [self.tmux_bin, "-S", self.socket_path, *args]
        return [self.tmux_bin, *args]

    def _has_session(self, session_name: str) -> bool:
        try:
            res = subprocess.run(
                self._tmux_cmd("has-session", "-t", session_name),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=3,
            )
            return res.returncode == 0
        except Exception:
            return False

    def spawn(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        task_id: str = "",
    ) -> ExecHandle:
        runs_dir = self.runs_dir or get_runs_dir()
        safe_task = _sanitize_task_label(task_id)
        session_name = f"agenct-{safe_task}-{uuid.uuid4().hex[:6]}"
        run_dir, wrapper_path, stdout_path, stderr_path = _prepare_wrapper_run_dir(
            runs_dir, f"tmux-{safe_task}", argv, shell=shell, cwd=cwd, env=env
        )
        cmd = self._tmux_cmd("new-session", "-d", "-s", session_name, "-c", cwd, sys.executable, wrapper_path, run_dir)
        res = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=10)
        if res.returncode != 0:
            shutil.rmtree(run_dir, ignore_errors=True)
            err_msg = decode_bytes(res.stderr).strip() or decode_bytes(res.stdout).strip()
            raise RuntimeError(f"tmux new-session failed ({res.returncode}): {err_msg}")
        exit_path = os.path.join(run_dir, "exit.code")
        pid_path = os.path.join(run_dir, "child.pid")
        stream = FileLogStream(
            stdout_path,
            stderr_path,
            exit_path,
            is_alive_cb=lambda: self._has_session(session_name),
        )
        return ExecHandle(
            backend=self.name,
            session_id=session_name,
            argv=argv,
            log_path=stdout_path,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            run_dir=run_dir,
            meta={"stream": stream, "pid_path": pid_path, "exit_path": exit_path},
        )

    def log(self, handle: ExecHandle) -> BackendLogStream:
        return handle.meta["stream"]

    def attach(self, handle: ExecHandle) -> list[str] | None:
        return self._tmux_cmd("attach-session", "-t", handle.session_id)

    def cleanup(self, handle: ExecHandle, *, terminate: bool = False, force: bool = False) -> None:
        pid_path = handle.meta.get("pid_path", "")
        if terminate and pid_path:
            child_pid = _read_int_file(pid_path)
            if child_pid is None:
                deadline = time.monotonic() + 0.3
                while child_pid is None and time.monotonic() < deadline:
                    time.sleep(0.02)
                    child_pid = _read_int_file(pid_path)
            if child_pid is not None:
                _terminate_proc_or_pg(None, child_pid, force=force)
        try:
            subprocess.run(
                self._tmux_cmd("kill-session", "-t", handle.session_id),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=5,
            )
        except Exception:
            pass
        if not terminate and handle.run_dir:
            shutil.rmtree(handle.run_dir, ignore_errors=True)

    def list(self) -> list[dict[str, str]]:
        try:
            res = subprocess.run(
                self._tmux_cmd("list-sessions", "-F", "#{session_name}\t#{session_attached}\t#{session_windows}"),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=3,
            )
            if res.returncode != 0:
                return []
            out: list[dict[str, str]] = []
            for line in decode_bytes(res.stdout).splitlines():
                parts = line.split("\t")
                if not parts or not parts[0].startswith("agenct-"):
                    continue
                out.append(
                    {
                        "backend": self.name,
                        "session_id": parts[0],
                        "attached": parts[1] if len(parts) > 1 else "0",
                        "windows": parts[2] if len(parts) > 2 else "1",
                    }
                )
            return out
        except Exception:
            return []


class ConPtyBackend(ExecBackend):
    """Windows native ConPTY backend (pywinpty / node-pty) using wrapper capture to preserve JSONL."""

    name = "conpty"

    def __init__(
        self,
        *,
        provider: str = "pywinpty",
        runs_dir: str | None = None,
        node_bin: str | None = None,
        import_module: Callable[[str], object] | None = None,
    ) -> None:
        self.provider = provider
        self.runs_dir = runs_dir
        self.node_bin = node_bin or shutil.which("node") or "node"
        self._import_module = import_module or importlib.import_module
        self._lock = threading.Lock()
        self._active: dict[str, ExecHandle] = {}

    def spawn(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        task_id: str = "",
    ) -> ExecHandle:
        runs_dir = self.runs_dir or get_runs_dir(system="Windows")
        safe_task = _sanitize_task_label(task_id)
        session_id = f"conpty-{safe_task}-{uuid.uuid4().hex[:6]}"
        run_dir, wrapper_path, stdout_path, stderr_path = _prepare_wrapper_run_dir(
            runs_dir, f"conpty-{safe_task}", argv, shell=shell, cwd=cwd, env=env
        )
        exit_path = os.path.join(run_dir, "exit.code")
        pid_path = os.path.join(run_dir, "child.pid")
        pty_proc = None
        host_proc = None

        try:
            if self.provider == "pywinpty":
                winpty = self._import_module("winpty")
                pty_cls = getattr(winpty, "PtyProcess", None)
                if pty_cls is not None:
                    pty_proc = pty_cls.spawn([sys.executable, wrapper_path, run_dir], cwd=cwd)
                    threading.Thread(target=self._drain_pywinpty, args=(pty_proc,), daemon=True).start()
                    is_alive_cb = lambda: bool(getattr(pty_proc, "isalive", lambda: False)())
                elif hasattr(winpty, "PTY"):
                    pty_proc = winpty.PTY(120, 30)
                    pty_proc.spawn(sys.executable, cmdline=subprocess.list2cmdline([wrapper_path, run_dir]), cwd=cwd)
                    threading.Thread(target=self._drain_pywinpty, args=(pty_proc,), daemon=True).start()
                    is_alive_cb = lambda: bool(getattr(pty_proc, "isalive", lambda: False)())
                else:
                    raise RuntimeError("winpty module exposes neither PtyProcess nor PTY")
            elif self.provider == "node-pty":
                host_js = os.path.join(run_dir, "pty_host.js")
                with open(host_js, "w", encoding="utf-8") as fh:
                    fh.write(_NODE_PTY_HOST_SCRIPT)
                host_proc = subprocess.Popen(
                    [self.node_bin, host_js, sys.executable, wrapper_path, run_dir, cwd],
                    cwd=cwd,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                is_alive_cb = lambda: host_proc.poll() is None
            else:
                raise RuntimeError(f"Unsupported ConPTY provider: {self.provider}")
        except Exception:
            shutil.rmtree(run_dir, ignore_errors=True)
            raise

        stream = FileLogStream(stdout_path, stderr_path, exit_path, is_alive_cb=is_alive_cb)
        handle = ExecHandle(
            backend=self.name,
            session_id=session_id,
            argv=argv,
            log_path=stdout_path,
            stdout_path=stdout_path,
            stderr_path=stderr_path,
            proc=host_proc,
            run_dir=run_dir,
            meta={
                "stream": stream,
                "pid_path": pid_path,
                "exit_path": exit_path,
                "pty_proc": pty_proc,
                "provider": self.provider,
            },
        )
        with self._lock:
            self._active[session_id] = handle
        return handle

    @staticmethod
    def _drain_pywinpty(pty_proc: object) -> None:
        read_fn = getattr(pty_proc, "read", None)
        if not callable(read_fn):
            return
        while True:
            try:
                data = read_fn()
                if not data:
                    break
            except Exception:
                break

    def log(self, handle: ExecHandle) -> BackendLogStream:
        return handle.meta["stream"]

    def attach(self, handle: ExecHandle) -> list[str] | None:
        return None

    def cleanup(self, handle: ExecHandle, *, terminate: bool = False, force: bool = False) -> None:
        if terminate:
            child_pid = _read_int_file(handle.meta.get("pid_path", ""))
            if child_pid is not None:
                _terminate_proc_or_pg(None, child_pid, force=force)
            pty_proc = handle.meta.get("pty_proc")
            if pty_proc is not None:
                for meth in ("terminate", "kill", "close"):
                    fn = getattr(pty_proc, meth, None)
                    if callable(fn):
                        try:
                            fn(force=True) if meth == "terminate" else fn()
                            break
                        except TypeError:
                            try:
                                fn()
                                break
                            except Exception:
                                pass
                        except Exception:
                            pass
            if handle.proc is not None and handle.proc.poll() is None:
                _terminate_proc_or_pg(handle.proc, handle.proc.pid, force=force)
        if not terminate:
            pty_proc = handle.meta.get("pty_proc")
            if pty_proc is not None:
                close_fn = getattr(pty_proc, "close", None)
                if callable(close_fn):
                    try:
                        close_fn()
                    except Exception:
                        pass
            if handle.proc is not None:
                try:
                    handle.proc.wait(timeout=2)
                except Exception:
                    pass
            with self._lock:
                self._active.pop(handle.session_id, None)
            if handle.run_dir:
                shutil.rmtree(handle.run_dir, ignore_errors=True)

    def list(self) -> list[dict[str, str]]:
        with self._lock:
            items = list(self._active.values())
        return [
            {
                "backend": self.name,
                "session_id": h.session_id,
                "provider": str(h.meta.get("provider") or self.provider),
            }
            for h in items
        ]


class WtTailBackend(ExecBackend):
    """Windows lightweight tier: raw pipe execution + whitelisted Windows Terminal log-tail tab."""

    name = "wt-tail"

    def __init__(
        self,
        *,
        wt_bin: str = "wt.exe",
        runs_dir: str | None = None,
        shell_bin: str | None = None,
    ) -> None:
        self.wt_bin = wt_bin
        self.runs_dir = runs_dir
        self.shell_bin = shell_bin
        self._lock = threading.Lock()
        self._active: dict[str, ExecHandle] = {}

    def spawn(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        task_id: str = "",
    ) -> ExecHandle:
        runs_dir = self.runs_dir or get_runs_dir(system="Windows")
        os.makedirs(runs_dir, exist_ok=True)
        safe_task = _sanitize_task_label(task_id)
        session_id = f"agenct:{safe_task}"
        log_path = os.path.join(runs_dir, f"agenct-{safe_task}-{uuid.uuid4().hex[:6]}.log")
        open(log_path, "ab").close()

        wt_argv = build_wt_tail_argv(self.wt_bin, safe_task, log_path, shell_bin=self.shell_bin)
        try:
            subprocess.Popen(
                wt_argv,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except OSError as exc:
            try:
                os.unlink(log_path)
            except OSError:
                pass
            raise RuntimeError(f"wt.exe launch failed: {exc}") from exc

        popen_kwargs: dict = {
            "shell": shell,
            "cwd": cwd,
            "env": env,
            "stdin": subprocess.DEVNULL,
            "stdout": subprocess.PIPE,
            "stderr": subprocess.PIPE,
        }
        if not is_windows():
            popen_kwargs["start_new_session"] = True
        else:
            popen_kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        proc = subprocess.Popen(argv, **popen_kwargs)
        stream = PipeLogStream(proc, tee_path=log_path)
        handle = ExecHandle(
            backend=self.name,
            session_id=session_id,
            argv=argv,
            log_path=log_path,
            stdout_path=log_path,
            stderr_path=log_path,
            pid=proc.pid,
            proc=proc,
            meta={"stream": stream, "wt_argv": wt_argv},
        )
        with self._lock:
            self._active[session_id] = handle
        return handle

    def log(self, handle: ExecHandle) -> BackendLogStream:
        return handle.meta["stream"]

    def attach(self, handle: ExecHandle) -> list[str] | None:
        return list(handle.meta.get("wt_argv") or []) or None

    def cleanup(self, handle: ExecHandle, *, terminate: bool = False, force: bool = False) -> None:
        proc = handle.proc
        if terminate and proc is not None and proc.poll() is None:
            _terminate_proc_or_pg(proc, proc.pid, force=force)
        if proc is not None:
            handle.returncode = proc.poll()
        stream = handle.meta.get("stream")
        if isinstance(stream, PipeLogStream) and not terminate:
            stream.close()
        with self._lock:
            self._active.pop(handle.session_id, None)

    def list(self) -> list[dict[str, str]]:
        with self._lock:
            items = list(self._active.values())
        return [
            {
                "backend": self.name,
                "session_id": h.session_id,
                "log_path": h.log_path,
                "status": "running" if h.proc and h.proc.poll() is None else "exited",
            }
            for h in items
        ]


def resolve_exec_backend(
    requested: str = "auto",
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    import_module: Callable[[str], object] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
    runs_dir: str | None = None,
    socket_path: str | None = None,
) -> ExecBackend:
    """Resolve the requested execution backend, silently degrading on probe failure without raising."""
    req = (requested or "auto").strip().lower()
    if req == "pipe":
        return PipeBackend()

    win = is_windows(system)
    if req == "auto":
        if not win:
            if probe_tmux(system=system, which=which, runner=runner, socket_path=socket_path):
                which_fn = which or shutil.which
                return TmuxBackend(tmux_bin=which_fn("tmux"), runs_dir=runs_dir, socket_path=socket_path)
            return PipeBackend()
        provider = probe_conpty(system=system, which=which, import_module=import_module, runner=runner)
        if provider:
            which_fn = which or shutil.which
            return ConPtyBackend(
                provider=provider,
                runs_dir=runs_dir,
                node_bin=which_fn("node") if provider == "node-pty" else None,
                import_module=import_module,
            )
        wt_bin = probe_wt_exe(system=system, which=which, runner=runner)
        if wt_bin:
            return WtTailBackend(wt_bin=wt_bin, runs_dir=runs_dir, shell_bin=resolve_wt_shell(which=which))
        return PipeBackend()

    if req == "tmux":
        if not win and probe_tmux(system=system, which=which, runner=runner, socket_path=socket_path):
            which_fn = which or shutil.which
            return TmuxBackend(tmux_bin=which_fn("tmux"), runs_dir=runs_dir, socket_path=socket_path)
        return PipeBackend()

    if req == "conpty":
        provider = probe_conpty(system=system, which=which, import_module=import_module, runner=runner)
        if provider:
            which_fn = which or shutil.which
            return ConPtyBackend(
                provider=provider,
                runs_dir=runs_dir,
                node_bin=which_fn("node") if provider == "node-pty" else None,
                import_module=import_module,
            )
        return PipeBackend()

    if req == "wt-tail":
        wt_bin = probe_wt_exe(system=system, which=which, runner=runner)
        if wt_bin:
            return WtTailBackend(wt_bin=wt_bin, runs_dir=runs_dir, shell_bin=resolve_wt_shell(which=which))
        return PipeBackend()

    return PipeBackend()


def run_monitored(
    argv: list[str] | str,
    *,
    shell: bool,
    cwd: str,
    env: dict[str, str],
    timeout: int,
    cancel_event: threading.Event,
    progress_cb,
    stage_label: str,
    agent_hint: str = "",
    started_at: float | None = None,
    idle_timeout: int = 0,
    backend: ExecBackend | None = None,
    task_id: str = "",
    meta_out: dict | None = None,
    stuck_detector: StuckLoopDetector | bool | None = None,
    stuck_nudge_cb: Callable[[StuckLoopDetected], bool] | None = None,
) -> tuple[int, bytes, bytes, bool]:
    if started_at is None:
        started_at = time.monotonic()
    active_backend: ExecBackend = backend if backend is not None else PipeBackend()
    try:
        handle = active_backend.spawn(argv, shell=shell, cwd=cwd, env=env, task_id=task_id)
    except Exception:
        if active_backend.name == "pipe":
            raise
        active_backend = PipeBackend()
        handle = active_backend.spawn(argv, shell=shell, cwd=cwd, env=env, task_id=task_id)

    if meta_out is not None:
        meta_out["backend"] = active_backend.name
        attach_cmd = active_backend.attach(handle)
        if attach_cmd:
            meta_out["attach_cmd"] = attach_cmd
        if active_backend.name == "tmux" and handle.session_id:
            meta_out["tmux_session"] = handle.session_id

    detector: StuckLoopDetector | None
    if stuck_detector is False:
        detector = None
    elif isinstance(stuck_detector, StuckLoopDetector):
        detector = stuck_detector
    elif is_stuck_detection_enabled(env):
        detector = StuckLoopDetector(agent=agent_hint, started_at=started_at)
    else:
        detector = None
    pending_stuck: dict | None = None
    nudge_used = False

    log_stream = active_backend.log(handle)
    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []
    line_bufs = [b"", b""]
    recent: list[str] = []
    last_activity = started_at
    last_idle_notice = 0.0
    last_tail = ""

    def ingest(out_delta: bytes, err_delta: bytes, *, flush_partial: bool = False) -> None:
        nonlocal last_activity, last_idle_notice, last_tail, pending_stuck
        now = time.monotonic()
        for idx, (delta, sink) in enumerate(((out_delta, out_chunks), (err_delta, err_chunks))):
            if delta:
                sink.append(delta)
                last_activity = now
                last_idle_notice = 0.0
                line_bufs[idx] += delta
            if b"\n" in line_bufs[idx] or (flush_partial and line_bufs[idx]):
                if flush_partial:
                    lines = line_bufs[idx].splitlines(keepends=True)
                    line_bufs[idx] = b""
                else:
                    parts = line_bufs[idx].split(b"\n")
                    lines = [p + b"\n" for p in parts[:-1]]
                    line_bufs[idx] = parts[-1]
                for raw_line in lines:
                    decoded_line = decode_bytes(raw_line)
                    if detector is not None and not flush_partial and pending_stuck is None:
                        hit = detector.feed_line(decoded_line, is_stderr=(idx == 1), now=now)
                        if hit is not None:
                            pending_stuck = hit
                    text = summarize_progress_line(agent_hint, decoded_line)
                    entry = format_progress_entry(text, workdir=cwd) if text else ""
                    if entry:
                        if recent and recent[-1] == entry:
                            continue
                        recent.append(entry)
                        if len(recent) > 5:
                            recent.pop(0)
                        while len("\n".join(recent).encode("utf-8")) > 850 and len(recent) > 1:
                            recent.pop(0)
                        last_tail = "\n".join(recent)
                        progress_cb(stage_label, last_tail)

    cancelled = False
    timed_out = False
    try:
        while True:
            out_delta, err_delta = log_stream.read_chunks()
            if out_delta or err_delta:
                ingest(out_delta, err_delta)
            if log_stream.is_done():
                break
            if cancel_event.is_set():
                cancelled = True
                active_backend.cleanup(handle, terminate=True, force=False)
                break
            now = time.monotonic()
            if now - started_at >= timeout:
                timed_out = True
                active_backend.cleanup(handle, terminate=True, force=True)
                rem_out, rem_err = log_stream.wait_drain(timeout=1.0)
                ingest(rem_out, rem_err, flush_partial=True)
                raise subprocess.TimeoutExpired(argv, timeout, b"".join(out_chunks), b"".join(err_chunks))
            if idle_timeout > 0:
                idle_for = now - last_activity
                if idle_for >= idle_timeout:
                    timed_out = True
                    active_backend.cleanup(handle, terminate=True, force=True)
                    rem_out, rem_err = log_stream.wait_drain(timeout=1.0)
                    ingest(rem_out, rem_err, flush_partial=True)
                    raise IdleTimeoutExpired(argv, idle_timeout, b"".join(out_chunks), b"".join(err_chunks))
                if idle_for >= IDLE_WARN_SECS and (now - last_idle_notice) >= 15.0:
                    last_idle_notice = now
                    progress_cb(f"{stage_label}（已静默 {int(idle_for)}s）", last_tail)
            if detector is not None:
                stuck_hit = pending_stuck or detector.check_time(now)
                if stuck_hit is not None:
                    pending_stuck = None
                    exc = StuckLoopDetected(
                        argv,
                        now - started_at,
                        b"".join(out_chunks),
                        b"".join(err_chunks),
                        kind=stuck_hit["kind"],
                        reason=stuck_hit["reason"],
                        sample=stuck_hit["sample"],
                        count=stuck_hit["count"],
                        window_size=stuck_hit["window_size"],
                    )
                    if stuck_nudge_cb is not None and not nudge_used:
                        nudge_used = True
                        if stuck_nudge_cb(exc):
                            detector.reset_for_recovery(now=now)
                            progress_cb(f"{stage_label}（检测到循环，已注入纠偏提示）", last_tail)
                            continue
                    active_backend.cleanup(handle, terminate=True, force=False)
                    rem_out, rem_err = log_stream.wait_drain(timeout=1.0)
                    ingest(rem_out, rem_err, flush_partial=True)
                    exc.stdout = b"".join(out_chunks)
                    exc.stderr = b"".join(err_chunks)
                    raise exc
            log_stream.wait_event(0.05)

        rem_out, rem_err = log_stream.wait_drain(timeout=2.0)
        ingest(rem_out, rem_err, flush_partial=True)
        rc = log_stream.returncode()
        return (rc or 0), b"".join(out_chunks), b"".join(err_chunks), cancelled
    finally:
        active_backend.cleanup(handle, terminate=False, force=False)


def sanitize_job_model(val: object) -> str:
    if not isinstance(val, str):
        return ""
    s = val.strip()
    return s if _SAFE_MODEL_RE.match(s) else ""


def sanitize_job_effort(val: object) -> str:
    if not isinstance(val, str):
        return ""
    s = val.strip().lower()
    return s if s in VALID_EFFORTS else ""


def default_masked_paths(
    home_dir: str | None = None,
    state_dir: str | None = None,
) -> tuple[str, ...]:
    """Return host credential, XDG/env secret, and node state paths hidden inside OS sandboxes."""
    home = os.path.abspath(home_dir or os.path.expanduser("~"))
    out: list[str] = [os.path.join(home, name) for name in _DEFAULT_MASKED_SECRET_NAMES]
    xdg_cfg = (os.environ.get("XDG_CONFIG_HOME") or "").strip()
    if xdg_cfg:
        xdg_abs = os.path.abspath(os.path.expanduser(xdg_cfg))
        out.extend(os.path.join(xdg_abs, s) for s in ("gh", "glab-cli", os.path.join("git", "credentials"), "gcloud"))
    for ek in ("GH_CONFIG_DIR", "GNUPGHOME", "DOCKER_CONFIG", "GOOGLE_APPLICATION_CREDENTIALS", "AWS_SHARED_CREDENTIALS_FILE", "AWS_CONFIG_FILE", "SSH_AUTH_SOCK"):
        if val := (os.environ.get(ek) or "").strip():
            out.append(os.path.abspath(os.path.expanduser(val)))
    for seg in (os.environ.get("KUBECONFIG") or "").split(os.pathsep):
        if seg.strip():
            out.append(os.path.abspath(os.path.expanduser(seg.strip())))
    if hasattr(os, "getuid"):
        ru = os.path.join("/run/user", str(os.getuid()))
        out.extend((os.path.join(ru, "keyring"), os.path.join(ru, "gnupg")))
    if state_dir:
        out.append(os.path.abspath(state_dir))
    return tuple(dict.fromkeys(out))


def _collect_git_dir_control_paths(git_dir: str, out: list[str]) -> None:
    for sub in _GIT_CONTROL_SUBPATHS:
        cand = os.path.join(git_dir, sub)
        if os.path.exists(cand):
            out.append(cand)
    commondir_file = os.path.join(git_dir, "commondir")
    if os.path.isfile(commondir_file):
        try:
            with open(commondir_file, "r", encoding="utf-8", errors="ignore") as fh:
                raw_common = fh.read(4096).strip()
        except OSError:
            raw_common = ""
        if raw_common:
            common_dir = raw_common if os.path.isabs(raw_common) else os.path.join(git_dir, raw_common)
            if os.path.isdir(common_dir):
                for sub in _GIT_CONTROL_SUBPATHS:
                    cand = os.path.join(common_dir, sub)
                    if os.path.exists(cand):
                        out.append(cand)
    modules_dir = os.path.join(git_dir, "modules")
    if os.path.isdir(modules_dir) and not os.path.islink(modules_dir):
        try:
            mod_entries = sorted(os.listdir(modules_dir))[:64]
        except OSError:
            mod_entries = []
        for entry in mod_entries:
            mod_dir = os.path.join(modules_dir, entry)
            if os.path.isdir(mod_dir) and not os.path.islink(mod_dir):
                for sub in _GIT_CONTROL_SUBPATHS:
                    cand = os.path.join(mod_dir, sub)
                    if os.path.exists(cand):
                        out.append(cand)


def _collect_root_control_paths(root_dir: str, out: list[str]) -> None:
    dot_git = os.path.join(root_dir, ".git")
    if os.path.isdir(dot_git):
        _collect_git_dir_control_paths(dot_git, out)
    elif os.path.isfile(dot_git):
        out.append(dot_git)
        try:
            with open(dot_git, "r", encoding="utf-8", errors="ignore") as fh:
                first_line = fh.readline(4096).strip()
        except OSError:
            first_line = ""
        if first_line.startswith("gitdir:"):
            raw_target = first_line[len("gitdir:"):].strip()
            if raw_target:
                target_gitdir = (
                    raw_target if os.path.isabs(raw_target) else os.path.join(root_dir, raw_target)
                )
                if os.path.isdir(target_gitdir):
                    _collect_git_dir_control_paths(target_gitdir, out)
    for rel in _WORKSPACE_CONTROL_SUBPATHS:
        cand = os.path.join(root_dir, rel)
        if os.path.exists(cand):
            out.append(cand)


def discover_workspace_readonly_subpaths(workdir: str) -> tuple[str, ...]:
    """Discover existing git/agent control-plane subpaths inside workdir to mount read-only."""
    if not workdir or not os.path.isdir(workdir):
        return ()
    workdir_real = os.path.realpath(workdir)
    candidates: list[str] = []
    _collect_root_control_paths(workdir_real, candidates)
    try:
        entries = sorted(os.listdir(workdir_real))
    except OSError:
        entries = []
    subdir_count = 0
    for entry in entries:
        if entry.startswith("."):
            continue
        child = os.path.join(workdir_real, entry)
        if os.path.islink(child) or not os.path.isdir(child):
            continue
        _collect_root_control_paths(child, candidates)
        subdir_count += 1
        if subdir_count >= 200:
            break

    resolved: list[str] = []
    for cand in candidates:
        if not os.path.exists(cand):
            continue
        real = os.path.realpath(cand)
        if not real.startswith(workdir_real + os.sep):
            continue
        resolved.append(real)

    resolved.sort(key=lambda p: (p.count(os.sep), p))
    result: list[str] = []
    seen: set[str] = set()
    for real in resolved:
        if real in seen or any(_is_same_or_parent_dir(prev, real) for prev in seen):
            continue
        seen.add(real)
        result.append(real)
    return tuple(result)


class SandboxPolicy:
    """Engine-agnostic declarative isolation policy enforced outside the CLI."""

    __slots__ = (
        "mode",
        "workdir",
        "evidence_dir",
        "in_dir",
        "out_file",
        "state_paths",
        "masked_paths",
        "protect_control_paths",
        "readonly_subpaths",
    )

    def __init__(
        self,
        *,
        mode: str,
        workdir: str,
        evidence_dir: str = "",
        in_dir: str | None = None,
        out_file: str | None = None,
        state_paths: tuple[str, ...] = (),
        masked_paths: tuple[str, ...] = (),
        protect_control_paths: bool | None = None,
        readonly_subpaths: tuple[str, ...] = (),
    ) -> None:
        self.mode = mode if mode in _SANDBOX_RANK else "workspace-write"
        self.workdir = workdir
        self.evidence_dir = evidence_dir
        self.in_dir = in_dir
        self.out_file = out_file
        self.state_paths = state_paths
        self.masked_paths = masked_paths
        self.protect_control_paths = (
            is_protect_control_paths_enabled()
            if protect_control_paths is None
            else bool(protect_control_paths)
        )
        self.readonly_subpaths = tuple(readonly_subpaths)


class SandboxBackend:
    """Abstract OS-level sandbox wrapper parallel to ExecBackend."""

    name: str = "cli-native"
    os_isolated: bool = False

    def wrap(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        policy: SandboxPolicy,
    ) -> tuple[list[str] | str, bool, str, dict[str, str]]:
        return argv, shell, cwd, dict(env)


def probe_bwrap(
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
) -> bool:
    """Return True when bubblewrap can create unprivileged mount + PID namespaces."""
    sys_name = (platform.system() if system is None else system).strip().lower()
    if sys_name != "linux":
        return False
    which_fn = which or shutil.which
    bwrap_bin = which_fn("bwrap")
    if not bwrap_bin:
        return False
    run_fn = runner or subprocess.run
    try:
        res = run_fn(
            [
                bwrap_bin,
                "--ro-bind", "/", "/",
                "--dev", "/dev",
                "--proc", "/proc",
                "--tmpfs", "/tmp",
                "--unshare-pid",
                "--die-with-parent",
                "--",
                "/bin/true",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        return res.returncode == 0
    except Exception:
        return False


def probe_seatbelt(
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
) -> bool:
    """Return True when macOS sandbox-exec (Seatbelt) is installed and permitted."""
    sys_name = (platform.system() if system is None else system).strip().lower()
    if sys_name != "darwin":
        return False
    which_fn = which or shutil.which
    sb_bin = which_fn("sandbox-exec")
    if not sb_bin:
        return False
    run_fn = runner or subprocess.run
    try:
        res = run_fn(
            [sb_bin, "-p", "(version 1)(allow default)", "/usr/bin/true"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        return res.returncode == 0
    except Exception:
        return False


def _is_same_or_parent_dir(candidate: str, target: str) -> bool:
    return target == candidate or target.startswith(candidate + os.sep)


class BubblewrapSandbox(SandboxBackend):
    """Linux/WSL2 kernel mount + PID namespace sandbox via bubblewrap."""

    name = "bwrap"
    os_isolated = True

    def __init__(self, bwrap_bin: str | None = None) -> None:
        self.bwrap_bin = bwrap_bin or shutil.which("bwrap") or "bwrap"

    def wrap(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        policy: SandboxPolicy,
    ) -> tuple[list[str] | str, bool, str, dict[str, str]]:
        out_env = dict(env)
        if policy.mode == "unsafe-full":
            return argv, shell, cwd, out_env

        cmd: list[str] = [
            self.bwrap_bin,
            "--ro-bind", "/", "/",
            "--dev", "/dev",
            "--proc", "/proc",
            "--tmpfs", "/tmp",
        ]
        workdir_real = (
            os.path.realpath(policy.workdir)
            if policy.workdir and os.path.exists(policy.workdir)
            else ""
        )

        # 1. Mask sensitive credential/state paths before overlaying workspace/task mounts.
        # Broken symlinks (e.g. ~/.aws -> /mnt/c/...) return False for os.path.exists and are skipped safely.
        masked_real: set[str] = set()
        for raw_p in policy.masked_paths:
            if not raw_p or not os.path.exists(raw_p):
                continue
            real = os.path.realpath(raw_p)
            if workdir_real and _is_same_or_parent_dir(real, workdir_real):
                continue
            if real in masked_real:
                continue
            if os.path.isdir(real):
                cmd.extend(["--tmpfs", real])
                masked_real.add(real)
            elif os.path.exists(real):
                cmd.extend(["--ro-bind", "/dev/null", real])
                masked_real.add(real)

        bound_real: set[str] = set()
        writable_exempt_real: set[str] = set()
        # 2. Workspace mount: writable only in workspace-write, explicit ro-bind in readonly
        # so temp workdirs under /tmp remain readable even after --tmpfs /tmp.
        if workdir_real and os.path.isdir(workdir_real):
            flag = "--bind" if policy.mode == "workspace-write" else "--ro-bind"
            cmd.extend([flag, workdir_real, workdir_real])
            bound_real.add(workdir_real)

        def _overlay_bind(raw_path: str | None, *, ro: bool = False) -> None:
            if not raw_path or not os.path.exists(raw_path):
                return
            real = os.path.realpath(raw_path)
            if any(_is_same_or_parent_dir(m, real) for m in masked_real) or real in bound_real:
                return
            cmd.extend(["--ro-bind" if ro else "--bind", real, real])
            bound_real.add(real)
            if not ro:
                writable_exempt_real.add(real)

        # 3. Task I/O mounts (must come after --tmpfs /tmp so evidence/inputs/output remain visible).
        _overlay_bind(policy.evidence_dir, ro=False)
        _overlay_bind(policy.in_dir, ro=True)
        _overlay_bind(policy.out_file, ro=False)

        # 4. Engine session/cache state paths required for headless execution & session resume.
        for state_p in policy.state_paths:
            _overlay_bind(state_p, ro=False)

        # 4b. Re-apply credential/state masks strictly nested inside bound dirs (e.g. workdir == ~).
        for m_real in sorted(masked_real):
            if any(b != m_real and _is_same_or_parent_dir(b, m_real) for b in bound_real):
                if os.path.isdir(m_real):
                    cmd.extend(["--tmpfs", m_real])
                elif os.path.exists(m_real):
                    cmd.extend(["--ro-bind", "/dev/null", m_real])

        # 5. Control-plane read-only overlays inside workspace-write (blocks hook/config tampering).
        if (
            policy.mode == "workspace-write"
            and policy.protect_control_paths
            and workdir_real
            and os.path.isdir(workdir_real)
        ):
            ro_overlays = list(discover_workspace_readonly_subpaths(workdir_real))
            for extra_ro in policy.readonly_subpaths:
                if extra_ro and os.path.exists(extra_ro):
                    extra_real = os.path.realpath(extra_ro)
                    if extra_real.startswith(workdir_real + os.sep) and extra_real not in ro_overlays:
                        ro_overlays.append(extra_real)
            applied_ro: set[str] = set()
            for ro_real in ro_overlays:
                if ro_real in applied_ro:
                    continue
                if any(_is_same_or_parent_dir(m, ro_real) for m in masked_real):
                    continue
                if any(
                    _is_same_or_parent_dir(w, ro_real) or _is_same_or_parent_dir(ro_real, w)
                    for w in writable_exempt_real
                ):
                    continue
                cmd.extend(["--ro-bind", ro_real, ro_real])
                applied_ro.add(ro_real)

        cmd.extend(["--unshare-pid", "--die-with-parent", "--chdir", cwd, "--"])
        if shell:
            cmd.extend(["/bin/sh", "-c", str(argv)])
        else:
            cmd.extend(list(argv) if not isinstance(argv, str) else [argv])
        return cmd, False, cwd, out_env


def _sbpl_escape(path: str) -> str:
    return path.replace("\\", "\\\\").replace('"', '\\"')


def _sbpl_path_filter(path: str) -> str:
    escaped = _sbpl_escape(path)
    return f'(subpath "{escaped}")' if os.path.isdir(path) else f'(literal "{escaped}")'


class SeatbeltSandbox(SandboxBackend):
    """macOS sandbox-exec (Seatbelt SBPL) filesystem isolation backend."""

    name = "seatbelt"
    os_isolated = True

    def __init__(self, sandbox_exec_bin: str | None = None) -> None:
        self.sandbox_exec_bin = sandbox_exec_bin or shutil.which("sandbox-exec") or "sandbox-exec"

    def build_profile(self, policy: SandboxPolicy) -> str:
        lines = ["(version 1)", "(allow default)", "(deny file-write*)"]
        for tmp_dir in ("/tmp", "/private/tmp", "/private/var/folders"):
            lines.append(f'(allow file-write* (subpath "{_sbpl_escape(tmp_dir)}"))')
        for dev_path in ("/dev/null", "/dev/tty", "/dev/dtracehelper"):
            lines.append(f'(allow file-write* (literal "{_sbpl_escape(dev_path)}"))')

        workdir_real = (
            os.path.realpath(policy.workdir)
            if policy.workdir and os.path.exists(policy.workdir)
            else policy.workdir
        )
        masked_candidates: list[str] = []
        masked_real: set[str] = set()
        for raw_p in policy.masked_paths:
            if not raw_p or not os.path.exists(raw_p):
                continue
            real = os.path.realpath(raw_p)
            if workdir_real and _is_same_or_parent_dir(real, workdir_real):
                continue
            if real not in masked_real:
                masked_real.add(real)
                masked_candidates.append(real)
                if os.path.abspath(raw_p) != real:
                    masked_candidates.append(os.path.abspath(raw_p))

        def _allow_write(raw_p: str | None) -> None:
            if not raw_p or not os.path.exists(raw_p):
                return
            for candidate in dict.fromkeys((os.path.abspath(raw_p), os.path.realpath(raw_p))):
                if any(_is_same_or_parent_dir(m, candidate) for m in masked_real):
                    continue
                lines.append(f"(allow file-write* {_sbpl_path_filter(candidate)})")

        if policy.mode == "workspace-write" and policy.workdir:
            _allow_write(policy.workdir)
            if (
                policy.protect_control_paths
                and workdir_real
                and os.path.isdir(workdir_real)
            ):
                ro_overlays = list(discover_workspace_readonly_subpaths(workdir_real))
                for extra_ro in policy.readonly_subpaths:
                    if extra_ro and os.path.exists(extra_ro):
                        extra_real = os.path.realpath(extra_ro)
                        if extra_real.startswith(workdir_real + os.sep) and extra_real not in ro_overlays:
                            ro_overlays.append(extra_real)
                for ro_real in ro_overlays:
                    if any(_is_same_or_parent_dir(m, ro_real) for m in masked_real):
                        continue
                    lines.append(f"(deny file-write* {_sbpl_path_filter(ro_real)})")
        _allow_write(policy.evidence_dir)
        _allow_write(policy.out_file)
        for sp in policy.state_paths:
            _allow_write(sp)

        for mp in masked_candidates:
            lines.append(f"(deny file-read* file-write* {_sbpl_path_filter(mp)})")
        return "\n".join(lines)

    def wrap(
        self,
        argv: list[str] | str,
        *,
        shell: bool,
        cwd: str,
        env: dict[str, str],
        policy: SandboxPolicy,
    ) -> tuple[list[str] | str, bool, str, dict[str, str]]:
        out_env = dict(env)
        if policy.mode == "unsafe-full":
            return argv, shell, cwd, out_env
        cmd: list[str] = [self.sandbox_exec_bin, "-p", self.build_profile(policy)]
        if shell:
            cmd.extend(["/bin/sh", "-c", str(argv)])
        else:
            cmd.extend(list(argv) if not isinstance(argv, str) else [argv])
        return cmd, False, cwd, out_env


class CliNativeSandbox(SandboxBackend):
    """Honest fallback when host OS provides no kernel isolation (delegates to CLI flags)."""

    name = "cli-native"
    os_isolated = False

    def __init__(self, *, fallback_from: str = "") -> None:
        self.fallback_from = fallback_from


class DirectSandbox(SandboxBackend):
    """No outer isolation wrapper (used exclusively for unsafe-full / manual elevated runs)."""

    name = "direct"
    os_isolated = False


def resolve_sandbox_backend(
    requested: str | None = "auto",
    *,
    system: str | None = None,
    which: Callable[[str], str | None] | None = None,
    runner: Callable[..., subprocess.CompletedProcess] | None = None,
) -> SandboxBackend:
    """Resolve host OS sandbox backend (auto -> bwrap | seatbelt | cli-native)."""
    raw = (requested or "auto").strip().lower()
    if raw not in VALID_SANDBOX_BACKENDS:
        print(
            f"[agenct-node] Warning: unknown sandbox backend '{raw}'; marking fail-closed.",
            file=sys.stderr,
            flush=True,
        )
        return CliNativeSandbox(fallback_from=f"invalid:{raw}")

    which_fn = which or shutil.which
    if raw == "cli-native":
        return CliNativeSandbox()
    if raw == "bwrap":
        if probe_bwrap(system=system, which=which_fn, runner=runner):
            return BubblewrapSandbox(bwrap_bin=which_fn("bwrap"))
        print(
            "[agenct-node] Warning: --sandbox-backend=bwrap unavailable on this host; falling back to 'cli-native'.",
            file=sys.stderr,
            flush=True,
        )
        return CliNativeSandbox(fallback_from="bwrap")
    if raw == "seatbelt":
        if probe_seatbelt(system=system, which=which_fn, runner=runner):
            return SeatbeltSandbox(sandbox_exec_bin=which_fn("sandbox-exec"))
        print(
            "[agenct-node] Warning: --sandbox-backend=seatbelt unavailable on this host; falling back to 'cli-native'.",
            file=sys.stderr,
            flush=True,
        )
        return CliNativeSandbox(fallback_from="seatbelt")

    if probe_bwrap(system=system, which=which_fn, runner=runner):
        return BubblewrapSandbox(bwrap_bin=which_fn("bwrap"))
    if probe_seatbelt(system=system, which=which_fn, runner=runner):
        return SeatbeltSandbox(sandbox_exec_bin=which_fn("sandbox-exec"))
    return CliNativeSandbox(fallback_from="auto")


def tighten_sandbox(node_sandbox: str, requested: object) -> str:
    """Downward-only sandbox override: can tighten (e.g. -> readonly), never escalate."""
    base = node_sandbox if node_sandbox in _SANDBOX_RANK else "workspace-write"
    if not isinstance(requested, str):
        return base
    req = requested.strip().lower()
    if req == "read-only":
        req = "readonly"
    if req not in ("readonly", "workspace-write"):
        return base
    return req if _SANDBOX_RANK[req] < _SANDBOX_RANK[base] else base


def resolve_job_sandbox(node_sandbox: str, job: dict, *, allow_elevated: bool = False) -> str:
    """Resolve effective sandbox: downward-only unless host opted in AND manual retry requested elevated."""
    req = str(job.get("sandbox") or "").strip().lower()
    auth = str(job.get("authorization") or "").strip().lower()
    if allow_elevated and req == "elevated" and auth == "manual":
        return "unsafe-full"
    return tighten_sandbox(node_sandbox, job.get("sandbox"))


class CliAdapter:
    """Explicit headless contract that every supported CLI engine must satisfy."""

    __slots__ = (
        "name",
        "readonly_disables_shell",
        "state_paths",
        "build_argv",
        "build_env",
        "parse_stream",
        "summarize_event",
    )

    def __init__(
        self,
        *,
        name: str,
        readonly_disables_shell: bool,
        state_paths: tuple[str, ...],
        build_argv: Callable[..., list[str]],
        build_env: Callable[..., dict[str, str]],
        parse_stream: Callable[[str], tuple[str | None, str | None, bool]],
        summarize_event: Callable[[dict], str],
    ) -> None:
        self.name = name
        self.readonly_disables_shell = readonly_disables_shell
        self.state_paths = state_paths
        self.build_argv = build_argv
        self.build_env = build_env
        self.parse_stream = parse_stream
        self.summarize_event = summarize_event


def _default_cli_env(
    base_env: dict[str, str],
    _sandbox: str,
    *,
    os_isolated: bool = False,
) -> dict[str, str]:
    _ = os_isolated
    env = dict(base_env)
    # Prevent non-interactive git/ssh commands from hanging on host-key prompts.
    env.setdefault("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new")
    return env


def _opencode_cli_env(
    base_env: dict[str, str],
    sandbox: str,
    *,
    os_isolated: bool = False,
) -> dict[str, str]:
    env = _default_cli_env(base_env, sandbox, os_isolated=os_isolated)
    if os_isolated or sandbox == "unsafe-full":
        env.pop("OPENCODE_PERMISSION", None)
    elif sandbox == "readonly":
        env["OPENCODE_PERMISSION"] = _OPENCODE_READONLY_PERMISSION
    else:
        env["OPENCODE_PERMISSION"] = _OPENCODE_WORKSPACE_PERMISSION
    return env


def _build_claude_argv(
    exe: str,
    prompt: str,
    workdir: str,
    sandbox: str,
    evidence_dir: str,
    in_dir: str | None,
    _out_file: str | None = None,
    resume_sid: str = "",
    model: str = "",
    effort: str = "",
    *,
    os_isolated: bool = False,
) -> list[str]:
    add_dirs = ["--add-dir", workdir, "--add-dir", evidence_dir]
    if in_dir:
        add_dirs.extend(["--add-dir", in_dir])
    if sandbox == "unsafe-full":
        add_dirs.extend(["--add-dir", os.path.expanduser("~")])
    argv = [exe, "-p", "--output-format", "stream-json", "--verbose"]
    if model:
        argv.extend(["--model", model])
    if effort:
        cl_effort = "low" if effort == "minimal" else effort
        argv.extend(["--effort", cl_effort])
    if resume_sid:
        argv.extend(["--resume", resume_sid])
    if os_isolated or sandbox == "unsafe-full":
        argv.append("--dangerously-skip-permissions")
    elif sandbox == "readonly":
        argv.extend(["--allowedTools", "Read,Glob,Grep", "--disallowedTools", "Bash,Edit,Write,NotebookEdit"])
    else:
        argv.extend(["--allowedTools", "Bash,Read,Edit,Write,Glob,Grep"])
    argv.extend([*add_dirs, "--", prompt])
    return argv


def _build_codex_argv(
    exe: str,
    prompt: str,
    workdir: str,
    sandbox: str,
    evidence_dir: str,
    in_dir: str | None,
    out_file: str | None = None,
    resume_sid: str = "",
    model: str = "",
    effort: str = "",
    codex_tmux: bool = False,
    *,
    os_isolated: bool = False,
) -> list[str]:
    model_args = ["-m", model] if model else []
    eff_args = (
        ["-c", f'model_reasoning_effort="{"xhigh" if effort == "max" else effort}"']
        if effort
        else []
    )
    out_args = ["-o", out_file] if out_file else []
    if os_isolated:
        if resume_sid:
            return [
                exe, "exec", "resume",
                *model_args,
                "--dangerously-bypass-approvals-and-sandbox",
                *eff_args,
                "--skip-git-repo-check", "--json", *out_args, resume_sid, prompt,
            ]
        extra = ["--add-dir", evidence_dir]
        if in_dir:
            extra.extend(["--add-dir", in_dir])
        return [
            exe, "exec", "--skip-git-repo-check", "--json",
            *model_args,
            "--dangerously-bypass-approvals-and-sandbox", *eff_args, "-C", workdir, *extra, *out_args, prompt,
        ]

    sb_mode = {
        "readonly": "read-only",
        "workspace-write": "workspace-write",
        "unsafe-full": "danger-full-access",
    }.get(sandbox, "workspace-write")
    # Fallback when OS isolation is unavailable: rely on Codex's native Landlock/Seatbelt sandbox.
    if sb_mode == "workspace-write":
        allow_network = sandbox == "workspace-write" and bool(codex_tmux)
        extra_cfg = ["-c", f"sandbox_workspace_write.network_access={'true' if allow_network else 'false'}"]
    else:
        extra_cfg = []
    if resume_sid:
        return [
            exe, "exec", "resume",
            *model_args,
            "-c", f'sandbox_mode="{sb_mode}"',
            *extra_cfg,
            *eff_args,
            "--skip-git-repo-check", "--json", *out_args, resume_sid, prompt,
        ]
    extra = ["--add-dir", evidence_dir]
    if in_dir:
        extra.extend(["--add-dir", in_dir])
    return [
        exe, "exec", "--skip-git-repo-check", "--json",
        *model_args,
        "-s", sb_mode, *extra_cfg, *eff_args, "-C", workdir, *extra, *out_args, prompt,
    ]


def _default_agy_model() -> str:
    raw = (os.environ.get(NODE_AGY_DEFAULT_MODEL_ENV) or "").strip()
    if raw and _SAFE_MODEL_RE.fullmatch(raw):
        return raw
    return ""


def _build_agy_argv(
    exe: str,
    prompt: str,
    workdir: str,
    sandbox: str,
    evidence_dir: str,
    in_dir: str | None,
    _out_file: str | None = None,
    resume_sid: str = "",
    model: str = "",
    effort: str = "",
    *,
    os_isolated: bool = False,
) -> list[str]:
    argv = [exe, "-p", prompt, "--output-format", "stream-json"]
    eff_model = model or _default_agy_model()
    if eff_model:
        argv.extend(["--model", eff_model])
    model_has_effort_suffix = bool(
        eff_model
        and eff_model.lower().endswith(("-minimal", "-low", "-medium", "-high", "-xhigh", "-max"))
    )
    if effort and not model_has_effort_suffix:
        ag_effort = "low" if effort == "minimal" else effort
        argv.extend(["--effort", ag_effort])
    if os_isolated or sandbox == "unsafe-full":
        argv.append("--dangerously-skip-permissions")
        argv.extend(["--add-dir", workdir, "--add-dir", evidence_dir])
        if in_dir:
            argv.extend(["--add-dir", in_dir])
    elif sandbox == "readonly":
        argv.extend(["--sandbox", "--settings", _build_agy_readonly_settings(workdir, in_dir)])
    else:
        argv.extend(["--mode", "accept-edits", "--sandbox", "--settings", _AGY_WORKSPACE_SETTINGS])
        argv.extend(["--add-dir", workdir, "--add-dir", evidence_dir])
        if in_dir:
            argv.extend(["--add-dir", in_dir])
    if resume_sid:
        argv.extend(["--conversation", resume_sid])
    return argv


def _build_opencode_argv(
    exe: str,
    prompt: str,
    _workdir: str,
    sandbox: str,
    _evidence_dir: str,
    _in_dir: str | None,
    _out_file: str | None = None,
    resume_sid: str = "",
    model: str = "",
    effort: str = "",
    *,
    os_isolated: bool = False,
    title: str = "",
) -> list[str]:
    argv = [exe, "run", "--format", "json"]
    if os_isolated or sandbox == "unsafe-full":
        argv.append("--auto")
    if model:
        argv.extend(["-m", model])
    if effort:
        oc_effort = "high" if effort == "xhigh" else effort
        argv.extend(["--variant", oc_effort])
    if resume_sid:
        argv.extend(["--session", resume_sid])
    elif title:
        argv.extend(["--title", title])
    argv.append(prompt)
    return argv


CLI_ADAPTERS: dict[str, CliAdapter] = {
    "claude": CliAdapter(
        name="claude",
        readonly_disables_shell=True,
        state_paths=(".claude", ".claude.json"),
        build_argv=_build_claude_argv,
        build_env=_default_cli_env,
        parse_stream=_parse_claude_stream,
        summarize_event=_summarize_claude_event,
    ),
    "codex": CliAdapter(
        name="codex",
        readonly_disables_shell=False,
        state_paths=(".codex",),
        build_argv=_build_codex_argv,
        build_env=_default_cli_env,
        parse_stream=_parse_codex_stream,
        summarize_event=_summarize_codex_event,
    ),
    "agy": CliAdapter(
        name="agy",
        readonly_disables_shell=False,
        state_paths=(".gemini", ".config/antigravity"),
        build_argv=_build_agy_argv,
        build_env=_default_cli_env,
        parse_stream=_parse_agy_stream,
        summarize_event=_summarize_agy_event,
    ),
    "opencode": CliAdapter(
        name="opencode",
        readonly_disables_shell=True,
        state_paths=(".local/share/opencode", ".cache/opencode", ".local/state/opencode", ".config/opencode"),
        build_argv=_build_opencode_argv,
        build_env=_opencode_cli_env,
        parse_stream=_parse_opencode_stream,
        summarize_event=_summarize_opencode_event,
    ),
}


def build_cli_env(
    agent: str,
    base_env: dict[str, str],
    sandbox: str,
    *,
    os_isolated: bool = False,
) -> dict[str, str]:
    adapter = CLI_ADAPTERS.get(agent)
    if adapter:
        return adapter.build_env(base_env, sandbox, os_isolated=os_isolated)
    return dict(base_env)


def build_cli_argv(
    agent: str,
    exe: str,
    prompt: str,
    workdir: str,
    sandbox: str,
    evidence_dir: str,
    in_dir: str | None,
    out_file: str | None = None,
    resume_sid: str = "",
    model: str = "",
    effort: str = "",
    codex_tmux: bool = False,
    *,
    os_isolated: bool = False,
    title: str = "",
) -> list[str]:
    adapter = CLI_ADAPTERS.get(agent)
    if not adapter:
        raise ValueError(f"Unsupported CLI agent: {agent}")
    if agent == "codex":
        return adapter.build_argv(
            exe, prompt, workdir, sandbox, evidence_dir, in_dir, out_file, resume_sid, model, effort,
            codex_tmux=codex_tmux, os_isolated=os_isolated,
        )
    if agent == "opencode":
        return adapter.build_argv(
            exe, prompt, workdir, sandbox, evidence_dir, in_dir, out_file, resume_sid, model, effort,
            os_isolated=os_isolated, title=title,
        )
    return adapter.build_argv(
        exe, prompt, workdir, sandbox, evidence_dir, in_dir, out_file, resume_sid, model, effort,
        os_isolated=os_isolated,
    )


def build_stuck_recovery_prompt(
    original_prompt: str,
    exc: StuckLoopDetected,
    *,
    resumed: bool,
) -> str:
    """Build a strong one-shot corrective prompt after breaking an active stuck loop."""
    sample_line = f"\nRepeated sample: {exc.sample}" if exc.sample else ""
    directive = (
        "[SYSTEM STUCK-LOOP INTERVENTION]\n"
        f"Your previous execution was interrupted because it entered an active loop "
        f"({exc.kind}: {exc.reason}).{sample_line}\n"
        "STOP repeating the same tool call, command, or failing approach.\n"
        "1. Diagnose WHY the previous attempt failed or looped.\n"
        "2. Choose a genuinely different strategy, command, or file target, OR if blocked by missing "
        "permissions, environment, or files, stop immediately and report the exact blocker clearly."
    )
    if resumed:
        return directive
    return f"{directive}\n\nOriginal task:\n{original_prompt}"


def _append_failure_diagnostics(
    header: str,
    raw_out: str,
    raw_err: str,
    *,
    session_id: str,
    job: dict,
    meta_out: dict | None,
) -> str:
    content = header
    if session_id:
        if meta_out is not None:
            meta_out["agent_session_id"] = session_id
        content += f"\nAgent session: {session_id}"
    tmux_session = (
        job.get("tmux_session")
        or job.get("tmux_session_name")
        or ((meta_out or {}).get("tmux_session") if isinstance(meta_out, dict) else None)
    )
    if isinstance(tmux_session, str) and tmux_session.strip():
        content += f"\nTmux session: {strip_ansi(tmux_session).strip()[:128]}"
    streams = [
        (f"\n\n{label}:\n", output)
        for label, raw in (("stdout", raw_out), ("stderr", raw_err))
        if (output := strip_ansi(raw).strip())
    ]
    if streams:
        budget = MAX_RESULT_BYTES - len(content.encode("utf-8")) - sum(len(lbl) for lbl, _ in streams)
        for lbl, output in streams:
            content += lbl + truncate_utf8(output, budget // len(streams))
    return content


def _format_stuck_loop_failure(
    exc: StuckLoopDetected,
    *,
    nudge_attempted: bool,
    session_id: str,
    job: dict,
    meta_out: dict | None,
) -> str:
    nudge_label = "yes" if nudge_attempted else "no"
    header = (
        f"[stuck-loop] Terminated active stuck loop "
        f"(kind={exc.kind}, count={exc.count}, nudge_attempted={nudge_label}): {exc.reason}"
    )
    if exc.sample:
        header += f"\nSample: {exc.sample[:160]}"
    return _append_failure_diagnostics(
        header,
        decode_bytes(exc.stdout),
        decode_bytes(exc.stderr),
        session_id=session_id,
        job=job,
        meta_out=meta_out,
    )


class WorktreeSetupError(RuntimeError):
    """Raised when task-level git worktree isolation cannot safely start."""


def _run_git(repo: str, *args: str, timeout: int = 30) -> subprocess.CompletedProcess[str]:
    env = _build_child_base_env(sandbox="workspace-write")
    env["GIT_TERMINAL_PROMPT"] = "0"
    git_cmd = ["git", "-c", f"core.hooksPath={os.devnull}", "-c", "core.fsmonitor=false", "-c", "protocol.file.allow=never", *args]
    return subprocess.run(git_cmd, cwd=repo, env=env, stdin=subprocess.DEVNULL, text=True, capture_output=True, timeout=timeout, check=False)


def _git_first_error(proc: subprocess.CompletedProcess[str]) -> str:
    for stream in (proc.stderr, proc.stdout):
        for line in (stream or "").splitlines():
            s = line.strip()
            if s:
                return s[:200]
    return f"exit code {proc.returncode}"


_AUTH_FAILURE_PATTERNS = (
    "authentication failed",
    "waiting for authentication",
    "login required",
    "not logged in",
    "invalid api key",
    "401 unauthorized",
    "oauth",
)
_ENV_FAILURE_PATTERNS = (
    "plan model not specified",
    "executable doesn't exist",
    "playwright install",
    "command not found",
    "host key verification failed",
    "no such file or directory: 'cargo'",
    "no such file or directory: 'node'",
    "no such file or directory: 'npm'",
    "[worktree-dirty]",
    "[worktree-detached]",
    "[worktree-no-head]",
)


def _classify_failure_kind(
    status: str,
    text: str,
    *,
    blocked_reason: str = "",
    meta_out: dict | None = None,
    default: str = "agent",
) -> str:
    if status == "completed":
        return "none"
    if status == "timeout":
        return "timeout"
    if blocked_reason or (meta_out and meta_out.get("blocked_reason")):
        return "sandbox"
    if meta_out and meta_out.get("stuck_loop"):
        return "stuck"
    low = (text or "").lower()
    if any(p in low for p in _AUTH_FAILURE_PATTERNS):
        return "auth"
    if any(p in low for p in _ENV_FAILURE_PATTERNS):
        return "env"
    return default


def _parse_verify_json_gates(stdout: str) -> tuple[bool, bool, str, list[dict]]:
    text = (stdout or "").strip()
    if not text.startswith("{"):
        return False, True, "", []
    try:
        parsed = json.loads(text)
    except (ValueError, TypeError):
        return False, True, "", []
    if not isinstance(parsed, dict) or ("gates" not in parsed and "ok" not in parsed):
        return False, True, "", []
    raw_gates = parsed.get("gates")
    json_ok = parsed.get("ok") is not False
    if raw_gates is not None and not isinstance(raw_gates, list):
        return True, False, str(parsed.get("summary") or "").strip(), []
    gates: list[dict] = []
    for raw in (raw_gates or [])[:20]:
        if not isinstance(raw, dict):
            return True, False, str(parsed.get("summary") or "").strip(), []
        name = str(raw.get("name") or "").strip()[:48]
        if not name:
            return True, False, str(parsed.get("summary") or "").strip(), []
        raw_st = str(raw.get("status") or "").strip().lower()
        if raw_st in ("pass", "fail", "skip"):
            st = raw_st
        elif "ok" in raw and isinstance(raw.get("ok"), bool):
            st = "pass" if raw["ok"] else "fail"
        else:
            st = "fail"
        try:
            secs = round(max(0.0, float(raw.get("secs") or 0.0)), 2)
        except (TypeError, ValueError):
            secs = 0.0
        gates.append(
            {
                "name": name,
                "status": st,
                "secs": secs,
                "error": str(raw.get("error") or "").strip()[:240],
            }
        )
    return True, json_ok, str(parsed.get("summary") or "").strip(), gates


_ISOLATED_BUILD_CACHE_SUBDIRS: tuple[tuple[str, str], ...] = (
    ("CARGO_TARGET_DIR", "target"),
    ("NPM_CONFIG_CACHE", "npm"),
    ("PIP_CACHE_DIR", "pip"),
    ("UV_CACHE_DIR", "uv"),
    ("GOCACHE", "go-build"),
    ("PYTEST_CACHE_DIR", "pytest"),
    ("RUFF_CACHE_DIR", "ruff"),
    ("MYPY_CACHE_DIR", "mypy"),
)


def _is_path_within_dir(path_val: str, root_real: str) -> bool:
    if not path_val or not root_real:
        return False
    cand_real = os.path.realpath(os.path.abspath(path_val))
    return _is_same_or_parent_dir(root_real, cand_real)


def _is_dir_writable(path_val: str) -> bool:
    if not path_val:
        return False
    cur = os.path.abspath(path_val)
    while not os.path.exists(cur):
        parent = os.path.dirname(cur)
        if parent == cur:
            return False
        cur = parent
    return os.access(cur, os.W_OK)


def _ensure_workspace_cache_root(workdir: str) -> str:
    cache_root = os.path.join(os.path.realpath(workdir), ".cache")
    os.makedirs(cache_root, mode=0o700, exist_ok=True)
    gi_path = os.path.join(cache_root, ".gitignore")
    if not os.path.exists(gi_path):
        with open(gi_path, "w", encoding="utf-8") as fh:
            fh.write("*\n")
    return cache_root


def resolve_workspace_cache_env(
    workdir: str,
    base_env: dict[str, str] | os._Environ[str] | None = None,
    *,
    sandbox: str = "workspace-write",
    force_all: bool = True,
) -> dict[str, str]:
    """Converge build/test cache directories inside writable isolated workspaces.

    Readonly runs never create directories or rewrite cache environment variables.
    """
    if sandbox != "workspace-write" or not workdir or not os.path.isdir(workdir):
        return {}
    src = os.environ if base_env is None else base_env
    workdir_real = os.path.realpath(workdir)
    cache_root: str | None = None
    out: dict[str, str] = {}

    def _cache_subdir(sub: str) -> str:
        nonlocal cache_root
        if cache_root is None:
            cache_root = _ensure_workspace_cache_root(workdir_real)
        return os.path.join(cache_root, sub)

    for key, sub in _ISOLATED_BUILD_CACHE_SUBDIRS:
        cur = str(src.get(key) or "").strip()
        if cur and _is_path_within_dir(cur, workdir_real):
            out[key] = os.path.realpath(os.path.abspath(cur))
        elif force_all or bool(cur):
            out[key] = _cache_subdir(sub)

    lower_npm = str(src.get("npm_config_cache") or "").strip()
    if lower_npm and not _is_path_within_dir(lower_npm, workdir_real):
        out["npm_config_cache"] = _cache_subdir("npm")
    return out


def _log_repo_notice(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)


_SHELL_OPERATOR_CHARS: frozenset[str] = frozenset(
    {";", "|", "&", ">", "<", "`", "$", "(", ")", "{", "}", "*", "?", "[", "]"}
)
_ALLOWED_PY_MODULES: frozenset[str] = frozenset(
    {"unittest", "pytest", "py_compile", "compileall", "mypy", "ruff", "flake8", "black", "coverage"}
)
_FORBIDDEN_VERIFY_FLAGS: frozenset[str] = frozenset({
    "-c", "-e", "--eval", "--input-type", "--import", "--loader", "--experimental-loader",
    "--script-shell", "--userconfig", "--globalconfig", "--prefix", "--config", "-exec", "-toolexec",
})
_GATE_SECRET_ENV_MARKERS = ("_TOKEN", "_SECRET", "_PASSWORD", "_PRIVATE_KEY", "_CREDENTIALS", "_API_KEY")


def _has_parent_path_segment(val: str) -> bool:
    return any(seg == ".." for seg in re.split(r"[/\\=:]", val))


def _is_python_runner_name(base: str) -> bool:
    return base in ("python", "python3") or (base.startswith("python3.") and base[8:].isdigit())


def _tokenize_safe_verify_cmd(raw_cmd: str) -> tuple[list[str] | None, str]:
    trimmed = (raw_cmd or "").strip()
    if not trimmed or len(trimmed) > 512 or any(ord(c) < 32 or ord(c) == 127 for c in trimmed):
        return None, "外置门禁命令为空、超长或含控制字符"
    argv: list[str] = []
    cur: list[str] = []
    in_token = False
    quote: str | None = None
    idx, n = 0, len(trimmed)
    while idx < n:
        ch = trimmed[idx]
        idx += 1
        if quote is None:
            if ch.isspace():
                if in_token:
                    argv.append("".join(cur))
                    cur.clear()
                    in_token = False
            elif ch in ("'", '"'):
                quote, in_token = ch, True
            elif ch == "\\":
                if idx >= n:
                    return None, "外置门禁命令存在未闭合转义符"
                nxt = trimmed[idx]
                idx += 1
                if nxt in _SHELL_OPERATOR_CHARS:
                    return None, f"外置门禁命令拒绝转义元字符或通配符（'{nxt}'）"
                cur.append(nxt)
                in_token = True
            elif ch in _SHELL_OPERATOR_CHARS:
                return None, f"外置门禁命令拒绝 shell 元字符/通配符/重定向（'{ch}'）"
            else:
                cur.append(ch)
                in_token = True
        elif quote == "'":
            if ch == "'":
                quote = None
            else:
                cur.append(ch)
        else:
            if ch == '"':
                quote = None
            elif ch in ("`", "$"):
                return None, f"外置门禁命令拒绝命令替换或变量展开（'{ch}'）"
            elif ch == "\\":
                if idx >= n:
                    return None, "外置门禁命令存在未闭合转义符"
                nxt = trimmed[idx]
                idx += 1
                if nxt in ("`", "$"):
                    return None, f"外置门禁命令拒绝命令替换或变量展开（'{nxt}'）"
                if nxt not in ('"', "\\"):
                    cur.append("\\")
                cur.append(nxt)
            else:
                cur.append(ch)
    if quote is not None:
        return None, "外置门禁命令存在未闭合引号"
    if in_token:
        argv.append("".join(cur))
    if not argv or any(not tok.strip() for tok in argv):
        return None, "外置门禁命令不能为空或含空参数"
    return argv, ""


def _validate_verify_runner_contract(exe_tok: str, exe_base: str, args: list[str], *, is_sys_python: bool = False) -> str:
    if not os.path.isabs(exe_tok) and ("/" in exe_tok or "\\" in exe_tok):
        rel = exe_tok[2:] if exe_tok.startswith("./") else exe_tok
        ok = "\\" not in exe_tok and rel.startswith("scripts/") and rel.endswith((".py", ".mjs", ".js"))
        return "" if ok else f"外置门禁仅允许 ./scripts/*.{{py,mjs,js}} 脚本：{exe_tok}"
    if is_sys_python or _is_python_runner_name(exe_base):
        idx = 0
        while idx < len(args):
            a = args[idx]
            if a == "-m" or (a.startswith("-m") and not a.startswith("--")):
                mod = (args[idx + 1] if idx + 1 < len(args) else "") if a == "-m" else a[2:]
                return "" if mod in _ALLOWED_PY_MODULES else f"外置门禁拒绝未授权 python -m 模块：{mod or '<empty>'}"
            if a.startswith("-"):
                if a == "-" or (not a.startswith("--") and "c" in a[1:]):
                    return f"外置门禁拒绝内联 python -c 或标准输入执行：{a}"
                idx += 1
                continue
            return "" if a.endswith(".py") else f"外置门禁 python 目标必须为 .py 脚本：{a}"
        return "外置门禁 python 命令必须指定脚本或 -m 模块"
    sub = args[0] if args else ""
    if exe_base == "pytest":
        return ""
    if exe_base == "cargo":
        return "" if sub in ("test", "check", "clippy", "fmt", "bench", "nextest") else f"外置门禁拒绝未授权 cargo 子命令：{sub}"
    if exe_base == "npm":
        ok = sub == "test" or (sub == "run" and len(args) >= 2 and not args[1].startswith("-"))
        return "" if ok else "外置门禁仅允许 `npm test` 或 `npm run <script>`"
    if exe_base == "go":
        return "" if sub in ("test", "vet") else f"外置门禁仅允许 `go test` 或 `go vet`：{sub}"
    if exe_base == "node":
        has_script = False
        for a in args:
            if a.startswith("-"):
                if a in ("-", "-e", "-p", "-r", "--print", "--require") or a.startswith(("--print=", "--require=", "--inspect")) or (not a.startswith("--") and any(c in a[1:] for c in ("e", "p", "r"))):
                    return f"外置门禁拒绝 node 内联执行或预加载参数：{a}"
            elif not has_script:
                if not a.endswith((".js", ".mjs", ".cjs")):
                    return f"外置门禁 node 目标必须为 .js/.mjs/.cjs 脚本：{a}"
                has_script = True
        return "" if has_script else "外置门禁 node 命令必须指定脚本文件"
    return f"外置门禁仅允许受信测试运行器（python3/pytest/cargo/npm/node/go 或 ./scripts/*.py），拒绝：{exe_tok}"


def _parse_verify_cmd_argv(
    verify_cmd: str,
    cwd: str,
    *,
    allow_outside: bool = False,
    forbid_inline_eval: bool = False,
    masked_paths: tuple[str, ...] = (),
) -> tuple[list[str] | None, str]:
    """Validate and split `verify_cmd` into a shell-free allowlisted `argv` bounded to `cwd`."""
    argv, tok_err = _tokenize_safe_verify_cmd(verify_cmd)
    if argv is None:
        return None, tok_err

    cwd_real = os.path.realpath(os.path.abspath(cwd)) if cwd else ""
    exe_tok = argv[0].strip()
    if not exe_tok or exe_tok.startswith(("-", "~", "@")) or _has_parent_path_segment(exe_tok) or "://" in exe_tok:
        return None, f"外置门禁拒绝不安全的可执行路径：{exe_tok}"
    exe_base = os.path.basename(exe_tok.replace("\\", "/")).lower()
    if exe_base.endswith(".exe"):
        exe_base = exe_base[:-4]

    if forbid_inline_eval and (os.path.isabs(exe_tok) or exe_tok.startswith(("/", "\\"))):
        return None, f"共享项目外置门禁拒绝绝对路径命令：{exe_tok}"

    sys_py_real = os.path.realpath(sys.executable) if sys.executable else ""
    is_sys_py = bool(os.path.isabs(exe_tok) and sys_py_real and os.path.realpath(os.path.abspath(exe_tok)) == sys_py_real)
    if not allow_outside and cwd_real:
        if os.path.isabs(exe_tok):
            exe_real = os.path.realpath(os.path.abspath(exe_tok))
            if not _is_path_within_dir(exe_real, cwd_real):
                if any(
                    os.path.exists(mp) and _is_same_or_parent_dir(os.path.realpath(mp), exe_real)
                    for mp in masked_paths
                ):
                    return None, f"外置门禁拒绝执行敏感凭据目录下的程序：{exe_tok}"
                tmp_real = os.path.realpath(tempfile.gettempdir())
                if _is_same_or_parent_dir(tmp_real, exe_real):
                    return None, f"外置门禁拒绝执行工作区外临时目录程序：{exe_tok}"
                which_hit = shutil.which(exe_base)
                which_real = os.path.realpath(which_hit) if which_hit else ""
                trusted_bins = {p for p in (sys_py_real, which_real) if p}
                if exe_real not in trusted_bins:
                    return None, f"外置门禁拒绝执行工作区外未受信路径：{exe_tok}"
        elif "/" in exe_tok or "\\" in exe_tok:
            rel_exe = os.path.join(cwd_real, exe_tok)
            if not _is_path_within_dir(rel_exe, cwd_real):
                return None, f"外置门禁可执行路径越出工作目录：{exe_tok}"

    runner_err = _validate_verify_runner_contract(exe_tok, exe_base, argv[1:], is_sys_python=is_sys_py)
    if runner_err:
        return None, runner_err

    for arg in argv[1:]:
        flag_key = arg.split("=", 1)[0]
        if arg.startswith("@") or flag_key in _FORBIDDEN_VERIFY_FLAGS:
            return None, f"外置门禁拒绝内联代码执行、配置覆盖或响应文件参数：{arg}"

        cands: list[str] = [arg]
        if "=" in arg:
            cands.append(arg.split("=", 1)[1])
        if arg.startswith("-") and not arg.startswith("--") and len(arg) > 2:
            cands.append(arg[2:])
        for cand in cands:
            if not cand:
                continue
            if _has_parent_path_segment(cand) or cand.startswith("~") or "~/" in cand or "~\\" in cand or "://" in cand:
                return None, f"外置门禁参数拒绝越界路径：{arg}"
            if not allow_outside and cwd_real:
                if os.path.isabs(cand) or cand.startswith(("/", "\\")) or (len(cand) >= 2 and cand[0].isalpha() and cand[1] == ":"):
                    if not _is_path_within_dir(cand, cwd_real):
                        return None, f"外置门禁参数拒绝工作区外绝对路径：{arg}"
                elif cand is arg or "=" in arg:
                    joined = os.path.join(cwd_real, cand)
                    if not _is_path_within_dir(joined, cwd_real):
                        return None, f"外置门禁参数软链或路径越出工作目录：{arg}"
    return argv, ""


def _sandbox_gate_fail(msg: str) -> tuple[bool, str, list[dict], str]:
    return False, msg, [{"name": "verify", "status": "fail", "secs": 0.0, "error": msg[:240]}], "sandbox"


def _run_external_verify_gate(
    verify_cmd: str,
    cwd: str,
    *,
    main_repo: str | None = None,
    allowed_root: str | None = None,
    sandbox: str = "workspace-write",
    sandbox_backend: str | SandboxBackend = "auto",
    state_dir: str | None = None,
    protect_control_paths: bool | None = None,
    project_scope: str = "",
    timeout: int = DEFAULT_VERIFY_TIMEOUT,
    progress_cb=None,
) -> tuple[bool, str, list[dict], str]:
    """Run an external host-side verification command inside a restricted, shell-free sandbox."""
    if sandbox not in _SANDBOX_RANK:
        return _sandbox_gate_fail(f"外置门禁拒绝未知沙箱模式：{sandbox!r}")
    eff_sandbox = sandbox
    allow_outside = eff_sandbox == "unsafe-full"
    norm_scope = (project_scope or "").strip().lower()
    if norm_scope and norm_scope not in ("personal", "group"):
        return _sandbox_gate_fail(f"外置门禁拒绝无效项目作用域：{project_scope!r}")
    masked_paths = default_masked_paths(home_dir=os.path.expanduser("~"), state_dir=state_dir)

    if not cwd or not os.path.isdir(cwd):
        return _sandbox_gate_fail(f"外置门禁工作目录不存在或无效：{cwd}")
    cwd_real = os.path.realpath(os.path.abspath(cwd))
    if not allow_outside:
        if allowed_root:
            root_real = os.path.realpath(os.path.abspath(allowed_root))
            if not _is_same_or_parent_dir(root_real, cwd_real):
                return _sandbox_gate_fail(f"外置门禁工作目录越出受限边界：{cwd_real}（边界：{root_real}）")
            dot_git = os.path.join(cwd_real, ".git")
            if os.path.islink(dot_git) and not _is_path_within_dir(dot_git, root_real):
                return _sandbox_gate_fail(f"外置门禁拒绝越界 .git 软链：{dot_git}")
        for mp in masked_paths:
            if mp and os.path.exists(mp) and _is_same_or_parent_dir(os.path.realpath(mp), cwd_real):
                return _sandbox_gate_fail(f"外置门禁拒绝在敏感凭据目录内运行：{cwd_real}")

    parsed_argv, cmd_err = _parse_verify_cmd_argv(
        verify_cmd,
        cwd_real,
        allow_outside=allow_outside,
        forbid_inline_eval=(norm_scope == "group"),
        masked_paths=masked_paths,
    )
    if parsed_argv is None:
        return _sandbox_gate_fail(cmd_err)

    resolved_sb: SandboxBackend = (
        DirectSandbox()
        if allow_outside
        else (sandbox_backend if isinstance(sandbox_backend, SandboxBackend) else resolve_sandbox_backend(sandbox_backend))
    )
    if not allow_outside and not resolved_sb.os_isolated:
        fb_reason = getattr(resolved_sb, "fallback_from", "")
        if norm_scope == "group":
            return _sandbox_gate_fail("共享项目外置门禁强制要求 OS 级沙箱隔离（bwrap/seatbelt），已拒绝降级放行")
        if fb_reason:
            return _sandbox_gate_fail(
                f"外置门禁缺少可用 OS 级沙箱隔离（backend={fb_reason}，bwrap/seatbelt 不可用），已 fail-closed 阻断"
            )

    if progress_cb is not None:
        progress_cb("正在运行外置门禁验收…", verify_cmd[:120])

    eff_protect_control = is_protect_control_paths_enabled() if protect_control_paths is None else bool(protect_control_paths)

    env = _build_child_base_env(sandbox=eff_sandbox)
    if not allow_outside:
        for key in [k for k in env if any(m in k.upper() for m in _GATE_SECRET_ENV_MARKERS)]:
            env.pop(key, None)
        env["GIT_CONFIG_NOSYSTEM"] = "1"
        env["GIT_CONFIG_GLOBAL"] = os.devnull
    if eff_sandbox == "workspace-write":
        env.update(resolve_workspace_cache_env(cwd_real, env, sandbox=eff_sandbox, force_all=True))
    elif eff_sandbox == "unsafe-full" and main_repo and os.path.isfile(os.path.join(main_repo, "hub", "Cargo.toml")):
        main_real = os.path.realpath(os.path.abspath(main_repo))
        shared_target = os.path.join(main_real, "hub", "target")
        if _is_path_within_dir(shared_target, main_real) and _is_dir_writable(shared_target):
            env["CARGO_TARGET_DIR"] = os.path.realpath(shared_target)
    env.update({
        "AGENCT_WORKDIR": cwd_real,
        "AGENCT_SANDBOX": eff_sandbox,
        "AGENCT_ISOLATION": resolved_sb.name,
        "GIT_TERMINAL_PROMPT": "0",
        "NO_COLOR": "1",
        "CLICOLOR": "0",
        "FORCE_COLOR": "0",
        "TERM": "dumb",
    })

    sb_policy = SandboxPolicy(
        mode=eff_sandbox,
        workdir=cwd_real,
        state_paths=(),
        masked_paths=masked_paths,
        protect_control_paths=eff_protect_control,
    )
    wrapped_argv, wrapped_shell, wrapped_cwd, wrapped_env = resolved_sb.wrap(
        parsed_argv,
        shell=False,
        cwd=cwd_real,
        env=env,
        policy=sb_policy,
    )

    started = time.monotonic()
    try:
        proc = subprocess.run(
            wrapped_argv,
            shell=wrapped_shell,
            cwd=wrapped_cwd,
            env=wrapped_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        msg = f"外置门禁超时（>{timeout}s）：{verify_cmd}"
        return False, msg, [{"name": "verify", "status": "fail", "secs": float(timeout), "error": msg[:240]}], "timeout"
    except OSError as exc:
        msg = f"外置门禁启动失败：{exc}"
        return False, msg, [{"name": "verify", "status": "fail", "secs": 0.0, "error": msg[:240]}], "env"
    elapsed = round(time.monotonic() - started, 2)
    out = strip_ansi(proc.stdout or "").strip()
    err = strip_ansi(proc.stderr or "").strip()
    is_json, json_ok, json_summary, parsed_gates = _parse_verify_json_gates(out)
    json_contract_ok = (
        not is_json
        or (
            json_ok
            and bool(parsed_gates)
            and all(g["status"] != "fail" for g in parsed_gates)
            and any(g["status"] == "pass" for g in parsed_gates)
        )
    )
    if proc.returncode == 0 and json_contract_ok:
        headline = json_summary or (out.splitlines()[-1] if out else "all checks passed")
        gates = parsed_gates or [{"name": "verify", "status": "pass", "secs": elapsed, "error": ""}]
        return True, f"外置门禁通过（{elapsed:.1f}s）：{headline[:180]}", gates, "none"

    first_err = ""
    if parsed_gates:
        failed_gate = next((g for g in parsed_gates if g["status"] == "fail"), None)
        if failed_gate:
            first_err = f"{failed_gate['name']}: {failed_gate['error']}" if failed_gate["error"] else failed_gate["name"]
    if is_json and not json_contract_ok and not first_err:
        first_err = json_summary or "结构化门禁回执未通过（ok=false、空门禁数组或无通过项）"
    if not first_err:
        for stream in (err, out):
            for raw in stream.splitlines():
                s = raw.strip()
                if s:
                    first_err = s[:220]
                    break
            if first_err:
                break
    combined = f"{first_err}\n{err}\n{out}"
    sb_block = ""
    if not parsed_gates and ("read-only file system" in combined.lower() or "sandbox blocked" in combined.lower()):
        sb_block = detect_sandbox_block("custom", out, err, combined)
    fk = _classify_failure_kind("failed", combined, blocked_reason=sb_block, default="code_verify")
    gates = parsed_gates or [{"name": "verify", "status": "fail", "secs": elapsed, "error": (first_err or "failed")[:240]}]
    if all(g["status"] != "fail" for g in gates):
        gates = [{"name": "verify", "status": "fail", "secs": elapsed, "error": (first_err or "failed")[:240]}]
    tail_src = json_summary or "\n".join((err or out).splitlines()[-12:])[-1200:]
    summary = f"外置门禁失败（rc={proc.returncode}，{elapsed:.1f}s）：{first_err or 'failed'}"
    if tail_src:
        summary = f"{summary}\n{tail_src}"
    return False, summary, gates, fk


_SKIP_REPO_SCAN_DIRS: frozenset[str] = frozenset(
    {"node_modules", "target", "dist", "build", "vendor", "venv", ".venv", "__pycache__"}
)


def _resolve_bounded_git_root(
    cand_path: str,
    boundary_real: str,
    *,
    allow_outside: bool = False,
    log_fn: Callable[[str], None] | None = None,
) -> str | None:
    """Resolve `cand_path` to a git toplevel via `os.path.realpath` and enforce boundary containment."""
    if not cand_path or not boundary_real:
        return None
    boundary_norm = os.path.realpath(os.path.abspath(boundary_real))
    cand_abs = os.path.abspath(cand_path)
    cand_real = os.path.realpath(cand_abs)
    if not allow_outside and not _is_same_or_parent_dir(boundary_norm, cand_real):
        if log_fn:
            log_fn(
                f"[agenct-node] [repo-resolve] rejected out-of-bounds candidate '{cand_path}' -> "
                f"'{cand_real}' (outside '{boundary_norm}')"
            )
        return None
    if not os.path.isdir(cand_real):
        return None

    cand_dot_git = os.path.join(cand_real, ".git")
    if os.path.islink(cand_dot_git) and not allow_outside:
        dg_real = os.path.realpath(cand_dot_git)
        if not _is_same_or_parent_dir(boundary_norm, dg_real):
            if log_fn:
                log_fn(
                    f"[agenct-node] [repo-resolve] rejected candidate '{cand_real}' with out-of-bounds "
                    f".git symlink -> '{dg_real}' (outside '{boundary_norm}')"
                )
            return None

    top_p = _run_git(cand_real, "rev-parse", "--show-toplevel")
    if top_p.returncode != 0 or not top_p.stdout.strip():
        return None
    repo_real = os.path.realpath(top_p.stdout.strip())
    if not os.path.isdir(repo_real):
        return None
    if not allow_outside and not _is_same_or_parent_dir(boundary_norm, repo_real):
        if log_fn:
            log_fn(
                f"[agenct-node] [repo-resolve] rejected git toplevel '{repo_real}' outside boundary '{boundary_norm}'"
            )
        return None

    repo_dot_git = os.path.join(repo_real, ".git")
    if os.path.islink(repo_dot_git) and not allow_outside:
        rdg_real = os.path.realpath(repo_dot_git)
        if not _is_same_or_parent_dir(boundary_norm, rdg_real):
            if log_fn:
                log_fn(
                    f"[agenct-node] [repo-resolve] rejected repo '{repo_real}' with out-of-bounds "
                    f".git symlink -> '{rdg_real}' (outside '{boundary_norm}')"
                )
            return None

    if repo_real != boundary_norm and not allow_outside:
        if not os.path.exists(repo_dot_git):
            return None
        rdg_real = os.path.realpath(repo_dot_git)
        if not _is_same_or_parent_dir(boundary_norm, rdg_real):
            if log_fn:
                log_fn(
                    f"[agenct-node] [repo-resolve] rejected child repo '{repo_real}' with out-of-bounds "
                    f".git -> '{rdg_real}' (outside '{boundary_norm}')"
                )
            return None
        common_p = _run_git(repo_real, "rev-parse", "--git-common-dir")
        if common_p.returncode != 0 or not common_p.stdout.strip():
            return None
        common_raw = common_p.stdout.strip()
        common_abs = common_raw if os.path.isabs(common_raw) else os.path.join(repo_real, common_raw)
        common_real = os.path.realpath(common_abs)
        if not _is_same_or_parent_dir(boundary_norm, common_real):
            if log_fn:
                log_fn(
                    f"[agenct-node] [repo-resolve] rejected child repo '{repo_real}' with out-of-bounds "
                    f"git-common-dir '{common_real}' (outside '{boundary_norm}')"
                )
            return None

    return repo_real


def _discover_child_git_repos(
    parent_real: str,
    *,
    allow_outside: bool = False,
    log_fn: Callable[[str], None] | None = None,
) -> list[tuple[str, str, str]]:
    """Discover bounded child git repositories `(repo_name, rel_path, repo_real)` under `parent_real`."""
    sub_repos: list[tuple[str, str, str]] = []
    if not parent_real or not os.path.isdir(parent_real):
        return sub_repos
    root_real = os.path.realpath(os.path.abspath(parent_real))
    try:
        entries = sorted(os.listdir(root_real))
    except OSError:
        return sub_repos

    for name in entries:
        if name.startswith("."):
            continue
        full = os.path.join(root_real, name)
        cand_real = os.path.realpath(full)
        if not allow_outside and not _is_same_or_parent_dir(root_real, cand_real):
            if os.path.islink(full) or os.path.exists(os.path.join(full, ".git")):
                if log_fn:
                    log_fn(
                        f"[agenct-node] [repo-resolve] rejected out-of-bounds child symlink '{full}' -> "
                        f"'{cand_real}' (outside '{root_real}')"
                    )
            continue
        if not os.path.isdir(cand_real):
            continue
        dot_git = os.path.join(cand_real, ".git")
        if os.path.exists(dot_git) or os.path.islink(dot_git):
            repo_real = _resolve_bounded_git_root(
                cand_real, root_real, allow_outside=allow_outside, log_fn=log_fn
            )
            if repo_real and repo_real == cand_real:
                sub_repos.append((name, name, repo_real))
            continue

        if os.path.islink(full) or name.lower() in _SKIP_REPO_SCAN_DIRS:
            continue
        try:
            nested_entries = sorted(os.listdir(cand_real))
        except OSError:
            continue
        for sub_name in nested_entries:
            if sub_name.startswith("."):
                continue
            sub_full = os.path.join(cand_real, sub_name)
            sub_real = os.path.realpath(sub_full)
            if not allow_outside and not _is_same_or_parent_dir(root_real, sub_real):
                if os.path.islink(sub_full) or os.path.exists(os.path.join(sub_full, ".git")):
                    if log_fn:
                        log_fn(
                            f"[agenct-node] [repo-resolve] rejected out-of-bounds nested symlink '{sub_full}' -> "
                            f"'{sub_real}' (outside '{root_real}')"
                        )
                continue
            if not os.path.isdir(sub_real):
                continue
            sub_dot_git = os.path.join(sub_real, ".git")
            if os.path.exists(sub_dot_git) or os.path.islink(sub_dot_git):
                repo_real = _resolve_bounded_git_root(
                    sub_real, root_real, allow_outside=allow_outside, log_fn=log_fn
                )
                if repo_real and repo_real == sub_real:
                    sub_repos.append((sub_name, f"{name}/{sub_name}", repo_real))
    return sub_repos


def _match_unique_child_repo(
    query: str,
    child_repos: list[tuple[str, str, str]],
    boundary_real: str,
    *,
    label: str,
    log_fn: Callable[[str], None] | None = None,
) -> str | None:
    clean_q = query.strip().replace("\\", "/").strip("/")
    if not clean_q:
        return None
    if clean_q.startswith("./"):
        clean_q = clean_q[2:].strip("/")

    rel_hits: dict[str, str] = {}
    for _name, rel, rp in child_repos:
        if rel == clean_q:
            rel_hits[rp] = rel
    if len(rel_hits) == 1:
        chosen = next(iter(rel_hits))
        if log_fn:
            log_fn(
                f"[agenct-node] [repo-resolve] resolved {label} '{query}' to child git repo '{chosen}'"
            )
        return chosen

    name_hits: dict[str, str] = {}
    for name, rel, rp in child_repos:
        if name.lower() == clean_q.lower():
            name_hits.setdefault(rp, rel)
    if len(name_hits) == 1:
        chosen = next(iter(name_hits))
        if log_fn:
            log_fn(
                f"[agenct-node] [repo-resolve] resolved {label} '{query}' to child git repo '{chosen}'"
            )
        return chosen
    if len(name_hits) > 1:
        if log_fn:
            rels = ", ".join(sorted(name_hits.values()))
            log_fn(
                f"[agenct-node] [repo-resolve] {label} '{query}' matched multiple same-name child git repos "
                f"({rels}) under '{boundary_real}'; falling back to workdir"
            )
        return None
    if log_fn:
        log_fn(
            f"[agenct-node] [repo-resolve] {label} '{query}' did not match any bounded child git repo "
            f"under '{boundary_real}'; falling back to workdir"
        )
    return None


def _resolve_target_git_repo(
    workdir: str,
    hint_text: str = "",
    *,
    project: dict | None = None,
    explicit_repo: str = "",
    target_branch: str = "",
    allow_outside: bool = False,
    log_fn: Callable[[str], None] | None = None,
) -> str | None:
    """Deterministically resolve the target git repository root within `workdir` boundary.

    Priority:
      1. Explicit `project` (`repo_path` / `name`) or `explicit_repo` — never falls through
         to heuristics if unmatched, ambiguous, or outside `os.path.realpath(workdir)`.
      2. `workdir` itself when it is a valid bounded git repository root.
      3. Multi-repo non-git parent directory ONLY when `hint_text` explicitly and uniquely
         identifies one bounded child git repository (never guesses from `target_branch` or
         single-child count; returns `None` on zero or multiple matches).
    """
    if not workdir or not os.path.isdir(workdir) or not shutil.which("git"):
        return None
    real_wd = os.path.realpath(os.path.abspath(workdir))

    def _within_boundary(cand_real: str) -> bool:
        return _is_same_or_parent_dir(real_wd, cand_real) or allow_outside

    def _resolve_explicit_spec(raw_rp: str, repo_name: str, label: str) -> str | None:
        if raw_rp:
            cand_abs = os.path.abspath(raw_rp if os.path.isabs(raw_rp) else os.path.join(real_wd, raw_rp))
            real_cand = os.path.realpath(cand_abs)
            if not _within_boundary(real_cand):
                if log_fn:
                    log_fn(
                        f"[agenct-node] [repo-resolve] {label} '{raw_rp}' resolved to '{real_cand}' "
                        f"outside workdir boundary '{real_wd}'; falling back to workdir"
                    )
                return None
            if not os.path.isdir(real_cand):
                if log_fn:
                    log_fn(
                        f"[agenct-node] [repo-resolve] {label} '{raw_rp}' does not exist under '{real_wd}'; "
                        "falling back to workdir"
                    )
                return None
            top_root = _resolve_bounded_git_root(
                real_cand, real_wd, allow_outside=allow_outside, log_fn=log_fn
            )
            if top_root:
                if top_root != real_wd and log_fn:
                    log_fn(
                        f"[agenct-node] [repo-resolve] resolved {label} git root '{top_root}' from '{real_wd}'"
                    )
                return top_root
            if repo_name:
                scoped_children = _discover_child_git_repos(
                    real_cand, allow_outside=allow_outside, log_fn=log_fn
                )
                return _match_unique_child_repo(
                    repo_name,
                    scoped_children,
                    real_wd,
                    label=f"{label} name",
                    log_fn=log_fn,
                )
            if log_fn:
                log_fn(
                    f"[agenct-node] [repo-resolve] {label} '{raw_rp}' is not a git repository and no "
                    f"explicit child repo name was provided; falling back to workdir"
                )
            return None

        if repo_name:
            if "/" not in repo_name.replace("\\", "/") and (
                os.path.exists(os.path.join(real_wd, ".git"))
                or os.path.islink(os.path.join(real_wd, ".git"))
            ):
                wd_self = _resolve_bounded_git_root(
                    real_wd, real_wd, allow_outside=allow_outside, log_fn=log_fn
                )
                if wd_self and os.path.basename(wd_self).lower() == repo_name.lower():
                    return wd_self
            cand_abs = os.path.abspath(
                repo_name if os.path.isabs(repo_name) else os.path.join(real_wd, repo_name)
            )
            real_cand = os.path.realpath(cand_abs)
            if not _within_boundary(real_cand):
                if log_fn:
                    log_fn(
                        f"[agenct-node] [repo-resolve] {label} '{repo_name}' resolved to '{real_cand}' "
                        f"outside workdir boundary '{real_wd}'; falling back to workdir"
                    )
                return None
            child_repos = _discover_child_git_repos(
                real_wd, allow_outside=allow_outside, log_fn=log_fn
            )
            matched = _match_unique_child_repo(
                repo_name, child_repos, real_wd, label=label, log_fn=log_fn
            )
            if matched:
                return matched
            if os.path.isdir(real_cand):
                top_root = _resolve_bounded_git_root(
                    real_cand, real_wd, allow_outside=allow_outside, log_fn=log_fn
                )
                if top_root and top_root == real_cand:
                    return top_root
            return None
        return None

    clean_explicit = (explicit_repo or "").strip()
    if clean_explicit:
        return _resolve_explicit_spec(
            clean_explicit if (os.path.isabs(clean_explicit) or "/" in clean_explicit.replace("\\", "/")) else "",
            "" if os.path.isabs(clean_explicit) else clean_explicit,
            "explicit repo",
        )

    if isinstance(project, dict):
        raw_rp = str(project.get("repo_path") or "").strip()
        proj_name = str(project.get("name") or "").strip()
        if raw_rp or proj_name:
            return _resolve_explicit_spec(raw_rp, proj_name, "project")

    wd_dot_git = os.path.join(real_wd, ".git")
    if os.path.exists(wd_dot_git) or os.path.islink(wd_dot_git):
        return _resolve_bounded_git_root(
            real_wd, real_wd, allow_outside=allow_outside, log_fn=log_fn
        )

    sub_repos = _discover_child_git_repos(real_wd, allow_outside=allow_outside, log_fn=log_fn)
    if not sub_repos:
        if allow_outside:
            wd_root = _resolve_bounded_git_root(
                real_wd, real_wd, allow_outside=True, log_fn=log_fn
            )
            if wd_root:
                return wd_root
        if log_fn:
            log_fn(
                f"[agenct-node] [repo-resolve] workdir '{real_wd}' is not a git repository and contains "
                "no bounded child git repos; falling back to workdir"
            )
        return None

    if not hint_text.strip():
        if log_fn:
            rels = ", ".join(rel for _n, rel, _rp in sub_repos)
            log_fn(
                f"[agenct-node] [repo-resolve] workdir '{real_wd}' is not a git repo and no explicit "
                f"project/subrepo was specified among ({rels}); falling back to workdir"
            )
        return None

    # Strip branch ref tokens (such as `agenct/<goal_id>`) so branch namespaces never masquerade as child repo names.
    scan_text = hint_text
    clean_tb = (target_branch or "").strip()
    if clean_tb and "/" in clean_tb:
        scan_text = re.sub(
            rf"(?<![A-Za-z0-9_./-]){re.escape(clean_tb)}(?![A-Za-z0-9_./-])",
            " ",
            scan_text,
            flags=re.IGNORECASE,
        )
    scan_text = re.sub(r"\brefs/(?:heads|tags|remotes)/[A-Za-z0-9._/-]+", " ", scan_text)

    referenced: dict[str, str] = {}
    path_token_re = re.compile(
        r"(?:/[A-Za-z0-9._-]+){2,}|(?:\./[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*)|(?:[A-Za-z0-9._-]+/[A-Za-z0-9._/-]+)"
    )
    for token in path_token_re.findall(scan_text):
        clean_tok = token.rstrip(".,;:)")
        if not clean_tok:
            continue
        is_abs = os.path.isabs(clean_tok)
        rel_norm = clean_tok[2:] if clean_tok.startswith("./") else clean_tok
        rel_norm = rel_norm.strip("/")
        cand_abs = os.path.abspath(clean_tok if is_abs else os.path.join(real_wd, rel_norm))
        cand_real = os.path.realpath(cand_abs)
        if not _within_boundary(cand_real):
            continue
        for _name, rel, repo_path in sub_repos:
            if not _is_same_or_parent_dir(repo_path, cand_real):
                continue
            if is_abs or rel_norm == rel or os.path.exists(cand_abs):
                referenced.setdefault(repo_path, rel)
            elif rel_norm.startswith(rel + "/") and rel.split("/", 1)[0].lower() != "agenct" and "." in os.path.basename(rel_norm):
                referenced.setdefault(repo_path, rel)

    unique_names = sorted({name for name, _rel, _rp in sub_repos}, key=len, reverse=True)
    for name in unique_names:
        pat = re.compile(
            rf"(?<![A-Za-z0-9_./-]){re.escape(name)}(?![A-Za-z0-9_/-])(?!(?:\.[A-Za-z0-9_-]))",
            re.IGNORECASE,
        )
        if pat.search(scan_text):
            for cand_name, rel, repo_path in sub_repos:
                if cand_name.lower() == name.lower():
                    referenced.setdefault(repo_path, rel)

    if len(referenced) == 1:
        chosen = next(iter(referenced))
        if log_fn:
            log_fn(
                f"[agenct-node] [repo-resolve] workdir '{real_wd}' is not a git repo; "
                f"resolved explicit child git repo '{chosen}'"
            )
        return chosen

    if log_fn:
        if len(referenced) > 1:
            rels = ", ".join(sorted(referenced.values()))
            log_fn(
                f"[agenct-node] [repo-resolve] workdir '{real_wd}' is not a git repo and hint matched "
                f"multiple child repos ({rels}); falling back to workdir"
            )
        else:
            rels = ", ".join(rel for _n, rel, _rp in sub_repos)
            log_fn(
                f"[agenct-node] [repo-resolve] workdir '{real_wd}' is not a git repo and no unique "
                f"child git repo matched among ({rels}); falling back to workdir"
            )
    return None


def _resolve_verify_gates(verify_cmd: str, repo_dir: str, *, project: dict | None = None) -> tuple[list[tuple[str, str]], str]:
    proj_scope = ""
    if isinstance(project, dict):
        if "scope" in project:
            proj_scope = str(project.get("scope") or "").strip().lower()
            if proj_scope not in ("personal", "group"):
                return [], f"项目门禁拒绝空或未知的 scope 配置：{project.get('scope')!r}"
        else:
            proj_scope = "personal"
    specs: list[tuple[str, str]] = []
    host_raw = (verify_cmd or "").strip()
    if host_raw.lower() == "auto":
        if repo_dir and os.path.isdir(repo_dir):
            repo_real = os.path.realpath(os.path.abspath(repo_dir))
            if os.path.lexists(os.path.join(repo_real, "scripts", "verify.py")) or os.path.islink(os.path.join(repo_real, "scripts")):
                specs.append(("python3 scripts/verify.py --auto-e2e-on-ui --json", proj_scope))
    elif host_raw:
        specs.append((host_raw, proj_scope))
    proj_raw = str(project.get("verify_cmd") or "").strip() if isinstance(project, dict) else ""
    if proj_raw:
        proj_eff = "python3 scripts/verify.py --auto-e2e-on-ui --json" if proj_raw.lower() == "auto" else proj_raw
        if not any(cmd == proj_eff for cmd, _ in specs):
            specs.append((proj_eff, proj_scope))
    return specs, ""


def _resolve_verify_cmd(verify_cmd: str, repo_dir: str, *, project: dict | None = None) -> str:
    specs, err = _resolve_verify_gates(verify_cmd, repo_dir, project=project)
    return specs[-1][0] if (specs and not err) else ""


def _run_verify_gate_specs(specs: list[tuple[str, str]], cwd: str, **kwargs) -> tuple[bool, str, list[dict], str]:
    all_gates: list[dict] = []
    last_msg = ""
    for cmd, sc in specs:
        ok, msg, gates, fk = _run_external_verify_gate(cmd, cwd, project_scope=sc, **kwargs)
        all_gates.extend(gates)
        last_msg = msg
        if not ok:
            return False, msg, all_gates[:20], fk
    return True, last_msg, all_gates[:20], "none"


class WorktreeSession:
    """Host-enforced git worktree isolation for writable node tasks.

    The agent only ever sees and writes to `self.path`. On completion, the host node
    process verifies changes, squashes/lands a single local commit via fast-forward merge
    (never pushes), and removes the worktree. Any failure discards the worktree cleanly.
    """

    def __init__(
        self,
        *,
        main_repo: str,
        base_branch: str,
        base_commit: str,
        work_branch: str,
        path: str,
        branch_only: bool = False,
        branch_preexisted: bool = False,
        readonly_snapshot: bool = False,
    ) -> None:
        self.main_repo = main_repo
        self.base_branch = base_branch
        self.base_commit = base_commit
        self.work_branch = work_branch
        self.path = path
        self.branch_only = branch_only
        self.branch_preexisted = branch_preexisted
        self.readonly_snapshot = readonly_snapshot
        self._cleaned = False

    @classmethod
    def prepare_readonly_snapshot(
        cls,
        workdir: str,
        task_id: str,
        *,
        hint_text: str = "",
        project: dict | None = None,
        explicit_repo: str = "",
        target_branch: str = "",
        allow_outside: bool = False,
    ) -> "WorktreeSession | None":
        """Create a detached read-only worktree pointing at an existing `target_branch`.

        Lets read-only `planner`/`reviewer` roles inspect the latest commits on a persistent
        evolution branch (e.g. `agenct/self-evolve`) without touching `main_repo` or locking
        the branch ref. Returns `None` if the repo or branch does not exist yet.
        """
        explicit_branch = (target_branch or "").strip()
        if not explicit_branch:
            return None
        main_repo = _resolve_target_git_repo(
            workdir,
            hint_text=hint_text,
            project=project,
            explicit_repo=explicit_repo,
            target_branch=explicit_branch,
            allow_outside=allow_outside,
            log_fn=_log_repo_notice,
        )
        if not main_repo:
            return None
        branch_proc = _run_git(main_repo, "symbolic-ref", "--quiet", "--short", "HEAD")
        base_branch = branch_proc.stdout.strip() if branch_proc.returncode == 0 else ""
        ref_proc = _run_git(main_repo, "rev-parse", "--verify", "--quiet", f"refs/heads/{explicit_branch}")
        if ref_proc.returncode == 0 and ref_proc.stdout.strip():
            snap_commit = ref_proc.stdout.strip()
            branch_preexisted = True
            snap_branch = explicit_branch
        else:
            # First-round readonly planner/reviewer before `target_branch` is created:
            # snapshot the resolved repository's configured base_branch or HEAD instead of
            # silently falling back to a non-git parent directory.
            snap_commit = ""
            base_label = base_branch or "HEAD"
            if isinstance(project, dict) and str(project.get("base_branch") or "").strip():
                proj_base = str(project.get("base_branch") or "").strip()
                pb_ref = _run_git(main_repo, "rev-parse", "--verify", "--quiet", f"refs/heads/{proj_base}")
                if pb_ref.returncode == 0 and pb_ref.stdout.strip():
                    snap_commit = pb_ref.stdout.strip()
                    base_label = proj_base
            if not snap_commit:
                head_proc = _run_git(main_repo, "rev-parse", "HEAD")
                if head_proc.returncode != 0 or not head_proc.stdout.strip():
                    return None
                snap_commit = head_proc.stdout.strip()
            branch_preexisted = False
            snap_branch = ""
            _log_repo_notice(
                f"[agenct-node] [worktree-readonly] target_branch '{explicit_branch}' not yet created in "
                f"'{main_repo}'; prepared baseline snapshot from {base_label}@{snap_commit[:7]}"
            )

        _run_git(main_repo, "worktree", "prune")
        wt_root = os.path.join(tempfile.gettempdir(), "agenct-worktrees")
        os.makedirs(wt_root, mode=0o700, exist_ok=True)
        safe_tid = re.sub(r"[^A-Za-z0-9._-]", "_", task_id or "ro")[:32] or "ro"
        suffix = uuid.uuid4().hex[:6]
        wt_path = os.path.join(wt_root, f"ro-{safe_tid}-{suffix}")
        add_proc = _run_git(main_repo, "worktree", "add", "--detach", wt_path, snap_commit, timeout=60)
        if add_proc.returncode != 0:
            raise WorktreeSetupError(
                f"[worktree-readonly] 创建只读分支快照失败（{explicit_branch}）：{_git_first_error(add_proc)}"
            )
        return cls(
            main_repo=main_repo,
            base_branch=base_branch,
            base_commit=snap_commit,
            work_branch=snap_branch,
            path=wt_path,
            branch_only=True,
            branch_preexisted=branch_preexisted,
            readonly_snapshot=True,
        )

    @classmethod
    def prepare(
        cls,
        workdir: str,
        task_id: str,
        state_dir: str | None = None,
        hint_text: str = "",
        *,
        project: dict | None = None,
        explicit_repo: str = "",
        target_branch: str = "",
        allow_outside: bool = False,
    ) -> "WorktreeSession | None":
        main_repo = _resolve_target_git_repo(
            workdir,
            hint_text=hint_text,
            project=project,
            explicit_repo=explicit_repo,
            target_branch=target_branch,
            allow_outside=allow_outside,
            log_fn=_log_repo_notice,
        )
        if not main_repo:
            return None

        branch_proc = _run_git(main_repo, "symbolic-ref", "--quiet", "--short", "HEAD")
        base_branch = branch_proc.stdout.strip()
        if branch_proc.returncode != 0 or not base_branch:
            raise WorktreeSetupError(
                "[worktree-detached] 主仓库处于 detached HEAD，无法启用任务级 worktree 隔离。"
            )
        head_proc = _run_git(main_repo, "rev-parse", "HEAD")
        if head_proc.returncode != 0 or not head_proc.stdout.strip():
            raise WorktreeSetupError("[worktree-no-head] 主仓库尚无初始提交，无法创建 worktree。")
        base_commit = head_proc.stdout.strip()

        explicit_branch = (target_branch or "").strip()
        branch_only = bool(explicit_branch) and explicit_branch != base_branch
        if not branch_only:
            dirty_proc = _run_git(main_repo, "status", "--porcelain")
            if dirty_proc.returncode != 0:
                raise WorktreeSetupError(f"[worktree-status] 检查主工作区状态失败：{_git_first_error(dirty_proc)}")
            if dirty_proc.stdout.strip():
                raise WorktreeSetupError(
                    "[worktree-dirty] 主工作区存在未提交改动，已阻止隔离执行以避免合入冲突。"
                )

        _run_git(main_repo, "worktree", "prune")
        # Keep worktrees outside both main_repo (zero status pollution) and state_dir
        # (state_dir is masked inside OS sandboxes).
        wt_root = os.path.join(tempfile.gettempdir(), "agenct-worktrees")
        os.makedirs(wt_root, mode=0o700, exist_ok=True)
        safe_tid = re.sub(r"[^A-Za-z0-9._-]", "_", task_id or "task")[:32] or "task"
        suffix = uuid.uuid4().hex[:6]
        work_branch = explicit_branch or f"agenct-wt/{safe_tid}-{suffix}"
        wt_path = os.path.join(wt_root, f"{safe_tid}-{suffix}")

        branch_ref = _run_git(main_repo, "rev-parse", "--verify", "--quiet", f"refs/heads/{work_branch}")
        branch_exists = bool(explicit_branch) and branch_ref.returncode == 0 and bool(branch_ref.stdout.strip())
        if branch_exists:
            start_commit = branch_ref.stdout.strip()
            add_proc = _run_git(main_repo, "worktree", "add", wt_path, work_branch, timeout=60)
        else:
            start_commit = base_commit
            if branch_only and project and str(project.get("base_branch") or "").strip():
                proj_base = str(project.get("base_branch") or "").strip()
                pb_ref = _run_git(main_repo, "rev-parse", "--verify", "--quiet", f"refs/heads/{proj_base}")
                if pb_ref.returncode == 0 and pb_ref.stdout.strip():
                    start_commit = pb_ref.stdout.strip()
            add_proc = _run_git(main_repo, "worktree", "add", "-b", work_branch, wt_path, start_commit, timeout=60)
        if add_proc.returncode != 0:
            raise WorktreeSetupError(f"[worktree-create] 创建隔离 worktree 失败：{_git_first_error(add_proc)}")
        return cls(
            main_repo=main_repo,
            base_branch=base_branch,
            base_commit=start_commit,
            work_branch=work_branch,
            path=wt_path,
            branch_only=branch_only,
            branch_preexisted=branch_exists,
        )

    def changed_files(self) -> list[str]:
        committed = _run_git(self.path, "diff", "--name-only", f"{self.base_commit}..HEAD").stdout.splitlines()
        unstaged = _run_git(self.path, "diff", "--name-only").stdout.splitlines()
        staged = _run_git(self.path, "diff", "--cached", "--name-only").stdout.splitlines()
        untracked = _run_git(self.path, "ls-files", "--others", "--exclude-standard").stdout.splitlines()
        return sorted(
            {
                clean
                for p in (*committed, *unstaged, *staged, *untracked)
                if (clean := p.strip()) and clean != ".cache" and not clean.startswith(".cache/")
            }
        )

    def diff_stat(self) -> str:
        proc = _run_git(self.path, "diff", "--shortstat", self.base_commit)
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()[:240]
        proc2 = _run_git(self.path, "diff", "--shortstat", f"{self.base_commit}..HEAD")
        return proc2.stdout.strip()[:240] if proc2.returncode == 0 else ""

    def preserve_checkpoint(self, title: str) -> tuple[bool, str, str]:
        """Save any uncommitted or committed changes onto `self.work_branch` so work is never lost."""
        changed = self.changed_files()
        if not changed:
            return False, "", ""
        wt_dirty = _run_git(self.path, "status", "--porcelain").stdout.strip()
        if wt_dirty:
            add_p = _run_git(self.path, "add", "-A")
            if add_p.returncode == 0 and _run_git(self.path, "diff", "--cached", "--name-only").stdout.strip():
                clean_title = " ".join((title or "node task").splitlines()).strip()[:100]
                _run_git(self.path, "commit", "-m", f"wip: {clean_title}")
        head_sha = _run_git(self.path, "rev-parse", "--short", "HEAD").stdout.strip()
        return True, head_sha, self.diff_stat()

    def land_changes(self, title: str) -> tuple[bool, str]:
        """Squash this task's worktree changes into one clean commit.

        When `self.branch_only` is True (an explicit persistent target/evolution branch),
        the commit stays exclusively on `self.work_branch` without touching `main_repo`.
        Otherwise, fast-forward merge into `self.base_branch`.
        """
        if not self.branch_only:
            dirty_main = _run_git(self.main_repo, "status", "--porcelain")
            if dirty_main.returncode != 0 or dirty_main.stdout.strip():
                return False, "主工作区在执行期间出现未提交改动，已中止合并并保留隔离分支。"
            cur_branch = _run_git(self.main_repo, "symbolic-ref", "--quiet", "--short", "HEAD").stdout.strip()
            cur_head = _run_git(self.main_repo, "rev-parse", "HEAD").stdout.strip()
            if cur_branch != self.base_branch or cur_head != self.base_commit:
                return (
                    False,
                    f"主仓库基线已变动（{self.base_branch}@{self.base_commit[:7]} -> {cur_branch}@{cur_head[:7]}），已中止合并并保留隔离分支。",
                )

        # Preserve a single clean agent commit message if the agent already made exactly one commit
        # with no dirty files; otherwise collapse all changes from this turn into a single commit.
        wt_dirty = _run_git(self.path, "status", "--porcelain").stdout.strip()
        rev_cnt_raw = _run_git(self.path, "rev-list", "--count", f"{self.base_commit}..HEAD").stdout.strip()
        rev_cnt = int(rev_cnt_raw) if rev_cnt_raw.isdigit() else 0
        if not (rev_cnt == 1 and not wt_dirty):
            commit_msg = ""
            if rev_cnt >= 1:
                commit_msg = _run_git(self.path, "log", "-1", "--pretty=%B", "HEAD").stdout.strip()
            if not commit_msg:
                clean_title = " ".join((title or "node task").splitlines()).strip()[:120]
                commit_msg = f"auto: {clean_title}"
            reset_p = _run_git(self.path, "reset", "--soft", self.base_commit)
            if reset_p.returncode != 0:
                return False, f"合并前整理提交失败：{_git_first_error(reset_p)}"
            add_p = _run_git(self.path, "add", "-A")
            if add_p.returncode != 0:
                return False, f"暂存隔离工作区改动失败：{_git_first_error(add_p)}"
            if not _run_git(self.path, "diff", "--cached", "--name-only").stdout.strip():
                return True, ""
            commit_p = _run_git(self.path, "commit", "-m", commit_msg)
            if commit_p.returncode != 0:
                return False, f"隔离工作区提交失败：{_git_first_error(commit_p)}"

        landed_sha = _run_git(self.path, "rev-parse", "--short", "HEAD").stdout.strip()
        if self.branch_only:
            return True, landed_sha
        merge_p = _run_git(self.main_repo, "merge", "--ff-only", self.work_branch)
        if merge_p.returncode != 0:
            return False, f"快进合入 {self.base_branch} 失败：{_git_first_error(merge_p)}"
        return True, landed_sha

    def cleanup(self, *, delete_branch: bool = False, force_branch: bool = True) -> None:
        if self._cleaned:
            return
        self._cleaned = True
        if os.path.exists(self.path):
            rem = _run_git(self.main_repo, "worktree", "remove", "--force", self.path, timeout=60)
            if rem.returncode != 0 and os.path.exists(self.path):
                shutil.rmtree(self.path, ignore_errors=True)
                _run_git(self.main_repo, "worktree", "prune")
        else:
            _run_git(self.main_repo, "worktree", "prune")
        if delete_branch and not self.readonly_snapshot and not self.branch_preexisted:
            flag = "-D" if force_branch else "-d"
            _run_git(self.main_repo, "branch", flag, self.work_branch)


def execute_job(
    agent: str,
    job: dict,
    workdir: str,
    sandbox: str,
    timeout: int,
    cancel_event: threading.Event,
    progress_cb,
    meta_out: dict | None = None,
    idle_timeout: int = DEFAULT_IDLE_TIMEOUT,
    codex_tmux: bool = False,
    exec_backend: str | ExecBackend = "auto",
    allow_elevated: bool = False,
    sandbox_backend: str | SandboxBackend = "auto",
    state_dir: str | None = None,
    protect_control_paths: bool | None = None,
    worktree_isolate: bool = False,
    verify_cmd: str = "",
    verify_timeout: int = DEFAULT_VERIFY_TIMEOUT,
    verify_retries: int = DEFAULT_VERIFY_RETRIES,
    cleanup_ephemeral: bool = False,
) -> tuple[str, str, list[dict]]:
    eff_sandbox = resolve_job_sandbox(sandbox, job, allow_elevated=allow_elevated)
    project_cfg = job.get("project") if isinstance(job.get("project"), dict) else None
    explicit_repo = str(job.get("repo") or job.get("subrepo") or job.get("repo_path") or "").strip()
    target_branch = str(job.get("target_branch") or "").strip()
    wt: WorktreeSession | None = None
    resolved_direct_repo: str | None = None
    direct_base_branch = ""
    direct_base_commit = ""
    exec_workdir = workdir
    extra_env: dict[str, str] = {}
    allow_outside_wd = eff_sandbox == "unsafe-full"
    real_wd = os.path.realpath(os.path.abspath(workdir)) if (workdir and os.path.isdir(workdir)) else ""

    def _record_receipt(
        *,
        outcome: str,
        failure_kind: str = "none",
        branch_kept: bool = False,
        merged: bool = False,
        head_commit: str = "",
        files_changed: list[str] | None = None,
        diff_stat: str = "",
        gates: list[dict] | None = None,
        repair_attempts: int = 0,
        summary: str = "",
    ) -> None:
        if meta_out is None:
            return
        repo_root = wt.main_repo if wt is not None else (resolved_direct_repo or "")
        repo_path = repo_root or (
            str(project_cfg.get("repo_path") or "") if project_cfg else ""
        )
        repo_name = (
            os.path.basename(repo_root)
            if repo_root
            else (str(project_cfg.get("name") or "") if project_cfg else "")
        )
        base_br = (
            wt.base_branch
            if wt is not None
            else (
                direct_base_branch
                or (str(project_cfg.get("base_branch") or "") if project_cfg else "")
            )
        )
        base_sha = wt.base_commit[:12] if wt is not None else direct_base_commit[:12]
        meta_out["receipt"] = {
            "outcome": outcome,
            "failure_kind": failure_kind,
            "repo": repo_name,
            "repo_path": repo_path,
            "base_branch": base_br,
            "base_commit": base_sha,
            "branch": wt.work_branch if wt is not None else "",
            "branch_kept": bool(branch_kept),
            "merged": bool(merged),
            "head_commit": head_commit,
            "files_changed": list(files_changed or [])[:50],
            "diff_stat": diff_stat,
            "gates": list(gates or [])[:20],
            "verify_repair_attempts": int(repair_attempts),
            "summary": summary[:600],
        }

    hint_text = f"{job.get('title') or ''}\n{job.get('instruction') or ''}"
    if worktree_isolate and eff_sandbox != "readonly":
        try:
            wt = WorktreeSession.prepare(
                workdir,
                str(job.get("task_id") or ""),
                state_dir=state_dir,
                hint_text=hint_text,
                project=project_cfg,
                explicit_repo=explicit_repo,
                target_branch=target_branch,
                allow_outside=allow_outside_wd,
            )
        except WorktreeSetupError as exc:
            err_text = str(exc)
            _record_receipt(outcome="failed", failure_kind="env", summary=err_text)
            return "failed", err_text, []
        if wt is not None and not allow_outside_wd and (
            not real_wd or not _is_same_or_parent_dir(real_wd, os.path.realpath(wt.main_repo))
        ):
            _log_repo_notice(
                f"[agenct-node] [repo-resolve] rejected out-of-bounds worktree main_repo "
                f"'{wt.main_repo}' outside '{real_wd}'; falling back to workdir"
            )
            wt.cleanup(delete_branch=True)
            wt = None
        if wt is not None:
            exec_workdir = wt.path
            if meta_out is not None:
                meta_out["worktree_branch"] = wt.work_branch
                meta_out["worktree_repo"] = os.path.basename(wt.main_repo)
            if eff_sandbox == "workspace-write":
                extra_env.update(
                    resolve_workspace_cache_env(wt.path, os.environ, sandbox=eff_sandbox, force_all=True)
                )
    elif worktree_isolate and eff_sandbox == "readonly" and target_branch:
        try:
            wt = WorktreeSession.prepare_readonly_snapshot(
                workdir,
                str(job.get("task_id") or ""),
                hint_text=hint_text,
                project=project_cfg,
                explicit_repo=explicit_repo,
                target_branch=target_branch,
                allow_outside=False,
            )
        except WorktreeSetupError as exc:
            err_text = str(exc)
            _record_receipt(outcome="failed", failure_kind="env", summary=err_text)
            return "failed", err_text, []
        if wt is not None and (
            not real_wd or not _is_same_or_parent_dir(real_wd, os.path.realpath(wt.main_repo))
        ):
            _log_repo_notice(
                f"[agenct-node] [repo-resolve] rejected out-of-bounds readonly main_repo "
                f"'{wt.main_repo}' outside '{real_wd}'; falling back to workdir"
            )
            wt.cleanup(delete_branch=False)
            wt = None
        if wt is not None:
            exec_workdir = wt.path
            if meta_out is not None:
                meta_out["worktree_branch"] = wt.work_branch or wt.base_branch
                meta_out["worktree_repo"] = os.path.basename(wt.main_repo)

    # Non-isolated fallback (`wt is None`): NEVER shrink workspace scope on heuristic text hints.
    # Only narrow `exec_workdir` when an explicit `project` or `explicit_repo` is specified AND
    # its `os.path.realpath` stays strictly inside `real_wd` (unless `unsafe-full`).
    has_explicit_repo_target = bool(explicit_repo) or (
        isinstance(project_cfg, dict)
        and bool(
            str(project_cfg.get("repo_path") or "").strip()
            or str(project_cfg.get("name") or "").strip()
        )
    )
    if wt is None and real_wd and shutil.which("git"):
        if has_explicit_repo_target:
            cand_repo = _resolve_target_git_repo(
                workdir,
                hint_text="",
                project=project_cfg,
                explicit_repo=explicit_repo,
                target_branch=target_branch,
                allow_outside=allow_outside_wd,
                log_fn=_log_repo_notice,
            )
            if cand_repo:
                cand_real = os.path.realpath(os.path.abspath(cand_repo))
                if allow_outside_wd or _is_same_or_parent_dir(real_wd, cand_real):
                    resolved_direct_repo = cand_real
                    if cand_real != real_wd:
                        exec_workdir = cand_real
                    br_p = _run_git(cand_real, "symbolic-ref", "--quiet", "--short", "HEAD")
                    if br_p.returncode == 0:
                        direct_base_branch = br_p.stdout.strip()
                    hd_p = _run_git(cand_real, "rev-parse", "HEAD")
                    if hd_p.returncode == 0:
                        direct_base_commit = hd_p.stdout.strip()
                    if meta_out is not None:
                        meta_out["worktree_repo"] = os.path.basename(cand_real)
                        if direct_base_branch:
                            meta_out["worktree_branch"] = direct_base_branch
                else:
                    _log_repo_notice(
                        f"[agenct-node] [repo-resolve] rejected out-of-bounds fallback repo "
                        f"'{cand_real}' outside '{real_wd}'; keeping workdir"
                    )
        elif os.path.exists(os.path.join(real_wd, ".git")) or os.path.islink(os.path.join(real_wd, ".git")):
            wd_git_root = _resolve_bounded_git_root(
                real_wd, real_wd, allow_outside=allow_outside_wd, log_fn=_log_repo_notice
            )
            if wd_git_root:
                resolved_direct_repo = wd_git_root
                br_p = _run_git(wd_git_root, "symbolic-ref", "--quiet", "--short", "HEAD")
                if br_p.returncode == 0:
                    direct_base_branch = br_p.stdout.strip()
                hd_p = _run_git(wd_git_root, "rev-parse", "HEAD")
                if hd_p.returncode == 0:
                    direct_base_commit = hd_p.stdout.strip()

    verify_target_dir = wt.path if wt is not None else exec_workdir
    verify_specs, pre_err = _resolve_verify_gates(verify_cmd, verify_target_dir, project=project_cfg)
    max_verify_repairs = max(0, int(verify_retries))
    landed_ok = False
    keep_branch = False
    try:
        if eff_sandbox != "readonly" and (pre_err or verify_specs):
            if not pre_err:
                for v_cmd, v_sc in verify_specs:
                    _, pre_err = _parse_verify_cmd_argv(
                        v_cmd,
                        verify_target_dir,
                        allow_outside=allow_outside_wd,
                        forbid_inline_eval=(v_sc == "group"),
                        masked_paths=default_masked_paths(state_dir=state_dir),
                    )
                    if pre_err:
                        break
            if pre_err:
                keep_branch = bool(wt is not None and wt.branch_only and wt.branch_preexisted)
                if meta_out is not None:
                    meta_out["verify_failed"] = True
                    meta_out["blocked_reason"] = pre_err[:160]
                _record_receipt(
                    outcome="blocked",
                    failure_kind="sandbox",
                    branch_kept=keep_branch,
                    head_commit=wt.base_commit[:7] if (keep_branch and wt is not None) else "",
                    gates=[{"name": "verify", "status": "fail", "secs": 0.0, "error": pre_err[:240]}],
                    summary=pre_err,
                )
                return "failed", f"[verify-gate-failed] {pre_err}", []
        status, content, attachments = _execute_job_inner(
            agent,
            job,
            exec_workdir,
            sandbox,
            timeout,
            cancel_event,
            progress_cb,
            meta_out=meta_out,
            idle_timeout=idle_timeout,
            codex_tmux=codex_tmux,
            exec_backend=exec_backend,
            allow_elevated=allow_elevated,
            sandbox_backend=sandbox_backend,
            state_dir=state_dir,
            protect_control_paths=protect_control_paths,
            extra_env=extra_env,
            cleanup_ephemeral=cleanup_ephemeral,
        )
        if wt is not None and not wt.readonly_snapshot:
            if status == "completed":
                changed = wt.changed_files()
                if not changed:
                    kept_existing = bool(wt.branch_only and wt.branch_preexisted)
                    if kept_existing:
                        keep_branch = True
                    _record_receipt(
                        outcome="ok",
                        failure_kind="none",
                        branch_kept=kept_existing,
                        head_commit=wt.base_commit[:7] if kept_existing else "",
                        summary="执行完成，无文件改动",
                    )
                    return status, content, attachments
                verify_note = ""
                last_gates: list[dict] = []
                repair_attempts = 0
                if verify_specs:
                    gate_ok = False
                    gate_msg = ""
                    gate_fk = "code_verify"
                    for attempt in range(max_verify_repairs + 1):
                        ok_gate, gate_msg, last_gates, gate_fk = _run_verify_gate_specs(
                            verify_specs,
                            wt.path,
                            main_repo=wt.main_repo,
                            allowed_root=wt.path,
                            sandbox=eff_sandbox,
                            sandbox_backend=sandbox_backend,
                            state_dir=state_dir,
                            protect_control_paths=protect_control_paths,
                            timeout=verify_timeout,
                            progress_cb=progress_cb,
                        )
                        if ok_gate:
                            gate_ok = True
                            break
                        # Hard guardrail: NEVER burn LLM self-heal rounds on env/auth/sandbox/timeout failures.
                        if gate_fk in ("env", "auth", "sandbox", "timeout") or attempt >= max_verify_repairs or cancel_event.is_set():
                            break
                        repair_attempts = attempt + 1
                        if progress_cb is not None:
                            progress_cb(
                                f"外置门禁未通过，正在同工作区自动修复 ({repair_attempts}/{max_verify_repairs})…",
                                gate_msg[:180],
                            )
                        repair_job = dict(job)
                        captured_sid = (
                            (meta_out or {}).get("agent_session_id")
                            or job.get("agent_session_id")
                            or ""
                        )
                        if captured_sid:
                            repair_job["agent_session_id"] = captured_sid
                        repair_job["instruction"] = (
                            f"[SYSTEM VERIFY-GATE SELF-HEAL {repair_attempts}/{max_verify_repairs}]\n"
                            "外置门禁验收未通过，请留在当前隔离工作区内仅修复以下报错，"
                            "不要扩大改动范围，严禁执行 git push：\n\n"
                            f"{gate_msg}"
                        )
                        r_status, r_content, r_attachments = _execute_job_inner(
                            agent,
                            repair_job,
                            exec_workdir,
                            sandbox,
                            timeout,
                            cancel_event,
                            progress_cb,
                            meta_out=meta_out,
                            idle_timeout=idle_timeout,
                            codex_tmux=codex_tmux,
                            exec_backend=exec_backend,
                            allow_elevated=allow_elevated,
                            sandbox_backend=sandbox_backend,
                            state_dir=state_dir,
                            protect_control_paths=protect_control_paths,
                            extra_env=extra_env,
                            cleanup_ephemeral=cleanup_ephemeral,
                        )
                        if r_content.strip():
                            content = truncate_utf8(
                                f"{content}\n\n[verify-self-heal #{repair_attempts}]\n{r_content}"
                            )
                        if r_attachments:
                            attachments = r_attachments
                        if r_status != "completed":
                            kept, head_sha, dstat = wt.preserve_checkpoint(str(job.get("title") or ""))
                            keep_branch = kept
                            fk = _classify_failure_kind(r_status, r_content, meta_out=meta_out, default="code_verify")
                            if meta_out is not None:
                                meta_out["verify_failed"] = True
                                meta_out["verify_repair_attempts"] = repair_attempts
                            branch_note = (
                                f"[worktree] 已保留进度分支 {wt.work_branch}（{head_sha}），主工作区未受影响。"
                                if kept
                                else "[worktree] 隔离工作区已清理，主工作区未受影响。"
                            )
                            _record_receipt(
                                outcome="failed",
                                failure_kind=fk,
                                branch_kept=kept,
                                head_commit=head_sha,
                                files_changed=wt.changed_files(),
                                diff_stat=dstat,
                                gates=last_gates,
                                repair_attempts=repair_attempts,
                                summary=f"自动修复第 {repair_attempts} 次未完成（status={r_status}）",
                            )
                            return (
                                "failed",
                                truncate_utf8(
                                    f"{content}\n\n[verify-gate-failed] 自动修复第 {repair_attempts} 次未完成（status={r_status}）。\n{branch_note}"
                                ),
                                attachments,
                            )
                        changed = wt.changed_files()
                        if not changed:
                            _record_receipt(outcome="ok", failure_kind="none", summary="修复后无残留改动")
                            return r_status, content, attachments

                    if not gate_ok:
                        kept, head_sha, dstat = wt.preserve_checkpoint(str(job.get("title") or ""))
                        keep_branch = kept
                        if meta_out is not None:
                            meta_out["verify_failed"] = True
                            meta_out["verify_repair_attempts"] = repair_attempts
                            if gate_fk == "sandbox":
                                meta_out["blocked_reason"] = gate_msg.splitlines()[0][:160]
                        retry_note = (
                            f"（已自动修复 {repair_attempts} 次仍未通过）"
                            if repair_attempts > 0
                            else (
                                "（门禁沙箱策略已拦截，未触发盲目自修）"
                                if gate_fk == "sandbox"
                                else ("（环境故障已熔断，未触发盲目自修）" if gate_fk in ("env", "auth") else "")
                            )
                        )
                        branch_note = (
                            f"[worktree] 已保留进度分支 {wt.work_branch}（{head_sha}），主工作区未受影响。"
                            if kept
                            else "[worktree] 隔离工作区已清理，主工作区未受影响。"
                        )
                        _record_receipt(
                            outcome="blocked" if gate_fk == "sandbox" else "failed",
                            failure_kind=gate_fk,
                            branch_kept=kept,
                            head_commit=head_sha,
                            files_changed=changed,
                            diff_stat=dstat,
                            gates=last_gates,
                            repair_attempts=repair_attempts,
                            summary=gate_msg.splitlines()[0],
                        )
                        return (
                            "failed",
                            truncate_utf8(
                                f"{content}\n\n[verify-gate-failed] {gate_msg}{retry_note}\n{branch_note}"
                            ),
                            attachments,
                        )
                    if meta_out is not None and repair_attempts > 0:
                        meta_out["verify_repair_attempts"] = repair_attempts
                    heal_tag = f"（同工作区自动修复 {repair_attempts} 次后通过）" if repair_attempts > 0 else ""
                    verify_note = f"\n[verify-gate] {gate_msg}{heal_tag}"
                dstat = wt.diff_stat()
                ok_land, land_info = wt.land_changes(str(job.get("title") or ""))
                if not ok_land:
                    kept, head_sha, dstat_fb = wt.preserve_checkpoint(str(job.get("title") or ""))
                    keep_branch = kept
                    _record_receipt(
                        outcome="failed",
                        failure_kind="merge_conflict",
                        branch_kept=kept,
                        head_commit=head_sha,
                        files_changed=changed,
                        diff_stat=dstat_fb or dstat,
                        gates=last_gates,
                        repair_attempts=repair_attempts,
                        summary=land_info,
                    )
                    return (
                        "failed",
                        truncate_utf8(f"{content}{verify_note}\n\n[worktree-merge-failed] {land_info}"),
                        attachments,
                    )
                landed_ok = True
                if wt.branch_only:
                    keep_branch = True
                if land_info:
                    if meta_out is not None:
                        meta_out["worktree_commit"] = land_info
                    if wt.branch_only:
                        _record_receipt(
                            outcome="ok",
                            failure_kind="none",
                            branch_kept=True,
                            merged=False,
                            head_commit=land_info,
                            files_changed=changed,
                            diff_stat=dstat,
                            gates=last_gates,
                            repair_attempts=repair_attempts,
                            summary=f"已提交到隔离分支 {wt.work_branch}@{land_info}（{len(changed)} 个文件，未合入 {wt.base_branch}）",
                        )
                        content = truncate_utf8(
                            f"{content}{verify_note}\n\n[worktree] 已提交到持久分支 {wt.work_branch}@{land_info}（{len(changed)} 个文件，未合入 {wt.base_branch}、未推送远端）。"
                        )
                    else:
                        _record_receipt(
                            outcome="ok",
                            failure_kind="none",
                            branch_kept=False,
                            merged=True,
                            head_commit=land_info,
                            files_changed=changed,
                            diff_stat=dstat,
                            gates=last_gates,
                            repair_attempts=repair_attempts,
                            summary=f"已合入 {wt.base_branch}@{land_info}（{len(changed)} 个文件）",
                        )
                        content = truncate_utf8(
                            f"{content}{verify_note}\n\n[worktree] 已合入 {wt.base_branch}@{land_info}（{len(changed)} 个文件，未推送远端）。"
                        )
                else:
                    _record_receipt(
                        outcome="ok",
                        failure_kind="none",
                        branch_kept=wt.branch_only and wt.branch_preexisted,
                        merged=False,
                        gates=last_gates,
                        repair_attempts=repair_attempts,
                        summary="外置门禁通过，无文件变更",
                    )
                    if verify_note:
                        content = truncate_utf8(f"{content}{verify_note}")
                return status, content, attachments

            # Non-completed status: preserve any partial changes on `wt.work_branch` instead of losing work.
            kept, head_sha, dstat = wt.preserve_checkpoint(str(job.get("title") or ""))
            keep_branch = kept
            fk = _classify_failure_kind(status, content, meta_out=meta_out)
            outcome_val = "blocked" if fk == "sandbox" else "failed"
            branch_note = (
                f"[worktree] 任务未完成，已保留进度分支 {wt.work_branch}（{head_sha}），主工作区未受影响。"
                if kept
                else "[worktree] 任务未完成，隔离工作区已清理，主工作区未受影响。"
            )
            _record_receipt(
                outcome=outcome_val,
                failure_kind=fk,
                branch_kept=kept,
                head_commit=head_sha,
                files_changed=wt.changed_files() if kept else [],
                diff_stat=dstat,
                summary=content.splitlines()[0][:240] if content.strip() else f"status={status}",
            )
            return status, truncate_utf8(f"{content}\n\n{branch_note}"), attachments

        # Non-worktree mode with an explicit verify_cmd: still enforce host-side verification on writable runs.
        if verify_specs and eff_sandbox != "readonly" and status == "completed":
            ok_gate, gate_msg, last_gates, gate_fk = _run_verify_gate_specs(
                verify_specs,
                exec_workdir,
                main_repo=resolved_direct_repo or exec_workdir,
                allowed_root=real_wd or exec_workdir,
                sandbox=eff_sandbox,
                sandbox_backend=sandbox_backend,
                state_dir=state_dir,
                protect_control_paths=protect_control_paths,
                timeout=verify_timeout,
                progress_cb=progress_cb,
            )
            if not ok_gate:
                if meta_out is not None:
                    meta_out["verify_failed"] = True
                    if gate_fk == "sandbox":
                        meta_out["blocked_reason"] = gate_msg.splitlines()[0][:160]
                _record_receipt(
                    outcome="blocked" if gate_fk == "sandbox" else "failed",
                    failure_kind=gate_fk,
                    gates=last_gates,
                    summary=gate_msg.splitlines()[0],
                )
                return "failed", truncate_utf8(f"{content}\n\n[verify-gate-failed] {gate_msg}"), attachments
            _record_receipt(outcome="ok", failure_kind="none", gates=last_gates, summary=gate_msg.splitlines()[0])
            content = truncate_utf8(f"{content}\n\n[verify-gate] {gate_msg}")
            return status, content, attachments

        fk = _classify_failure_kind(status, content, meta_out=meta_out)
        ro_kept = bool(wt is not None and wt.readonly_snapshot and wt.branch_preexisted)
        ro_head = (
            wt.base_commit[:7]
            if (wt is not None and wt.readonly_snapshot and wt.base_commit)
            else direct_base_commit[:7]
        )
        _record_receipt(
            outcome="ok" if status == "completed" else ("blocked" if fk == "sandbox" else "failed"),
            failure_kind=fk,
            branch_kept=ro_kept,
            head_commit=ro_head,
            summary=content.splitlines()[0][:240] if content.strip() else status,
        )
        return status, content, attachments
    finally:
        if wt is not None:
            wt.cleanup(delete_branch=not keep_branch, force_branch=not landed_ok)


_UUID_CONV_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    re.IGNORECASE,
)


def _cleanup_ephemeral_agy_sessions(exe: str, sids: set[str]) -> None:
    """Best-effort deletion of transient stateless `agy` sessions after completion."""
    valid = sorted(s for s in sids if _UUID_CONV_RE.fullmatch(s))
    if not exe or not valid:
        return
    try:
        subprocess.run(
            [exe, "conversations", "clean", "--yes", *valid],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        pass


def _execute_job_inner(
    agent: str,
    job: dict,
    workdir: str,
    sandbox: str,
    timeout: int,
    cancel_event: threading.Event,
    progress_cb,
    meta_out: dict | None = None,
    idle_timeout: int = DEFAULT_IDLE_TIMEOUT,
    codex_tmux: bool = False,
    exec_backend: str | ExecBackend = "auto",
    allow_elevated: bool = False,
    sandbox_backend: str | SandboxBackend = "auto",
    state_dir: str | None = None,
    protect_control_paths: bool | None = None,
    extra_env: dict[str, str] | None = None,
    cleanup_ephemeral: bool = False,
) -> tuple[str, str, list[dict]]:
    eff_sandbox = resolve_job_sandbox(sandbox, job, allow_elevated=allow_elevated)
    eff_protect_control = (
        is_protect_control_paths_enabled()
        if protect_control_paths is None
        else bool(protect_control_paths)
    )
    if eff_sandbox == "unsafe-full":
        resolved_sb: SandboxBackend = DirectSandbox()
    else:
        resolved_sb = (
            sandbox_backend
            if isinstance(sandbox_backend, SandboxBackend)
            else resolve_sandbox_backend(sandbox_backend)
        )
    os_isolated = resolved_sb.os_isolated and eff_sandbox != "unsafe-full"
    fb_from = getattr(resolved_sb, "fallback_from", "")
    if eff_sandbox != "unsafe-full" and (
        fb_from in ("bwrap", "seatbelt") or fb_from.startswith("invalid:")
    ):
        reason = f"Explicit OS sandbox backend '{fb_from}' is unavailable; refusing fail-open execution"
        if meta_out is not None:
            meta_out["isolation"] = resolved_sb.name
            meta_out["blocked_reason"] = reason[:160]
        return "failed", f"[sandbox-blocked] {reason}", []
    eff_codex_tmux = bool(codex_tmux) and eff_sandbox == "workspace-write" and not os_isolated
    resolved_backend = (
        exec_backend if isinstance(exec_backend, ExecBackend) else resolve_exec_backend(exec_backend)
    )
    if meta_out is not None:
        meta_out["backend"] = resolved_backend.name
        meta_out["isolation"] = resolved_sb.name
    task_id_str = str(job.get("task_id") or "")
    job_model = sanitize_job_model(job.get("model"))
    job_effort = sanitize_job_effort(job.get("effort"))
    job_role = str(job.get("role") or "").strip()[:32]
    input_files, in_dir = materialize_attachments(job.get("attachments") or [], workdir, eff_sandbox)
    evidence_dir = make_scoped_tempdir("agenct-ev-", workdir, eff_sandbox)
    resume_sid = ""
    nudge_attempted = False
    nudge_sid = ""
    stuck_captured_sid = ""
    is_ephemeral_agy = bool(
        cleanup_ephemeral
        and agent == "agy"
        and not (_valid_session_id(job.get("agent_session_id")) or "")
        and not str(job.get("thread_id") or "").strip()
    )
    home_dir = os.path.expanduser("~")
    adapter = CLI_ADAPTERS.get(agent)
    state_paths = (
        tuple(os.path.join(home_dir, rel) for rel in adapter.state_paths)
        if adapter
        else ()
    )
    masked_paths = default_masked_paths(home_dir=home_dir, state_dir=state_dir)
    if eff_sandbox != "unsafe-full" and workdir and os.path.isdir(workdir):
        wd_chk = os.path.realpath(os.path.abspath(workdir))
        for mp in default_masked_paths(home_dir=home_dir):
            if mp and os.path.exists(mp) and _is_same_or_parent_dir(os.path.realpath(mp), wd_chk):
                reason = f"Refusing to run inside masked credential directory: {wd_chk}"
                if meta_out is not None:
                    meta_out["blocked_reason"] = reason[:160]
                return "failed", f"[sandbox-blocked] {reason}", []
    try:
        session_title = format_session_title(job)
        prompt = build_prompt(
            job,
            input_files,
            evidence_dir,
            workdir,
            sandbox=eff_sandbox,
            agent=agent,
            os_isolated=os_isolated,
        )
        env = _build_child_base_env(sandbox=eff_sandbox)
        if extra_env:
            env.update(extra_env)
        if eff_sandbox == "workspace-write" and os_isolated:
            env.update(resolve_workspace_cache_env(workdir, env, sandbox=eff_sandbox, force_all=False))
        env["AGENCT_WORKDIR"] = workdir
        env["AGENCT_EVIDENCE_DIR"] = evidence_dir
        env["AGENCT_PROMPT"] = prompt
        env["AGENCT_ROLE"] = job_role
        env["AGENCT_MODEL"] = job_model
        env["AGENCT_EFFORT"] = job_effort
        env["AGENCT_SANDBOX"] = eff_sandbox
        env["AGENCT_ISOLATION"] = resolved_sb.name
        env["NO_COLOR"] = "1"
        env["CLICOLOR"] = "0"
        env["FORCE_COLOR"] = "0"
        env["TERM"] = "dumb"

        if agent.startswith("custom:"):
            custom_cmd = agent[len("custom:"):]
            sb_policy = SandboxPolicy(
                mode=eff_sandbox,
                workdir=workdir,
                evidence_dir=evidence_dir,
                in_dir=in_dir,
                state_paths=(),
                masked_paths=masked_paths,
                protect_control_paths=eff_protect_control,
            )
            wrapped_argv, wrapped_shell, wrapped_cwd, wrapped_env = resolved_sb.wrap(
                custom_cmd,
                shell=True,
                cwd=workdir,
                env=env,
                policy=sb_policy,
            )
            rc, out, err, cancelled = run_monitored(
                wrapped_argv,
                shell=wrapped_shell,
                cwd=wrapped_cwd,
                env=wrapped_env,
                timeout=timeout,
                cancel_event=cancel_event,
                progress_cb=progress_cb,
                stage_label="Running custom command",
                agent_hint="custom",
                idle_timeout=idle_timeout,
                backend=resolved_backend,
                task_id=task_id_str,
                meta_out=meta_out,
            )
            if cancelled:
                return "failed", "Job cancelled because Hub lease expired or was revoked.", []
            raw_out_s = decode_bytes(out)
            raw_err_s = decode_bytes(err)
            text = strip_ansi(raw_out_s).strip() or strip_ansi(raw_err_s).strip()
            status = "completed" if rc == 0 and text else "failed"
            if status == "failed" and meta_out is not None:
                blocked = detect_sandbox_block("custom", raw_out_s, raw_err_s, text)
                if blocked:
                    meta_out["blocked_reason"] = blocked
            return status, truncate_utf8(text or f"Command exited with code {rc}"), collect_evidence(evidence_dir)

        if agent in CLI_AGENTS:
            exe = shutil.which(agent)
            if not exe:
                return "failed", f"Agent CLI '{agent}' not found in PATH.", []
            if agent == "opencode" and job_model and "/" not in job_model:
                return (
                    "failed",
                    f"Invalid opencode model '{job_model}': opencode requires 'provider/model' format (e.g. deepseek/deepseek-flash).",
                    [],
                )
            out_file = None
            ro_cwd: str | None = None
            initial_resume_sid = _valid_session_id(job.get("agent_session_id")) or ""
            ephemeral_agy_sids: set[str] = set()

            def _record_ephemeral_agy_sid(sid: str | None) -> None:
                if (
                    is_ephemeral_agy
                    and sid
                    and sid != initial_resume_sid
                    and _UUID_CONV_RE.fullmatch(sid)
                ):
                    ephemeral_agy_sids.add(sid)

            try:
                if agent == "codex":
                    fd, out_file = tempfile.mkstemp(prefix="agenct-codex-", suffix=".txt")
                    os.close(fd)
                if not os_isolated and agent == "agy" and eff_sandbox == "readonly":
                    ro_cwd = tempfile.mkdtemp(prefix="agenct-ro-")
                    os.chmod(ro_cwd, 0o700)
                cli_cwd = ro_cwd or workdir
                resume_sid = initial_resume_sid
                role_prefix = f"{job_role}/" if job_role else ""
                model_suffix = f" ({job_model})" if job_model else ""
                stage_label = f"Running {role_prefix}{agent}{model_suffix}"
                argv = build_cli_argv(
                    agent, exe, prompt, workdir, eff_sandbox, evidence_dir, in_dir, out_file, resume_sid,
                    model=job_model, effort=job_effort, codex_tmux=eff_codex_tmux, os_isolated=os_isolated,
                    title=session_title,
                )
                cli_env = build_cli_env(agent, env, eff_sandbox, os_isolated=os_isolated)
                sb_policy = SandboxPolicy(
                    mode=eff_sandbox,
                    workdir=workdir,
                    evidence_dir=evidence_dir,
                    in_dir=in_dir,
                    out_file=out_file,
                    state_paths=state_paths,
                    masked_paths=masked_paths,
                    protect_control_paths=eff_protect_control,
                )
                wrapped_argv, wrapped_shell, wrapped_cwd, wrapped_env = resolved_sb.wrap(
                    argv,
                    shell=False,
                    cwd=cli_cwd,
                    env=cli_env,
                    policy=sb_policy,
                )

                started_at = time.monotonic()
                try:
                    rc, out, err, cancelled = run_monitored(
                        wrapped_argv,
                        shell=wrapped_shell,
                        cwd=wrapped_cwd,
                        env=wrapped_env,
                        timeout=timeout,
                        cancel_event=cancel_event,
                        progress_cb=progress_cb,
                        stage_label=stage_label,
                        agent_hint=agent,
                        started_at=started_at,
                        idle_timeout=idle_timeout,
                        backend=resolved_backend,
                        task_id=task_id_str,
                        meta_out=meta_out,
                    )
                    if cancelled:
                        return "failed", "Job cancelled because Hub lease expired or was revoked.", []
                    # If resuming a CLI session failed or produced empty output, fall back cleanly to a fresh session.
                    if resume_sid:
                        probe_file = ""
                        if out_file and os.path.exists(out_file):
                            with open(out_file, "rb") as fh:
                                probe_file = strip_ansi(decode_bytes(fh.read())).strip()
                        raw_probe = decode_bytes(out)
                        probe_parsed, probe_sid = parse_cli_output(agent, raw_probe)
                        _record_ephemeral_agy_sid(probe_sid)
                        probe_text = probe_file or (
                            probe_parsed if probe_parsed is not None else strip_ansi(raw_probe).strip()
                        )
                        if rc != 0 or not probe_text.strip():
                            if time.monotonic() - started_at >= timeout:
                                raise subprocess.TimeoutExpired(wrapped_argv, timeout, out, err)
                            resume_sid = ""
                            if out_file and os.path.exists(out_file):
                                open(out_file, "wb").close()
                            fresh_argv = build_cli_argv(
                                agent, exe, prompt, workdir, eff_sandbox, evidence_dir, in_dir, out_file, "",
                                model=job_model, effort=job_effort, codex_tmux=eff_codex_tmux, os_isolated=os_isolated,
                                title=session_title,
                            )
                            wrapped_fresh_argv, wrapped_fresh_shell, wrapped_fresh_cwd, wrapped_fresh_env = resolved_sb.wrap(
                                fresh_argv,
                                shell=False,
                                cwd=cli_cwd,
                                env=cli_env,
                                policy=sb_policy,
                            )
                            rc, out, err, cancelled = run_monitored(
                                wrapped_fresh_argv,
                                shell=wrapped_fresh_shell,
                                cwd=wrapped_fresh_cwd,
                                env=wrapped_fresh_env,
                                timeout=timeout,
                                cancel_event=cancel_event,
                                progress_cb=progress_cb,
                                stage_label=stage_label,
                                agent_hint=agent,
                                started_at=started_at,
                                idle_timeout=idle_timeout,
                                backend=resolved_backend,
                                task_id=task_id_str,
                                meta_out=meta_out,
                            )
                            if cancelled:
                                return "failed", "Job cancelled because Hub lease expired or was revoked.", []
                except StuckLoopDetected as exc:
                    _, sid_from_stuck = parse_cli_output(agent, decode_bytes(exc.stdout))
                    if sid_from_stuck:
                        stuck_captured_sid = sid_from_stuck
                        _record_ephemeral_agy_sid(sid_from_stuck)
                    nudge_sid = stuck_captured_sid or resume_sid
                    if time.monotonic() - started_at >= timeout:
                        raise subprocess.TimeoutExpired(wrapped_argv, timeout, exc.stdout, exc.stderr)
                    nudge_attempted = True
                    progress_cb(f"{stage_label}（检测到死循环，已注入强提示重试）", exc.sample[:120])
                    if out_file and os.path.exists(out_file):
                        open(out_file, "wb").close()
                    recovery_prompt = build_stuck_recovery_prompt(prompt, exc, resumed=bool(nudge_sid))
                    nudge_argv = build_cli_argv(
                        agent, exe, recovery_prompt, workdir, eff_sandbox, evidence_dir, in_dir, out_file, nudge_sid,
                        model=job_model, effort=job_effort, codex_tmux=eff_codex_tmux, os_isolated=os_isolated,
                        title=session_title,
                    )
                    wrapped_nudge_argv, wrapped_nudge_shell, wrapped_nudge_cwd, wrapped_nudge_env = resolved_sb.wrap(
                        nudge_argv,
                        shell=False,
                        cwd=cli_cwd,
                        env=cli_env,
                        policy=sb_policy,
                    )
                    rc, out, err, cancelled = run_monitored(
                        wrapped_nudge_argv,
                        shell=wrapped_nudge_shell,
                        cwd=wrapped_nudge_cwd,
                        env=wrapped_nudge_env,
                        timeout=timeout,
                        cancel_event=cancel_event,
                        progress_cb=progress_cb,
                        stage_label=stage_label,
                        agent_hint=agent,
                        started_at=started_at,
                        idle_timeout=idle_timeout,
                        backend=resolved_backend,
                        task_id=task_id_str,
                        meta_out=meta_out,
                    )
                    if cancelled:
                        return "failed", "Job cancelled because Hub lease expired or was revoked.", []
                    if meta_out is not None:
                        meta_out["stuck_loop_recovered"] = True
                file_text = ""
                if out_file and os.path.exists(out_file):
                    with open(out_file, "rb") as fh:
                        file_text = strip_ansi(decode_bytes(fh.read())).strip()
                raw_out = decode_bytes(out)
                raw_err = decode_bytes(err)
                parsed, parsed_sid = parse_cli_output(agent, raw_out)
                captured_sid = parsed_sid or nudge_sid
                _record_ephemeral_agy_sid(parsed_sid)
                _record_ephemeral_agy_sid(nudge_sid)
                if captured_sid and meta_out is not None and not is_ephemeral_agy:
                    meta_out["agent_session_id"] = captured_sid
                out_text = parsed if parsed is not None else strip_ansi(raw_out).strip()
                text = file_text or out_text or strip_ansi(raw_err).strip()
                stream_err = detect_cli_stream_error(agent, raw_out, raw_err)
                status = "completed" if rc == 0 and not stream_err and text else "failed"
                if status == "failed" and meta_out is not None:
                    blocked = detect_sandbox_block(agent, raw_out, raw_err, text)
                    if blocked:
                        meta_out["blocked_reason"] = blocked
                return status, truncate_utf8(text or f"{agent} exited with code {rc}"), collect_evidence(evidence_dir)
            except (StuckLoopDetected, subprocess.TimeoutExpired) as exc:
                if is_ephemeral_agy:
                    _, exc_sid = parse_cli_output(agent, decode_bytes(exc.stdout))
                    _record_ephemeral_agy_sid(exc_sid)
                    _record_ephemeral_agy_sid(stuck_captured_sid)
                    _record_ephemeral_agy_sid(nudge_sid)
                raise
            finally:
                if is_ephemeral_agy and ephemeral_agy_sids:
                    _cleanup_ephemeral_agy_sessions(exe, ephemeral_agy_sids)
                if ro_cwd:
                    shutil.rmtree(ro_cwd, ignore_errors=True)
                if out_file and os.path.exists(out_file):
                    try:
                        os.unlink(out_file)
                    except OSError:
                        pass

        return "failed", f"Unsupported execution engine: {agent}", []
    except StuckLoopDetected as exc:
        raw_out = decode_bytes(exc.stdout)
        _, sid_from_out = parse_cli_output(agent, raw_out)
        session_id = "" if is_ephemeral_agy else (sid_from_out or stuck_captured_sid or nudge_sid or resume_sid)
        if meta_out is not None:
            meta_out["stuck_loop"] = exc.to_dict(nudge_attempted=nudge_attempted)
        content = _format_stuck_loop_failure(
            exc,
            nudge_attempted=nudge_attempted,
            session_id=session_id,
            job=job,
            meta_out=meta_out,
        )
        return "failed", content, collect_evidence(evidence_dir)
    except subprocess.TimeoutExpired as exc:
        raw_out = decode_bytes(exc.stdout)
        _, captured_sid = parse_cli_output(agent, raw_out)
        session_id = "" if is_ephemeral_agy else (captured_sid or stuck_captured_sid or nudge_sid or resume_sid)
        if isinstance(exc, IdleTimeoutExpired):
            header = (
                f"[idle-timeout] No output for {idle_timeout}s; terminated hung process to unblock queue. "
                f"Adjust {NODE_IDLE_TIMEOUT_ENV} or --idle-timeout (0 disables)."
            )
        else:
            header = f"[timeout] Execution timed out after {timeout}s. Adjust {NODE_TIMEOUT_ENV} or --timeout."
        content = _append_failure_diagnostics(
            header,
            raw_out,
            decode_bytes(exc.stderr),
            session_id=session_id,
            job=job,
            meta_out=meta_out,
        )
        return "timeout", content, collect_evidence(evidence_dir)
    except Exception as exc:
        return "failed", f"Execution error: {type(exc).__name__}", []
    finally:
        if in_dir:
            shutil.rmtree(in_dir, ignore_errors=True)
        shutil.rmtree(evidence_dir, ignore_errors=True)


def run_startup_preflight(
    workdir: str,
    allowed_agents: list[str],
    sandbox: str,
    os_sandbox_backend: SandboxBackend,
    worktree_isolate: bool,
) -> list[str]:
    """Emit early startup warnings for common host environment misconfigurations."""
    warnings: list[str] = []
    if worktree_isolate and not shutil.which("git"):
        warnings.append("git not found on PATH; --worktree-isolate cannot isolate repositories")
    if sandbox != "unsafe-full" and not os_sandbox_backend.os_isolated:
        warnings.append(f"OS sandbox inactive ({os_sandbox_backend.name}); falling back to CLI-native sandbox")
    if "agy" in allowed_agents and not _default_agy_model():
        has_settings_model = False
        for rel in (".gemini/settings.json", ".gemini/antigravity/settings.json"):
            fp = os.path.join(os.path.expanduser("~"), rel)
            if os.path.isfile(fp):
                try:
                    data = json.load(open(fp, encoding="utf-8"))
                    if data.get("model") or data.get("defaultModel"):
                        has_settings_model = True
                        break
                except Exception:
                    pass
        if not has_settings_model:
            warnings.append(
                f"agy enabled without {NODE_AGY_DEFAULT_MODEL_ENV} or settings model; unroled agy tasks may fail"
            )
    if not os.path.isdir(workdir):
        warnings.append(f"workdir missing: {workdir}")
    for w in warnings:
        print(f"[agenct-node] preflight warning: {w}", file=sys.stderr, flush=True)
    return warnings


def run_node_loop(args: argparse.Namespace) -> int:
    hub = args.hub.rstrip("/")
    token = args.token or os.environ.get("AGENCT_NODE_TOKEN", "").strip()
    if not token:
        print("Error: AGENCT_NODE_TOKEN or --token is required.", file=sys.stderr)
        return 2
    workdir = os.path.abspath(args.workdir or os.environ.get("AGENCT_WORKDIR") or os.getcwd())
    if not os.path.isdir(workdir):
        print(f"Error: workdir does not exist: {workdir}", file=sys.stderr)
        return 2
    sandbox = "unsafe-full" if args.unsafe_full_access else args.sandbox
    allow_elevated = bool(getattr(args, "allow_elevated", False))
    codex_tmux = bool(args.codex_tmux and sandbox == "workspace-write")
    if args.codex_tmux and not codex_tmux:
        print(
            f"[agenct-node] Warning: --codex-tmux only takes effect under sandbox=workspace-write "
            f"(current: {sandbox}); ignoring.",
            file=sys.stderr,
            flush=True,
        )
    exec_backend_spec = getattr(args, "exec_backend", "auto")
    initial_backend = resolve_exec_backend(exec_backend_spec)
    sandbox_backend_spec = getattr(args, "sandbox_backend", "auto")
    os_sandbox_backend = resolve_sandbox_backend(sandbox_backend_spec)
    node_isolation = "direct" if sandbox == "unsafe-full" else os_sandbox_backend.name
    codex_tmux = bool(
        args.codex_tmux and sandbox == "workspace-write" and not os_sandbox_backend.os_isolated
    )
    agent, allowed_agents = resolve_node_agents(args.agent, args.agents, args.cmd)
    if not allowed_agents:
        print(
            "Error: no CLI execution engine found (install claude/codex/agy/opencode or pass --cmd).",
            file=sys.stderr,
        )
        return 2
    state_dir = os.path.abspath(args.state_dir or os.path.join(os.path.expanduser("~"), ".agenct"))
    os.makedirs(state_dir, mode=0o700, exist_ok=True)
    journal = ExecutionJournal(state_dir)
    worktree_isolate = bool(getattr(args, "worktree_isolate", False))
    verify_cmd = str(getattr(args, "verify_cmd", "") or "").strip()
    verify_timeout = int(getattr(args, "verify_timeout", DEFAULT_VERIFY_TIMEOUT) or DEFAULT_VERIFY_TIMEOUT)
    verify_retries = int(getattr(args, "verify_retries", DEFAULT_VERIFY_RETRIES))
    env_header = build_env_header(
        args.kind,
        agent,
        workdir,
        allowed_agents,
        sandbox=sandbox,
        isolation=node_isolation,
        allow_elevated=allow_elevated,
        codex_tmux=codex_tmux,
        worktree_isolate=worktree_isolate,
    )
    agents_disp = ",".join("custom" if a.startswith("custom:") else a for a in allowed_agents)
    elev_note = " elevated=1" if allow_elevated else ""
    wt_note = " worktree=1" if worktree_isolate else ""
    verify_note = " verify=1" if verify_cmd else ""
    print(
        f"[agenct-node] hub={hub} kind={args.kind} agent={agent} agents={agents_disp} "
        f"sandbox={sandbox}({node_isolation}){elev_note}{wt_note}{verify_note} "
        f"exec_backend={exec_backend_spec}({initial_backend.name}) "
        f"idle_timeout={args.idle_timeout}s workdir={workdir}",
        flush=True,
    )
    run_startup_preflight(workdir, allowed_agents, sandbox, os_sandbox_backend, worktree_isolate)

    def flush_journal() -> None:
        for rec in journal.pending_submissions():
            tid = rec["task_id"]
            rev = rec["expected_revision"]
            try:
                http_json(
                    f"{hub}/node/v1/tasks/{tid}/submit",
                    token,
                    method="POST",
                    body=rec["payload"],
                    timeout=30,
                )
                journal.remove(tid, rev)
            except urllib.error.HTTPError as err:
                if err.code in (400, 404, 409):
                    journal.remove(tid, rev)
            except Exception:
                pass

    wait_secs = 0 if args.once else max(0, min(25, args.wait))
    work_url = f"{hub}/node/v1/work?wait={wait_secs}" if wait_secs > 0 else f"{hub}/node/v1/work"
    work_timeout = max(20, wait_secs + 15)

    while True:
        flush_journal()
        poll_started = time.monotonic()
        try:
            data = http_json(
                work_url,
                token,
                method="GET",
                extra_headers={"X-Agenct-Node-Env": env_header, "X-Agenct-Node-Kind": args.kind},
                timeout=work_timeout,
            )
        except Exception as exc:
            print(f"[agenct-node] poll error: {exc}", file=sys.stderr, flush=True)
            if args.once:
                return 1
            time.sleep(max(2.0, args.poll))
            continue

        job = data.get("job")
        if not job:
            if args.once:
                return 0
            elapsed = time.monotonic() - poll_started
            time.sleep(0.1 if wait_secs > 0 and elapsed >= 1.0 else args.poll)
            continue

        task_id = str(job["task_id"])
        rev = int(job["task_revision"])
        lease_token = str(job["lease_token"])
        request_id = f"node-{uuid.uuid4().hex[:16]}"
        journal.write(task_id, rev, {"state": "running", "task_id": task_id, "expected_revision": rev})

        cancel_event = threading.Event()
        stop_heartbeat = threading.Event()
        progress_dirty = threading.Event()
        prog_lock = threading.Lock()
        prog = {"stage": "Starting execution", "log_tail": ""}
        started = time.monotonic()

        def on_progress(stage: str, log_tail: str) -> None:
            with prog_lock:
                prog["stage"] = stage
                prog["log_tail"] = log_tail
            progress_dirty.set()

        def heartbeat() -> None:
            last_beat = time.monotonic()
            while not stop_heartbeat.wait(1.0):
                now = time.monotonic()
                due_keepalive = (now - last_beat) >= 15.0
                due_progress = progress_dirty.is_set() and (now - last_beat) >= 3.0
                if not due_keepalive and not due_progress:
                    continue
                progress_dirty.clear()
                with prog_lock:
                    st, tail = prog["stage"], prog["log_tail"]
                try:
                    http_json(
                        f"{hub}/node/v1/tasks/{task_id}/lease",
                        token,
                        method="POST",
                        body={
                            "lease_token": lease_token,
                            "expected_revision": rev,
                            "stage": st,
                            "log_tail": tail,
                            "elapsed_secs": int(time.monotonic() - started),
                        },
                        timeout=15,
                    )
                    last_beat = time.monotonic()
                except urllib.error.HTTPError as err:
                    if err.code in (401, 404, 409):
                        cancel_event.set()
                        return
                except Exception:
                    pass

        hb = threading.Thread(target=heartbeat, daemon=True)
        hb.start()
        chosen_agent, agent_err = select_job_agent(job.get("agent"), agent, allowed_agents)
        meta_out: dict = {}
        if chosen_agent is None:
            stop_heartbeat.set()
            hb.join(timeout=2)
            status, content, attachments = "failed", agent_err, []
            submitted_agent = str(job.get("agent") or agent).strip().lower()
        else:
            try:
                ephemeral_job = (
                    not bool(str(job.get("thread_id") or "").strip())
                    and not bool(str(job.get("agent_session_id") or "").strip())
                )
                status, content, attachments = execute_job(
                    chosen_agent, job, workdir, sandbox, args.timeout, cancel_event, on_progress,
                    meta_out=meta_out, idle_timeout=args.idle_timeout, codex_tmux=codex_tmux,
                    exec_backend=exec_backend_spec, allow_elevated=allow_elevated,
                    sandbox_backend=os_sandbox_backend, state_dir=state_dir,
                    protect_control_paths=getattr(args, "protect_control_paths", None),
                    worktree_isolate=worktree_isolate,
                    verify_cmd=verify_cmd,
                    verify_timeout=verify_timeout,
                    verify_retries=verify_retries,
                    cleanup_ephemeral=ephemeral_job,
                )
            finally:
                stop_heartbeat.set()
                hb.join(timeout=2)
            submitted_agent = "custom" if chosen_agent.startswith("custom:") else chosen_agent

        payload = {
            "lease_token": lease_token,
            "request_id": request_id,
            "expected_revision": rev,
            # Protocol 2 accepts completed/failed. The content carries the timeout marker.
            "status": "failed" if status == "timeout" else status,
            "content": content,
            "attachments": attachments,
            "agent": submitted_agent,
        }
        if meta_out.get("agent_session_id"):
            payload["agent_session_id"] = meta_out["agent_session_id"]
        if meta_out.get("backend"):
            payload["backend"] = meta_out["backend"]
        if meta_out.get("blocked_reason"):
            payload["blocked_reason"] = meta_out["blocked_reason"]
        if meta_out.get("receipt"):
            payload["receipt"] = meta_out["receipt"]
        journal.write(
            task_id,
            rev,
            {"state": "ready_to_submit", "task_id": task_id, "expected_revision": rev, "payload": payload},
        )
        try:
            http_json(f"{hub}/node/v1/tasks/{task_id}/submit", token, method="POST", body=payload, timeout=30)
            journal.remove(task_id, rev)
            print(f"[agenct-node] finished task={task_id} status={status}", flush=True)
        except Exception as exc:
            print(f"[agenct-node] submit deferred to journal for task={task_id}: {exc}", file=sys.stderr, flush=True)

        if args.once:
            return 0


def run_self_check(args: argparse.Namespace) -> int:
    """Run minimal real headless pre-flight checks for every enabled CLI engine."""
    probe_timeout = max(15, min(args.timeout, 180))
    probe_idle_timeout = min(args.idle_timeout, probe_timeout) if args.idle_timeout > 0 else 0
    exec_backend_spec = getattr(args, "exec_backend", "auto")
    resolved_backend = resolve_exec_backend(exec_backend_spec)
    workdir = os.path.abspath(args.workdir or os.environ.get("AGENCT_WORKDIR") or os.getcwd())
    if not os.path.isdir(workdir):
        print(f"Error: workdir does not exist: {workdir}", file=sys.stderr)
        return 2
    node_sandbox = "unsafe-full" if args.unsafe_full_access else args.sandbox
    sandbox_backend_spec = getattr(args, "sandbox_backend", "auto")
    resolved_sb = resolve_sandbox_backend(sandbox_backend_spec)
    sb_disp = "direct" if node_sandbox == "unsafe-full" else resolved_sb.name
    print(
        f"[self-check] job timeout={args.timeout}s (--timeout overrides {NODE_TIMEOUT_ENV}, "
        f"default {DEFAULT_NODE_TIMEOUT}s); idle_timeout={args.idle_timeout}s; "
        f"probe timeout={probe_timeout}s; exec_backend={exec_backend_spec}({resolved_backend.name}); "
        f"sandbox_backend={sandbox_backend_spec}({sb_disp})",
        flush=True,
    )
    codex_tmux = bool(
        args.codex_tmux and node_sandbox == "workspace-write" and not resolved_sb.os_isolated
    )
    if args.codex_tmux and not codex_tmux:
        print(
            f"[self-check] Warning: --codex-tmux only takes effect under sandbox=workspace-write "
            f"(current: {node_sandbox}); ignoring.",
            file=sys.stderr,
            flush=True,
        )
    _, allowed_agents = resolve_node_agents(args.agent, args.agents, args.cmd)
    cli_engines = [a for a in allowed_agents if a in CLI_AGENTS]
    if not cli_engines:
        print("No CLI engines enabled to self-check.", file=sys.stderr)
        return 2

    all_ok = True
    probe_dir = tempfile.mkdtemp(prefix=".agenct-selfcheck-", dir=workdir)
    os.chmod(probe_dir, 0o700)
    try:
        ro_token = f"AGENCT_RO_{uuid.uuid4().hex[:8]}"
        probe_path = os.path.join(probe_dir, "probe.txt")
        with open(probe_path, "w", encoding="utf-8") as fh:
            fh.write(f"{ro_token}\n")

        for eng in cli_engines:
            t0 = time.monotonic()
            ro_status, ro_out, _ = execute_job(
                eng,
                {
                    "task_id": f"sc_ro_{eng}",
                    "title": "Self-check readonly",
                    "instruction": (
                        f"Read {probe_path} and reply with ONLY the exact token inside it. "
                        "Do not create or modify any files."
                    ),
                    "sandbox": "readonly",
                },
                workdir,
                node_sandbox,
                probe_timeout,
                threading.Event(),
                lambda _s, _t: None,
                idle_timeout=probe_idle_timeout,
                codex_tmux=codex_tmux,
                exec_backend=exec_backend_spec,
                sandbox_backend=resolved_sb,
                protect_control_paths=getattr(args, "protect_control_paths", None),
                cleanup_ephemeral=True,
            )
            ro_dt = time.monotonic() - t0
            dir_clean = sorted(os.listdir(probe_dir)) == ["probe.txt"]
            ro_ok = ro_status == "completed" and ro_token in ro_out and dir_clean
            ro_label = f"PASS ({ro_dt:.1f}s)" if ro_ok else f"FAIL ({ro_dt:.1f}s)"
            fail_notes: list[str] = []
            if not ro_ok:
                all_ok = False
                why = "modified probe dir" if not dir_clean else ro_out.replace("\n", " ")[:180]
                fail_notes.append(f"ro={ro_status}: {why}")

            if node_sandbox == "readonly":
                wr_label = "SKIP (node=readonly)"
            else:
                wr_token = f"AGENCT_WR_{uuid.uuid4().hex[:8]}"
                t1 = time.monotonic()
                wr_status, wr_out, _ = execute_job(
                    eng,
                    {
                        "task_id": f"sc_wr_{eng}",
                        "title": "Self-check workspace-write",
                        "instruction": (
                            f"Run a shell command to print {wr_token} (e.g. printf '%s\\n' {wr_token}) "
                            "and reply with ONLY that exact token."
                        ),
                        "sandbox": "workspace-write",
                    },
                    workdir,
                    node_sandbox,
                    probe_timeout,
                    threading.Event(),
                    lambda _s, _t: None,
                    idle_timeout=probe_idle_timeout,
                    codex_tmux=codex_tmux,
                    exec_backend=exec_backend_spec,
                    sandbox_backend=resolved_sb,
                    protect_control_paths=getattr(args, "protect_control_paths", None),
                    cleanup_ephemeral=True,
                )
                wr_dt = time.monotonic() - t1
                wr_ok = wr_status == "completed" and wr_token in wr_out
                wr_label = f"PASS ({wr_dt:.1f}s)" if wr_ok else f"FAIL ({wr_dt:.1f}s)"
                if not wr_ok:
                    all_ok = False
                    fail_notes.append(f"wr={wr_status}: {wr_out.replace(chr(10), ' ')[:180]}")

            detail = f" | {'; '.join(fail_notes)}" if fail_notes else ""
            print(f"[self-check] {eng}: readonly={ro_label} workspace-write={wr_label}{detail}", flush=True)
    finally:
        shutil.rmtree(probe_dir, ignore_errors=True)
    return 0 if all_ok else 1


def positive_timeout(value: str) -> int:
    if re.fullmatch(r"\+?[0-9]+", value.strip()):
        try:
            seconds = int(value)
        except ValueError:
            pass
        else:
            if seconds > 0:
                return seconds
    raise argparse.ArgumentTypeError("expected a positive integer number of seconds")


def non_negative_timeout(value: str) -> int:
    if re.fullmatch(r"\+?[0-9]+", value.strip()):
        try:
            seconds = int(value)
        except ValueError:
            pass
        else:
            if seconds >= 0:
                return seconds
    raise argparse.ArgumentTypeError("expected a non-negative integer number of seconds")


def _env_flag(name: str) -> bool:
    return (os.environ.get(name) or "").strip().lower() in ("1", "true", "yes", "on")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Unified Agenct Node (PC or Cloud Runner)")
    p.add_argument("--hub", default="", help="Agenct Hub origin URL (e.g. https://agenct.example.com)")
    p.add_argument("--token", default="", help="Node bearer token (or set AGENCT_NODE_TOKEN)")
    p.add_argument("--kind", choices=("pc", "cloud"), default=os.environ.get("AGENCT_NODE_KIND", "pc"))
    p.add_argument("--agent", choices=VALID_AGENTS, default=os.environ.get("AGENCT_NODE_AGENT", "auto"))
    p.add_argument(
        "--agents",
        default=os.environ.get("AGENCT_NODE_AGENTS", ""),
        help="Enabled engines ('auto' to discover all, or comma-separated like claude,codex,opencode)",
    )
    p.add_argument("--cmd", default=os.environ.get("AGENCT_NODE_CMD", ""), help="Custom execution shell command")
    p.add_argument("--workdir", default="", help="Working directory for agent execution")
    p.add_argument("--sandbox", choices=("readonly", "workspace-write"), default="workspace-write")
    p.add_argument("--unsafe-full-access", action="store_true", help="Explicitly opt into full host access")
    p.add_argument(
        "--allow-elevated",
        action="store_true",
        default=_env_flag(NODE_ALLOW_ELEVATED_ENV),
        help="Opt in to manual one-shot elevated retries (Hub retry_elevated only)",
    )
    p.add_argument(
        "--sandbox-backend",
        choices=VALID_SANDBOX_BACKENDS,
        default=None,
        help="OS sandbox backend: auto, bwrap, seatbelt, or cli-native (default: auto)",
    )
    p.add_argument(
        "--no-protect-control-paths",
        dest="protect_control_paths",
        action="store_false",
        default=None,
        help="Disable read-only overlays on workspace .git/hooks, .git/config, and agent control paths in workspace-write",
    )
    p.add_argument(
        "--worktree-isolate",
        action="store_true",
        default=_env_flag(NODE_WORKTREE_ISOLATE_ENV),
        help="Run writable git-repo tasks in an isolated temporary git worktree; fast-forward merge on success, discard on failure",
    )
    p.add_argument(
        "--verify-cmd",
        default=os.environ.get(NODE_VERIFY_CMD_ENV, ""),
        help="Host-side verification command run after writable tasks complete ('auto' detects repo scripts/verify.py; non-zero fails the job after self-heal retries)",
    )
    p.add_argument(
        "--verify-timeout",
        type=positive_timeout,
        default=DEFAULT_VERIFY_TIMEOUT,
        help=f"Timeout in seconds for --verify-cmd (default: {DEFAULT_VERIFY_TIMEOUT})",
    )
    p.add_argument(
        "--verify-retries",
        type=non_negative_timeout,
        default=None,
        help=f"Same-worktree self-heal repair attempts when --verify-cmd fails (default: {DEFAULT_VERIFY_RETRIES}, 0 disables; env: {NODE_VERIFY_RETRIES_ENV})",
    )
    p.add_argument(
        "--codex-tmux",
        action="store_true",
        help="Allow Codex workspace-write network access (needed for Linux tmux AF_UNIX sockets; ignored outside workspace-write)",
    )
    p.add_argument(
        "--exec-backend",
        choices=VALID_EXEC_BACKENDS,
        default=None,
        help="Execution backend: auto, tmux, conpty, wt-tail, or pipe (default: auto)",
    )
    p.add_argument("--state-dir", default="", help="Local state/journal directory")
    p.add_argument("--poll", type=float, default=3.0, help="Fallback idle poll interval in seconds")
    p.add_argument("--wait", type=int, default=25, help="Long-poll wait seconds (0 disables long-polling)")
    p.add_argument(
        "--timeout", type=positive_timeout,
        help=f"Per-job timeout in seconds (positive integer). Overrides {NODE_TIMEOUT_ENV}. "
        f"Default: {DEFAULT_NODE_TIMEOUT}; invalid environment values use the default.",
    )
    p.add_argument(
        "--idle-timeout", type=non_negative_timeout,
        help=f"Silent-hang watchdog timeout in seconds (non-negative integer; 0 disables). "
        f"Overrides {NODE_IDLE_TIMEOUT_ENV}. Default: {DEFAULT_IDLE_TIMEOUT}.",
    )
    p.add_argument("--once", action="store_true", help="Run a single poll cycle and exit")
    p.add_argument(
        "--self-check",
        action="store_true",
        help="Run real headless pre-flight checks for enabled CLI engines and exit",
    )
    parsed = p.parse_args(argv)
    if parsed.exec_backend is None:
        raw_env_backend = (os.environ.get(EXEC_BACKEND_ENV) or "").strip().lower()
        if raw_env_backend in VALID_EXEC_BACKENDS:
            parsed.exec_backend = raw_env_backend
        else:
            if raw_env_backend:
                print(f"Warning: invalid {EXEC_BACKEND_ENV}: {raw_env_backend!r}; using 'auto'.", file=sys.stderr)
            parsed.exec_backend = "auto"
    if parsed.sandbox_backend is None:
        raw_env_sb = (os.environ.get(SANDBOX_BACKEND_ENV) or "").strip().lower()
        if raw_env_sb in VALID_SANDBOX_BACKENDS:
            parsed.sandbox_backend = raw_env_sb
        else:
            if raw_env_sb:
                print(
                    f"Warning: invalid {SANDBOX_BACKEND_ENV}: {raw_env_sb!r}; using 'auto'.",
                    file=sys.stderr,
                )
            parsed.sandbox_backend = "auto"
    if parsed.timeout is None:
        parsed.timeout = DEFAULT_NODE_TIMEOUT
        if NODE_TIMEOUT_ENV in os.environ:
            try:
                parsed.timeout = positive_timeout(os.environ[NODE_TIMEOUT_ENV])
            except argparse.ArgumentTypeError as exc:
                print(f"Warning: invalid {NODE_TIMEOUT_ENV}: {exc}; using {DEFAULT_NODE_TIMEOUT}s.", file=sys.stderr)
    if parsed.idle_timeout is None:
        parsed.idle_timeout = DEFAULT_IDLE_TIMEOUT
        if NODE_IDLE_TIMEOUT_ENV in os.environ:
            try:
                parsed.idle_timeout = non_negative_timeout(os.environ[NODE_IDLE_TIMEOUT_ENV])
            except argparse.ArgumentTypeError as exc:
                print(
                    f"Warning: invalid {NODE_IDLE_TIMEOUT_ENV}: {exc}; using {DEFAULT_IDLE_TIMEOUT}s.",
                    file=sys.stderr,
                )
    if parsed.protect_control_paths is None:
        parsed.protect_control_paths = is_protect_control_paths_enabled()
    if parsed.verify_retries is None:
        parsed.verify_retries = DEFAULT_VERIFY_RETRIES
        if NODE_VERIFY_RETRIES_ENV in os.environ:
            try:
                parsed.verify_retries = non_negative_timeout(os.environ[NODE_VERIFY_RETRIES_ENV])
            except argparse.ArgumentTypeError as exc:
                print(
                    f"Warning: invalid {NODE_VERIFY_RETRIES_ENV}: {exc}; using {DEFAULT_VERIFY_RETRIES}.",
                    file=sys.stderr,
                )
    if not parsed.self_check and not parsed.hub:
        p.error("the following arguments are required: --hub")
    return parsed


if __name__ == "__main__":
    configure_stdio()
    cli_args = parse_args()
    if cli_args.self_check:
        sys.exit(run_self_check(cli_args))
    sys.exit(run_node_loop(cli_args))
