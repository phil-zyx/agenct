#!/usr/bin/env python3
"""Deterministic repository verification gate runner for Agenct.

Designed to be invoked both locally and as `agenct-node.py --verify-cmd "python3 scripts/verify.py"`
inside isolated git worktrees. Automatically resolves headless cargo/Node>=20 PATH and reuses
the main repository's Cargo target cache when running inside a linked worktree.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

UI_PATH_PREFIXES = ("hub/web/", "scripts/e2e_", "scripts/test_web_helpers.mjs")


@dataclasses.dataclass(frozen=True)
class Gate:
    name: str
    argv: tuple[str, ...]
    timeout: int = 600


DEFAULT_GATES: tuple[Gate, ...] = (
    Gate("rust_fmt", ("cargo", "fmt", "--manifest-path", "hub/Cargo.toml", "--", "--check"), 120),
    Gate(
        "rust_clippy",
        ("cargo", "clippy", "--manifest-path", "hub/Cargo.toml", "--all-targets", "--", "-D", "warnings"),
        600,
    ),
    Gate("rust_test", ("cargo", "test", "--manifest-path", "hub/Cargo.toml"), 600),
    Gate("py_node_test", (sys.executable, "-m", "unittest", "discover", "-s", "node", "-p", "test_*.py", "-v"), 300),
    Gate("py_scripts_test", (sys.executable, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py", "-v"), 300),
    Gate("py_compile", (sys.executable, "-m", "py_compile", "node/agenct-node.py", "scripts/backup.py", "scripts/verify.py"), 60),
    Gate("web_check", ("npm", "run", "check"), 120),
    Gate("web_test", ("npm", "run", "test:web"), 120),
)

E2E_GATE = Gate("web_e2e", ("npm", "run", "test:e2e"), 600)


def _semver(raw: str) -> tuple[int, int, int] | None:
    m = re.search(r"v?(\d+)\.(\d+)\.(\d+)", raw)
    return (int(m.group(1)), int(m.group(2)), int(m.group(3))) if m else None


def _node_major(node_bin: str) -> int:
    try:
        proc = subprocess.run([node_bin, "-v"], text=True, capture_output=True, timeout=5, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return 0
    ver = _semver(proc.stdout.strip())
    return ver[0] if ver else 0


def _is_path_within(cand: Path | str, root: Path | str) -> bool:
    cand_real = os.path.realpath(os.path.abspath(os.fspath(cand)))
    root_real = os.path.realpath(os.path.abspath(os.fspath(root)))
    return cand_real == root_real or cand_real.startswith(root_real + os.sep)


def _can_write_dir(cand: Path) -> bool:
    cur = cand
    while not cur.exists():
        if cur.parent == cur:
            return False
        cur = cur.parent
    return os.access(str(cur), os.W_OK)


def _ensure_local_cache_root(workdir: Path) -> Path:
    cache_root = Path(os.path.realpath(os.path.abspath(os.fspath(workdir)))) / ".cache"
    cache_root.mkdir(parents=True, exist_ok=True)
    gi = cache_root / ".gitignore"
    if not gi.exists():
        gi.write_text("*\n", encoding="utf-8")
    return cache_root


def resolve_main_repo(workdir: Path) -> Path:
    """Return the main repository root (resolves linked git worktrees back to their main repo).

    Never guesses or shrinks into child repositories under a non-git parent directory.
    """
    wd_resolved = Path(os.path.realpath(os.path.abspath(os.fspath(workdir))))
    dot_git = wd_resolved / ".git"
    if dot_git.is_symlink() and not _is_path_within(dot_git, wd_resolved):
        print(
            f"[verify] rejected out-of-bounds .git symlink in '{wd_resolved}'; keeping workdir",
            file=sys.stderr,
            flush=True,
        )
        return wd_resolved
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "--git-common-dir"],
            cwd=str(wd_resolved),
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            common = Path(proc.stdout.strip())
            if not common.is_absolute():
                common = Path(os.path.realpath(os.path.abspath(os.fspath(wd_resolved / common))))
            else:
                common = Path(os.path.realpath(os.fspath(common)))
            if common.name == ".git":
                return Path(os.path.realpath(os.fspath(common.parent)))
            top = subprocess.run(
                ["git", "rev-parse", "--show-toplevel"],
                cwd=str(wd_resolved),
                text=True,
                capture_output=True,
                timeout=10,
                check=False,
            )
            if top.returncode == 0 and top.stdout.strip():
                return Path(os.path.realpath(top.stdout.strip()))
    except (OSError, subprocess.TimeoutExpired):
        pass
    return wd_resolved


def _discover_bounded_child_repos(parent_dir: Path) -> list[tuple[str, str, Path]]:
    """Discover bounded child git repos `(name, rel_path, real_path)` strictly inside `parent_dir`."""
    root_real = Path(os.path.realpath(os.path.abspath(os.fspath(parent_dir))))
    found: list[tuple[str, str, Path]] = []
    if not root_real.is_dir():
        return found
    skip_dirs = {"node_modules", "target", "dist", "build", "vendor", "venv", ".venv", "__pycache__"}

    def _check_repo_dir(cand: Path) -> Path | None:
        cand_real = Path(os.path.realpath(os.path.abspath(os.fspath(cand))))
        if not _is_path_within(cand_real, root_real) or not cand_real.is_dir():
            return None
        dg = cand_real / ".git"
        if not dg.exists() and not dg.is_symlink():
            return None
        if not _is_path_within(dg, root_real):
            print(
                f"[verify] rejected out-of-bounds child .git '{dg}' outside '{root_real}'",
                file=sys.stderr,
                flush=True,
            )
            return None
        try:
            cp = subprocess.run(
                ["git", "rev-parse", "--show-toplevel", "--git-common-dir"],
                cwd=str(cand_real),
                text=True,
                capture_output=True,
                timeout=10,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            return None
        lines = [ln.strip() for ln in cp.stdout.splitlines() if ln.strip()]
        if cp.returncode != 0 or len(lines) < 2:
            return None
        top_real = Path(os.path.realpath(lines[0]))
        common_raw = Path(lines[1])
        common_real = Path(
            os.path.realpath(
                os.fspath(common_raw if common_raw.is_absolute() else (top_real / common_raw))
            )
        )
        if top_real != cand_real or not _is_path_within(top_real, root_real) or not _is_path_within(common_real, root_real):
            print(
                f"[verify] rejected out-of-bounds child git repo '{cand}' outside '{root_real}'",
                file=sys.stderr,
                flush=True,
            )
            return None
        return top_real

    try:
        entries = sorted(root_real.iterdir())
    except OSError:
        return found
    for entry in entries:
        if entry.name.startswith("."):
            continue
        if not _is_path_within(entry, root_real):
            if entry.is_symlink() or (entry / ".git").exists():
                print(
                    f"[verify] rejected out-of-bounds child symlink '{entry}' outside '{root_real}'",
                    file=sys.stderr,
                    flush=True,
                )
            continue
        if not entry.is_dir():
            continue
        repo_p = _check_repo_dir(entry)
        if repo_p is not None:
            found.append((entry.name, entry.name, repo_p))
            continue
        if entry.is_symlink() or entry.name.lower() in skip_dirs:
            continue
        try:
            sub_entries = sorted(entry.iterdir())
        except OSError:
            continue
        for sub in sub_entries:
            if sub.name.startswith("."):
                continue
            if not _is_path_within(sub, root_real):
                if sub.is_symlink() or (sub / ".git").exists():
                    print(
                        f"[verify] rejected out-of-bounds nested symlink '{sub}' outside '{root_real}'",
                        file=sys.stderr,
                        flush=True,
                    )
                continue
            if sub.is_dir():
                sub_repo = _check_repo_dir(sub)
                if sub_repo is not None:
                    found.append((sub.name, f"{entry.name}/{sub.name}", sub_repo))
    return found


def resolve_target_workdir(workdir: Path, repo_name: str = "") -> Path:
    """Resolve explicit `repo_name` under a non-git parent workdir with `os.path.realpath` containment.

    Without an explicit `repo_name`, or on zero/ambiguous/out-of-bounds matches, never shrinks
    scope and falls back to the canonical parent `workdir`.
    """
    wd_real = Path(os.path.realpath(os.path.abspath(os.fspath(workdir))))
    clean_repo = (repo_name or "").strip().replace("\\", "/").strip("/")
    if clean_repo.startswith("./"):
        clean_repo = clean_repo[2:].strip("/")

    if not clean_repo:
        if not (wd_real / ".git").exists() and not (wd_real / "hub" / "Cargo.toml").is_file():
            children = _discover_bounded_child_repos(wd_real)
            if children:
                rels = ", ".join(rel for _n, rel, _p in children)
                print(
                    f"[verify] workdir '{wd_real}' is not a git repository (children: {rels}) and no "
                    "explicit --repo was specified; keeping parent workdir",
                    file=sys.stderr,
                    flush=True,
                )
        return wd_real

    if (
        "/" not in clean_repo
        and wd_real.name.lower() == clean_repo.lower()
        and (wd_real / ".git").exists()
        and _is_path_within(wd_real / ".git", wd_real)
    ):
        return wd_real

    cand_direct = wd_real / clean_repo
    if not _is_path_within(cand_direct, wd_real):
        print(
            f"[verify] rejected --repo '{repo_name}' outside workdir '{wd_real}'; keeping parent workdir",
            file=sys.stderr,
            flush=True,
        )
        return wd_real

    children = _discover_bounded_child_repos(wd_real)
    rel_hits = {p: rel for _n, rel, p in children if rel == clean_repo}
    if len(rel_hits) == 1:
        chosen = next(iter(rel_hits))
        print(
            f"[verify] workdir '{wd_real}' is not a git repository; resolved explicit child repo '{chosen}'",
            file=sys.stderr,
            flush=True,
        )
        return chosen

    name_hits: dict[Path, str] = {}
    for name, rel, p in children:
        if name.lower() == clean_repo.lower():
            name_hits.setdefault(p, rel)
    if len(name_hits) == 1:
        chosen = next(iter(name_hits))
        print(
            f"[verify] workdir '{wd_real}' is not a git repository; resolved explicit child repo '{chosen}'",
            file=sys.stderr,
            flush=True,
        )
        return chosen
    if len(name_hits) > 1:
        rels = ", ".join(sorted(name_hits.values()))
        print(
            f"[verify] --repo '{repo_name}' matched multiple same-name child repos ({rels}) under "
            f"'{wd_real}'; keeping parent workdir",
            file=sys.stderr,
            flush=True,
        )
        return wd_real
    print(
        f"[verify] --repo '{repo_name}' did not match any bounded child git repo under '{wd_real}'; "
        "keeping parent workdir",
        file=sys.stderr,
        flush=True,
    )
    return wd_real


def build_gate_env(workdir: Path, base_env: dict[str, str] | None = None) -> dict[str, str]:
    """Ensure cargo and Node >=20 are on PATH and keep build caches writable inside sandboxes."""
    env_src = os.environ if base_env is None else base_env
    env = dict(env_src)
    parts = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    home = Path(env.get("HOME", "") or str(Path.home()))

    def prepend(d: Path) -> None:
        s = str(d)
        if d.is_dir() and s not in parts:
            parts.insert(0, s)

    if not shutil.which("cargo", path=os.pathsep.join(parts)):
        prepend(home / ".cargo" / "bin")

    cur_node = shutil.which("node", path=os.pathsep.join(parts))
    if not cur_node or _node_major(cur_node) < 20:
        nvm_root = home / ".nvm" / "versions" / "node"
        if nvm_root.is_dir():
            cands = [
                (ver, entry / "bin")
                for entry in nvm_root.iterdir()
                if (ver := _semver(entry.name)) and ver[0] >= 20 and (entry / "bin" / "node").is_file()
            ]
            if cands:
                cands.sort(key=lambda item: item[0], reverse=True)
                prepend(cands[0][1])

    env["PATH"] = os.pathsep.join(parts)
    sandbox_mode = str(env.get("AGENCT_SANDBOX") or "").strip().lower()
    if sandbox_mode == "readonly":
        return env

    wd_resolved = workdir.resolve()
    main_repo = resolve_main_repo(wd_resolved)
    is_linked_worktree = main_repo != wd_resolved
    os_isolated = str(env.get("AGENCT_ISOLATION") or "").strip().lower() in ("bwrap", "seatbelt")
    cur_target = str(env.get("CARGO_TARGET_DIR") or "").strip()

    if sandbox_mode == "workspace-write" and (is_linked_worktree or os_isolated):
        if cur_target and _is_path_within(Path(cur_target), wd_resolved):
            env["CARGO_TARGET_DIR"] = str(Path(cur_target).resolve())
        else:
            cache_root = _ensure_local_cache_root(wd_resolved)
            env["CARGO_TARGET_DIR"] = str((cache_root / "target").resolve())
        for key, sub in (
            ("NPM_CONFIG_CACHE", "npm"),
            ("PIP_CACHE_DIR", "pip"),
            ("UV_CACHE_DIR", "uv"),
            ("GOCACHE", "go-build"),
        ):
            val = str(env.get(key) or "").strip()
            if not val or not _is_path_within(Path(val), wd_resolved):
                cache_root = _ensure_local_cache_root(wd_resolved)
                env[key] = str((cache_root / sub).resolve())
        return env

    wt_local_target = wd_resolved / ".cache" / "target"
    wt_populated = wt_local_target.is_dir() and any(
        entry.name != ".gitignore" for entry in wt_local_target.iterdir()
    )
    if cur_target:
        if not _can_write_dir(Path(cur_target)) and _can_write_dir(wd_resolved):
            cache_root = _ensure_local_cache_root(wd_resolved)
            env["CARGO_TARGET_DIR"] = str((cache_root / "target").resolve())
    elif is_linked_worktree and wt_populated:
        env["CARGO_TARGET_DIR"] = str(wt_local_target.resolve())
    else:
        shared_target = (main_repo / "hub" / "target").resolve()
        if not _can_write_dir(shared_target) and _can_write_dir(wd_resolved):
            cache_root = _ensure_local_cache_root(wd_resolved)
            env["CARGO_TARGET_DIR"] = str((cache_root / "target").resolve())
        else:
            env["CARGO_TARGET_DIR"] = str(shared_target)
    return env


def changed_ui_paths(workdir: Path) -> bool:
    """Detect uncommitted or HEAD-commit UI changes to auto-trigger Playwright E2E."""
    paths: set[str] = set()
    for args in (
        ["git", "diff", "--name-only"],
        ["git", "diff", "--cached", "--name-only"],
        ["git", "ls-files", "--others", "--exclude-standard"],
    ):
        proc = subprocess.run(args, cwd=str(workdir), text=True, capture_output=True, check=False)
        if proc.returncode == 0:
            paths.update(p.strip() for p in proc.stdout.splitlines() if p.strip())
    if not paths:
        proc = subprocess.run(
            ["git", "diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"],
            cwd=str(workdir),
            text=True,
            capture_output=True,
            check=False,
        )
        if proc.returncode == 0:
            paths.update(p.strip() for p in proc.stdout.splitlines() if p.strip())
    return any(p.replace("\\", "/").startswith(UI_PATH_PREFIXES) for p in paths)


def first_error_line(stdout: str, stderr: str) -> str:
    for stream in (stderr, stdout):
        for raw in stream.splitlines():
            line = raw.strip()
            if line and not line.startswith(("Compiling ", "Checking ", "Finished ", "Running ", "warning: ")):
                return line[:220]
    for stream in (stderr, stdout):
        for raw in stream.splitlines():
            if raw.strip():
                return raw.strip()[:220]
    return "command failed without output"


def playwright_chromium_available(workdir: Path, env: dict[str, str] | None = None) -> bool:
    """Return True when Playwright and its Chromium binary are installed on this host."""
    main_repo = resolve_main_repo(workdir)
    nm = main_repo / "node_modules" / "playwright"
    if not nm.is_dir():
        return False
    check_env = build_gate_env(workdir) if env is None else env
    node_exe = shutil.which("node", path=check_env.get("PATH", ""))
    if not node_exe:
        return False
    probe = (
        "import fs from 'node:fs';"
        "import { chromium } from 'playwright';"
        "const p = chromium.executablePath();"
        "process.exit(p && fs.existsSync(p) ? 0 : 1);"
    )
    proc = subprocess.run(
        [node_exe, "--input-type=module", "-e", probe],
        cwd=str(main_repo),
        env=check_env,
        text=True,
        capture_output=True,
        timeout=15,
        check=False,
    )
    return proc.returncode == 0


def select_gates(
    workdir: Path,
    *,
    include_e2e: bool = False,
    auto_e2e_on_ui: bool = False,
    skip: set[str] | None = None,
    only: set[str] | None = None,
    skipped_out: list[dict[str, Any]] | None = None,
    quiet: bool = False,
) -> list[Gate]:
    gates = list(DEFAULT_GATES)
    if include_e2e:
        gates.append(E2E_GATE)
    elif auto_e2e_on_ui and changed_ui_paths(workdir):
        if playwright_chromium_available(workdir):
            gates.append(E2E_GATE)
        else:
            msg = "Playwright Chromium 未安装；如需启用 UI E2E 请在主仓库执行 npx playwright install chromium"
            if skipped_out is not None:
                skipped_out.append({"name": E2E_GATE.name, "ok": True, "status": "skip", "rc": 0, "secs": 0.0, "error": msg})
            if not quiet:
                print(f"[web_e2e] SKIP ({msg})", file=sys.stderr, flush=True)
    if only:
        gates = [g for g in gates if g.name in only]
    if skip:
        gates = [g for g in gates if g.name not in skip]
    return gates


def run_verify(
    workdir: Path,
    gates: list[Gate],
    *,
    env: dict[str, str] | None = None,
) -> tuple[bool, list[dict[str, Any]]]:
    gate_env = build_gate_env(workdir) if env is None else env
    main_repo = resolve_main_repo(workdir)
    linked_nm = False
    if any(g.name == E2E_GATE.name for g in gates):
        src_nm = main_repo / "node_modules"
        dst_nm = workdir / "node_modules"
        if src_nm.is_dir() and not dst_nm.exists():
            try:
                dst_nm.symlink_to(src_nm)
                linked_nm = True
            except OSError:
                pass

    results: list[dict[str, Any]] = []
    all_ok = True
    try:
        for gate in gates:
            t0 = time.monotonic()
            try:
                proc = subprocess.run(
                    list(gate.argv),
                    cwd=str(workdir),
                    env=gate_env,
                    text=True,
                    capture_output=True,
                    timeout=gate.timeout,
                    check=False,
                )
                dur = round(time.monotonic() - t0, 2)
                ok = proc.returncode == 0
                entry = {
                    "name": gate.name,
                    "ok": ok,
                    "status": "pass" if ok else "fail",
                    "rc": proc.returncode,
                    "secs": dur,
                    "error": "" if ok else first_error_line(proc.stdout, proc.stderr),
                }
            except subprocess.TimeoutExpired:
                entry = {
                    "name": gate.name,
                    "ok": False,
                    "status": "fail",
                    "rc": 124,
                    "secs": round(time.monotonic() - t0, 2),
                    "error": f"timed out after {gate.timeout}s",
                }
            except OSError as exc:
                entry = {
                    "name": gate.name,
                    "ok": False,
                    "status": "fail",
                    "rc": 127,
                    "secs": round(time.monotonic() - t0, 2),
                    "error": str(exc),
                }
            results.append(entry)
            if not entry["ok"]:
                all_ok = False
                break
    finally:
        if linked_nm:
            try:
                (workdir / "node_modules").unlink()
            except OSError:
                pass
    return all_ok, results


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Run deterministic Agenct verification gates")
    p.add_argument("--workdir", default=".", help="Repository or worktree directory")
    p.add_argument("--repo", default="", help="Explicit child repository name/path when workdir is a parent dir")
    p.add_argument("--e2e", action="store_true", help="Include Playwright E2E suite")
    p.add_argument("--auto-e2e-on-ui", action="store_true", help="Auto-include E2E when UI files changed")
    p.add_argument("--skip", default="", help="Comma-separated gate names to skip")
    p.add_argument("--only", default="", help="Comma-separated gate names to run")
    p.add_argument("--json", action="store_true", dest="as_json")
    args = p.parse_args(argv)

    workdir = Path(os.path.realpath(os.path.abspath(args.workdir)))
    if args.repo or (not (workdir / "hub" / "Cargo.toml").is_file() and not (workdir / ".git").exists()):
        workdir = resolve_target_workdir(workdir, repo_name=args.repo)
    skip = {s.strip() for s in args.skip.split(",") if s.strip()}
    only = {s.strip() for s in args.only.split(",") if s.strip()}
    skipped: list[dict[str, Any]] = []
    gates = select_gates(
        workdir,
        include_e2e=args.e2e,
        auto_e2e_on_ui=args.auto_e2e_on_ui,
        skip=skip,
        only=only,
        skipped_out=skipped,
        quiet=args.as_json,
    )
    ok, results = run_verify(workdir, gates)
    all_results = [*results, *skipped] if ok else results
    summary = " / ".join(
        f"{r['name']} {('skip' if r.get('status') == 'skip' else ('ok' if r['ok'] else 'FAIL'))} {r['secs']:.1f}s"
        for r in all_results
    )

    if args.as_json:
        print(json.dumps({"ok": ok, "summary": summary, "gates": all_results}, ensure_ascii=False, indent=2))
    else:
        for r in results:
            mark = "OK" if r["ok"] else f"FAIL ({r['error']})"
            print(f"[{r['name']}] {mark} ({r['secs']:.1f}s)", file=sys.stdout if r["ok"] else sys.stderr)
        print(f"VERIFY {'PASS' if ok else 'FAIL'}: {summary}", file=sys.stdout if ok else sys.stderr)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
