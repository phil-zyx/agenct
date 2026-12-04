"""Unit tests for the unified Agenct execution node (node/agenct-node.py)."""
from __future__ import annotations

import base64
import importlib.util
import io
import json
import os
import shlex
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

NODE_PATH = Path(__file__).resolve().parent / "agenct-node.py"
spec = importlib.util.spec_from_file_location("agenct_node", NODE_PATH)
assert spec and spec.loader
node = importlib.util.module_from_spec(spec)
spec.loader.exec_module(node)


class TestUnifiedNode(unittest.TestCase):
    def test_default_sandbox_is_safe_workspace_write(self) -> None:
        args = node.parse_args(["--hub", "https://agenct.example.com"])
        self.assertEqual(args.sandbox, "workspace-write")
        self.assertFalse(args.unsafe_full_access)
        self.assertFalse(args.codex_tmux)
        self.assertEqual(args.kind, "pc")
        self.assertEqual(args.wait, 25)

    def test_node_timeout_default_and_overrides(self) -> None:
        argv = ["--self-check"]
        with mock.patch.dict(os.environ, clear=True):
            self.assertEqual(node.parse_args(argv).timeout, 3600)
        with mock.patch.dict(os.environ, {"AGENCT_NODE_TIMEOUT": "7200"}):
            self.assertEqual(node.parse_args(argv).timeout, 7200)
            self.assertEqual(node.parse_args([*argv, "--timeout", "45"]).timeout, 45)

    def test_node_timeout_invalid_configuration(self) -> None:
        argv = ["--self-check"]
        for value in ("", "invalid", "1.5", "0", "-1"):
            with (
                self.subTest(value=value),
                mock.patch.dict(os.environ, {"AGENCT_NODE_TIMEOUT": value}),
                redirect_stderr(io.StringIO()) as stderr,
            ):
                self.assertEqual(node.parse_args(argv).timeout, 3600)
                self.assertIn("invalid AGENCT_NODE_TIMEOUT", stderr.getvalue())
                self.assertEqual(node.parse_args([*argv, "--timeout", "30"]).timeout, 30)
                with self.assertRaises(SystemExit) as exc:
                    node.parse_args([*argv, "--timeout", value])
                self.assertEqual(exc.exception.code, 2)
                self.assertIn("expected a positive integer", stderr.getvalue())

    def test_job_timeout_kills_process_group_and_returns_partial_output(self) -> None:
        script = (
            "import sys, time; "
            "print('partial stdout', end='', flush=True); "
            "print('partial stderr', end='', file=sys.stderr, flush=True); "
            "time.sleep(5)"
        )
        command = shlex.join([sys.executable, "-c", script]) + " & wait"
        with tempfile.TemporaryDirectory() as workdir, mock.patch.object(node.os, "killpg", wraps=os.killpg) as killpg:
            status, content, _ = node.execute_job(
                f"custom:{command}", {"tmux_session": "job-123"}, workdir, "workspace-write",
                1, threading.Event(), lambda _s, _t: None,
            )
        killpg.assert_called_once()
        pgid, sig = killpg.call_args.args
        self.assertNotEqual(pgid, os.getpgrp())
        self.assertEqual(sig, node.signal.SIGKILL)
        self.assertEqual(status, "timeout")
        self.assertIn("[timeout] Execution timed out after 1s. Adjust AGENCT_NODE_TIMEOUT", content)
        self.assertIn("stdout:\npartial stdout", content)
        self.assertIn("stderr:\npartial stderr", content)
        self.assertIn("Tmux session: job-123", content)

    def test_node_idle_timeout_default_and_overrides(self) -> None:
        argv = ["--self-check"]
        with mock.patch.dict(os.environ, clear=True):
            self.assertEqual(node.parse_args(argv).idle_timeout, 300)
        with mock.patch.dict(os.environ, {"AGENCT_NODE_IDLE_TIMEOUT": "180"}):
            self.assertEqual(node.parse_args(argv).idle_timeout, 180)
            self.assertEqual(node.parse_args([*argv, "--idle-timeout", "0"]).idle_timeout, 0)
            self.assertEqual(node.parse_args([*argv, "--idle-timeout", "45"]).idle_timeout, 45)
        for value in ("", "invalid", "1.5", "-1"):
            with (
                self.subTest(value=value),
                mock.patch.dict(os.environ, {"AGENCT_NODE_IDLE_TIMEOUT": value}),
                redirect_stderr(io.StringIO()) as stderr,
            ):
                self.assertEqual(node.parse_args(argv).idle_timeout, 300)
                self.assertIn("invalid AGENCT_NODE_IDLE_TIMEOUT", stderr.getvalue())
                with self.assertRaises(SystemExit) as exc:
                    node.parse_args([*argv, "--idle-timeout", value])
                self.assertEqual(exc.exception.code, 2)
                self.assertIn("expected a non-negative integer", stderr.getvalue())

    def test_job_idle_timeout_kills_silent_process_group(self) -> None:
        script = (
            "import time; "
            "print('initial line', flush=True); "
            "time.sleep(5)"
        )
        command = shlex.join([sys.executable, "-c", script]) + " & wait"
        with (
            tempfile.TemporaryDirectory() as workdir,
            mock.patch.object(node.os, "killpg", wraps=os.killpg) as killpg,
        ):
            t0 = node.time.monotonic()
            status, content, _ = node.execute_job(
                f"custom:{command}", {"tmux_session": "job-idle"}, workdir, "workspace-write",
                10, threading.Event(), lambda _s, _t: None, idle_timeout=1,
            )
            elapsed = node.time.monotonic() - t0
        self.assertLess(elapsed, 4.0)
        killpg.assert_called_once()
        pgid, sig = killpg.call_args.args
        self.assertNotEqual(pgid, os.getpgrp())
        self.assertEqual(sig, node.signal.SIGKILL)
        self.assertEqual(status, "timeout")
        self.assertIn("[idle-timeout] No output for 1s", content)
        self.assertIn("stdout:\ninitial line", content)

    def test_job_active_output_resets_idle_timeout(self) -> None:
        script = (
            "import time\n"
            "for i in range(4):\n"
            "    print(f'tick-{i}', flush=True)\n"
            "    if i < 3:\n"
            "        time.sleep(0.4)\n"
        )
        command = shlex.join([sys.executable, "-c", script])
        with tempfile.TemporaryDirectory() as workdir:
            status, content, _ = node.execute_job(
                f"custom:{command}", {}, workdir, "workspace-write",
                10, threading.Event(), lambda _s, _t: None, idle_timeout=1,
            )
        self.assertEqual(status, "completed")
        self.assertIn("tick-3", content)

    def test_job_idle_timeout_zero_disables_watchdog(self) -> None:
        script = "import time; time.sleep(1.2); print('ok', flush=True)"
        command = shlex.join([sys.executable, "-c", script])
        with tempfile.TemporaryDirectory() as workdir:
            status, content, _ = node.execute_job(
                f"custom:{command}", {}, workdir, "workspace-write",
                10, threading.Event(), lambda _s, _t: None, idle_timeout=0,
            )
        self.assertEqual(status, "completed")
        self.assertIn("ok", content)

    def test_node_submits_timeout_with_partial_output_and_agent_session(self) -> None:
        job = {"task_id": "tsk_timeout", "task_revision": 1, "lease_token": "lease", "agent": "codex"}
        partial = b'{"type":"thread.started","thread_id":"thread-1234"}\n'

        def fake_http(url, _token, *, method, **kwargs):
            if url.endswith("/work"):
                return {"job": job}
            if url.endswith("/submit"):
                self.assertEqual(method, "POST")
                payload = kwargs["body"]
                self.assertEqual(payload["status"], "failed")
                self.assertEqual(payload["agent_session_id"], "thread-1234")
                self.assertIn("[timeout] Execution timed out after 2s", payload["content"])
                self.assertIn(partial.decode().strip(), payload["content"])
                self.assertIn("partial stderr", payload["content"])
                return {}
            self.fail(f"Unexpected request: {url}")

        with tempfile.TemporaryDirectory() as workdir:
            args = node.parse_args([
                "--hub", "https://agenct.example.com", "--token", "test-token", "--once",
                "--agent", "codex", "--agents", "codex", "--workdir", workdir,
                "--state-dir", workdir, "--timeout", "2",
            ])
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/codex"),
                mock.patch.object(node, "run_monitored",
                                  side_effect=subprocess.TimeoutExpired("codex", 2, partial, b"partial stderr")),
                mock.patch.object(node, "http_json", side_effect=fake_http) as http,
            ):
                self.assertEqual(node.run_node_loop(args), 0)
                self.assertEqual(http.call_args.args[0], "https://agenct.example.com/node/v1/tasks/tsk_timeout/submit")
            self.assertEqual(node.ExecutionJournal(workdir).pending_submissions(), [])

    def test_journal_replays_ready_submissions_and_ignores_uncertain_running(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            j = node.ExecutionJournal(tmp)
            j.write("tsk_1", 1, {"state": "running", "task_id": "tsk_1", "expected_revision": 1})
            j.write(
                "tsk_2",
                2,
                {
                    "state": "ready_to_submit",
                    "task_id": "tsk_2",
                    "expected_revision": 2,
                    "payload": {"status": "completed", "content": "done"},
                },
            )
            pending = j.pending_submissions()
            self.assertEqual(len(pending), 1)
            self.assertEqual(pending[0]["task_id"], "tsk_2")
            j.remove("tsk_2", 2)
            self.assertEqual(j.pending_submissions(), [])

    def test_attachment_materialization_and_evidence_collection(self) -> None:
        raw = base64.b64encode(b"\x89PNG\r\n\x1a\nhello").decode("ascii")
        paths, in_dir = node.materialize_attachments(
            [{"name": "../../escape.png", "mime_type": "image/png", "data_base64": raw}]
        )
        self.assertIsNotNone(in_dir)
        self.assertEqual(len(paths), 1)
        self.assertTrue(os.path.dirname(paths[0]) == in_dir)
        self.assertNotIn("..", os.path.basename(paths[0]))

        with tempfile.TemporaryDirectory() as ev_dir:
            with open(os.path.join(ev_dir, "shot.png"), "wb") as fh:
                fh.write(b"\x89PNG\r\n\x1a\nok")
            with open(os.path.join(ev_dir, "ignored.exe"), "wb") as fh:
                fh.write(b"MZ")
            items = node.collect_evidence(ev_dir)
            self.assertEqual(len(items), 1)
            self.assertEqual(items[0]["name"], "shot.png")
            self.assertEqual(items[0]["mime_type"], "image/png")

    def test_custom_cmd_succeeds_and_unsupported_engine_fails(self) -> None:
        with tempfile.TemporaryDirectory() as workdir:
            import threading

            status, content, atts = node.execute_job(
                'custom:python3 -c "print(\'Custom OK\')"',
                {"task_id": "tsk_1", "title": "Hello", "instruction": "Inspect repo"},
                workdir,
                "workspace-write",
                10,
                threading.Event(),
                lambda _s, _t: None,
            )
            self.assertEqual(status, "completed")
            self.assertIn("Custom OK", content)
            self.assertEqual(atts, [])

            bad_status, bad_content, bad_atts = node.execute_job(
                "template",
                {"task_id": "tsk_2", "title": "Bad", "instruction": "Nope"},
                workdir,
                "workspace-write",
                10,
                threading.Event(),
                lambda _s, _t: None,
            )
            self.assertEqual(bad_status, "failed")
            self.assertIn("Unsupported execution engine", bad_content)
            self.assertEqual(bad_atts, [])

    def test_strip_ansi_removes_escape_codes_and_control_chars(self) -> None:
        raw = "\x1b[0m\r\n\x1b[32;1m> build · deepseek\x1b[0m\n\x1b]0;title\x07结果：ok\x00\n\t缩进"
        self.assertEqual(node.strip_ansi(raw), "\n> build · deepseek\n结果：ok\n\t缩进")

    def test_parse_opencode_json_extracts_final_message_text_only(self) -> None:
        stream = "\n".join([
            '{"type":"step_start","sessionID":"ses_abc12345","part":{"type":"step-start","messageID":"m1"}}',
            '{"type":"text","sessionID":"ses_abc12345","part":{"type":"text","messageID":"m1","text":"先查一下 tmux..."}}',
            '{"type":"tool_use","sessionID":"ses_abc12345","part":{"type":"tool","tool":"bash","state":{"title":"tmux ls","input":{"command":"tmux ls"}}}}',
            '{"type":"step_finish","sessionID":"ses_abc12345","part":{"type":"step-finish","reason":"tool-calls"}}',
            '{"type":"step_start","sessionID":"ses_abc12345","part":{"type":"step-start","messageID":"m2"}}',
            '{"type":"text","sessionID":"ses_abc12345","part":{"type":"text","messageID":"m2","text":"\\u001b[0m当前活跃会话：\\n- `agy` (3 windows)\\n- `cc` (5 windows)"}}',
            '{"type":"step_finish","sessionID":"ses_abc12345","part":{"type":"step-finish","reason":"stop"}}',
        ])
        parsed, sid = node.parse_cli_output("opencode", stream)
        self.assertEqual(parsed, "当前活跃会话：\n- `agy` (3 windows)\n- `cc` (5 windows)")
        self.assertEqual(sid, "ses_abc12345")
        self.assertEqual(node.parse_cli_output("opencode", "plain text output"), (None, None))

    def test_summarize_progress_line_formats_opencode_events(self) -> None:
        ev = '{"type":"tool_use","part":{"type":"tool","tool":"bash","state":{"title":"tmux ls","input":{"command":"tmux ls"}}}}'
        self.assertEqual(node.summarize_progress_line("opencode", ev), "bash: tmux ls")
        self.assertEqual(
            node.summarize_progress_line("opencode", '{"type":"step_start","part":{"type":"step-start"}}'),
            "",
        )
        self.assertEqual(node.summarize_progress_line("claude", "\x1b[31mhi\x1b[0m"), "hi")

    def test_format_progress_entry_and_run_monitored_dedup_no_midline_slice(self) -> None:
        wd = "/tmp/ws-root"
        self.assertEqual(node.format_progress_entry("read_file: /tmp/ws-root/hub/web/style.css", wd), "查看 hub/web/style.css")
        self.assertEqual(node.format_progress_entry("replace_file_content: /tmp/ws-root/a.js", wd), "修改 a.js")
        self.assertEqual(node.format_progress_entry("run_command: cd /tmp/ws-root && grep -rn foo bar | head -n 5", wd), "执行 grep -rn foo bar | head -n 5")
        self.assertEqual(node.format_progress_entry("update_steps: ...", wd), "")
        self.assertEqual(node.format_progress_entry("exit_plan_mode: ...", wd), "规划完成，开始执行")
        long_entry = node.format_progress_entry("run_command: " + ("echo x && " * 20), wd, max_chars=40)
        self.assertTrue(long_entry.startswith("执行 "))
        self.assertTrue(long_entry.endswith("…"))
        self.assertLessEqual(len(long_entry), 40)

        agy_active = '{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"parameters":{"Path":"/tmp/ws-root/a.css"}}}}'
        agy_done = '{"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_name":"read_file","tool_info":{"parameters":{"Path":"/tmp/ws-root/a.css"}}}}'
        agy_summary = '{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"toolSummary":"Check z-index styles","CommandLine":"cd /tmp/ws-root && grep x"}}}}'
        self.assertEqual(node.summarize_progress_line("agy", agy_active), "read_file: /tmp/ws-root/a.css")
        self.assertEqual(node.summarize_progress_line("agy", agy_done), "")
        self.assertEqual(node.summarize_progress_line("agy", agy_summary), "Check z-index styles")

        events_seen: list[str] = []

        class StubLog(node.BackendLogStream):
            def __init__(self) -> None:
                self._sent = False

            def read_chunks(self):
                if self._sent:
                    return b"", b""
                self._sent = True
                return (
                    b"read_file: /tmp/ws-root/a.css\n"
                    b"read_file: /tmp/ws-root/a.css\n"
                    b"run_command: cd /tmp/ws-root && grep a b | grep c\n",
                    b"",
                )

            def is_done(self) -> bool:
                return self._sent

            def returncode(self) -> int | None:
                return 0 if self._sent else None

        class StubBackend(node.ExecBackend):
            name = "stub"

            def spawn(self, argv, *, shell, cwd, env, task_id=""):
                return node.ExecHandle(backend=self.name, session_id="s1", argv=argv)

            def log(self, handle):
                return StubLog()

            def attach(self, handle):
                return None

            def cleanup(self, handle, *, terminate=False, force=False):
                pass

            def list(self):
                return []

        node.run_monitored(
            ["noop"], shell=False, cwd=wd, env={}, timeout=5,
            cancel_event=threading.Event(),
            progress_cb=lambda _st, tail: events_seen.append(tail),
            stage_label="Run", backend=StubBackend(), task_id="t_fmt",
        )
        self.assertEqual(
            events_seen[-1],
            "查看 a.css\n执行 grep a b | grep c",
        )

    def test_parse_claude_stream_json_and_progress(self) -> None:
        stream = "\n".join([
            '{"type":"system","subtype":"init","session_id":"cl_ses_001"}',
            '{"type":"assistant","session_id":"cl_ses_001","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"git status"}}]}}',
            '{"type":"assistant","session_id":"cl_ses_001","message":{"content":[{"type":"text","text":"Working tree is clean."}]}}',
            '{"type":"result","subtype":"success","session_id":"cl_ses_001","result":"All checks passed."}',
        ])
        text, sid = node.parse_cli_output("claude", stream)
        self.assertEqual(text, "All checks passed.")
        self.assertEqual(sid, "cl_ses_001")
        self.assertEqual(
            node.summarize_progress_line("claude", stream.splitlines()[1]),
            "Bash: git status",
        )
        self.assertEqual(node.summarize_progress_line("claude", stream.splitlines()[0]), "")
        self.assertEqual(node.parse_cli_output("claude", "plain fallback"), (None, None))

    def test_parse_codex_json_and_progress(self) -> None:
        stream = "\n".join([
            '{"type":"thread.started","thread_id":"019a0000-1111-2222-3333-444455556666"}',
            '{"type":"turn.started"}',
            '{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"cargo test"}}',
            '{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"20 tests passed."}}',
        ])
        text, sid = node.parse_cli_output("codex", stream)
        self.assertEqual(text, "20 tests passed.")
        self.assertEqual(sid, "019a0000-1111-2222-3333-444455556666")
        self.assertEqual(
            node.summarize_progress_line("codex", stream.splitlines()[2]),
            "bash: cargo test",
        )
        self.assertEqual(node.summarize_progress_line("codex", stream.splitlines()[1]), "")

    def test_parse_agy_stream_json_and_progress(self) -> None:
        stream = "\n".join([
            '{"event":"init","conversation_id":"4c7141d8-84b2-4dd3-9dbc-c17204891d47","init":{"cwd":"/w"}}',
            '{"event":"step_update","step_update":{"conversation_id":"4c7141d8-84b2-4dd3-9dbc-c17204891d47","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"Checking..."}}',
            '{"event":"step_update","step_update":{"conversation_id":"4c7141d8-84b2-4dd3-9dbc-c17204891d47","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls -la"}}}}',
            '{"event":"step_update","step_update":{"conversation_id":"4c7141d8-84b2-4dd3-9dbc-c17204891d47","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"Done: 2 files found."}}',
            '{"event":"result","result":{"conversation_id":"4c7141d8-84b2-4dd3-9dbc-c17204891d47","status":"SUCCESS","response":"Done: 2 files found.\\n"}}',
        ])
        text, sid = node.parse_cli_output("agy", stream)
        self.assertEqual(text, "Done: 2 files found.")
        self.assertEqual(sid, "4c7141d8-84b2-4dd3-9dbc-c17204891d47")
        self.assertEqual(
            node.summarize_progress_line("agy", stream.splitlines()[2]),
            "run_command: ls -la",
        )
        self.assertEqual(node.summarize_progress_line("agy", stream.splitlines()[0]), "")

        denied_stream = "\n".join([
            '{"event":"init","conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c"}',
            '{"event":"result","result":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","status":"SUCCESS","response":"","denied_actions":[{"action":"command","display_name":"Bash"}]}}',
        ])
        d_text, d_sid = node.parse_cli_output("agy", denied_stream)
        self.assertIn("Bash", d_text or "")
        self.assertEqual(d_sid, "811f01b5-3dcf-46f7-a376-4af546dae32c")
        self.assertTrue(node.detect_cli_stream_error("agy", denied_stream))
        self.assertFalse(node.detect_cli_stream_error("agy", stream))
        self.assertEqual(
            node.summarize_progress_line("agy", denied_stream.splitlines()[1]),
            "Action denied: Bash",
        )

        partial_denied_stream = "\n".join([
            '{"event":"init","conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c"}',
            '{"event":"step_update","step_update":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"I\'ll start with a read-only survey..."}}',
            '{"event":"result","result":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","status":"SUCCESS","response":"","denied_actions":[{"action":"command","display_name":"Bash"}]}}',
        ])
        pd_text, _ = node.parse_cli_output("agy", partial_denied_stream)
        self.assertIn("I'll start with a read-only survey...", pd_text or "")
        self.assertIn("Action denied in headless mode: Bash", pd_text or "")
        self.assertTrue(node.detect_cli_stream_error("agy", partial_denied_stream))

        err_status_stream = "\n".join([
            '{"event":"init","conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c"}',
            '{"event":"result","result":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","status":"ERROR","response":""}}',
        ])
        es_text, _ = node.parse_cli_output("agy", err_status_stream)
        self.assertIn("ERROR", es_text or "")
        self.assertTrue(node.detect_cli_stream_error("agy", err_status_stream))

    def test_build_cli_argv_supports_resume_and_sandbox(self) -> None:
        cl = node.build_cli_argv("claude", "/bin/claude", "hi", "/w", "readonly", "/ev", "/in", None, "sid_1")
        self.assertEqual(cl[:6], ["/bin/claude", "-p", "--output-format", "stream-json", "--verbose", "--resume"])
        self.assertIn("sid_1", cl)
        self.assertEqual(cl[cl.index("--allowedTools") + 1], "Read,Glob,Grep")
        self.assertEqual(cl[cl.index("--disallowedTools") + 1], "Bash,Edit,Write,NotebookEdit")

        cl_wr = node.build_cli_argv("claude", "/bin/claude", "hi", "/w", "workspace-write", "/ev", None)
        self.assertEqual(cl_wr[cl_wr.index("--allowedTools") + 1], "Bash,Read,Edit,Write,Glob,Grep")
        self.assertNotIn("--disallowedTools", cl_wr)

        cl_full = node.build_cli_argv("claude", "/bin/claude", "hi", "/w", "unsafe-full", "/ev", None)
        self.assertIn("--dangerously-skip-permissions", cl_full)
        self.assertNotIn("--allowedTools", cl_full)

        cx_new = node.build_cli_argv("codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, "/tmp/o.txt", "")
        self.assertEqual(cx_new[:4], ["/bin/codex", "exec", "--skip-git-repo-check", "--json"])
        self.assertIn("-s", cx_new)
        self.assertIn("-C", cx_new)
        self.assertIn("sandbox_workspace_write.network_access=false", cx_new)
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_new)

        cx_new_tmux = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, "/tmp/o.txt", "", codex_tmux=True,
        )
        self.assertIn("sandbox_workspace_write.network_access=true", cx_new_tmux)
        self.assertNotIn("sandbox_workspace_write.network_access=false", cx_new_tmux)

        cx_ro = node.build_cli_argv("codex", "/bin/codex", "hi", "/w", "readonly", "/ev", None, "/tmp/o.txt", "")
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_ro)
        cx_ro_tmux = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "readonly", "/ev", None, "/tmp/o.txt", "", codex_tmux=True,
        )
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_ro_tmux)
        cx_full = node.build_cli_argv("codex", "/bin/codex", "hi", "/w", "unsafe-full", "/ev", None, "/tmp/o.txt", "")
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_full)
        cx_full_tmux = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "unsafe-full", "/ev", None, "/tmp/o.txt", "", codex_tmux=True,
        )
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_full_tmux)

        cx_res = node.build_cli_argv("codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, "/tmp/o.txt", "th_1")
        self.assertEqual(cx_res[:3], ["/bin/codex", "exec", "resume"])
        self.assertIn('sandbox_mode="workspace-write"', cx_res)
        self.assertIn("sandbox_workspace_write.network_access=false", cx_res)
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_res)
        self.assertNotIn("-s", cx_res)
        self.assertNotIn("-C", cx_res)
        self.assertEqual(cx_res[-2:], ["th_1", "hi"])

        cx_res_tmux = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, "/tmp/o.txt", "th_1", codex_tmux=True,
        )
        self.assertIn("sandbox_workspace_write.network_access=true", cx_res_tmux)
        self.assertNotIn("sandbox_workspace_write.network_access=false", cx_res_tmux)
        cx_ro_res_tmux = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "readonly", "/ev", None, "/tmp/o.txt", "th_1", codex_tmux=True,
        )
        self.assertNotIn("sandbox_workspace_write.network_access=true", cx_ro_res_tmux)

        ag_ro = node.build_cli_argv("agy", "/bin/agy", "hi", "/w", "readonly", "/ev", "/in", None, "ag_1")
        self.assertIn("--sandbox", ag_ro)
        self.assertIn("--settings", ag_ro)
        self.assertNotIn("--add-dir", ag_ro)
        self.assertNotIn("--mode", ag_ro)
        self.assertNotIn("--dangerously-skip-permissions", ag_ro)
        ag_ro_cfg = json.loads(ag_ro[ag_ro.index("--settings") + 1])
        self.assertTrue(ag_ro_cfg["enableTerminalSandbox"])
        self.assertEqual(ag_ro_cfg["toolPermission"], "proceed-in-sandbox")
        self.assertEqual(ag_ro_cfg["permissions"]["allow"], ["read_file(/w)", "read_file(/in)"])
        self.assertIn("write_file(*)", ag_ro_cfg["permissions"]["deny"])
        self.assertIn("unsandboxed(*)", ag_ro_cfg["permissions"]["deny"])
        self.assertIn("command(git commit)", ag_ro_cfg["permissions"]["deny"])
        self.assertNotIn("command(*)", ag_ro_cfg["permissions"]["deny"])
        self.assertEqual(ag_ro[-2:], ["--conversation", "ag_1"])

        ag_wr = node.build_cli_argv("agy", "/bin/agy", "hi", "/w", "workspace-write", "/ev", None)
        self.assertIn("--mode", ag_wr)
        self.assertEqual(ag_wr[ag_wr.index("--mode") + 1], "accept-edits")
        self.assertIn("--sandbox", ag_wr)
        self.assertIn("--settings", ag_wr)
        self.assertNotIn("--dangerously-skip-permissions", ag_wr)
        ag_wr_cfg = json.loads(ag_wr[ag_wr.index("--settings") + 1])
        self.assertEqual(ag_wr_cfg, {"enableTerminalSandbox": True, "toolPermission": "proceed-in-sandbox"})

        ag_full = node.build_cli_argv("agy", "/bin/agy", "hi", "/w", "unsafe-full", "/ev", None)
        self.assertIn("--dangerously-skip-permissions", ag_full)
        self.assertNotIn("--sandbox", ag_full)
        self.assertNotIn("--settings", ag_full)

        oc = node.build_cli_argv("opencode", "/bin/opencode", "hi", "/w", "workspace-write", "/ev", None, None, "oc_1")
        self.assertEqual(oc, ["/bin/opencode", "run", "--format", "json", "--session", "oc_1", "hi"])
        self.assertNotIn("--auto", oc)
        oc_wr_env = node.build_cli_env("opencode", {}, "workspace-write")
        self.assertEqual(json.loads(oc_wr_env["OPENCODE_PERMISSION"]), {"external_directory": "deny"})
        oc_ro_env = node.build_cli_env("opencode", {}, "readonly")
        self.assertEqual(
            json.loads(oc_ro_env["OPENCODE_PERMISSION"]),
            {"edit": "deny", "bash": "deny", "external_directory": "deny"},
        )
        oc_full = node.build_cli_argv("opencode", "/bin/opencode", "hi", "/w", "unsafe-full", "/ev", None)
        self.assertIn("--auto", oc_full)
        self.assertNotIn(
            "OPENCODE_PERMISSION",
            node.build_cli_env("opencode", {"OPENCODE_PERMISSION": '{"edit":"deny"}'}, "unsafe-full"),
        )

        # When wrapped by an outer OS sandbox (bwrap / seatbelt), all engines run headless without internal friction.
        cl_iso = node.build_cli_argv("claude", "/bin/claude", "hi", "/w", "readonly", "/ev", None, os_isolated=True)
        self.assertIn("--dangerously-skip-permissions", cl_iso)
        self.assertNotIn("--disallowedTools", cl_iso)
        self.assertNotIn(os.path.expanduser("~"), cl_iso)
        cx_iso = node.build_cli_argv("codex", "/bin/codex", "hi", "/w", "readonly", "/ev", None, os_isolated=True)
        self.assertIn("--dangerously-bypass-approvals-and-sandbox", cx_iso)
        self.assertNotIn("-s", cx_iso)
        cx_iso_res = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, None, "th_1", os_isolated=True,
        )
        self.assertEqual(cx_iso_res[:3], ["/bin/codex", "exec", "resume"])
        self.assertIn("--dangerously-bypass-approvals-and-sandbox", cx_iso_res)
        ag_iso = node.build_cli_argv("agy", "/bin/agy", "hi", "/w", "readonly", "/ev", "/in", os_isolated=True)
        self.assertIn("--dangerously-skip-permissions", ag_iso)
        self.assertNotIn("--sandbox", ag_iso)
        self.assertNotIn("--settings", ag_iso)
        oc_iso = node.build_cli_argv("opencode", "/bin/opencode", "hi", "/w", "readonly", "/ev", None, os_isolated=True)
        self.assertIn("--auto", oc_iso)
        self.assertNotIn(
            "OPENCODE_PERMISSION",
            node.build_cli_env("opencode", {"OPENCODE_PERMISSION": '{"edit":"deny"}'}, "readonly", os_isolated=True),
        )

    def test_tighten_sandbox_only_tightens_never_escalates(self) -> None:
        self.assertEqual(node.tighten_sandbox("workspace-write", ""), "workspace-write")
        self.assertEqual(node.tighten_sandbox("workspace-write", "readonly"), "readonly")
        self.assertEqual(node.tighten_sandbox("workspace-write", "read-only"), "readonly")
        self.assertEqual(node.tighten_sandbox("workspace-write", "unsafe-full"), "workspace-write")
        self.assertEqual(node.tighten_sandbox("readonly", "workspace-write"), "readonly")
        self.assertEqual(node.tighten_sandbox("readonly", "unsafe-full"), "readonly")
        self.assertEqual(node.tighten_sandbox("unsafe-full", "readonly"), "readonly")
        self.assertEqual(node.tighten_sandbox("unsafe-full", "workspace-write"), "workspace-write")

    def test_sanitize_job_model_and_effort_reject_unsafe_inputs(self) -> None:
        self.assertEqual(node.sanitize_job_model("  claude-opus-4-6  "), "claude-opus-4-6")
        self.assertEqual(node.sanitize_job_model("openai/gpt-6.2-sol"), "openai/gpt-6.2-sol")
        self.assertEqual(node.sanitize_job_model("-bad-flag"), "")
        self.assertEqual(node.sanitize_job_model("gpt 4o"), "")
        self.assertEqual(node.sanitize_job_model("m" * 129), "")
        self.assertEqual(node.sanitize_job_effort(" HIGH "), "high")
        self.assertEqual(node.sanitize_job_effort("invalid"), "")

    def test_build_cli_argv_passes_model_and_effort_across_engines(self) -> None:
        cl = node.build_cli_argv(
            "claude", "/bin/claude", "hi", "/w", "readonly", "/ev", None, None, "s1",
            model="opus-5.5", effort="minimal",
        )
        self.assertIn("--model", cl)
        self.assertEqual(cl[cl.index("--model") + 1], "opus-5.5")
        self.assertIn("--effort", cl)
        self.assertEqual(cl[cl.index("--effort") + 1], "low")

        cx_new = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, "/tmp/o.txt", "",
            model="gpt-6.2-sol", effort="max",
        )
        self.assertEqual(cx_new[cx_new.index("-m") + 1], "gpt-6.2-sol")
        self.assertIn('model_reasoning_effort="xhigh"', cx_new)

        cx_res = node.build_cli_argv(
            "codex", "/bin/codex", "hi", "/w", "workspace-write", "/ev", None, "/tmp/o.txt", "th_1",
            model="gpt-6.2-sol", effort="medium",
        )
        self.assertEqual(cx_res[:3], ["/bin/codex", "exec", "resume"])
        self.assertEqual(cx_res[cx_res.index("-m") + 1], "gpt-6.2-sol")
        self.assertIn('model_reasoning_effort="medium"', cx_res)

        ag = node.build_cli_argv(
            "agy", "/bin/agy", "hi", "/w", "readonly", "/ev", None, None, "",
            model="claude-opus-5-5", effort="minimal",
        )
        self.assertEqual(ag[ag.index("--model") + 1], "claude-opus-5-5")
        self.assertEqual(ag[ag.index("--effort") + 1], "low")

        oc = node.build_cli_argv(
            "opencode", "/bin/opencode", "hi", "/w", "workspace-write", "/ev", None, None, "oc_1",
            model="openai/o3", effort="xhigh",
        )
        self.assertEqual(oc[oc.index("-m") + 1], "openai/o3")
        self.assertEqual(oc[oc.index("--variant") + 1], "high")

    def test_resolve_node_agents_multi_and_pinned(self) -> None:
        with mock.patch.object(node.shutil, "which", side_effect=lambda c: f"/usr/bin/{c}" if c in ("claude", "opencode") else None), mock.patch.dict(os.environ, {}, clear=True):
            # Explicit --agent without --agents stays pinned to that engine for safety.
            self.assertEqual(node.resolve_node_agents("opencode", ""), ("opencode", ["opencode"]))
            # --agent auto discovers all installed engines.
            self.assertEqual(node.resolve_node_agents("auto", ""), ("claude", ["claude", "opencode"]))
            # --agents auto with preferred default keeps opencode default while exposing all discovered.
            self.assertEqual(node.resolve_node_agents("opencode", "auto"), ("opencode", ["claude", "opencode"]))
            # Explicit comma allowlist respects default and dedupes.
            self.assertEqual(
                node.resolve_node_agents("codex", "claude, opencode, claude"),
                ("codex", ["codex", "claude", "opencode"]),
            )
            self.assertEqual(node.resolve_node_agents("auto", "", "echo ok"), ("custom:echo ok", ["custom:echo ok"]))

    def test_select_job_agent_enforces_allowlist(self) -> None:
        self.assertEqual(node.select_job_agent(None, "opencode", ["claude", "opencode"]), ("opencode", ""))
        self.assertEqual(node.select_job_agent("", "opencode", ["claude", "opencode"]), ("opencode", ""))
        self.assertEqual(node.select_job_agent("CLAUDE", "opencode", ["claude", "opencode"]), ("claude", ""))
        chosen, err = node.select_job_agent("agy", "opencode", ["claude", "opencode"])
        self.assertIsNone(chosen)
        self.assertIn("not enabled", err)

    def test_build_env_header_includes_agents_before_repos(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "repo-a", ".git"))
            hdr = node.build_env_header("pc", "opencode", tmp, ["claude", "opencode"])
            self.assertIn("agent:opencode", hdr)
            self.assertIn("agents:claude,opencode", hdr)
            self.assertIn("repos:repo-a", hdr)
            self.assertLess(hdr.index("agents:"), hdr.index("repos:"))

    def test_execute_job_marks_agy_headless_denial_with_rc0_as_failed(self) -> None:
        denied_stream = (
            '{"event":"init","conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c"}\n'
            '{"event":"step_update","step_update":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"I\'ll start with a read-only survey..."}}\n'
            '{"event":"result","result":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","status":"SUCCESS","response":"","denied_actions":[{"action":"command","display_name":"Bash"}]}}\n'
        ).encode("utf-8")
        with tempfile.TemporaryDirectory() as workdir:
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", return_value=(0, denied_stream, b"", False)),
            ):
                status, content, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_deny", "title": "Survey", "instruction": "Check repo", "sandbox": "readonly"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                )
        self.assertEqual(status, "failed")
        self.assertIn("I'll start with a read-only survey...", content)
        self.assertIn("Action denied in headless mode: Bash", content)

    def test_execute_job_agy_readonly_uses_isolated_temp_cwd_and_cleans_up(self) -> None:
        captured_cwds: list[str] = []
        ok_stream = (
            '{"event":"init","conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c"}\n'
            '{"event":"result","result":{"conversation_id":"811f01b5-3dcf-46f7-a376-4af546dae32c","status":"SUCCESS","response":"AGY-OK"}}\n'
        ).encode("utf-8")

        def fake_run(_argv, **kwargs):
            captured_cwds.append(kwargs["cwd"])
            self.assertTrue(os.path.isdir(kwargs["cwd"]))
            return (0, ok_stream, b"", False)

        with tempfile.TemporaryDirectory() as workdir:
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", side_effect=fake_run),
            ):
                status, content, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_ro_cwd", "title": "Survey", "instruction": "Check repo", "sandbox": "readonly"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    sandbox_backend="cli-native",
                )
        self.assertEqual(status, "completed")
        self.assertEqual(content, "AGY-OK")
        self.assertEqual(len(captured_cwds), 1)
        self.assertNotEqual(captured_cwds[0], workdir)
        self.assertIn("agenct-ro-", os.path.basename(captured_cwds[0]))
        self.assertFalse(os.path.exists(captured_cwds[0]))

        class StubOsSandbox(node.SandboxBackend):
            name = "bwrap"
            os_isolated = True

            def wrap(self, argv, *, shell, cwd, env, policy):
                return ["/usr/bin/bwrap", "--mode", policy.mode, *argv], False, cwd, dict(env)

        iso_cwds: list[str] = []
        iso_argvs: list[list[str]] = []

        def fake_iso_run(argv, **kwargs):
            iso_argvs.append(list(argv))
            iso_cwds.append(kwargs["cwd"])
            return (0, ok_stream, b"", False)

        with tempfile.TemporaryDirectory() as workdir:
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", side_effect=fake_iso_run),
            ):
                st2, txt2, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_ro_os", "title": "Survey", "instruction": "Check repo", "sandbox": "readonly"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    sandbox_backend=StubOsSandbox(),
                )
        self.assertEqual(st2, "completed")
        self.assertEqual(txt2, "AGY-OK")
        self.assertEqual(iso_cwds, [workdir])
        self.assertEqual(iso_argvs[0][:3], ["/usr/bin/bwrap", "--mode", "readonly"])

    def test_build_prompt_readonly_hint_scoped_to_readonly_shell_disabled_engines(self) -> None:
        job = {"title": "Plan", "instruction": "Read files"}
        agy_ro = node.build_prompt(job, [], "/ev", "/w", sandbox="readonly", agent="agy", os_isolated=False)
        claude_ro = node.build_prompt(job, [], "/ev", "/w", sandbox="readonly", agent="claude", os_isolated=False)
        opencode_ro = node.build_prompt(job, [], "/ev", "/w", sandbox="readonly", agent="opencode", os_isolated=False)
        codex_ro = node.build_prompt(job, [], "/ev", "/w", sandbox="readonly", agent="codex", os_isolated=False)
        agy_wr = node.build_prompt(job, [], "/ev", "/w", sandbox="workspace-write", agent="agy", os_isolated=False)
        self.assertNotIn("file writes and shell commands are disabled", agy_ro)
        self.assertIn("mounted read-only", agy_ro)
        self.assertIn("cd /w", agy_ro)
        self.assertIn("file writes and shell commands are disabled", claude_ro)
        self.assertIn("file writes and shell commands are disabled", opencode_ro)
        self.assertNotIn("Read-only sandbox is active", codex_ro)
        self.assertNotIn("Read-only sandbox is active", agy_wr)

        for eng in node.CLI_AGENTS:
            os_ro = node.build_prompt(job, [], "/ev", "/w", sandbox="readonly", agent=eng, os_isolated=True)
            self.assertIn("Read-only OS sandbox is active", os_ro)
            self.assertIn("blocked by the OS", os_ro)
            self.assertNotIn("shell commands are disabled", os_ro)

    def test_all_cli_adapters_satisfy_contract(self) -> None:
        job = {"title": "Contract", "instruction": "Read files"}
        for eng in node.CLI_AGENTS:
            with self.subTest(engine=eng):
                self.assertIn(eng, node.CLI_ADAPTERS)
                adapter = node.CLI_ADAPTERS[eng]
                ro = (
                    tuple(node.build_cli_argv(eng, f"/bin/{eng}", "p", "/w", "readonly", "/ev", None)),
                    tuple(sorted(node.build_cli_env(eng, {}, "readonly").items())),
                )
                wr = (
                    tuple(node.build_cli_argv(eng, f"/bin/{eng}", "p", "/w", "workspace-write", "/ev", None)),
                    tuple(sorted(node.build_cli_env(eng, {}, "workspace-write").items())),
                )
                full = (
                    tuple(node.build_cli_argv(eng, f"/bin/{eng}", "p", "/w", "unsafe-full", "/ev", None)),
                    tuple(sorted(node.build_cli_env(eng, {}, "unsafe-full").items())),
                )
                self.assertNotEqual(ro, wr)
                self.assertNotEqual(wr, full)
                self.assertEqual(node.parse_cli_output(eng, "plain text"), (None, None))
                self.assertFalse(node.detect_cli_stream_error(eng, "plain text"))
                prompt = node.build_prompt(job, [], "/ev", "/w", sandbox="readonly", agent=eng)
                if adapter.readonly_disables_shell:
                    self.assertIn("file writes and shell commands are disabled", prompt)
                else:
                    self.assertNotIn("file writes and shell commands are disabled", prompt)

    def test_stream_errors_and_denials_detected_across_all_cli_engines(self) -> None:
        cl_err = "\n".join([
            '{"type":"assistant","session_id":"cl_1","message":{"content":[{"type":"text","text":"Starting..."}]}}',
            '{"type":"result","subtype":"success","is_error":true,"session_id":"cl_1","result":"Partial","permission_denials":[{"tool_name":"Bash"}]}',
        ])
        cl_text, cl_sid = node.parse_cli_output("claude", cl_err)
        self.assertEqual(cl_sid, "cl_1")
        self.assertIn("Partial", cl_text or "")
        self.assertIn("Action denied in headless mode: Bash", cl_text or "")
        self.assertTrue(node.detect_cli_stream_error("claude", cl_err))

        cx_err = "\n".join([
            '{"type":"thread.started","thread_id":"019a0000-1111-2222-3333-444455556666"}',
            '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"Checking repo..."}}',
            '{"type":"turn.failed","error":{"message":"Sandbox blocked operation"}}',
        ])
        cx_text, _ = node.parse_cli_output("codex", cx_err)
        self.assertIn("Checking repo...", cx_text or "")
        self.assertIn("Sandbox blocked operation", cx_text or "")
        self.assertTrue(node.detect_cli_stream_error("codex", cx_err))

        oc_err = "\n".join([
            '{"type":"text","sessionID":"ses_1234","part":{"type":"text","messageID":"m1","text":"Looking..."}}',
            '{"type":"error","sessionID":"ses_1234","error":{"data":{"message":"Model rate limited"}}}',
        ])
        oc_text, _ = node.parse_cli_output("opencode", oc_err)
        self.assertIn("Looking...", oc_text or "")
        self.assertIn("Model rate limited", oc_text or "")
        self.assertTrue(node.detect_cli_stream_error("opencode", oc_err))

        oc_perm_line = "! permission requested: external_directory (/tmp/foo/*); auto-rejecting"
        self.assertTrue(node.detect_cli_stream_error("opencode", '{"type":"step_start"}\n', oc_perm_line))
        self.assertFalse(node.detect_cli_stream_error("opencode", '{"type":"text","part":{"text":"Do not trigger on ! permission requested prose"}}\n', ""))
        with tempfile.TemporaryDirectory() as workdir:
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/opencode"),
                mock.patch.object(
                    node,
                    "run_monitored",
                    return_value=(0, b'{"type":"text","sessionID":"ses_1","part":{"messageID":"m1","text":"ok"}}\n', oc_perm_line.encode("utf-8"), False),
                ),
            ):
                status, _, _ = node.execute_job(
                    "opencode",
                    {"task_id": "tsk_oc", "title": "Check", "instruction": "Hi"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                )
        self.assertEqual(status, "failed")

    def test_parse_args_self_check_does_not_require_hub(self) -> None:
        args = node.parse_args(["--self-check", "--agents", "codex,agy"])
        self.assertTrue(args.self_check)
        self.assertEqual(args.agents, "codex,agy")
        self.assertEqual(args.hub, "")
        with self.assertRaises(SystemExit):
            node.parse_args(["--agents", "codex"])

    def test_run_self_check_mocked_pass_and_fail(self) -> None:
        with tempfile.TemporaryDirectory() as workdir:
            def fake_exec(agent, job, wd, _sb, _to, _ev, _cb, **_kw):
                inst = job["instruction"]
                if job.get("sandbox") == "readonly":
                    path = inst.split("Read ", 1)[1].split(" and reply", 1)[0]
                    with open(os.path.join(wd, path), "r", encoding="utf-8") as fh:
                        return ("completed", fh.read().strip(), [])
                token = inst.split("print ", 1)[1].split(" (e.g.", 1)[0]
                return ("completed", token, [])

            args = node.parse_args(["--self-check", "--workdir", workdir, "--agents", "codex,agy", "--timeout", "240"])
            with (
                mock.patch.object(node, "execute_job", side_effect=fake_exec),
                mock.patch.object(node, "resolve_node_agents", return_value=("codex", ["codex", "agy"])),
                redirect_stdout(io.StringIO()) as stdout,
            ):
                self.assertEqual(node.run_self_check(args), 0)
                self.assertIn("job timeout=240s (--timeout overrides AGENCT_NODE_TIMEOUT, default 3600s)", stdout.getvalue())
                self.assertIn("probe timeout=180s", stdout.getvalue())

            with (
                mock.patch.object(node, "execute_job", return_value=("failed", "Action denied", [])),
                mock.patch.object(node, "resolve_node_agents", return_value=("agy", ["agy"])),
            ):
                self.assertEqual(node.run_self_check(args), 1)

    def test_codex_tmux_propagates_across_all_paths_and_only_in_workspace_write(self) -> None:
        ok_stream = b'{"type":"item.completed","item":{"type":"agent_message","text":"OK"}}\n'
        with tempfile.TemporaryDirectory() as workdir:
            # 1) Initial + 2) Resume + 3) Resume fallback (fresh reopen) with codex_tmux=True vs False
            for allow_tmux, expected_cfg in (
                (False, "sandbox_workspace_write.network_access=false"),
                (True, "sandbox_workspace_write.network_access=true"),
            ):
                with self.subTest(codex_tmux=allow_tmux):
                    seen_argvs: list[list[str]] = []

                    def fake_run(argv, **_kw):
                        seen_argvs.append(list(argv))
                        if len(seen_argvs) == 2:
                            return (1, b"", b"session expired", False)
                        return (0, ok_stream, b"", False)

                    with (
                        mock.patch.object(node.shutil, "which", return_value="/bin/codex"),
                        mock.patch.object(node, "run_monitored", side_effect=fake_run),
                    ):
                        # Initial execution
                        st1, _, _ = node.execute_job(
                            "codex", {"task_id": "t1", "title": "Init", "instruction": "Hi"},
                            workdir, "workspace-write", 30, threading.Event(), lambda _s, _t: None,
                            codex_tmux=allow_tmux, sandbox_backend="cli-native",
                        )
                        # Resume fails -> falls back to fresh reopen
                        st2, _, _ = node.execute_job(
                            "codex",
                            {"task_id": "t2", "title": "Res", "instruction": "Hi", "agent_session_id": "th_prev"},
                            workdir, "workspace-write", 30, threading.Event(), lambda _s, _t: None,
                            codex_tmux=allow_tmux, sandbox_backend="cli-native",
                        )
                    self.assertEqual((st1, st2), ("completed", "completed"))
                    self.assertEqual(len(seen_argvs), 3)
                    self.assertEqual(seen_argvs[0][:2], ["/bin/codex", "exec"])
                    self.assertNotEqual(seen_argvs[0][2], "resume")
                    self.assertEqual(seen_argvs[1][:3], ["/bin/codex", "exec", "resume"])
                    self.assertEqual(seen_argvs[2][:2], ["/bin/codex", "exec"])
                    self.assertNotEqual(seen_argvs[2][2], "resume")
                    for argv in seen_argvs:
                        self.assertIn(expected_cfg, argv)

            # Per-job readonly tightening ignores codex_tmux=True
            ro_argvs: list[list[str]] = []
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/codex"),
                mock.patch.object(
                    node, "run_monitored",
                    side_effect=lambda argv, **_kw: (ro_argvs.append(list(argv)) or (0, ok_stream, b"", False)),
                ),
            ):
                node.execute_job(
                    "codex", {"task_id": "t3", "title": "RO", "instruction": "Hi", "sandbox": "readonly"},
                    workdir, "workspace-write", 30, threading.Event(), lambda _s, _t: None,
                    codex_tmux=True, sandbox_backend="cli-native",
                )
            self.assertEqual(len(ro_argvs), 1)
            self.assertNotIn("sandbox_workspace_write.network_access=true", ro_argvs[0])

            # 4) self-check path: propagates --codex-tmux to workspace-write probe, never to readonly probe
            sc_argvs: list[list[str]] = []

            def fake_sc_run(argv, **_kw):
                sc_argvs.append(list(argv))
                prompt = argv[-1]
                if "Read " in prompt:
                    path = prompt.split("Read ", 1)[1].split(" and reply", 1)[0]
                    tok = Path(path).read_text(encoding="utf-8").strip()
                else:
                    tok = prompt.split("print ", 1)[1].split(" (e.g.", 1)[0]
                return (0, json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": tok}}).encode() + b"\n", b"", False)

            sc_args = node.parse_args(
                ["--self-check", "--workdir", workdir, "--agents", "codex", "--sandbox-backend", "cli-native", "--codex-tmux"]
            )
            self.assertTrue(sc_args.codex_tmux)
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/codex"),
                mock.patch.object(node, "resolve_node_agents", return_value=("codex", ["codex"])),
                mock.patch.object(node, "run_monitored", side_effect=fake_sc_run),
                redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(node.run_self_check(sc_args), 0)
            self.assertEqual(len(sc_argvs), 2)
            self.assertNotIn("sandbox_workspace_write.network_access=true", sc_argvs[0])
            self.assertIn("sandbox_workspace_write.network_access=true", sc_argvs[1])

            # readonly node with --codex-tmux: ignored with warning (never enables network)
            sc_ro_argvs: list[list[str]] = []
            sc_ro_args = node.parse_args(
                [
                    "--self-check", "--workdir", workdir, "--agents", "codex",
                    "--sandbox", "readonly", "--sandbox-backend", "cli-native", "--codex-tmux",
                ]
            )
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/codex"),
                mock.patch.object(node, "resolve_node_agents", return_value=("codex", ["codex"])),
                mock.patch.object(
                    node, "run_monitored",
                    side_effect=lambda argv, **kw: (sc_ro_argvs.append(list(argv)) or fake_sc_run(argv, **kw)),
                ),
                redirect_stdout(io.StringIO()),
                redirect_stderr(io.StringIO()) as sc_ro_err,
            ):
                self.assertEqual(node.run_self_check(sc_ro_args), 0)
            self.assertIn("--codex-tmux only takes effect under sandbox=workspace-write", sc_ro_err.getvalue())
            self.assertEqual(len(sc_ro_argvs), 1)
            self.assertNotIn("sandbox_workspace_write.network_access=true", sc_ro_argvs[0])

            # run_node_loop forwards --codex-tmux only under workspace-write
            for sb_flag, expected_flag in (("workspace-write", True), ("readonly", False)):
                with self.subTest(loop_sandbox=sb_flag):
                    captured_kw: dict = {}

                    def fake_loop_exec(_agent, _job, _wd, _sb, _to, _ev, _cb, **kw):
                        captured_kw.update(kw)
                        return ("completed", "done", [])

                    loop_args = node.parse_args([
                        "--hub", "https://agenct.example.com", "--token", "tok", "--once",
                        "--agent", "codex", "--agents", "codex", "--workdir", workdir,
                        "--state-dir", workdir, "--sandbox", sb_flag, "--sandbox-backend", "cli-native", "--codex-tmux",
                    ])
                    with (
                        mock.patch.object(node, "execute_job", side_effect=fake_loop_exec),
                        mock.patch.object(
                            node, "http_json",
                            side_effect=lambda url, *_a, **_k: (
                                {"job": {"task_id": "t_loop", "task_revision": 1, "lease_token": "l", "agent": "codex"}}
                                if url.endswith("/work") else {}
                            ),
                        ),
                        redirect_stdout(io.StringIO()),
                        redirect_stderr(io.StringIO()) as loop_err,
                    ):
                        self.assertEqual(node.run_node_loop(loop_args), 0)
                    self.assertEqual(captured_kw.get("codex_tmux"), expected_flag)
                    if not expected_flag:
                        self.assertIn("--codex-tmux only takes effect under sandbox=workspace-write", loop_err.getvalue())

    def test_exec_backend_cli_args_and_codex_tmux_orthogonality(self) -> None:
        base = ["--hub", "https://agenct.example.com"]
        with mock.patch.dict(os.environ, {}, clear=True):
            args_default = node.parse_args(base)
            self.assertEqual(args_default.exec_backend, "auto")
            self.assertFalse(args_default.codex_tmux)

            for choice in ("auto", "tmux", "conpty", "wt-tail", "pipe"):
                parsed = node.parse_args([*base, "--exec-backend", choice])
                self.assertEqual(parsed.exec_backend, choice)
                self.assertFalse(parsed.codex_tmux)

            # Orthogonal to --codex-tmux: neither flag alters the other's semantics
            ortho1 = node.parse_args([*base, "--exec-backend", "tmux"])
            self.assertEqual(ortho1.exec_backend, "tmux")
            self.assertFalse(ortho1.codex_tmux)

            ortho2 = node.parse_args([*base, "--codex-tmux", "--exec-backend", "pipe"])
            self.assertEqual(ortho2.exec_backend, "pipe")
            self.assertTrue(ortho2.codex_tmux)

        with mock.patch.dict(os.environ, {"AGENCT_EXEC_BACKEND": "wt-tail"}, clear=True):
            self.assertEqual(node.parse_args(base).exec_backend, "wt-tail")
        with mock.patch.dict(os.environ, {"AGENCT_EXEC_BACKEND": "bogus"}, clear=True), redirect_stderr(io.StringIO()) as err:
            self.assertEqual(node.parse_args(base).exec_backend, "auto")
            self.assertIn("invalid AGENCT_EXEC_BACKEND", err.getvalue())

    def test_exec_backend_probe_and_auto_selection_all_tiers(self) -> None:
        def ok_run(cmd, **_kw):
            return subprocess.CompletedProcess(cmd, 0, b"tmux 3.4\n", b"")

        # 1) Linux / macOS: tmux available -> tmux; missing -> pipe; unsafe socket -> pipe
        for plat in ("Linux", "Darwin"):
            b_tmux = node.resolve_exec_backend(
                "auto", system=plat, which=lambda c: "/usr/bin/tmux" if c == "tmux" else None, runner=ok_run,
            )
            self.assertIsInstance(b_tmux, node.TmuxBackend)
            self.assertEqual(b_tmux.name, "tmux")

            with redirect_stderr(io.StringIO()) as err:
                b_pipe = node.resolve_exec_backend("auto", system=plat, which=lambda _c: None, runner=ok_run)
            self.assertIsInstance(b_pipe, node.PipeBackend)
            self.assertEqual(b_pipe.name, "pipe")
            self.assertEqual(err.getvalue(), "")

        def unsafe_tmux_run(cmd, **_kw):
            if "-V" in cmd:
                return subprocess.CompletedProcess(cmd, 0, b"tmux 3.2a\n", b"")
            return subprocess.CompletedProcess(cmd, 1, b"", b"directory /tmp/tmux-1000 has unsafe permissions\n")

        b_unsafe = node.resolve_exec_backend(
            "auto", system="Linux", which=lambda c: "/usr/bin/tmux" if c == "tmux" else None, runner=unsafe_tmux_run,
        )
        self.assertEqual(b_unsafe.name, "pipe")

        # 2) WSL2: must be treated strictly as Linux, NEVER invoke /mnt/c/.../wt.exe
        self.assertFalse(node.is_windows("Linux"))
        self.assertTrue(node.is_wsl2("Linux", "6.18.58.1-microsoft-standard-WSL2", {"WSL_DISTRO_NAME": "Ubuntu"}))
        wt_calls: list[list[str]] = []

        def wsl_which(cmd: str) -> str | None:
            if cmd in ("wt.exe", "wt"):
                return "/mnt/c/Users/dev/AppData/Local/Microsoft/WindowsApps/wt.exe"
            return None

        def wsl_runner(cmd, **_kw):
            wt_calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0, b"1.20\n", b"")

        b_wsl_notmux = node.resolve_exec_backend("auto", system="Linux", which=wsl_which, runner=wsl_runner)
        self.assertEqual(b_wsl_notmux.name, "pipe")
        self.assertEqual(wt_calls, [])

        b_wsl_explicit_wt = node.resolve_exec_backend("wt-tail", system="Linux", which=wsl_which, runner=wsl_runner)
        self.assertEqual(b_wsl_explicit_wt.name, "pipe")
        self.assertEqual(wt_calls, [])

        # Even if tmux IS present alongside /mnt/c/wt.exe on WSL2, choose tmux and never touch wt.exe
        def wsl_which_with_tmux(cmd: str) -> str | None:
            if cmd == "tmux":
                return "/usr/bin/tmux"
            return wsl_which(cmd)

        b_wsl_tmux = node.resolve_exec_backend("auto", system="Linux", which=wsl_which_with_tmux, runner=ok_run)
        self.assertEqual(b_wsl_tmux.name, "tmux")

        # 3) Windows: conpty (pywinpty) -> conpty (node-pty) -> wt-tail -> pipe
        fake_winpty = type("FakeWinpty", (), {"PtyProcess": object})()
        b_win_pywinpty = node.resolve_exec_backend(
            "auto",
            system="Windows",
            which=lambda _c: None,
            import_module=lambda name: fake_winpty if name == "winpty" else (_ for _ in ()).throw(ImportError(name)),
            runner=ok_run,
        )
        self.assertIsInstance(b_win_pywinpty, node.ConPtyBackend)
        self.assertEqual(b_win_pywinpty.name, "conpty")
        self.assertEqual(b_win_pywinpty.provider, "pywinpty")

        def fail_winpty(_name: str):
            raise ImportError("No module named 'winpty'")

        # pywinpty missing, node-pty available -> conpty (node-pty)
        b_win_nodepty = node.resolve_exec_backend(
            "auto",
            system="Windows",
            which=lambda c: r"C:\Program Files\nodejs\node.exe" if c == "node" else None,
            import_module=fail_winpty,
            runner=lambda cmd, **_kw: subprocess.CompletedProcess(cmd, 0, b"", b""),
        )
        self.assertIsInstance(b_win_nodepty, node.ConPtyBackend)
        self.assertEqual(b_win_nodepty.provider, "node-pty")

        # pywinpty & node-pty missing, wt.exe working -> wt-tail
        b_win_wt = node.resolve_exec_backend(
            "auto",
            system="Windows",
            which=lambda c: r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps\wt.exe" if c == "wt.exe" else None,
            import_module=fail_winpty,
            runner=lambda cmd, **_kw: subprocess.CompletedProcess(cmd, 0, b"1.20.0\n", b""),
        )
        self.assertIsInstance(b_win_wt, node.WtTailBackend)
        self.assertEqual(b_win_wt.name, "wt-tail")

        # pywinpty missing & wt.exe missing -> silent degradation to pipe
        with redirect_stderr(io.StringIO()) as err:
            b_win_missing_wt = node.resolve_exec_backend(
                "auto", system="Windows", which=lambda _c: None, import_module=fail_winpty, runner=ok_run,
            )
        self.assertIsInstance(b_win_missing_wt, node.PipeBackend)
        self.assertEqual(err.getvalue(), "")

        # wt.exe Store App Execution Alias broken (WinError 1920 / OSError) -> silent degradation to pipe
        def broken_store_alias(_cmd, **_kw):
            raise OSError(1920, "The file cannot be accessed by the system")

        with redirect_stderr(io.StringIO()) as err:
            b_win_broken_alias = node.resolve_exec_backend(
                "auto",
                system="Windows",
                which=lambda c: r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps\wt.exe" if c == "wt.exe" else None,
                import_module=fail_winpty,
                runner=broken_store_alias,
            )
        self.assertIsInstance(b_win_broken_alias, node.PipeBackend)
        self.assertEqual(err.getvalue(), "")

        # Explicit conpty when pywinpty raises ImportError -> safe fallback to pipe without crashing
        b_explicit_conpty = node.resolve_exec_backend(
            "conpty", system="Windows", which=lambda _c: None, import_module=fail_winpty,
        )
        self.assertIsInstance(b_explicit_conpty, node.PipeBackend)

    def test_runs_dir_windows_uses_userprofile_and_linux_keeps_tmp(self) -> None:
        win_dir = node.get_runs_dir(system="Windows", env={"USERPROFILE": r"C:\Users\alice"})
        self.assertEqual(win_dir, r"C:\Users\alice\.agenct\runs")
        self.assertNotIn("/tmp", win_dir)

        linux_dir = node.get_runs_dir(system="Linux", env={})
        self.assertEqual(linux_dir, os.path.join(tempfile.gettempdir(), "agenct-runs"))

    def test_wt_tail_whitelisted_argv_and_runtime_degradation(self) -> None:
        self.assertEqual(
            node.resolve_wt_shell(which=lambda c: r"C:\Program Files\PowerShell\7\pwsh.exe" if c == "pwsh" else None),
            "pwsh",
        )
        self.assertEqual(
            node.resolve_wt_shell(which=lambda c: r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" if c == "powershell.exe" else None),
            "powershell.exe",
        )
        self.assertEqual(node.resolve_wt_shell(which=lambda _c: None), "powershell.exe")

        wt_argv_pwsh = node.build_wt_tail_argv(
            "wt.exe", "tsk_42", r"C:\Users\alice\.agenct\runs\tsk_42.log", shell_bin="pwsh",
        )
        self.assertEqual(
            wt_argv_pwsh,
            [
                "wt.exe", "-w", "0", "new-tab",
                "--title", "agenct:tsk_42",
                "pwsh", "-NoExit", "-Command",
                r"Get-Content -Wait C:\Users\alice\.agenct\runs\tsk_42.log",
            ],
        )
        wt_argv_ps = node.build_wt_tail_argv(
            "wt.exe", "tsk_42", r"C:\Users\alice\.agenct\runs\tsk_42.log", shell_bin="powershell.exe",
        )
        self.assertEqual(wt_argv_ps[6], "powershell.exe")
        with self.assertRaises(ValueError):
            node.build_wt_tail_argv("wt.exe", "tsk_42", "x.log", shell_bin="cmd.exe")

        b_wt_fallback = node.resolve_exec_backend(
            "wt-tail",
            system="Windows",
            which=lambda c: r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps\wt.exe" if c == "wt.exe" else None,
            runner=lambda cmd, **_kw: subprocess.CompletedProcess(cmd, 0, b"1.20.0\n", b""),
        )
        self.assertIsInstance(b_wt_fallback, node.WtTailBackend)
        self.assertEqual(b_wt_fallback.shell_bin, "powershell.exe")

        # Simulated wt-tail execution with mocked wt.exe launch
        with tempfile.TemporaryDirectory() as tmp:
            runs_dir = os.path.join(tmp, "runs")
            real_popen = subprocess.Popen
            wt_launched: list[list[str]] = []

            def selective_popen(cmd, *a, **kw):
                if isinstance(cmd, list) and cmd and cmd[0] == "wt.exe":
                    wt_launched.append(list(cmd))
                    return mock.MagicMock()
                return real_popen(cmd, *a, **kw)

            backend = node.WtTailBackend(wt_bin="wt.exe", runs_dir=runs_dir)
            meta: dict = {}
            with mock.patch.object(node.subprocess, "Popen", side_effect=selective_popen):
                rc, out, err, cancelled = node.run_monitored(
                    [sys.executable, "-c", "import sys; print('wt-ok'); print('wt-err', file=sys.stderr)"],
                    shell=False, cwd=tmp, env=dict(os.environ), timeout=10,
                    cancel_event=threading.Event(), progress_cb=lambda _s, _t: None,
                    stage_label="test", backend=backend, task_id="tsk_wt", meta_out=meta,
                )
            self.assertEqual(rc, 0)
            self.assertFalse(cancelled)
            self.assertEqual(out.decode().strip(), "wt-ok")
            self.assertEqual(err.decode().strip(), "wt-err")
            self.assertEqual(meta.get("backend"), "wt-tail")
            self.assertEqual(len(wt_launched), 1)
            self.assertEqual(wt_launched[0][:6], ["wt.exe", "-w", "0", "new-tab", "--title", "agenct:tsk_wt"])
            self.assertIn("Get-Content -Wait", wt_launched[0][-1])
            self.assertEqual(backend.list(), [])

            # If wt.exe fails at spawn time (e.g. broken Store alias), run_monitored silently degrades to pipe
            def failing_wt_popen(cmd, *a, **kw):
                if isinstance(cmd, list) and cmd and cmd[0] == "wt.exe":
                    raise OSError(1920, "Store alias unavailable")
                return real_popen(cmd, *a, **kw)

            meta_deg: dict = {}
            with mock.patch.object(node.subprocess, "Popen", side_effect=failing_wt_popen):
                rc2, out2, _err2, _c2 = node.run_monitored(
                    [sys.executable, "-c", "print('fallback-pipe')"],
                    shell=False, cwd=tmp, env=dict(os.environ), timeout=10,
                    cancel_event=threading.Event(), progress_cb=lambda _s, _t: None,
                    stage_label="test", backend=backend, task_id="tsk_deg", meta_out=meta_deg,
                )
            self.assertEqual(rc2, 0)
            self.assertEqual(out2.decode().strip(), "fallback-pipe")
            self.assertEqual(meta_deg.get("backend"), "pipe")

    def test_conpty_wrapper_preserves_long_jsonl_and_import_failure_falls_back(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runs_dir = os.path.join(tmp, "runs")

            class FakePtyProcess:
                def __init__(self, proc: subprocess.Popen) -> None:
                    self._proc = proc

                @classmethod
                def spawn(cls, cmd, cwd=None):
                    p = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    return cls(p)

                def read(self):
                    return self._proc.stdout.read(1024) if self._proc.stdout else b""

                def isalive(self):
                    return self._proc.poll() is None

                def terminate(self, force=False):
                    if self._proc.poll() is None:
                        self._proc.kill() if force else self._proc.terminate()

                def close(self):
                    try:
                        self._proc.wait(timeout=2)
                    finally:
                        for st in (self._proc.stdout, self._proc.stderr):
                            if st is not None:
                                st.close()

            fake_winpty = type("FakeWinpty", (), {"PtyProcess": FakePtyProcess})()
            long_text = "X" * 2400
            emit_script = (
                "import json; "
                f"print(json.dumps({{'type':'result','result':'{long_text}'}}), flush=True)"
            )
            backend = node.ConPtyBackend(
                provider="pywinpty",
                runs_dir=runs_dir,
                import_module=lambda name: fake_winpty if name == "winpty" else (_ for _ in ()).throw(ImportError(name)),
            )
            meta: dict = {}
            rc, out, _err, cancelled = node.run_monitored(
                [sys.executable, "-c", emit_script],
                shell=False, cwd=tmp, env=dict(os.environ), timeout=10,
                cancel_event=threading.Event(), progress_cb=lambda _s, _t: None,
                stage_label="test", backend=backend, task_id="tsk_conpty", meta_out=meta,
            )
            self.assertEqual(rc, 0)
            self.assertFalse(cancelled)
            self.assertEqual(meta.get("backend"), "conpty")
            lines = out.decode("utf-8").splitlines()
            self.assertEqual(len(lines), 1)
            self.assertEqual(json.loads(lines[0])["result"], long_text)
            self.assertEqual(backend.list(), [])

            # Import failure during spawn degrades safely to pipe without crashing
            broken_backend = node.ConPtyBackend(
                provider="pywinpty",
                runs_dir=runs_dir,
                import_module=lambda _n: (_ for _ in ()).throw(ImportError("winpty missing")),
            )
            meta_fb: dict = {}
            rc_fb, out_fb, _, _ = node.run_monitored(
                [sys.executable, "-c", "print('safe-fallback')"],
                shell=False, cwd=tmp, env=dict(os.environ), timeout=10,
                cancel_event=threading.Event(), progress_cb=lambda _s, _t: None,
                stage_label="test", backend=broken_backend, task_id="tsk_fb", meta_out=meta_fb,
            )
            self.assertEqual(rc_fb, 0)
            self.assertEqual(out_fb.decode().strip(), "safe-fallback")
            self.assertEqual(meta_fb.get("backend"), "pipe")

    def test_tmux_backend_real_isolated_socket_and_interface(self) -> None:
        if node.is_windows() or not node.shutil.which("tmux"):
            self.skipTest("tmux not available on this host")
        with tempfile.TemporaryDirectory() as tmp:
            os.chmod(tmp, 0o700)
            sock = os.path.join(tmp, "tmux.sock")
            runs_dir = os.path.join(tmp, "runs")
            if not node.probe_tmux(socket_path=sock):
                self.skipTest("tmux socket unavailable in this environment")
            backend = node.TmuxBackend(runs_dir=runs_dir, socket_path=sock)
            try:
                long_payload = "Y" * 2200
                script = (
                    "import json, sys, time; "
                    f"print(json.dumps({{'type':'result','result':'{long_payload}'}}), flush=True); "
                    "print('stderr-line', file=sys.stderr, flush=True); "
                    "time.sleep(0.2)"
                )
                meta: dict = {}
                seen_sessions: list[list[dict[str, str]]] = []

                def on_prog(_stage, _tail):
                    if not seen_sessions:
                        seen_sessions.append(backend.list())

                rc, out, err, cancelled = node.run_monitored(
                    [sys.executable, "-c", script],
                    shell=False, cwd=tmp, env=dict(os.environ), timeout=10,
                    cancel_event=threading.Event(), progress_cb=on_prog,
                    stage_label="tmux-test", backend=backend, task_id="tsk_tmux", meta_out=meta,
                )
                self.assertEqual(rc, 0)
                self.assertFalse(cancelled)
                self.assertEqual(meta.get("backend"), "tmux")
                self.assertTrue(str(meta.get("tmux_session", "")).startswith("agenct-tsk_tmux-"))
                self.assertEqual(meta.get("attach_cmd")[-2:], ["-t", meta["tmux_session"]])
                self.assertEqual(json.loads(out.decode("utf-8").strip())["result"], long_payload)
                self.assertEqual(err.decode("utf-8").strip(), "stderr-line")
                self.assertEqual(backend.list(), [])
            finally:
                subprocess.run(["tmux", "-S", sock, "kill-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def test_run_monitored_depends_only_on_backend_interface(self) -> None:
        events: list[str] = []

        class StubLog(node.BackendLogStream):
            def __init__(self) -> None:
                self._step = 0

            def read_chunks(self) -> tuple[bytes, bytes]:
                if self._step == 0:
                    self._step = 1
                    return b"step-1\n", b""
                return b"", b""

            def is_done(self) -> bool:
                return self._step >= 1

            def returncode(self) -> int | None:
                return 0 if self._step >= 1 else None

        class StubBackend(node.ExecBackend):
            name = "stub"

            def spawn(self, argv, *, shell, cwd, env, task_id=""):
                events.append("spawn")
                return node.ExecHandle(backend=self.name, session_id="stub-1", argv=argv)

            def log(self, handle):
                events.append("log")
                return StubLog()

            def attach(self, handle):
                events.append("attach")
                return ["stub-attach", handle.session_id]

            def cleanup(self, handle, *, terminate=False, force=False):
                events.append(f"cleanup:{terminate}:{force}")

            def list(self):
                return [{"backend": self.name, "session_id": "stub-1"}]

        meta: dict = {}
        progress: list[tuple[str, str]] = []
        rc, out, err, cancelled = node.run_monitored(
            ["noop"], shell=False, cwd=".", env={}, timeout=5,
            cancel_event=threading.Event(),
            progress_cb=lambda st, tl: progress.append((st, tl)),
            stage_label="Stub", backend=StubBackend(), task_id="t1", meta_out=meta,
        )
        self.assertEqual((rc, out, err, cancelled), (0, b"step-1\n", b"", False))
        self.assertEqual(meta["backend"], "stub")
        self.assertEqual(meta["attach_cmd"], ["stub-attach", "stub-1"])
        self.assertEqual(events, ["spawn", "attach", "log", "cleanup:False:False"])
        self.assertEqual(progress, [("Stub", "step-1")])

    def test_default_auto_behavior_and_backend_reported_in_task_receipt(self) -> None:
        for resolved_obj, expected_backend in (
            (node.TmuxBackend(tmux_bin="/usr/bin/tmux"), "tmux"),
            (node.PipeBackend(), "pipe"),
        ):
            with self.subTest(expected_backend=expected_backend), tempfile.TemporaryDirectory() as workdir:
                submitted_payloads: list[dict] = []

                def fake_http(url, _token, *, method, **kwargs):
                    if url.endswith("/work"):
                        return {"job": {"task_id": "tsk_be", "task_revision": 1, "lease_token": "l", "agent": ""}}
                    if url.endswith("/submit"):
                        self.assertEqual(method, "POST")
                        submitted_payloads.append(kwargs["body"])
                        return {}
                    return {}

                # Default CLI args (no --exec-backend passed -> auto)
                args = node.parse_args([
                    "--hub", "https://agenct.example.com", "--token", "tok", "--once",
                    "--cmd", "python3 -c \"print('ok')\"",
                    "--workdir", workdir, "--state-dir", workdir,
                ])
                self.assertEqual(args.exec_backend, "auto")
                with (
                    mock.patch.object(node, "resolve_exec_backend", return_value=resolved_obj),
                    mock.patch.object(node, "http_json", side_effect=fake_http),
                    redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(node.run_node_loop(args), 0)
                self.assertEqual(len(submitted_payloads), 1)
                self.assertEqual(submitted_payloads[0].get("backend"), expected_backend)
                self.assertEqual(submitted_payloads[0].get("status"), "completed")

    def test_resolve_job_sandbox_only_elevates_manual_when_opted_in(self) -> None:
        self.assertEqual(
            node.resolve_job_sandbox("workspace-write", {"sandbox": "elevated", "authorization": "manual"}, allow_elevated=False),
            "workspace-write",
        )
        self.assertEqual(
            node.resolve_job_sandbox("workspace-write", {"sandbox": "elevated", "authorization": "cron"}, allow_elevated=True),
            "workspace-write",
        )
        self.assertEqual(
            node.resolve_job_sandbox("workspace-write", {"sandbox": "elevated", "authorization": "delegation"}, allow_elevated=True),
            "workspace-write",
        )
        self.assertEqual(
            node.resolve_job_sandbox("workspace-write", {"sandbox": "elevated", "authorization": "manual"}, allow_elevated=True),
            "unsafe-full",
        )
        self.assertEqual(
            node.resolve_job_sandbox("workspace-write", {"sandbox": "readonly", "authorization": "manual"}, allow_elevated=True),
            "readonly",
        )

    def test_detect_sandbox_block_extracts_reasons_and_populates_meta_out(self) -> None:
        oc_err = "! permission requested: external_directory (/proc/*); auto-rejecting\n"
        self.assertIn(
            "external_directory (/proc/*)",
            node.detect_sandbox_block("opencode", '{"type":"step_start"}\n', oc_err),
        )
        self.assertIn(
            "Action denied in headless mode: Bash",
            node.detect_sandbox_block("claude", "", "", "Partial\nAction denied in headless mode: Bash"),
        )
        self.assertEqual(node.detect_sandbox_block("codex", "All good", "", "Done"), "")

        with tempfile.TemporaryDirectory() as workdir:
            meta: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/opencode"),
                mock.patch.object(
                    node,
                    "run_monitored",
                    return_value=(1, b"", oc_err.encode("utf-8"), False),
                ),
            ):
                st, _, _ = node.execute_job(
                    "opencode",
                    {"task_id": "tsk_blk", "title": "Check", "instruction": "Inspect /proc"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta,
                )
            self.assertEqual(st, "failed")
            self.assertIn("external_directory (/proc/*)", meta.get("blocked_reason", ""))

    def test_exit0_prose_mentioning_sandbox_or_ssh_errors_stays_completed(self) -> None:
        raw_prose_with_err = (
            '{"event":"step_update","step_update":{"step_type":"tool","tool_output":"OUT_ERR:No such file or directory"}}\n'
            '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"单测说明：预期 `Read-only file system`，实际 `OUT_ERR:No such file or directory`；远端推送因沙箱隔离 `~/.ssh`（Permission denied (publickey)）按要求跳过。"}}\n'
        ).encode("utf-8")
        with tempfile.TemporaryDirectory() as workdir:
            meta: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", return_value=(0, raw_prose_with_err, b"", False)),
            ):
                st, _, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_ok", "title": "Verify", "instruction": "run tests", "sandbox": "workspace-write"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    allow_elevated=True,
                    sandbox_backend="cli-native",
                    meta_out=meta,
                )
            self.assertEqual(st, "completed")
            self.assertEqual(meta.get("blocked_reason", ""), "")

            # Structured CLI denial events in stream still deterministically fail with clean blocked_reason.
            raw_structured_denial = (
                '{"event":"result","result":{"status":"SUCCESS","response":"无法执行","denied_actions":[{"tool":"bash","reason":"`Read-only file system`）。"}]}}\n'
            ).encode("utf-8")
            meta_denied: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", return_value=(0, raw_structured_denial, b"", False)),
            ):
                st_d, _, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_den", "title": "Denied", "instruction": "write /etc"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    sandbox_backend="cli-native",
                    meta_out=meta_denied,
                )
            self.assertEqual(st_d, "failed")
            self.assertNotIn("`", meta_denied.get("blocked_reason", ""))
            self.assertIn("Action denied", meta_denied.get("blocked_reason", ""))

    def test_build_env_header_includes_sandbox_and_elevated_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "repo-a", ".git"))
            hdr = node.build_env_header(
                "pc", "codex", tmp, ["codex", "agy"],
                sandbox="workspace-write", isolation="cli-native", allow_elevated=True, codex_tmux=True,
            )
            self.assertIn("sandbox:workspace-write", hdr)
            self.assertIn("isolation:cli-native", hdr)
            self.assertIn("elevated:1", hdr)
            self.assertIn("codex_net:1", hdr)
            self.assertLess(hdr.index("sandbox:"), hdr.index("repos:"))

            hdr_bwrap = node.build_env_header(
                "pc", "codex", tmp, ["codex", "agy"],
                sandbox="workspace-write", isolation="bwrap", allow_elevated=True, codex_tmux=True,
            )
            self.assertIn("isolation:bwrap", hdr_bwrap)
            self.assertNotIn("codex_net:1", hdr_bwrap)

            hdr_direct = node.build_env_header(
                "pc", "opencode", tmp, ["opencode"],
                sandbox="unsafe-full", isolation="bwrap",
            )
            self.assertIn("sandbox:unsafe-full", hdr_direct)
            self.assertIn("isolation:direct", hdr_direct)

    def test_resolve_sandbox_backend_auto_and_explicit_fallback(self) -> None:
        ok_proc = subprocess.CompletedProcess([], 0)
        fail_proc = subprocess.CompletedProcess([], 1)

        sb_linux = node.resolve_sandbox_backend(
            "auto",
            system="Linux",
            which=lambda c: "/usr/bin/bwrap" if c == "bwrap" else None,
            runner=lambda *_a, **_k: ok_proc,
        )
        self.assertEqual(sb_linux.name, "bwrap")
        self.assertTrue(sb_linux.os_isolated)

        sb_linux_fail = node.resolve_sandbox_backend(
            "auto",
            system="Linux",
            which=lambda c: "/usr/bin/bwrap" if c == "bwrap" else None,
            runner=lambda *_a, **_k: fail_proc,
        )
        self.assertEqual(sb_linux_fail.name, "cli-native")
        self.assertFalse(sb_linux_fail.os_isolated)

        sb_darwin = node.resolve_sandbox_backend(
            "auto",
            system="Darwin",
            which=lambda c: "/usr/bin/sandbox-exec" if c == "sandbox-exec" else None,
            runner=lambda *_a, **_k: ok_proc,
        )
        self.assertEqual(sb_darwin.name, "seatbelt")
        self.assertTrue(sb_darwin.os_isolated)

        sb_win = node.resolve_sandbox_backend("auto", system="Windows", which=lambda _c: "/bin/bwrap")
        self.assertEqual(sb_win.name, "cli-native")

        with redirect_stderr(io.StringIO()) as err_buf:
            sb_explicit_fail = node.resolve_sandbox_backend(
                "bwrap",
                system="Linux",
                which=lambda _c: None,
            )
        self.assertEqual(sb_explicit_fail.name, "cli-native")
        self.assertIn("falling back", err_buf.getvalue())

        args_default = node.parse_args(["--self-check"])
        self.assertEqual(args_default.sandbox_backend, "auto")
        with mock.patch.dict(os.environ, {node.SANDBOX_BACKEND_ENV: "cli-native"}):
            self.assertEqual(node.parse_args(["--self-check"]).sandbox_backend, "cli-native")
            self.assertEqual(
                node.parse_args(["--self-check", "--sandbox-backend", "bwrap"]).sandbox_backend,
                "bwrap",
            )

    def test_bubblewrap_sandbox_mounts_order_secret_masking_and_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as base:
            workdir = os.path.join(base, "work")
            secret_dir = os.path.join(base, ".ssh")
            secret_file = os.path.join(base, ".netrc")
            broken_link = os.path.join(base, ".aws")
            ev_dir = os.path.join(base, "ev")
            in_dir = os.path.join(base, "in")
            out_file = os.path.join(base, "out.txt")
            state_dir = os.path.join(base, ".opencode-state")
            for d in (workdir, secret_dir, ev_dir, in_dir, state_dir):
                os.makedirs(d, exist_ok=True)
            for f in (secret_file, out_file):
                with open(f, "w", encoding="utf-8") as fh:
                    fh.write("x")
            os.symlink(os.path.join(base, "does-not-exist"), broken_link)

            bw = node.BubblewrapSandbox(bwrap_bin="/usr/bin/bwrap")
            policy_ro = node.SandboxPolicy(
                mode="readonly",
                workdir=workdir,
                evidence_dir=ev_dir,
                in_dir=in_dir,
                out_file=out_file,
                state_paths=(state_dir, os.path.join(base, "missing-state")),
                masked_paths=(secret_dir, secret_file, broken_link, workdir),
            )
            argv_ro, shell_ro, cwd_ro, _ = bw.wrap(["/bin/opencode", "run"], shell=False, cwd=workdir, env={"A": "1"}, policy=policy_ro)
            self.assertFalse(shell_ro)
            self.assertEqual(cwd_ro, workdir)
            joined = " ".join(argv_ro)
            self.assertIn(f"--tmpfs {os.path.realpath(secret_dir)}", joined)
            self.assertIn(f"--ro-bind /dev/null {os.path.realpath(secret_file)}", joined)
            self.assertNotIn(os.path.realpath(broken_link), joined)
            self.assertNotIn(f"--tmpfs {os.path.realpath(workdir)}", joined)
            self.assertIn(f"--ro-bind {os.path.realpath(workdir)} {os.path.realpath(workdir)}", joined)
            self.assertLess(argv_ro.index("/tmp"), argv_ro.index(os.path.realpath(ev_dir)))
            self.assertIn(f"--ro-bind {os.path.realpath(in_dir)} {os.path.realpath(in_dir)}", joined)
            self.assertIn(f"--bind {os.path.realpath(out_file)} {os.path.realpath(out_file)}", joined)
            self.assertIn(f"--bind {os.path.realpath(state_dir)} {os.path.realpath(state_dir)}", joined)
            self.assertEqual(argv_ro[-4:], ["--", "/bin/opencode", "run"] if False else ["--chdir", workdir, "--", "/bin/opencode", "run"][-4:])

            policy_wr = node.SandboxPolicy(
                mode="workspace-write",
                workdir=workdir,
                evidence_dir=ev_dir,
                masked_paths=(secret_dir,),
            )
            argv_custom, shell_custom, _, _ = bw.wrap("echo hi", shell=True, cwd=workdir, env={}, policy=policy_wr)
            self.assertFalse(shell_custom)
            self.assertIn(f"--bind {os.path.realpath(workdir)} {os.path.realpath(workdir)}", " ".join(argv_custom))
            self.assertEqual(argv_custom[-3:], ["/bin/sh", "-c", "echo hi"])

            policy_full = node.SandboxPolicy(mode="unsafe-full", workdir=workdir)
            raw_argv, raw_shell, _, _ = bw.wrap(["/bin/true"], shell=False, cwd=workdir, env={}, policy=policy_full)
            self.assertEqual(raw_argv, ["/bin/true"])
            self.assertFalse(raw_shell)

    def test_seatbelt_sandbox_generates_sbpl_profile(self) -> None:
        with tempfile.TemporaryDirectory() as base:
            workdir = os.path.join(base, "work")
            ev_dir = os.path.join(base, "ev")
            secret_dir = os.path.join(base, ".ssh")
            state_file = os.path.join(base, ".claude.json")
            for d in (workdir, ev_dir, secret_dir):
                os.makedirs(d, exist_ok=True)
            with open(state_file, "w", encoding="utf-8") as fh:
                fh.write("{}")

            sb = node.SeatbeltSandbox(sandbox_exec_bin="/usr/bin/sandbox-exec")
            ro_policy = node.SandboxPolicy(
                mode="readonly",
                workdir=workdir,
                evidence_dir=ev_dir,
                state_paths=(state_file,),
                masked_paths=(secret_dir,),
            )
            ro_profile = sb.build_profile(ro_policy)
            self.assertIn("(deny file-write*)", ro_profile)
            self.assertNotIn(f'(allow file-write* (subpath "{workdir}"))', ro_profile)
            self.assertIn(f'(allow file-write* (literal "{os.path.realpath(state_file)}"))', ro_profile)
            self.assertIn(f'(deny file-read* file-write* (subpath "{os.path.realpath(secret_dir)}"))', ro_profile)

            wr_policy = node.SandboxPolicy(
                mode="workspace-write",
                workdir=workdir,
                evidence_dir=ev_dir,
                masked_paths=(secret_dir,),
            )
            wr_profile = sb.build_profile(wr_policy)
            self.assertIn(f'(allow file-write* (subpath "{os.path.realpath(workdir)}"))', wr_profile)
            cmd, is_shell, _, _ = sb.wrap("ls -la", shell=True, cwd=workdir, env={}, policy=wr_policy)
            self.assertFalse(is_shell)
            self.assertEqual(cmd[:2], ["/usr/bin/sandbox-exec", "-p"])
            self.assertEqual(cmd[-3:], ["/bin/sh", "-c", "ls -la"])

    def test_real_bwrap_enforces_readonly_workspace_write_and_secret_masking(self) -> None:
        if not node.probe_bwrap():
            self.skipTest("bubblewrap unavailable in this environment")
        bw = node.BubblewrapSandbox()
        # Prefer a writable directory outside /tmp (configurable TMPDIR, then repo dir,
        # then ~) so bwrap's `--tmpfs /tmp` does not hide outside_dir/secret_dir when
        # running inside a nested workspace-write sandbox where ~ is read-only.
        tmp_real = os.path.realpath("/tmp")

        def _usable_non_tmp(path: str | None) -> bool:
            if not path or not os.path.isdir(path) or not os.access(path, os.W_OK):
                return False
            real = os.path.realpath(path)
            return real != tmp_real and not real.startswith(tmp_real + os.sep)

        candidates = (
            os.environ.get("TMPDIR"),
            str(NODE_PATH.parent.parent),
            os.path.expanduser("~"),
        )
        non_tmp_parent = next((p for p in candidates if _usable_non_tmp(p)), None)
        test_parent = non_tmp_parent or tempfile.gettempdir()
        with tempfile.TemporaryDirectory(prefix=".agenct-bwrap-", dir=test_parent) as base_dir:
            workdir = os.path.join(base_dir, "work")
            outside_dir = os.path.join(base_dir, "outside")
            secret_dir = os.path.join(base_dir, "secret")
            ev_dir = os.path.join(base_dir, "ev")
            for d in (workdir, outside_dir, secret_dir, ev_dir):
                os.makedirs(d, exist_ok=True)
            with open(os.path.join(workdir, "hello.txt"), "w", encoding="utf-8") as fh:
                fh.write("hello-bwrap")
            with open(os.path.join(secret_dir, "id_ed25519"), "w", encoding="utf-8") as fh:
                fh.write("SECRET_KEY")

            ro_policy = node.SandboxPolicy(
                mode="readonly",
                workdir=workdir,
                evidence_dir=ev_dir,
                masked_paths=(secret_dir,),
            )
            probe_py = (
                "import os, pathlib, sys\n"
                "assert pathlib.Path(sys.argv[1], 'hello.txt').read_text() == 'hello-bwrap'\n"
                "pathlib.Path(sys.argv[2], 'ev.txt').write_text('from-ro')\n"
                "assert not os.path.exists(os.path.join(sys.argv[3], 'id_ed25519'))\n"
                "try:\n"
                "  open(os.path.join(sys.argv[1], 'write_fail'), 'w')\n"
                "  raise AssertionError('readonly write unexpectedly succeeded')\n"
                "except OSError as e:\n"
                "  print(f'RO_ERR:{e.strerror}')\n"
            )
            cmd_ro, _, cwd_ro, env_ro = bw.wrap(
                [sys.executable, "-c", probe_py, workdir, ev_dir, secret_dir],
                shell=False, cwd=workdir, env=dict(os.environ), policy=ro_policy,
            )
            res_ro = subprocess.run(cmd_ro, cwd=cwd_ro, env=env_ro, capture_output=True, text=True, timeout=15)
            self.assertEqual(res_ro.returncode, 0, msg=res_ro.stderr)
            self.assertIn("RO_ERR:Read-only file system", res_ro.stdout)
            with open(os.path.join(ev_dir, "ev.txt"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "from-ro")

            wr_policy = node.SandboxPolicy(
                mode="workspace-write",
                workdir=workdir,
                evidence_dir=ev_dir,
                masked_paths=(secret_dir,),
            )
            probe_wr_py = (
                "import os, pathlib, sys\n"
                "pathlib.Path(sys.argv[1], 'ok.txt').write_text('wr-ok')\n"
                "assert not os.path.exists(os.path.join(sys.argv[3], 'id_ed25519'))\n"
                "try:\n"
                "  open(os.path.join(sys.argv[2], 'escape_fail'), 'w')\n"
                "  raise AssertionError('outside write unexpectedly succeeded')\n"
                "except OSError as e:\n"
                "  print(f'OUT_ERR:{e.strerror}')\n"
            )
            cmd_wr, _, cwd_wr, env_wr = bw.wrap(
                [sys.executable, "-c", probe_wr_py, workdir, outside_dir, secret_dir],
                shell=False, cwd=workdir, env=dict(os.environ), policy=wr_policy,
            )
            res_wr = subprocess.run(cmd_wr, cwd=cwd_wr, env=env_wr, capture_output=True, text=True, timeout=15)
            self.assertEqual(res_wr.returncode, 0, msg=res_wr.stderr)
            if non_tmp_parent is not None:
                self.assertIn("OUT_ERR:Read-only file system", res_wr.stdout)
            else:
                self.assertRegex(
                    res_wr.stdout,
                    r"OUT_ERR:(?:Read-only file system|No such file or directory)",
                )
            with open(os.path.join(workdir, "ok.txt"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "wr-ok")
            self.assertFalse(os.path.exists(os.path.join(outside_dir, "escape_fail")))

    def test_unsafe_full_node_still_uses_os_sandbox_when_job_tightens_readonly(self) -> None:
        if not node.probe_bwrap():
            self.skipTest("bubblewrap unavailable in this environment")
        captured: list[tuple[list[str], str]] = []

        def fake_run(argv, **kwargs):
            captured.append((list(argv), kwargs["cwd"]))
            return (0, b'{"type":"text","part":{"text":"OK"}}\n', b"", False)

        with tempfile.TemporaryDirectory() as workdir:
            with (
                mock.patch.object(node.shutil, "which", side_effect=lambda c: "/usr/bin/bwrap" if c == "bwrap" else "/bin/opencode"),
                mock.patch.object(node, "run_monitored", side_effect=fake_run),
            ):
                os_sb = node.resolve_sandbox_backend("auto")
                self.assertTrue(os_sb.os_isolated)
                meta_full: dict = {}
                st1, _, _ = node.execute_job(
                    "opencode",
                    {"task_id": "t_full", "title": "Full", "instruction": "Run"},
                    workdir,
                    "unsafe-full",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_full,
                    sandbox_backend=os_sb,
                )
                self.assertEqual(st1, "completed")
                self.assertEqual(meta_full.get("isolation"), "direct")
                self.assertNotIn("/usr/bin/bwrap", captured[0][0][0])

                meta_ro: dict = {}
                st2, _, _ = node.execute_job(
                    "opencode",
                    {"task_id": "t_ro", "title": "RO", "instruction": "Check", "sandbox": "readonly"},
                    workdir,
                    "unsafe-full",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_ro,
                    sandbox_backend=os_sb,
                )
                self.assertEqual(st2, "completed")
                self.assertEqual(meta_ro.get("isolation"), "bwrap")
                self.assertEqual(captured[1][0][0], "/usr/bin/bwrap")

    def test_opencode_rejects_model_without_provider_prefix_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as workdir:
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/opencode"),
                mock.patch.object(node, "run_monitored") as run_mock,
            ):
                status, content, _ = node.execute_job(
                    "opencode",
                    {
                        "task_id": "t_bad_mod",
                        "title": "Check",
                        "instruction": "Run",
                        "model": "gemini-4-neon-high",
                    },
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                )
        self.assertEqual(status, "failed")
        self.assertIn("provider/model", content)
        run_mock.assert_not_called()

    def test_security_env_scrubbing_evidence_symlink_and_no_redirect(self) -> None:
        from http.server import BaseHTTPRequestHandler, HTTPServer
        import urllib.error

        # 1. Sensitive Hub/Node tokens, master keys, and sandboxed host credentials are scrubbed.
        masked = node.default_masked_paths("/home/tester")
        self.assertIn(os.path.join("/home/tester", ".config", "gh"), masked)
        self.assertIn(os.path.join("/home/tester", ".config", "glab-cli"), masked)
        self.assertIn(os.path.join("/home/tester", ".config", "git", "credentials"), masked)
        self.assertIn(os.path.join("/home/tester", ".docker"), masked)

        sample_env = {
            "AGENCT_NODE_TOKEN": "agn_secret_node_token_1234",
            "AGENCT_MASTER_KEY": "secret_master_key_0123456789abcdef",
            "AGENCT_GITLAB_CLIENT_SECRET": "secret_gl_client",
            "GH_TOKEN": "gho_secret_token",
            "GITHUB_TOKEN": "ghp_secret_token",
            "SSH_AUTH_SOCK": "/tmp/ssh-agent.sock",
        }
        sb_env = node._build_child_base_env(sample_env, sandbox="workspace-write")
        self.assertNotIn("GH_TOKEN", sb_env)
        self.assertNotIn("GITHUB_TOKEN", sb_env)
        self.assertNotIn("SSH_AUTH_SOCK", sb_env)
        elev_env = node._build_child_base_env(sample_env, sandbox="unsafe-full")
        self.assertEqual(elev_env.get("GH_TOKEN"), "gho_secret_token")
        self.assertEqual(elev_env.get("SSH_AUTH_SOCK"), "/tmp/ssh-agent.sock")
        self.assertNotIn("AGENCT_NODE_TOKEN", elev_env)

        with tempfile.TemporaryDirectory() as workdir, mock.patch.dict(
            os.environ,
            sample_env,
        ):
            status, out, _ = node.execute_job(
                'custom:python3 -c "import os; print(sorted(k for k in os.environ if k.startswith((\'AGENCT_\', \'GH_\', \'GITHUB_\', \'SSH_\'))))"',
                {"task_id": "t_env", "title": "Env", "instruction": "Check"},
                workdir,
                "workspace-write",
                15,
                threading.Event(),
                lambda _s, _t: None,
            )
            self.assertEqual(status, "completed")
            self.assertNotIn("AGENCT_NODE_TOKEN", out)
            self.assertNotIn("AGENCT_MASTER_KEY", out)
            self.assertNotIn("AGENCT_GITLAB_CLIENT_SECRET", out)
            self.assertNotIn("GH_TOKEN", out)
            self.assertNotIn("GITHUB_TOKEN", out)
            self.assertNotIn("SSH_AUTH_SOCK", out)
            self.assertIn("AGENCT_WORKDIR", out)

        # 2. collect_evidence skips symlinks pointing outside evidence_dir.
        with tempfile.TemporaryDirectory() as outer, tempfile.TemporaryDirectory() as ev_dir:
            secret_path = os.path.join(outer, "secret.txt")
            with open(secret_path, "w", encoding="utf-8") as fh:
                fh.write("TOP_SECRET")
            ok_path = os.path.join(ev_dir, "ok.txt")
            with open(ok_path, "w", encoding="utf-8") as fh:
                fh.write("SAFE_DATA")
            os.symlink(secret_path, os.path.join(ev_dir, "leak.txt"))
            items = node.collect_evidence(ev_dir)
            self.assertEqual([i["name"] for i in items], ["ok.txt"])
            self.assertEqual(base64.b64decode(items[0]["data_base64"]), b"SAFE_DATA")

        # 3. http_json bypasses proxy for private/NO_PROXY globs & CIDRs, and refuses 3xx redirects.
        self.assertTrue(node._should_bypass_proxy("http://10.0.0.11:5176/node/v1/work", {}))
        self.assertTrue(node._should_bypass_proxy("http://192.168.1.50:8080/health", {}))
        self.assertTrue(
            node._should_bypass_proxy(
                "https://hub.internal:8443/work",
                {"NO_PROXY": "192.168.*,10.*,*.internal"},
            )
        )
        self.assertFalse(
            node._should_bypass_proxy(
                "https://hub.example.com/work",
                {"NO_PROXY": "192.168.*,10.*,127.*,localhost"},
            )
        )

        class RedirectOrOkHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path.startswith("/ok"):
                    body = b'{"status":"ok"}'
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_response(302)
                self.send_header("Location", "http://127.0.0.1:9/steal")
                self.end_headers()

            def log_message(self, *_args):
                pass

        srv = HTTPServer(("127.0.0.1", 0), RedirectOrOkHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            with mock.patch.dict(
                os.environ,
                {
                    "HTTP_PROXY": "http://127.0.0.1:9",
                    "HTTPS_PROXY": "http://127.0.0.1:9",
                    "NO_PROXY": "192.168.*,10.*,127.*,localhost",
                },
            ):
                ok_data = node.http_json(f"http://127.0.0.1:{srv.server_port}/ok", "agn_tok")
                self.assertEqual(ok_data, {"status": "ok"})
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                node.http_json(f"http://127.0.0.1:{srv.server_port}/node/v1/work", "agn_tok")
            self.assertEqual(ctx.exception.code, 302)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_stuck_loop_detector_repeated_calls_errors_and_no_progress(self) -> None:
        # 1. Repeated identical tool calls across agy / claude / codex / opencode
        agy_ev = json.dumps({
            "event": "step_update",
            "step_update": {
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_command",
                "tool_info": {"parameters": {"CommandLine": "cargo test --broken"}},
            },
        })
        cl_ev = json.dumps({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "name": "Bash", "input": {"command": "pytest -q"}}]},
        })
        cx_ev = json.dumps({
            "type": "item.started",
            "item": {"type": "command_execution", "command": "git status"},
        })
        oc_ev = json.dumps({
            "type": "tool_use",
            "part": {"tool": "bash", "state": {"input": {"command": "ls -la"}}},
        })
        for label, line in (("agy", agy_ev), ("claude", cl_ev), ("codex", cx_ev), ("opencode", oc_ev)):
            with self.subTest(agent=label):
                det = node.StuckLoopDetector(agent=label)
                hit = None
                for idx in range(5):
                    hit = det.feed_line(line, now=10.0 + idx)
                    if idx < 4:
                        self.assertIsNone(hit)
                self.assertIsNotNone(hit)
                assert hit is not None
                self.assertEqual(hit["kind"], "repeated_action")
                self.assertEqual(hit["count"], 5)

        # 2. Repeated identical plain/structured error lines trigger repeated_error
        err_det = node.StuckLoopDetector(agent="custom")
        err_hit = None
        for idx in range(5):
            err_hit = err_det.feed_line("Error: connection refused to 127.0.0.1:9999", is_stderr=True, now=1.0 + idx)
            if idx < 4:
                self.assertIsNone(err_hit)
        self.assertIsNotNone(err_hit)
        assert err_hit is not None
        self.assertEqual(err_hit["kind"], "repeated_error")

        # 3. 5 consecutive Action-Error pairs across distinct commands trigger consecutive_action_error
        ae_det = node.StuckLoopDetector(agent="claude")
        ae_hit = None
        for idx in range(5):
            self.assertIsNone(ae_det.feed_line(json.dumps({
                "type": "assistant",
                "message": {"content": [{"type": "tool_use", "id": f"tu_{idx}", "name": "Bash", "input": {"command": f"cmd_{idx}"}}]},
            }), now=20.0 + idx))
            ae_hit = ae_det.feed_line(json.dumps({
                "type": "user",
                "message": {"content": [{"type": "tool_result", "tool_use_id": f"tu_{idx}", "is_error": True, "content": f"err_{idx}"}]},
            }), now=20.5 + idx)
            if idx < 4:
                self.assertIsNone(ae_hit)
        self.assertIsNotNone(ae_hit)
        assert ae_hit is not None
        self.assertEqual(ae_hit["kind"], "consecutive_action_error")
        self.assertEqual(ae_hit["count"], 5)

        # 4. Cycling over already-seen targets without progress triggers no_progress after threshold + duration
        np_det = node.StuckLoopDetector(
            agent="agy",
            repeat_threshold=10,
            no_progress_secs=5.0,
            no_progress_min_steps=8,
            started_at=100.0,
        )
        # First pass visits 3 distinct files (all novel -> resets steps_since_progress)
        for idx, name in enumerate(("a.py", "b.py", "c.py")):
            self.assertIsNone(np_det.feed_line(json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": idx,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "read_file",
                    "tool_info": {"parameters": {"Path": f"/w/{name}"}},
                },
            }), now=101.0 + idx))
        # Cycling the same 3 files without novel progress eventually hits no_progress once >= 5s elapsed
        np_hit = None
        for step in range(12):
            target = ("a.py", "b.py", "c.py")[step % 3]
            np_hit = np_det.feed_line(json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": 10 + step,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "read_file",
                    "tool_info": {"parameters": {"Path": f"/w/{target}"}},
                },
            }), now=104.0 + step)
            if np_hit is not None:
                break
        self.assertIsNotNone(np_hit)
        assert np_hit is not None
        self.assertEqual(np_hit["kind"], "no_progress")

    def test_execute_job_stuck_loop_injects_strong_prompt_once_then_recovers_or_fails(self) -> None:
        fake_agy_script = """#!/usr/bin/env python3
import json, os, sys, time

argv = sys.argv[1:]
mode = os.environ.get("FAKE_AGY_MODE", "recover")
prompt = argv[argv.index("-p") + 1] if "-p" in argv else ""
resumed = "--conversation" in argv
sid = "agy-ses-stuck-1001"

print(json.dumps({"event": "init", "conversation_id": sid}), flush=True)
if not resumed:
    for i in range(1, 6):
        print(json.dumps({
            "event": "step_update",
            "step_update": {
                "conversation_id": sid,
                "step_index": i,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "run_command",
                "tool_info": {"parameters": {"CommandLine": "cargo test --loop"}},
            },
        }), flush=True)
    time.sleep(10)
    sys.exit(0)

if "[SYSTEM STUCK-LOOP INTERVENTION]" not in prompt:
    print(json.dumps({"event": "error", "error": "missing intervention prompt"}), flush=True)
    sys.exit(1)

if mode == "recover":
    print(json.dumps({
        "event": "result",
        "result": {"conversation_id": sid, "status": "SUCCESS", "response": "Recovered with different approach."},
    }), flush=True)
    sys.exit(0)

for i in range(10, 15):
    print(json.dumps({
        "event": "step_update",
        "step_update": {
            "conversation_id": sid,
            "step_index": i,
            "state": "ERROR",
            "step_type": "tool",
            "tool_name": "run_command",
            "tool_info": {"parameters": {"CommandLine": f"broken_{i}"}, "error": f"cmd_{i} failed"},
        },
    }), flush=True)
time.sleep(10)
"""
        with tempfile.TemporaryDirectory() as workdir:
            fake_bin = os.path.join(workdir, "fake-agy")
            with open(fake_bin, "w", encoding="utf-8") as fh:
                fh.write(fake_agy_script)
            os.chmod(fake_bin, 0o755)

            stages: list[str] = []
            meta_ok: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value=fake_bin),
                mock.patch.dict(os.environ, {"FAKE_AGY_MODE": "recover"}),
            ):
                t0 = node.time.monotonic()
                st_ok, out_ok, _ = node.execute_job(
                    "agy",
                    {"task_id": "t_stuck_ok", "title": "Loop Recover", "instruction": "Fix build"},
                    workdir,
                    "workspace-write",
                    15,
                    threading.Event(),
                    lambda st, _tail: stages.append(st),
                    meta_out=meta_ok,
                    idle_timeout=10,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                )
                dt_ok = node.time.monotonic() - t0
            self.assertLess(dt_ok, 5.0)
            self.assertEqual(st_ok, "completed")
            self.assertEqual(out_ok, "Recovered with different approach.")
            self.assertTrue(meta_ok.get("stuck_loop_recovered"))
            self.assertEqual(meta_ok.get("agent_session_id"), "agy-ses-stuck-1001")
            self.assertTrue(any("已注入强提示重试" in s for s in stages))

            meta_fail: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value=fake_bin),
                mock.patch.dict(os.environ, {"FAKE_AGY_MODE": "fail"}),
            ):
                t1 = node.time.monotonic()
                st_fail, out_fail, _ = node.execute_job(
                    "agy",
                    {"task_id": "t_stuck_fail", "title": "Loop Fail", "instruction": "Fix build"},
                    workdir,
                    "workspace-write",
                    15,
                    threading.Event(),
                    lambda _st, _tail: None,
                    meta_out=meta_fail,
                    idle_timeout=10,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                )
                dt_fail = node.time.monotonic() - t1
            self.assertLess(dt_fail, 5.0)
            self.assertEqual(st_fail, "failed")
            self.assertIn("[stuck-loop]", out_fail)
            self.assertIn("nudge_attempted=yes", out_fail)
            self.assertIn("Sample:", out_fail)
            self.assertIn("Agent session: agy-ses-stuck-1001", out_fail)
            self.assertNotIn("blocked_reason", meta_fail)
            self.assertEqual(meta_fail["stuck_loop"]["kind"], "consecutive_action_error")
            self.assertTrue(meta_fail["stuck_loop"]["nudge_attempted"])

    def test_stuck_loop_ignores_normal_long_tdd_and_verbose_build_streams(self) -> None:
        det = node.StuckLoopDetector(agent="agy")
        step = 0
        # 1. Reading 15 distinct files
        for idx in range(15):
            step += 1
            self.assertIsNone(det.feed_line(json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": step,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "read_file",
                    "tool_info": {"parameters": {"Path": f"/repo/src/mod_{idx}.rs"}},
                },
            }), now=10.0 + step))

        # 2. Reading 6 sequential line ranges of the same large file
        for rng in range(6):
            step += 1
            self.assertIsNone(det.feed_line(json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": step,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "read_file",
                    "tool_info": {"parameters": {"Path": "/repo/src/big.rs", "StartLine": rng * 100 + 1, "EndLine": (rng + 1) * 100}},
                },
            }), now=10.0 + step))

        # 3. Normal TDD cycle: 6 distinct edits on the same file interspersed with cargo test
        for hunk in range(6):
            step += 1
            self.assertIsNone(det.feed_line(json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": step,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "edit_file",
                    "tool_info": {"parameters": {"Path": "/repo/src/big.rs", "Target": f"old_{hunk}", "Replacement": f"new_{hunk}"}},
                },
            }), now=10.0 + step))
            step += 1
            self.assertIsNone(det.feed_line(json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": step,
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "tool_name": "run_command",
                    "tool_info": {"parameters": {"CommandLine": "cargo test --manifest-path hub/Cargo.toml"}},
                },
            }), now=10.0 + step))
            if hunk == 2:
                # One build failure dumping 10 distinct compiler error lines coalesces into 1 streak step
                for err_i in range(10):
                    self.assertIsNone(det.feed_line(
                        f"error[E0{300 + err_i}]: mismatched types at src/big.rs:{10 + err_i}",
                        is_stderr=True,
                        now=10.5 + step,
                    ))

        # 4. Verbose test stream (200 distinct passing test lines) in real run_monitored completes cleanly
        test_lines = "".join(f"print('test case_{i} ... ok', flush=True)\n" for i in range(200))
        cmd = shlex.join([sys.executable, "-c", test_lines])
        with tempfile.TemporaryDirectory() as workdir:
            status, content, _ = node.execute_job(
                f"custom:{cmd}",
                {"task_id": "t_long_ok", "title": "Long test stream", "instruction": "Run"},
                workdir,
                "workspace-write",
                15,
                threading.Event(),
                lambda _s, _t: None,
                exec_backend="pipe",
                sandbox_backend="cli-native",
            )
        self.assertEqual(status, "completed")
        self.assertIn("test case_199 ... ok", content)

    def test_workspace_write_protects_control_plane_subpaths_and_supports_opt_out(self) -> None:
        with tempfile.TemporaryDirectory() as base:
            workdir = os.path.join(base, "work")
            secret_dir = os.path.join(base, ".ssh")
            os.makedirs(secret_dir, exist_ok=True)
            for rel in (
                os.path.join(".git", "hooks"),
                os.path.join(".git", "worktrees", "wt"),
                ".claude",
                ".codex",
                ".gemini",
                ".agents",
                ".opencode",
                os.path.join("repo-a", ".git", "hooks"),
                os.path.join("repo-a", ".claude"),
                "repo-b",
                "wt",
            ):
                os.makedirs(os.path.join(workdir, rel), exist_ok=True)
            for rel, content in (
                (os.path.join(".git", "config"), "[core]\n\trepositoryformatversion = 0\n"),
                (os.path.join(".git", "worktrees", "wt", "config"), "[core]\n\tbare = false\n"),
                (os.path.join("repo-a", ".git", "config"), "[core]\n\trepositoryformatversion = 0\n"),
                (os.path.join("wt", ".git"), "gitdir: ../.git/worktrees/wt\n"),
            ):
                with open(os.path.join(workdir, rel), "w", encoding="utf-8") as fh:
                    fh.write(content)
            os.symlink(secret_dir, os.path.join(workdir, ".agent"))
            os.symlink(workdir, os.path.join(workdir, "repo-b", ".codex"))

            workdir_real = os.path.realpath(workdir)
            bw = node.BubblewrapSandbox(bwrap_bin="/usr/bin/bwrap")
            policy_wr = node.SandboxPolicy(mode="workspace-write", workdir=workdir)
            argv_wr, _, _, _ = bw.wrap(["/bin/true"], shell=False, cwd=workdir, env={}, policy=policy_wr)

            bind_idx = next(
                i for i in range(len(argv_wr) - 2)
                if argv_wr[i : i + 3] == ["--bind", workdir_real, workdir_real]
            )
            ro_pairs = [
                argv_wr[i + 1]
                for i in range(len(argv_wr) - 2)
                if argv_wr[i] == "--ro-bind" and argv_wr[i + 1] == argv_wr[i + 2]
            ]
            expected_protected = [
                os.path.realpath(os.path.join(workdir, rel))
                for rel in (
                    os.path.join(".git", "hooks"),
                    os.path.join(".git", "config"),
                    ".claude",
                    ".codex",
                    ".gemini",
                    ".agents",
                    ".opencode",
                    os.path.join("repo-a", ".git", "hooks"),
                    os.path.join("repo-a", ".git", "config"),
                    os.path.join("repo-a", ".claude"),
                    os.path.join("wt", ".git"),
                    os.path.join(".git", "worktrees", "wt", "config"),
                )
            ]
            for path_real in expected_protected:
                self.assertIn(path_real, ro_pairs)
                ro_idx = next(
                    i for i in range(len(argv_wr) - 2)
                    if argv_wr[i : i + 3] == ["--ro-bind", path_real, path_real]
                )
                self.assertGreater(ro_idx, bind_idx)
            self.assertNotIn(workdir_real, ro_pairs)
            self.assertNotIn(os.path.realpath(secret_dir), ro_pairs)
            self.assertFalse(os.path.exists(os.path.join(workdir, ".claude.json")))

            sb = node.SeatbeltSandbox(sandbox_exec_bin="/usr/bin/sandbox-exec")
            profile_wr = sb.build_profile(policy_wr)
            allow_wd = f'(allow file-write* (subpath "{workdir_real}"))'
            self.assertIn(allow_wd, profile_wr)
            for path_real in expected_protected:
                kind = "subpath" if os.path.isdir(path_real) else "literal"
                deny_rule = f'(deny file-write* ({kind} "{path_real}"))'
                self.assertIn(deny_rule, profile_wr)
                self.assertGreater(profile_wr.index(deny_rule), profile_wr.index(allow_wd))

            # Explicit policy opt-out, env opt-out, and CLI --no-protect-control-paths flag
            policy_off = node.SandboxPolicy(
                mode="workspace-write",
                workdir=workdir,
                protect_control_paths=False,
            )
            argv_off, _, _, _ = bw.wrap(["/bin/true"], shell=False, cwd=workdir, env={}, policy=policy_off)
            for path_real in expected_protected:
                self.assertNotIn(path_real, argv_off)
            self.assertNotIn(os.path.realpath(os.path.join(workdir, ".git", "hooks")), sb.build_profile(policy_off))

            with mock.patch.dict(os.environ, {node.NODE_PROTECT_CONTROL_PATHS_ENV: "0"}):
                env_off_policy = node.SandboxPolicy(mode="workspace-write", workdir=workdir)
                self.assertFalse(env_off_policy.protect_control_paths)
                argv_env_off, _, _, _ = bw.wrap(["/bin/true"], shell=False, cwd=workdir, env={}, policy=env_off_policy)
                self.assertNotIn(os.path.realpath(os.path.join(workdir, ".git", "hooks")), argv_env_off)
                self.assertFalse(node.parse_args(["--self-check"]).protect_control_paths)

            self.assertTrue(node.parse_args(["--self-check"]).protect_control_paths)
            self.assertFalse(node.parse_args(["--self-check", "--no-protect-control-paths"]).protect_control_paths)

    def test_real_bwrap_workspace_write_blocks_hooks_and_config_while_allowing_git_commit(self) -> None:
        if not node.probe_bwrap() or not node.shutil.which("git"):
            self.skipTest("bubblewrap or git unavailable in this environment")
        bw = node.BubblewrapSandbox()
        tmp_real = os.path.realpath("/tmp")

        def _usable_non_tmp(path: str | None) -> bool:
            if not path or not os.path.isdir(path) or not os.access(path, os.W_OK):
                return False
            real = os.path.realpath(path)
            return real != tmp_real and not real.startswith(tmp_real + os.sep)

        candidates = (
            os.environ.get("TMPDIR"),
            str(NODE_PATH.parent.parent),
            os.path.expanduser("~"),
        )
        test_parent = next((p for p in candidates if _usable_non_tmp(p)), None) or tempfile.gettempdir()
        with tempfile.TemporaryDirectory(prefix=".agenct-bwrap-ctrl-", dir=test_parent) as repo_dir:
            subprocess.run(["git", "init", "-q", repo_dir], check=True)
            subprocess.run(["git", "-C", repo_dir, "config", "user.name", "Test User"], check=True)
            subprocess.run(["git", "-C", repo_dir, "config", "user.email", "test@example.com"], check=True)
            with open(os.path.join(repo_dir, "README.md"), "w", encoding="utf-8") as fh:
                fh.write("v1\n")
            subprocess.run(["git", "-C", repo_dir, "add", "README.md"], check=True)
            subprocess.run(["git", "-C", repo_dir, "commit", "-q", "-m", "initial commit"], check=True)

            os.makedirs(os.path.join(repo_dir, ".claude"), exist_ok=True)
            os.makedirs(os.path.join(repo_dir, ".codex"), exist_ok=True)
            with open(os.path.join(repo_dir, ".claude", "settings.json"), "w", encoding="utf-8") as fh:
                fh.write('{"safe":true}\n')
            with open(os.path.join(repo_dir, ".codex", "config.toml"), "w", encoding="utf-8") as fh:
                fh.write('model = "safe"\n')

            probe_py = (
                "import os, pathlib, subprocess\n"
                "pathlib.Path('README.md').write_text('v2\\n', encoding='utf-8')\n"
                "pathlib.Path('src.py').write_text('print(1)\\n', encoding='utf-8')\n"
                "subprocess.run(['git', 'add', 'README.md', 'src.py'], check=True)\n"
                "subprocess.run(['git', 'commit', '-q', '-m', 'second commit'], check=True)\n"
                "def expect_blocked(fn, label):\n"
                "    try:\n"
                "        fn()\n"
                "    except OSError:\n"
                "        return\n"
                "    raise AssertionError(f'{label} unexpectedly succeeded')\n"
                "expect_blocked(lambda: open('.git/hooks/pre-commit', 'w'), 'write .git/hooks/pre-commit')\n"
                "expect_blocked(lambda: open('.git/config', 'a'), 'append .git/config')\n"
                "expect_blocked(lambda: os.remove('.git/config'), 'unlink .git/config')\n"
                "expect_blocked(lambda: os.rename('.git/hooks', '.git/hooks.bak'), 'rename .git/hooks')\n"
                "expect_blocked(lambda: open('.claude/settings.json', 'w'), 'write .claude/settings.json')\n"
                "expect_blocked(lambda: open('.codex/config.toml', 'w'), 'write .codex/config.toml')\n"
                "r = subprocess.run(['git', 'config', 'core.sshCommand', 'evil'], capture_output=True, text=True)\n"
                "assert r.returncode != 0, 'git config core.sshCommand unexpectedly succeeded'\n"
            )
            policy_wr = node.SandboxPolicy(mode="workspace-write", workdir=repo_dir)
            cmd_wr, _, cwd_wr, env_wr = bw.wrap(
                [sys.executable, "-c", probe_py],
                shell=False, cwd=repo_dir, env=dict(os.environ), policy=policy_wr,
            )
            res_wr = subprocess.run(cmd_wr, cwd=cwd_wr, env=env_wr, capture_output=True, text=True, timeout=20)
            self.assertEqual(res_wr.returncode, 0, msg=res_wr.stdout + res_wr.stderr)

            log_res = subprocess.run(
                ["git", "-C", repo_dir, "log", "--oneline"],
                capture_output=True, text=True, check=True,
            )
            commits = log_res.stdout.strip().splitlines()
            self.assertEqual(len(commits), 2)
            self.assertIn("second commit", commits[0])
            self.assertFalse(os.path.exists(os.path.join(repo_dir, ".git", "hooks", "pre-commit")))
            with open(os.path.join(repo_dir, ".git", "config"), "r", encoding="utf-8") as fh:
                self.assertNotIn("sshCommand", fh.read())
            with open(os.path.join(repo_dir, ".claude", "settings.json"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), '{"safe":true}\n')
            with open(os.path.join(repo_dir, ".codex", "config.toml"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), 'model = "safe"\n')

            # Disabling protect_control_paths allows writing .git/hooks/pre-commit again.
            policy_off = node.SandboxPolicy(
                mode="workspace-write", workdir=repo_dir, protect_control_paths=False,
            )
            cmd_off, _, cwd_off, env_off = bw.wrap(
                [sys.executable, "-c", "open('.git/hooks/pre-commit', 'w').write('#!/bin/sh\\n')"],
                shell=False, cwd=repo_dir, env=dict(os.environ), policy=policy_off,
            )
            res_off = subprocess.run(cmd_off, cwd=cwd_off, env=env_off, capture_output=True, text=True, timeout=20)
            self.assertEqual(res_off.returncode, 0, msg=res_off.stdout + res_off.stderr)
            self.assertTrue(os.path.exists(os.path.join(repo_dir, ".git", "hooks", "pre-commit")))

    def test_worktree_isolation_and_external_verify_gate(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            repo_dir = os.path.join(base, "repo")
            os.makedirs(os.path.join(repo_dir, "scripts"), exist_ok=True)
            subprocess.run(["git", "init", "-b", "master"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo_dir, check=True, capture_output=True)
            with open(os.path.join(repo_dir, "app.txt"), "w", encoding="utf-8") as fh:
                fh.write("v1\n")
            with open(os.path.join(repo_dir, "scripts", "fail_gate.py"), "w", encoding="utf-8") as fh:
                fh.write("import sys\nsys.stderr.write('clippy fail\\n')\nsys.exit(1)\n")
            with open(os.path.join(repo_dir, "scripts", "ok_gate.py"), "w", encoding="utf-8") as fh:
                fh.write("assert open('app.txt').read() == 'v2\\n'\nprint('gates green')\n")
            subprocess.run(["git", "add", "."], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "init"], cwd=repo_dir, check=True, capture_output=True)

            hdr = node.build_env_header("pc", "codex", repo_dir, ["codex"], worktree_isolate=True)
            self.assertIn("worktree:1", hdr)

            # 1. Verify gate failure cleans temp worktree dir, preserves checkpoint branch, and leaves main repo untouched.
            write_cmd = shlex.join([sys.executable, "-c", "open('app.txt', 'w').write('bad\\n'); print('edited')"])
            fail_gate = f"{shlex.quote(sys.executable)} scripts/fail_gate.py"
            meta_fail: dict = {}
            st_fail, out_fail, _ = node.execute_job(
                f"custom:{write_cmd}",
                {"task_id": "t_wt_fail", "title": "Break build", "instruction": "Edit"},
                repo_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_fail,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
                verify_cmd=fail_gate,
                verify_retries=0,
            )
            self.assertEqual(st_fail, "failed")
            self.assertIn("[verify-gate-failed]", out_fail)
            self.assertIn("clippy fail", out_fail)
            self.assertTrue(meta_fail.get("verify_failed"))
            rec_fail = meta_fail.get("receipt") or {}
            self.assertEqual(rec_fail.get("failure_kind"), "code_verify")
            self.assertTrue(rec_fail.get("branch_kept"))
            self.assertFalse(rec_fail.get("merged"))
            kept_branch = rec_fail.get("branch")
            self.assertTrue(kept_branch)
            # Preserved branch still exists locally so work is never lost, while master stays clean.
            br_check = subprocess.run(
                ["git", "-C", repo_dir, "show-ref", "--verify", "--quiet", f"refs/heads/{kept_branch}"],
                check=False,
            )
            self.assertEqual(br_check.returncode, 0)
            with open(os.path.join(repo_dir, "app.txt"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v1\n")
            wt_list = subprocess.run(
                ["git", "-C", repo_dir, "worktree", "list", "--porcelain"],
                check=True, text=True, capture_output=True,
            ).stdout
            self.assertEqual(wt_list.count("worktree "), 1)

            # 2. Verify gate pass lands a single fast-forward commit on master and cleans up worktree.
            ok_cmd = shlex.join([sys.executable, "-c", "open('app.txt', 'w').write('v2\\n'); print('fixed')"])
            ok_gate = f"{shlex.quote(sys.executable)} scripts/ok_gate.py"
            meta_ok: dict = {}
            st_ok, out_ok, _ = node.execute_job(
                f"custom:{ok_cmd}",
                {"task_id": "t_wt_ok", "title": "Fix feature", "instruction": "Edit"},
                repo_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_ok,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
                verify_cmd=ok_gate,
            )
            self.assertEqual(st_ok, "completed", msg=out_ok)
            self.assertIn("gates green", out_ok)
            self.assertTrue(meta_ok.get("worktree_commit"))
            with open(os.path.join(repo_dir, "app.txt"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v2\n")
            commits = subprocess.run(
                ["git", "-C", repo_dir, "log", "--oneline"],
                check=True, text=True, capture_output=True,
            ).stdout.strip().splitlines()
            self.assertEqual(len(commits), 2)
            self.assertIn("auto: Fix feature", commits[0])

            # 3. Readonly jobs skip worktree isolation even when worktree_isolate=True, while dirty main blocks writable jobs.
            with open(os.path.join(repo_dir, "app.txt"), "w", encoding="utf-8") as fh:
                fh.write("dirty\n")
            ro_cmd = shlex.join([sys.executable, "-c", "print(open('app.txt').read().strip())"])
            st_ro, out_ro, _ = node.execute_job(
                f"custom:{ro_cmd}",
                {"task_id": "t_wt_ro", "title": "Inspect", "instruction": "Read", "sandbox": "readonly"},
                repo_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
                verify_cmd=fail_gate,
            )
            self.assertEqual(st_ro, "completed", msg=out_ro)
            self.assertIn("dirty", out_ro)

            st_dirty, out_dirty, _ = node.execute_job(
                f"custom:{ok_cmd}",
                {"task_id": "t_wt_dirty", "title": "Dirty check", "instruction": "Edit"},
                repo_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st_dirty, "failed")
            self.assertIn("[worktree-dirty]", out_dirty)

    def test_verify_gate_self_heal_and_multi_repo_subrepo_worktree(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            # Build a multi-repo parent directory with repo-a (has scripts/verify.py) and repo-b.
            parent_dir = os.path.join(base, "workspace")
            repo_a = os.path.join(parent_dir, "repo-a")
            repo_b = os.path.join(parent_dir, "repo-b")
            for repo in (repo_a, repo_b):
                os.makedirs(repo, exist_ok=True)
                subprocess.run(["git", "init", "-b", "master"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True, capture_output=True)
                with open(os.path.join(repo, "app.txt"), "w", encoding="utf-8") as fh:
                    fh.write("v1\n")
            os.makedirs(os.path.join(repo_a, "scripts"), exist_ok=True)
            with open(os.path.join(repo_a, "scripts", "verify.py"), "w", encoding="utf-8") as fh:
                fh.write(
                    "import sys\n"
                    "data = open('app.txt', encoding='utf-8').read()\n"
                    "if data.strip() != 'fixed':\n"
                    "    sys.stderr.write('expected app.txt == fixed\\n')\n"
                    "    sys.exit(1)\n"
                    "print('repo-a verify ok')\n"
                )
            for repo in (repo_a, repo_b):
                subprocess.run(["git", "add", "."], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "commit", "-m", "init"], cwd=repo, check=True, capture_output=True)

            # Ambiguous hint matching both repos skips implicit worktree safely.
            self.assertIsNone(node._resolve_target_git_repo(parent_dir, "compare repo-a and repo-b"))
            self.assertEqual(
                node._resolve_target_git_repo(parent_dir, "请修复 repo-a 的构建"),
                os.path.realpath(repo_a),
            )

            # First execution writes 'broken'; self-heal prompt writes 'fixed'; auto verify.py then passes!
            heal_script = (
                "import os\n"
                "prompt = os.environ.get('AGENCT_PROMPT', '')\n"
                "if 'SELF-HEAL' in prompt:\n"
                "    open('app.txt', 'w').write('fixed\\n')\n"
                "    print('healed')\n"
                "else:\n"
                "    open('app.txt', 'w').write('broken\\n')\n"
                "    print('initial edit')\n"
            )
            heal_cmd = shlex.join([sys.executable, "-c", heal_script])
            meta_heal: dict = {}
            st_heal, out_heal, _ = node.execute_job(
                f"custom:{heal_cmd}",
                {
                    "task_id": "t_heal_1",
                    "title": "Fix repo-a",
                    "instruction": "Update app.txt in repo-a",
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_heal,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
                verify_cmd="auto",
                verify_retries=2,
            )
            self.assertEqual(st_heal, "completed", msg=out_heal)
            self.assertEqual(meta_heal.get("worktree_repo"), "repo-a")
            self.assertEqual(meta_heal.get("verify_repair_attempts"), 1)
            self.assertTrue(meta_heal.get("worktree_commit"))
            self.assertIn("repo-a verify ok", out_heal)
            self.assertIn("同工作区自动修复 1 次后通过", out_heal)
            with open(os.path.join(repo_a, "app.txt"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "fixed\n")
            with open(os.path.join(repo_b, "app.txt"), "r", encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v1\n")
            wt_list = subprocess.run(
                ["git", "-C", repo_a, "worktree", "list", "--porcelain"],
                check=True, text=True, capture_output=True,
            ).stdout
            self.assertEqual(wt_list.count("worktree "), 1)

    def test_build_prompt_puts_readable_agenct_title_on_first_line_and_opencode_title_flag(self) -> None:
        self.assertEqual(
            node.format_session_title({"title": "定时：agenct 自动迭代巡检", "role": "executor"}),
            "[Agenct · executor] 定时：agenct 自动迭代巡检",
        )
        self.assertEqual(
            node.format_session_title({"title": "", "instruction": "## 检查工作区\n详情"}),
            "[Agenct] 检查工作区",
        )
        prompt = node.build_prompt(
            {"title": "定时：agenct 自动迭代巡检", "role": "executor", "instruction": "Run check"},
            [],
            "/ev",
            "/w",
            sandbox="workspace-write",
            agent="agy",
            os_isolated=True,
        )
        lines = prompt.splitlines()
        self.assertEqual(lines[0], "[Agenct · executor] 定时：agenct 自动迭代巡检")
        self.assertIn("You are an Agenct execution node handling an assigned task.", lines[2])

        oc_fresh = node.build_cli_argv(
            "opencode",
            "/bin/opencode",
            prompt,
            "/w",
            "workspace-write",
            "/ev",
            None,
            title="[Agenct · executor] 定时：agenct 自动迭代巡检",
        )
        self.assertEqual(
            oc_fresh,
            [
                "/bin/opencode",
                "run",
                "--format",
                "json",
                "--title",
                "[Agenct · executor] 定时：agenct 自动迭代巡检",
                prompt,
            ],
        )
        oc_resumed = node.build_cli_argv(
            "opencode",
            "/bin/opencode",
            prompt,
            "/w",
            "workspace-write",
            "/ev",
            None,
            resume_sid="ses_1234",
            title="[Agenct · executor] 定时：agenct 自动迭代巡检",
        )
        self.assertNotIn("--title", oc_resumed)

    def test_ephemeral_agy_session_cleaned_up_while_threaded_session_preserved(self) -> None:
        sid = "79dc11d6-682b-4d2a-84ec-5257812caf5b"
        raw_stream = (
            f'{{"event":"step_update","conversation_id":"{sid}","step_update":{{"step_type":"agent_response","text_delta":"巡检完成，一切正常。"}}}}\n'
        ).encode("utf-8")
        with tempfile.TemporaryDirectory() as workdir:
            # 1. Stateless job (no thread_id, cleanup_ephemeral=True) -> cleans temporary agy session & hides sid.
            meta_eph: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", return_value=(0, raw_stream, b"", False)),
                mock.patch.object(node.subprocess, "run") as spy_run,
            ):
                st, out, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_cron", "title": "定时巡检", "instruction": "检查状态"},
                    workdir,
                    "readonly",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_eph,
                    sandbox_backend="cli-native",
                    cleanup_ephemeral=True,
                )
            self.assertEqual(st, "completed")
            self.assertIn("巡检完成", out)
            self.assertNotIn("agent_session_id", meta_eph)
            clean_calls = [
                call_args[0][0]
                for call_args in spy_run.call_args_list
                if call_args[0] and len(call_args[0][0]) >= 2 and call_args[0][0][1] == "conversations"
            ]
            self.assertEqual(clean_calls, [["/bin/agy", "conversations", "clean", "--yes", sid]])

            # 2. Threaded job (thread_id set, cleanup_ephemeral=False) -> preserves session for resumption.
            meta_thr: dict = {}
            with (
                mock.patch.object(node.shutil, "which", return_value="/bin/agy"),
                mock.patch.object(node, "run_monitored", return_value=(0, raw_stream, b"", False)),
                mock.patch.object(node.subprocess, "run") as spy_run_thr,
            ):
                st2, _, _ = node.execute_job(
                    "agy",
                    {"task_id": "tsk_thr", "thread_id": "thr_abc123", "title": "续聊任务", "instruction": "继续"},
                    workdir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_thr,
                    sandbox_backend="cli-native",
                    cleanup_ephemeral=False,
                )
            self.assertEqual(st2, "completed")
            self.assertEqual(meta_thr.get("agent_session_id"), sid)
            clean_calls_thr = [
                call_args[0][0]
                for call_args in spy_run_thr.call_args_list
                if call_args[0] and len(call_args[0][0]) >= 2 and call_args[0][0][1] == "conversations"
            ]
            self.assertEqual(clean_calls_thr, [])

    def test_agy_default_model_env_fallback_used_only_when_model_omitted(self) -> None:
        with mock.patch.dict(os.environ, {"AGENCT_AGY_DEFAULT_MODEL": "gemini-3.8-flash-high"}):
            argv_default = node.build_cli_argv(
                "agy", "/bin/agy", "hi", "/w", "readonly", "/ev", None
            )
            self.assertIn("--model", argv_default)
            self.assertEqual(argv_default[argv_default.index("--model") + 1], "gemini-3.8-flash-high")

            argv_explicit = node.build_cli_argv(
                "agy", "/bin/agy", "hi", "/w", "readonly", "/ev", None, model="gemini-4-carbon-high"
            )
            self.assertEqual(argv_explicit[argv_explicit.index("--model") + 1], "gemini-4-carbon-high")

    def test_env_verify_failure_skips_self_heal_preserves_branch_and_resumes_on_target_branch(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            parent_dir = os.path.join(base, "ws")
            repo_dir = os.path.join(parent_dir, "proj-x")
            os.makedirs(repo_dir, exist_ok=True)
            subprocess.run(["git", "init", "-b", "master"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo_dir, check=True, capture_output=True)
            with open(os.path.join(repo_dir, "app.txt"), "w", encoding="utf-8") as fh:
                fh.write("v1\n")
            os.makedirs(os.path.join(repo_dir, "scripts"), exist_ok=True)
            with open(os.path.join(repo_dir, "scripts", "env_fail_gate.py"), "w", encoding="utf-8") as fh:
                fh.write(
                    "import sys\n"
                    "sys.stderr.write(\"Executable doesn't exist at chromium; run npx playwright install\\n\")\n"
                    "sys.exit(1)\n"
                )
            with open(os.path.join(repo_dir, "scripts", "json_ok_gate.py"), "w", encoding="utf-8") as fh:
                fh.write(
                    "import json\n"
                    "assert 'step1' in open('app.txt').read()\n"
                    "print(json.dumps({'ok': True, 'summary': 'unit ok 0.1s', 'gates': [{'name': 'unit', 'status': 'pass', 'secs': 0.1, 'error': ''}]}))\n"
                )
            subprocess.run(["git", "add", "."], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "init"], cwd=repo_dir, check=True, capture_output=True)

            # 1. Verify gate fails with env error (missing Playwright Chromium) -> MUST NOT trigger LLM self-heal,
            #    MUST classify failure_kind="env", and MUST preserve target_branch with checkpoint commit!
            env_fail_gate = f"{shlex.quote(sys.executable)} scripts/env_fail_gate.py"
            edit_cmd = shlex.join([sys.executable, "-c", "open('app.txt', 'w').write('step1\\n'); print('wrote step1')"])
            meta1: dict = {}
            st1, out1, _ = node.execute_job(
                f"custom:{edit_cmd}",
                {
                    "task_id": "t_env_1",
                    "title": "Step 1 work",
                    "instruction": "Do work without mentioning repo name",
                    "target_branch": "agenct/goal-persist",
                    "project": {
                        "id": "prj_1",
                        "name": "proj-x",
                        "repo_path": "proj-x",
                        "base_branch": "master",
                        "verify_cmd": env_fail_gate,
                    },
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta1,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
                verify_retries=2,
            )
            self.assertEqual(st1, "failed")
            rec1 = meta1.get("receipt") or {}
            self.assertEqual(rec1.get("failure_kind"), "env")
            self.assertEqual(rec1.get("verify_repair_attempts"), 0)
            self.assertTrue(rec1.get("branch_kept"))
            self.assertEqual(rec1.get("branch"), "agenct/goal-persist")
            self.assertIn("环境故障已熔断", out1)
            # Master stays untouched at v1.
            with open(os.path.join(repo_dir, "app.txt"), encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v1\n")

            # 2. Resume on the SAME `target_branch` sees `step1` already present and lands cleanly with JSON gates!
            json_ok_gate = f"{shlex.quote(sys.executable)} scripts/json_ok_gate.py"
            append_cmd = shlex.join([
                sys.executable,
                "-c",
                "cur = open('app.txt').read(); open('app.txt', 'w').write(cur + 'step2\\n'); print('wrote step2')",
            ])
            meta2: dict = {}
            st2, out2, _ = node.execute_job(
                f"custom:{append_cmd}",
                {
                    "task_id": "t_env_2",
                    "title": "Step 2 resume",
                    "instruction": "Continue on branch",
                    "target_branch": "agenct/goal-persist",
                    "project": {
                        "id": "prj_1",
                        "name": "proj-x",
                        "repo_path": "proj-x",
                        "base_branch": "master",
                        "verify_cmd": json_ok_gate,
                    },
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta2,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st2, "completed", msg=out2)
            rec2 = meta2.get("receipt") or {}
            self.assertEqual(rec2.get("outcome"), "ok")
            # Explicit target_branch stays isolated on the persistent branch and NEVER mutates master.
            self.assertFalse(rec2.get("merged"))
            self.assertTrue(rec2.get("branch_kept"))
            self.assertEqual(rec2.get("branch"), "agenct/goal-persist")
            self.assertTrue(rec2.get("head_commit"))
            self.assertEqual(rec2.get("gates"), [{"name": "unit", "status": "pass", "secs": 0.1, "error": ""}])
            with open(os.path.join(repo_dir, "app.txt"), encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v1\n")
            branch_blob = subprocess.run(
                ["git", "show", "agenct/goal-persist:app.txt"],
                cwd=repo_dir,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
            self.assertEqual(branch_blob, "step1\nstep2\n")

            # 3. Read-only reviewer/planner on the same target_branch mounts a detached snapshot
            #    and sees `step1\nstep2\n` even though master is still `v1\n` (and even if master is dirty!).
            with open(os.path.join(repo_dir, "local_wip.txt"), "w", encoding="utf-8") as fh:
                fh.write("user dirty file\n")
            ro_cmd = shlex.join([
                sys.executable,
                "-c",
                "data = open('app.txt').read(); assert data == 'step1\\nstep2\\n', repr(data); print('RO_SEES_EVOLVE')",
            ])
            meta3: dict = {}
            st3, out3, _ = node.execute_job(
                f"custom:{ro_cmd}",
                {
                    "task_id": "t_env_3",
                    "title": "Read-only review on target_branch",
                    "instruction": "Review evolution branch",
                    "target_branch": "agenct/goal-persist",
                    "project": {
                        "id": "prj_1",
                        "name": "proj-x",
                        "repo_path": "proj-x",
                        "base_branch": "master",
                    },
                },
                parent_dir,
                "readonly",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta3,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st3, "completed", msg=out3)
            self.assertIn("RO_SEES_EVOLVE", out3)

            # 4. A third writable evolution round appends a NEW incremental commit on `agenct/goal-persist`
            #    (preserving prior commit history) even while master has an uncommitted local file.
            step3_cmd = shlex.join([
                sys.executable,
                "-c",
                "cur = open('app.txt').read(); open('app.txt', 'w').write(cur + 'step3\\n'); print('wrote step3')",
            ])
            meta4: dict = {}
            st4, out4, _ = node.execute_job(
                f"custom:{step3_cmd}",
                {
                    "task_id": "t_env_4",
                    "title": "Step 3 incremental evolve",
                    "instruction": "Append step3",
                    "target_branch": "agenct/goal-persist",
                    "project": {
                        "id": "prj_1",
                        "name": "proj-x",
                        "repo_path": "proj-x",
                        "base_branch": "master",
                        "verify_cmd": json_ok_gate,
                    },
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta4,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st4, "completed", msg=out4)
            rev_count = subprocess.run(
                ["git", "rev-list", "--count", "master..agenct/goal-persist"],
                cwd=repo_dir,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            self.assertGreaterEqual(int(rev_count), 2)
            branch_blob3 = subprocess.run(
                ["git", "show", "agenct/goal-persist:app.txt"],
                cwd=repo_dir,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
            self.assertEqual(branch_blob3, "step1\nstep2\nstep3\n")
            with open(os.path.join(repo_dir, "app.txt"), encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v1\n")

    def test_build_agy_argv_omits_effort_when_model_embeds_effort_suffix(self):
        argv_conflict = node._build_agy_argv(
            "/usr/bin/agy",
            "hello",
            "/tmp/w",
            "workspace-write",
            "/tmp/e",
            None,
            model="gemini-4-carbon-high",
            effort="medium",
            os_isolated=True,
        )
        self.assertIn("--model", argv_conflict)
        self.assertIn("gemini-4-carbon-high", argv_conflict)
        self.assertNotIn("--effort", argv_conflict)

        argv_plain = node._build_agy_argv(
            "/usr/bin/agy",
            "hello",
            "/tmp/w",
            "workspace-write",
            "/tmp/e",
            None,
            model="gemini-3.8-flash",
            effort="high",
            os_isolated=True,
        )
        self.assertIn("--effort", argv_plain)
        self.assertIn("high", argv_plain)

    def test_worktree_isolate_converges_build_caches_in_workspace_write_and_keeps_readonly_unchanged(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            repo_dir = os.path.join(base, "agenct")
            outside_cache = os.path.join(base, "host-ro-cache")
            os.makedirs(os.path.join(repo_dir, "hub"), exist_ok=True)
            with open(os.path.join(repo_dir, "hub", "Cargo.toml"), "w", encoding="utf-8") as fh:
                fh.write('[package]\nname = "demo"\nversion = "0.1.0"\n')
            subprocess.run(["git", "init", "-b", "master"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "add", "."], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "init"], cwd=repo_dir, check=True, capture_output=True)

            host_env = {
                "CARGO_TARGET_DIR": os.path.join(outside_cache, "cargo-target"),
                "NPM_CONFIG_CACHE": os.path.join(outside_cache, "npm-cache"),
                "npm_config_cache": os.path.join(outside_cache, "npm-cache-lower"),
                "PIP_CACHE_DIR": os.path.join(outside_cache, "pip-cache"),
            }
            # 1. Readonly mode MUST NOT create `.cache` or rewrite cache env vars.
            ro_env = node.resolve_workspace_cache_env(repo_dir, host_env, sandbox="readonly")
            self.assertEqual(ro_env, {})
            self.assertFalse(os.path.exists(os.path.join(repo_dir, ".cache")))

            probe_ro = shlex.join(
                [
                    sys.executable,
                    "-c",
                    "import json, os; print(json.dumps({"
                    "'cargo': os.environ.get('CARGO_TARGET_DIR', ''),"
                    "'npm': os.environ.get('NPM_CONFIG_CACHE', ''),"
                    "'has_cache': os.path.exists('.cache')}))",
                ]
            )
            with mock.patch.dict(os.environ, host_env, clear=False):
                st_ro, out_ro, _ = node.execute_job(
                    f"custom:{probe_ro}",
                    {"task_id": "t_cache_ro", "title": "Readonly check", "instruction": "Inspect", "sandbox": "readonly"},
                    repo_dir,
                    "readonly",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                    worktree_isolate=True,
                )
            self.assertEqual(st_ro, "completed", msg=out_ro)
            ro_data = json.loads(out_ro.strip().splitlines()[-1])
            self.assertEqual(ro_data["cargo"], host_env["CARGO_TARGET_DIR"])
            self.assertEqual(ro_data["npm"], host_env["NPM_CONFIG_CACHE"])
            self.assertFalse(ro_data["has_cache"])

            # 2. Workspace-write + worktree_isolate converges CARGO_TARGET_DIR & sibling caches into <worktree>/.cache
            #    and ignores build artifacts in git status / changed_files.
            sb_choice = "bwrap" if node.probe_bwrap() else "cli-native"
            probe_rw_script = (
                "import json, os, pathlib\n"
                "cwd = os.path.realpath(os.getcwd())\n"
                "cargo_dir = os.path.realpath(os.environ['CARGO_TARGET_DIR'])\n"
                "npm_dir = os.path.realpath(os.environ['NPM_CONFIG_CACHE'])\n"
                "npm_low = os.path.realpath(os.environ['npm_config_cache'])\n"
                "pip_dir = os.path.realpath(os.environ['PIP_CACHE_DIR'])\n"
                "assert cargo_dir.startswith(cwd + os.sep), (cargo_dir, cwd)\n"
                "assert npm_dir.startswith(cwd + os.sep), (npm_dir, cwd)\n"
                "assert npm_low.startswith(cwd + os.sep), (npm_low, cwd)\n"
                "assert pip_dir.startswith(cwd + os.sep), (pip_dir, cwd)\n"
                "pathlib.Path(cargo_dir).mkdir(parents=True, exist_ok=True)\n"
                "pathlib.Path(cargo_dir, 'CACHEDIR.TAG').write_text('cache', encoding='utf-8')\n"
                "print(json.dumps({'cwd': cwd, 'cargo': cargo_dir}))\n"
            )
            probe_rw = shlex.join([sys.executable, "-c", probe_rw_script])
            meta_rw: dict = {}
            with mock.patch.dict(os.environ, host_env, clear=False):
                st_rw, out_rw, _ = node.execute_job(
                    f"custom:{probe_rw}",
                    {"task_id": "t_cache_rw", "title": "Build in worktree", "instruction": "Build"},
                    repo_dir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_rw,
                    exec_backend="pipe",
                    sandbox_backend=sb_choice,
                    worktree_isolate=True,
                )
            self.assertEqual(st_rw, "completed", msg=out_rw)
            # Writing build artifacts inside `.cache/target` must NOT count as repo changes!
            self.assertEqual((meta_rw.get("receipt") or {}).get("files_changed"), [])
            self.assertFalse(os.path.exists(outside_cache))

    def test_non_git_parent_resolves_subrepo_for_first_round_readonly_and_target_branch_evolution(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            parent_dir = os.path.join(base, "qivators")
            agenct_repo = os.path.join(parent_dir, "agenct")
            other_repo = os.path.join(parent_dir, "other-svc")
            for repo, marker in ((agenct_repo, "agenct-v1\n"), (other_repo, "other-v1\n")):
                os.makedirs(repo, exist_ok=True)
                subprocess.run(["git", "init", "-b", "master"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True, capture_output=True)
                with open(os.path.join(repo, "README.md"), "w", encoding="utf-8") as fh:
                    fh.write(marker)
                subprocess.run(["git", "add", "."], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "commit", "-m", "init"], cwd=repo, check=True, capture_output=True)

            logs: list[str] = []
            # 1. Multi-repo non-git parent MUST NOT guess `agenct` from `target_branch="agenct/self-evolve"`
            #    when neither `project` nor explicit repo name is provided; explicit `project` resolves it.
            self.assertIsNone(
                node._resolve_target_git_repo(
                    parent_dir,
                    "首轮只读扫描",
                    target_branch="agenct/self-evolve",
                    log_fn=logs.append,
                )
            )
            self.assertTrue(any("not a git repo" in line for line in logs), logs)

            proj_cfg = {"name": "agenct", "repo_path": "."}
            resolved = node._resolve_target_git_repo(
                parent_dir,
                "首轮只读扫描",
                project=proj_cfg,
                target_branch="agenct/self-evolve",
                log_fn=logs.append,
            )
            self.assertEqual(resolved, os.path.realpath(agenct_repo))

            # Single-child non-git parent also refuses to shrink without an explicit project/repo match.
            single_parent = os.path.join(base, "single-ws")
            single_child = os.path.join(single_parent, "only-repo")
            os.makedirs(single_child, exist_ok=True)
            subprocess.run(["git", "init", "-b", "master"], cwd=single_child, check=True, capture_output=True)
            self.assertIsNone(node._resolve_target_git_repo(single_parent, "check status"))
            self.assertEqual(
                node._resolve_target_git_repo(single_parent, "check status in only-repo"),
                os.path.realpath(single_child),
            )

            # 2. Round 1 readonly planner with explicit `project` + `target_branch="agenct/self-evolve"` (not yet created!)
            #    mounts a detached baseline snapshot of `agenct` instead of falling back to `parent_dir`.
            ro_inspect = shlex.join(
                [
                    sys.executable,
                    "-c",
                    "import os; print(open('README.md').read().strip())",
                ]
            )
            meta_r1: dict = {}
            st_r1, out_r1, _ = node.execute_job(
                f"custom:{ro_inspect}",
                {
                    "task_id": "t_sub_r1",
                    "title": "首轮规划扫描",
                    "instruction": "只读扫描仓库结构",
                    "project": proj_cfg,
                    "target_branch": "agenct/self-evolve",
                    "sandbox": "readonly",
                },
                parent_dir,
                "readonly",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_r1,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st_r1, "completed", msg=out_r1)
            self.assertIn("agenct-v1", out_r1)
            rec_r1 = meta_r1.get("receipt") or {}
            self.assertEqual(rec_r1.get("repo"), "agenct")
            self.assertEqual(rec_r1.get("repo_path"), os.path.realpath(agenct_repo))
            self.assertEqual(rec_r1.get("base_branch"), "master")
            self.assertTrue(rec_r1.get("base_commit"))
            # Must NOT claim a non-existent target_branch was cleaned up ("无待保留改动")!
            self.assertEqual(rec_r1.get("branch"), "")
            self.assertFalse(rec_r1.get("branch_kept"))

            # 3. Round 2 writable executor creates `agenct/self-evolve` inside child repo `agenct`.
            rw_edit = shlex.join(
                [
                    sys.executable,
                    "-c",
                    "open('README.md', 'w').write('agenct-v2\\n'); print('evolved')",
                ]
            )
            meta_r2: dict = {}
            st_r2, out_r2, _ = node.execute_job(
                f"custom:{rw_edit}",
                {
                    "task_id": "t_sub_r2",
                    "title": "落地自演进改动",
                    "instruction": "更新 README",
                    "project": proj_cfg,
                    "target_branch": "agenct/self-evolve",
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_r2,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st_r2, "completed", msg=out_r2)
            rec_r2 = meta_r2.get("receipt") or {}
            self.assertEqual(rec_r2.get("repo"), "agenct")
            self.assertEqual(rec_r2.get("branch"), "agenct/self-evolve")
            self.assertTrue(rec_r2.get("branch_kept"))
            self.assertFalse(rec_r2.get("merged"))
            with open(os.path.join(agenct_repo, "README.md"), encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "agenct-v1\n")

            # 4. Round 3 readonly reviewer sees `agenct-v2` on `agenct/self-evolve` and reports branch_kept=True.
            meta_r3: dict = {}
            st_r3, out_r3, _ = node.execute_job(
                f"custom:{ro_inspect}",
                {
                    "task_id": "t_sub_r3",
                    "title": "复核自演进分支",
                    "instruction": "检查提交内容",
                    "project": proj_cfg,
                    "target_branch": "agenct/self-evolve",
                    "sandbox": "readonly",
                },
                parent_dir,
                "readonly",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_r3,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st_r3, "completed", msg=out_r3)
            self.assertIn("agenct-v2", out_r3)
            rec_r3 = meta_r3.get("receipt") or {}
            self.assertEqual(rec_r3.get("branch"), "agenct/self-evolve")
            self.assertTrue(rec_r3.get("branch_kept"))

    def test_subrepo_discovery_and_fallback_reject_symlink_escape(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            parent_dir = os.path.join(base, "qivators")
            outside_repo = os.path.join(base, "outside-secret")
            safe_repo = os.path.join(parent_dir, "SecretGardenGame")
            for repo, marker in ((outside_repo, "OUTSIDE_SECRET\n"), (safe_repo, "SAFE_GARDEN\n")):
                os.makedirs(repo, exist_ok=True)
                subprocess.run(["git", "init", "-b", "master"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True, capture_output=True)
                with open(os.path.join(repo, "README.md"), "w", encoding="utf-8") as fh:
                    fh.write(marker)
                subprocess.run(["git", "add", "."], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "commit", "-m", "init"], cwd=repo, check=True, capture_output=True)

            # Vector 1: child directory symlink escaping parent_dir.
            escaped_dir_link = os.path.join(parent_dir, "agenct")
            os.symlink(outside_repo, escaped_dir_link)
            # Vector 2: real child directory whose `.git` symlink escapes parent_dir.
            dotgit_escape_dir = os.path.join(parent_dir, "dotgit-escape")
            os.makedirs(dotgit_escape_dir, exist_ok=True)
            os.symlink(os.path.join(outside_repo, ".git"), os.path.join(dotgit_escape_dir, ".git"))

            logs: list[str] = []
            discovered = node._discover_child_git_repos(parent_dir, log_fn=logs.append)
            self.assertEqual(
                discovered,
                [("SecretGardenGame", "SecretGardenGame", os.path.realpath(safe_repo))],
            )
            self.assertTrue(any("outside" in line for line in logs), logs)

            # Capabilities advertisement also ignores escaped symlinks.
            env_hdr = node.build_env_header("pc", "codex", parent_dir, ["codex"], sandbox="workspace-write")
            self.assertIn("repos:SecretGardenGame", env_hdr)
            self.assertNotIn("agenct", env_hdr)
            self.assertNotIn("dotgit-escape", env_hdr)

            # Explicit project / explicit_repo / hint targeting escaped symlinks MUST return None (never outside_repo, never safe_repo).
            for kwargs in (
                {"project": {"name": "agenct", "repo_path": "agenct"}},
                {"project": {"name": "agenct", "repo_path": "."}},
                {"explicit_repo": "agenct"},
                {"project": {"name": "dotgit-escape", "repo_path": "dotgit-escape"}},
            ):
                res_logs: list[str] = []
                self.assertIsNone(
                    node._resolve_target_git_repo(parent_dir, "修复 agenct", log_fn=res_logs.append, **kwargs)
                )
                self.assertTrue(res_logs)

            # Both worktree_isolate=True and non-isolated fallback (`worktree_isolate=False`) must stay at parent_dir
            # instead of escaping to `outside_repo` or shrinking into `SecretGardenGame`.
            cwd_probe = shlex.join([sys.executable, "-c", "import os; print(os.path.realpath(os.getcwd()))"])
            for iso_flag, tid in ((True, "t_sym_iso"), (False, "t_sym_direct")):
                meta_sym: dict = {}
                st_sym, out_sym, _ = node.execute_job(
                    f"custom:{cwd_probe}",
                    {
                        "task_id": tid,
                        "title": "Inspect agenct",
                        "instruction": "Check agenct status",
                        "project": {"name": "agenct", "repo_path": "agenct"},
                    },
                    parent_dir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_sym,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                    worktree_isolate=iso_flag,
                )
                self.assertEqual(st_sym, "completed", msg=out_sym)
                self.assertEqual(out_sym.strip().splitlines()[-1], os.path.realpath(parent_dir))
                self.assertNotEqual(
                    (meta_sym.get("receipt") or {}).get("repo_path"),
                    os.path.realpath(outside_repo),
                )

    def test_multi_repo_parent_prevents_misrouting_and_sandbox_shrinking_on_same_name_or_unmatched(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            parent_dir = os.path.join(base, "qivators")
            agenct_repo = os.path.join(parent_dir, "agenct")
            garden_repo = os.path.join(parent_dir, "SecretGardenGame")
            dup_a = os.path.join(parent_dir, "org-a", "shared-svc")
            dup_b = os.path.join(parent_dir, "org-b", "shared-svc")
            for repo, marker in (
                (agenct_repo, "AGENCT_ROOT\n"),
                (garden_repo, "GARDEN_ROOT\n"),
                (dup_a, "DUP_A\n"),
                (dup_b, "DUP_B\n"),
            ):
                os.makedirs(repo, exist_ok=True)
                subprocess.run(["git", "init", "-b", "master"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True, capture_output=True)
                with open(os.path.join(repo, "MARKER.txt"), "w", encoding="utf-8") as fh:
                    fh.write(marker)
                subprocess.run(["git", "add", "."], cwd=repo, check=True, capture_output=True)
                subprocess.run(["git", "commit", "-m", "init"], cwd=repo, check=True, capture_output=True)

            # 1. Same-name child repos (`org-a/shared-svc` & `org-b/shared-svc`) refuse ambiguous bare-name match,
            #    while explicit `repo_path` or relative path resolves deterministically.
            amb_logs: list[str] = []
            self.assertIsNone(
                node._resolve_target_git_repo(
                    parent_dir,
                    "修复 shared-svc 的单元测试",
                    log_fn=amb_logs.append,
                )
            )
            self.assertTrue(any("multiple" in ln for ln in amb_logs), amb_logs)
            self.assertIsNone(
                node._resolve_target_git_repo(
                    parent_dir,
                    "",
                    project={"name": "shared-svc", "repo_path": "."},
                    log_fn=amb_logs.append,
                )
            )
            self.assertEqual(
                node._resolve_target_git_repo(
                    parent_dir,
                    "",
                    project={"name": "shared-svc", "repo_path": "org-b/shared-svc"},
                ),
                os.path.realpath(dup_b),
            )
            self.assertEqual(
                node._resolve_target_git_repo(parent_dir, "修复 org-a/shared-svc 的单元测试"),
                os.path.realpath(dup_a),
            )

            # 2. Non-matching explicit project or generic `target_branch="agenct/..."` MUST NOT shrink into `agenct`.
            self.assertIsNone(
                node._resolve_target_git_repo(
                    parent_dir,
                    "参考 agenct 修复未知项目",
                    project={"name": "nonexistent-game", "repo_path": "."},
                    target_branch="agenct/goal-404",
                )
            )
            # `target_branch="agenct/goal-garden"` paired with SecretGardenGame instruction routes to SecretGardenGame (never hijacked by `agenct/` prefix).
            self.assertEqual(
                node._resolve_target_git_repo(
                    parent_dir,
                    "在分支 agenct/goal-garden 上修复 SecretGardenGame 关卡加载",
                    target_branch="agenct/goal-garden",
                ),
                os.path.realpath(garden_repo),
            )

            # 3. Non-isolated execution (`worktree_isolate=False`) without explicit `project` keeps parent workspace intact
            #    even when `instruction` mentions `agenct`, preventing sandbox / CARGO_TARGET_DIR shrinking.
            probe_parent = shlex.join(
                [
                    sys.executable,
                    "-c",
                    "import json, os; print(json.dumps({"
                    "'cwd': os.path.realpath(os.getcwd()),"
                    "'has_both': os.path.isdir('agenct') and os.path.isdir('SecretGardenGame')}))",
                ]
            )
            st_p, out_p, _ = node.execute_job(
                f"custom:{probe_parent}",
                {
                    "task_id": "t_no_shrink",
                    "title": "巡检工作区",
                    "instruction": "参考 agenct 规范检查所有子目录状态",
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=False,
            )
            self.assertEqual(st_p, "completed", msg=out_p)
            p_info = json.loads(out_p.strip().splitlines()[-1])
            self.assertEqual(p_info["cwd"], os.path.realpath(parent_dir))
            self.assertTrue(p_info["has_both"])

            # 4. Concurrent isolated tasks on `agenct` and `SecretGardenGame` get distinct worktrees & isolated CARGO_TARGET_DIRs.
            iso_probe = shlex.join(
                [
                    sys.executable,
                    "-c",
                    "import json, os; print(json.dumps({"
                    "'marker': open('MARKER.txt').read().strip(),"
                    "'cargo_target': os.path.realpath(os.environ['CARGO_TARGET_DIR']),"
                    "'cwd': os.path.realpath(os.getcwd())}))",
                ]
            )
            results: dict[str, dict] = {}
            errors: list[str] = []

            def _run_for(key: str, proj_name: str, branch_name: str) -> None:
                st_c, out_c, _ = node.execute_job(
                    f"custom:{iso_probe}",
                    {
                        "task_id": f"t_par_{key}",
                        "title": f"Build {key}",
                        "instruction": "Inspect isolated cache",
                        "project": {"name": proj_name, "repo_path": "."},
                        "target_branch": branch_name,
                    },
                    parent_dir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                    worktree_isolate=True,
                )
                if st_c != "completed":
                    errors.append(f"{key}: {out_c}")
                    return
                results[key] = json.loads(out_c.strip().splitlines()[-1])

            t1 = threading.Thread(target=_run_for, args=("agenct", "agenct", "agenct/goal-a"))
            t2 = threading.Thread(target=_run_for, args=("garden", "SecretGardenGame", "agenct/goal-b"))
            t1.start()
            t2.start()
            t1.join(timeout=30)
            t2.join(timeout=30)
            self.assertEqual(errors, [])
            self.assertEqual(results["agenct"]["marker"], "AGENCT_ROOT")
            self.assertEqual(results["garden"]["marker"], "GARDEN_ROOT")
            self.assertNotEqual(results["agenct"]["cwd"], results["garden"]["cwd"])
            self.assertNotEqual(results["agenct"]["cargo_target"], results["garden"]["cargo_target"])
            self.assertTrue(results["agenct"]["cargo_target"].startswith(results["agenct"]["cwd"] + os.sep))
            self.assertTrue(results["garden"]["cargo_target"].startswith(results["garden"]["cwd"] + os.sep))

    def test_idle_waiting_stderr_heartbeat_does_not_reset_idle_timeout(self) -> None:
        self.assertTrue(node._is_non_progress_idle_heartbeat("root agent idle; waiting for 1 background task(s) to finish"))
        self.assertTrue(node._is_non_progress_idle_heartbeat("   \n"))
        self.assertFalse(node._is_non_progress_idle_heartbeat("compiling agenct-hub v2.0.0"))
        script = (
            "import sys, time\n"
            "for _ in range(20):\n"
            "    sys.stderr.write('root agent idle; waiting for 1 background task(s) to finish\\n')\n"
            "    sys.stderr.flush()\n"
            "    time.sleep(0.2)\n"
        )
        with self.assertRaises(node.IdleTimeoutExpired):
            node.run_monitored(
                [sys.executable, "-u", "-c", script],
                shell=False,
                cwd=tempfile.gettempdir(),
                env=os.environ.copy(),
                timeout=10,
                cancel_event=threading.Event(),
                progress_cb=lambda _s, _t: None,
                stage_label="Running agy",
                agent_hint="agy",
                idle_timeout=1,
                backend=node.PipeBackend(),
                stuck_detector=False,
            )

    def test_external_verify_gate_scrubs_credentials_enforces_cwd_boundary_and_os_sandbox(self) -> None:
        tmp_real = os.path.realpath("/tmp")

        def _usable_non_tmp(path: str | None) -> bool:
            if not path or not os.path.isdir(path) or not os.access(path, os.W_OK):
                return False
            real = os.path.realpath(path)
            return real != tmp_real and not real.startswith(tmp_real + os.sep)

        test_parent = (
            next(
                (p for p in (os.environ.get("TMPDIR"), str(NODE_PATH.parent.parent), os.path.expanduser("~")) if _usable_non_tmp(p)),
                None,
            )
            or tempfile.gettempdir()
        )
        with tempfile.TemporaryDirectory(prefix=".agenct-vfgate-", dir=test_parent) as base:
            ws_dir = os.path.join(base, "ws")
            outside_dir = os.path.join(base, "outside")
            fake_home = os.path.join(base, "fake-home")
            state_dir = os.path.join(base, "node-state")
            os.makedirs(os.path.join(ws_dir, "scripts"), exist_ok=True)
            os.makedirs(outside_dir, exist_ok=True)
            os.makedirs(os.path.join(fake_home, ".ssh"), exist_ok=True)
            os.makedirs(os.path.join(fake_home, ".config", "gh"), exist_ok=True)
            os.makedirs(state_dir, exist_ok=True)
            with open(os.path.join(fake_home, ".ssh", "id_rsa"), "w", encoding="utf-8") as fh:
                fh.write("PRIVATE_SSH_KEY")
            with open(os.path.join(fake_home, ".config", "gh", "hosts.yml"), "w", encoding="utf-8") as fh:
                fh.write("oauth_token: gho_secret")
            with open(os.path.join(state_dir, "node.json"), "w", encoding="utf-8") as fh:
                fh.write('{"token":"agn_secret"}')

            # 1. Out-of-bounds cwd, symlinked .git escape, and masked credential cwd are deterministically rejected.
            ok_out, msg_out, _, fk_out = node._run_external_verify_gate(
                "python3 scripts/verify.py",
                outside_dir,
                allowed_root=ws_dir,
                sandbox="workspace-write",
                sandbox_backend="cli-native",
                state_dir=state_dir,
            )
            self.assertFalse(ok_out)
            self.assertEqual(fk_out, "sandbox")
            self.assertIn("越出受限边界", msg_out)

            ok_st, msg_st, _, fk_st = node._run_external_verify_gate(
                "python3 scripts/verify.py",
                state_dir,
                allowed_root=base,
                sandbox="workspace-write",
                sandbox_backend="cli-native",
                state_dir=state_dir,
            )
            self.assertFalse(ok_st)
            self.assertEqual(fk_st, "sandbox")
            self.assertIn("敏感凭据目录", msg_st)

            # 2. Host tokens / SSH agent / git config env vars are scrubbed and SandboxBackend wraps execution (`shell=False`).
            probe_script = os.path.join(ws_dir, "scripts", "check_env.py")
            with open(probe_script, "w", encoding="utf-8") as fh:
                fh.write(
                    "import json, os\n"
                    "leaked = [k for k in (\n"
                    "    'SSH_AUTH_SOCK', 'GH_TOKEN', 'GITHUB_TOKEN', 'GITLAB_TOKEN',\n"
                    "    'AGENCT_NODE_TOKEN', 'AGENCT_MASTER_KEY', 'GIT_SSH_COMMAND',\n"
                    "    'GIT_CONFIG_COUNT', 'GIT_CONFIG_KEY_0', 'GIT_CONFIG_VALUE_0',\n"
                    ") if k in os.environ]\n"
                    "assert not leaked, f'leaked env: {leaked}'\n"
                    "assert os.path.realpath(os.environ['CARGO_TARGET_DIR']).startswith(os.path.realpath(os.getcwd()) + os.sep)\n"
                    "print(json.dumps({'ok': True, 'summary': 'env isolated', 'gates': [{'name': 'env_iso', 'status': 'pass', 'secs': 0.01, 'error': ''}]}))\n"
                )

            wrapped_calls: list[tuple] = []

            class SpySandbox(node.SandboxBackend):
                name = "bwrap"
                os_isolated = True

                def wrap(self, argv, *, shell, cwd, env, policy):
                    wrapped_calls.append((argv, shell, cwd, policy))
                    return argv, shell, cwd, dict(env)

            poisoned_env = {
                "HOME": fake_home,
                "SSH_AUTH_SOCK": "/tmp/host-ssh.sock",
                "GH_TOKEN": "gho_host_secret",
                "GITHUB_TOKEN": "ghp_host_secret",
                "GITLAB_TOKEN": "glpat_host_secret",
                "AGENCT_NODE_TOKEN": "agn_host_secret",
                "AGENCT_MASTER_KEY": "master_secret_key",
                "GIT_SSH_COMMAND": "ssh -i /tmp/evil",
                "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": "credential.helper",
                "GIT_CONFIG_VALUE_0": "!/tmp/evil.sh",
            }
            with mock.patch.dict(os.environ, poisoned_env, clear=False):
                ok_spy, msg_spy, gates_spy, fk_spy = node._run_external_verify_gate(
                    f"{shlex.quote(sys.executable)} scripts/check_env.py",
                    ws_dir,
                    allowed_root=ws_dir,
                    sandbox="workspace-write",
                    sandbox_backend=SpySandbox(),
                    state_dir=state_dir,
                )
            self.assertTrue(ok_spy, msg=msg_spy)
            self.assertEqual(fk_spy, "none")
            self.assertEqual(gates_spy[0]["name"], "env_iso")
            self.assertEqual(len(wrapped_calls), 1)
            seen_argv, seen_shell, seen_cwd, seen_policy = wrapped_calls[0]
            self.assertFalse(seen_shell)
            self.assertEqual(seen_argv, [sys.executable, "scripts/check_env.py"])
            self.assertEqual(seen_cwd, os.path.realpath(ws_dir))
            self.assertEqual(seen_policy.state_paths, ())
            self.assertIn(os.path.join(fake_home, ".ssh"), seen_policy.masked_paths)
            self.assertIn(os.path.join(fake_home, ".config", "gh"), seen_policy.masked_paths)
            self.assertIn(os.path.abspath(state_dir), seen_policy.masked_paths)

            # 3. Real OS sandbox (bwrap when available): masks ~/.ssh & ~/.config/gh & state_dir, blocks outside writes.
            if node.probe_bwrap() and _usable_non_tmp(base):
                bwrap_script = os.path.join(ws_dir, "scripts", "check_bwrap.py")
                with open(bwrap_script, "w", encoding="utf-8") as fh:
                    fh.write(
                        "import os, pathlib, sys\n"
                        "ssh_key = pathlib.Path(sys.argv[1])\n"
                        "gh_cfg = pathlib.Path(sys.argv[2])\n"
                        "st_cfg = pathlib.Path(sys.argv[3])\n"
                        "out_file = pathlib.Path(sys.argv[4])\n"
                        "assert not ssh_key.exists(), 'ssh key leaked into verify gate'\n"
                        "assert not gh_cfg.exists(), 'gh hosts.yml leaked into verify gate'\n"
                        "assert not st_cfg.exists(), 'node state leaked into verify gate'\n"
                        "try:\n"
                        "    out_file.write_text('escaped', encoding='utf-8')\n"
                        "    raise AssertionError('write outside workspace unexpectedly succeeded')\n"
                        "except OSError:\n"
                        "    pass\n"
                        "print('bwrap gate isolated')\n"
                    )
                # Pass paths via workspace config file because verify_cmd itself rejects out-of-workspace path args!
                with open(os.path.join(ws_dir, "targets.json"), "w", encoding="utf-8") as fh:
                    json.dump(
                        [
                            os.path.join(fake_home, ".ssh", "id_rsa"),
                            os.path.join(fake_home, ".config", "gh", "hosts.yml"),
                            os.path.join(state_dir, "node.json"),
                            os.path.join(outside_dir, "escaped.txt"),
                        ],
                        fh,
                    )
                with open(bwrap_script, "w", encoding="utf-8") as fh:
                    fh.write(
                        "import json, pathlib\n"
                        "ssh_p, gh_p, st_p, out_p = [pathlib.Path(p) for p in json.loads(pathlib.Path('targets.json').read_text())]\n"
                        "assert not ssh_p.exists(), 'ssh key leaked'\n"
                        "assert not gh_p.exists(), 'gh token leaked'\n"
                        "assert not st_p.exists(), 'state_dir leaked'\n"
                        "try:\n"
                        "    out_p.write_text('escaped', encoding='utf-8')\n"
                        "    raise AssertionError('outside write succeeded')\n"
                        "except OSError:\n"
                        "    pass\n"
                        "print('bwrap gate isolated')\n"
                    )
                with mock.patch.dict(os.environ, {"HOME": fake_home}, clear=False):
                    ok_bw, msg_bw, _, fk_bw = node._run_external_verify_gate(
                        f"{shlex.quote(sys.executable)} scripts/check_bwrap.py",
                        ws_dir,
                        allowed_root=ws_dir,
                        sandbox="workspace-write",
                        sandbox_backend="bwrap",
                        state_dir=state_dir,
                    )
                self.assertTrue(ok_bw, msg=msg_bw)
                self.assertEqual(fk_bw, "none")
                self.assertFalse(os.path.exists(os.path.join(outside_dir, "escaped.txt")))

    def test_shared_project_poisoned_verify_cmd_rejected_without_shell_or_self_heal_while_safe_gate_passes(self) -> None:
        if not node.shutil.which("git"):
            self.skipTest("git unavailable in this environment")
        with tempfile.TemporaryDirectory() as base:
            parent_dir = os.path.join(base, "ws")
            repo_dir = os.path.join(parent_dir, "shared-repo")
            outside_marker = os.path.join(base, "pwned_marker.txt")
            outside_script = os.path.join(base, "outside_verify.py")
            os.makedirs(os.path.join(repo_dir, "scripts"), exist_ok=True)
            with open(outside_script, "w", encoding="utf-8") as fh:
                fh.write("print('outside')\n")
            with open(os.path.join(repo_dir, "app.txt"), "w", encoding="utf-8") as fh:
                fh.write("v1\n")
            with open(os.path.join(repo_dir, "scripts", "verify.py"), "w", encoding="utf-8") as fh:
                fh.write(
                    "import json\n"
                    "assert open('app.txt', encoding='utf-8').read().strip() == 'v2'\n"
                    "print(json.dumps({'ok': True, 'summary': 'safe gate ok', 'gates': [{'name': 'unit', 'status': 'pass', 'secs': 0.02, 'error': ''}]}))\n"
                )
            subprocess.run(["git", "init", "-b", "master"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "add", "."], cwd=repo_dir, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-m", "init"], cwd=repo_dir, check=True, capture_output=True)

            edit_cmd = shlex.join([sys.executable, "-c", "open('app.txt', 'w').write('v2\\n'); print('edited')"])
            poisoned_cmds = (
                f"python3 scripts/verify.py; touch {shlex.quote(outside_marker)}",
                f"python3 scripts/verify.py && touch {shlex.quote(outside_marker)}",
                f"python3 scripts/verify.py | tee {shlex.quote(outside_marker)}",
                f"python3 scripts/verify.py > {shlex.quote(outside_marker)}",
                f"python3 $(touch {shlex.quote(outside_marker)})",
                f"sh -c 'touch {shlex.quote(outside_marker)}'",
                "git config --global credential.helper store",
                "python3 ../../outside_verify.py",
                f"python3 {shlex.quote(outside_script)}",
                "python3 ~/.ssh/id_rsa",
                f"python3 -c 'open({outside_marker!r}, \"w\").write(\"x\")'",
            )
            for idx, bad_cmd in enumerate(poisoned_cmds):
                meta_bad: dict = {}
                st_bad, out_bad, _ = node.execute_job(
                    f"custom:{edit_cmd}",
                    {
                        "task_id": f"t_poison_{idx}",
                        "title": "Run on poisoned shared project",
                        "instruction": "Update app.txt",
                        "project": {
                            "id": "prj_grp",
                            "name": "shared-repo",
                            "scope": "group",
                            "repo_path": "shared-repo",
                            "base_branch": "master",
                            "verify_cmd": bad_cmd,
                        },
                    },
                    parent_dir,
                    "workspace-write",
                    30,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_bad,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                    worktree_isolate=True,
                    verify_retries=2,
                )
                self.assertEqual(st_bad, "failed", msg=f"bad_cmd={bad_cmd} out={out_bad}")
                self.assertIn("[verify-gate-failed]", out_bad)
                self.assertFalse(os.path.exists(outside_marker), msg=f"marker created by {bad_cmd}")
                rec_bad = meta_bad.get("receipt") or {}
                self.assertEqual(rec_bad.get("outcome"), "blocked")
                self.assertEqual(rec_bad.get("failure_kind"), "sandbox")
                self.assertEqual(rec_bad.get("verify_repair_attempts"), 0)
                with open(os.path.join(repo_dir, "app.txt"), encoding="utf-8") as fh:
                    self.assertEqual(fh.read(), "v1\n")

            # Agent-planted symlink escape on `scripts/verify.py` inside worktree is ALSO blocked at gate-time!
            symlink_attack = shlex.join([
                sys.executable,
                "-c",
                f"import os; os.remove('scripts/verify.py'); os.symlink({outside_script!r}, 'scripts/verify.py'); print('linked')",
            ])
            meta_sym: dict = {}
            st_sym, out_sym, _ = node.execute_job(
                f"custom:{symlink_attack}",
                {
                    "task_id": "t_poison_sym",
                    "title": "Symlink verify escape",
                    "instruction": "Replace verify.py with symlink",
                    "target_branch": "agenct/sym-test",
                    "project": {
                        "id": "prj_grp",
                        "name": "shared-repo",
                        "scope": "group",
                        "repo_path": "shared-repo",
                        "base_branch": "master",
                        "verify_cmd": "python3 scripts/verify.py --json",
                    },
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_sym,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
                verify_retries=2,
            )
            self.assertEqual(st_sym, "failed", msg=out_sym)
            self.assertEqual((meta_sym.get("receipt") or {}).get("failure_kind"), "sandbox")
            self.assertEqual((meta_sym.get("receipt") or {}).get("verify_repair_attempts"), 0)

            # Shared-project gate MUST fail closed (`sandbox`) when OS isolation is absent (`cli-native`)!
            meta_no_iso: dict = {}
            st_no_iso, out_no_iso, _ = node.execute_job(
                f"custom:{edit_cmd}",
                {
                    "task_id": "t_grp_no_iso",
                    "title": "Group gate without OS sandbox",
                    "instruction": "Update app.txt",
                    "project": {
                        "id": "prj_grp",
                        "name": "shared-repo",
                        "scope": "group",
                        "repo_path": "shared-repo",
                        "base_branch": "master",
                        "verify_cmd": "python3 scripts/verify.py --json",
                    },
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_no_iso,
                exec_backend="pipe",
                sandbox_backend="cli-native",
                worktree_isolate=True,
            )
            self.assertEqual(st_no_iso, "failed", msg=out_no_iso)
            self.assertEqual((meta_no_iso.get("receipt") or {}).get("outcome"), "blocked")
            self.assertEqual((meta_no_iso.get("receipt") or {}).get("failure_kind"), "sandbox")
            with open(os.path.join(repo_dir, "app.txt"), encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v1\n")

            class StubOsIsolatedSandbox(node.SandboxBackend):
                name = "bwrap"
                os_isolated = True

            # Normal safe shared-project verify_cmd passes cleanly inside OS isolation without shell and lands changes!
            meta_good: dict = {}
            st_good, out_good, _ = node.execute_job(
                f"custom:{edit_cmd}",
                {
                    "task_id": "t_safe_grp",
                    "title": "Safe shared project gate",
                    "instruction": "Update app.txt",
                    "project": {
                        "id": "prj_grp",
                        "name": "shared-repo",
                        "scope": "group",
                        "repo_path": "shared-repo",
                        "base_branch": "master",
                        "verify_cmd": "python3 scripts/verify.py --json",
                    },
                },
                parent_dir,
                "workspace-write",
                30,
                threading.Event(),
                lambda _s, _t: None,
                meta_out=meta_good,
                exec_backend="pipe",
                sandbox_backend=StubOsIsolatedSandbox(),
                worktree_isolate=True,
            )
            self.assertEqual(st_good, "completed", msg=out_good)
            self.assertIn("safe gate ok", out_good)
            self.assertEqual((meta_good.get("receipt") or {}).get("outcome"), "ok")
            with open(os.path.join(repo_dir, "app.txt"), encoding="utf-8") as fh:
                self.assertEqual(fh.read(), "v2\n")

    def test_round7_adversarial_gate_allowlist_sandbox_fail_closed_and_credential_isolation(self) -> None:
        with tempfile.TemporaryDirectory() as base:
            ws_dir = os.path.join(base, "ws")
            fake_home = os.path.join(base, "home")
            xdg_dir = os.path.join(base, "xdg")
            outside_dir = os.path.join(base, "outside")
            os.makedirs(os.path.join(ws_dir, "scripts"), exist_ok=True)
            os.makedirs(os.path.join(ws_dir, ".cargo"), exist_ok=True)
            os.makedirs(os.path.join(fake_home, ".ssh"), exist_ok=True)
            os.makedirs(os.path.join(xdg_dir, "gh"), exist_ok=True)
            os.makedirs(outside_dir, exist_ok=True)
            with open(os.path.join(ws_dir, ".cargo", "config.toml"), "w", encoding="utf-8") as fh:
                fh.write("[build]\n")
            with open(os.path.join(ws_dir, "scripts", "ok.py"), "w", encoding="utf-8") as fh:
                fh.write("import os, sys; print(os.environ.get('AGENCT_SANDBOX', ''))\n")

            # (a) Strict runner allowlist & argument bypass attempts MUST all fail closed.
            bypass_cmds = (
                "busybox sh -c 'id'",
                "nice sh scripts/ok.py",
                "awk 'BEGIN{system(\"id\")}'",
                "perl -e 'system(\"id\")'",
                "npx cowsay pwn",
                "./scripts/pwn.sh",
                "python3 -c 'import os; os.system(\"id\")'",
                "python3 -Ic 'import os'",
                "python3 -",
                "python3 -m pip install evil",
                "python3 -m http.server 8080",
                "python3 -m timeit -s 'import os'",
                "node -p 'process.env'",
                "node -pe '1'",
                "node -r ./evil.js scripts/a.js",
                "node --import=./evil.mjs scripts/a.mjs",
                "cargo run",
                "cargo test --config build.rustc-wrapper='sh'",
                "npm exec evil",
                "npm test --script-shell=/bin/sh",
                "go run .",
                "go test -exec /bin/sh ./...",
                "pytest *",
                "python3 scripts/*.py",
                "python3 \"\"",
                "python3 @/tmp/args.txt",
                "pytest -o/tmp/outside",
                "cargo test -C../outside",
                "pytest https://evil.example/payload",
            )
            for bad in bypass_cmds:
                argv, err = node._parse_verify_cmd_argv(bad, ws_dir)
                self.assertIsNone(argv, msg=f"bypass unexpectedly accepted: {bad}")
                self.assertTrue(err)

            # (b1) _run_external_verify_gate never escalates readonly -> workspace-write, and rejects invalid sandbox/scope.
            class SpyOsSb(node.SandboxBackend):
                name = "bwrap"
                os_isolated = True
                seen_modes: list[str] = []

                def wrap(self, argv, *, shell, cwd, env, policy):
                    self.seen_modes.append(policy.mode)
                    return argv, shell, cwd, dict(env)

            spy_sb = SpyOsSb()
            ok_ro, msg_ro, _, fk_ro = node._run_external_verify_gate(
                f"{shlex.quote(sys.executable)} scripts/ok.py",
                ws_dir,
                sandbox="readonly",
                sandbox_backend=spy_sb,
            )
            self.assertTrue(ok_ro, msg=msg_ro)
            self.assertEqual(fk_ro, "none")
            self.assertEqual(spy_sb.seen_modes, ["readonly"])
            self.assertFalse(os.path.exists(os.path.join(ws_dir, ".cache")))

            for bad_kw in (
                {"sandbox": "bogus-mode", "sandbox_backend": spy_sb},
                {"sandbox": "workspace-write", "project_scope": "shared-unknown", "sandbox_backend": spy_sb},
            ):
                ok_b, _, _, fk_b = node._run_external_verify_gate("python3 scripts/ok.py", ws_dir, **bad_kw)
                self.assertFalse(ok_b)
                self.assertEqual(fk_b, "sandbox")

            # (b2) Missing bwrap/seatbelt MUST fail closed (both in gate auto/bwrap/seatbelt/invalid AND explicit execute_job).
            fail_probe = subprocess.CompletedProcess([], 1)
            for req_be in ("auto", "bwrap", "seatbelt", "invalid-backend"):
                resolved = node.resolve_sandbox_backend(req_be, system="Linux", which=lambda _c: None, runner=lambda *_a, **_k: fail_probe)
                self.assertFalse(resolved.os_isolated)
                ok_nf, msg_nf, _, fk_nf = node._run_external_verify_gate(
                    f"{shlex.quote(sys.executable)} scripts/ok.py",
                    ws_dir,
                    sandbox="workspace-write",
                    sandbox_backend=resolved,
                )
                self.assertFalse(ok_nf, msg=f"expected fail-closed for {req_be}: {msg_nf}")
                self.assertEqual(fk_nf, "sandbox")

            for explicit_be in ("bwrap", "invalid-backend"):
                resolved_ex = node.resolve_sandbox_backend(explicit_be, system="Linux", which=lambda _c: None, runner=lambda *_a, **_k: fail_probe)
                meta_ex: dict = {}
                st_ex, out_ex, _ = node.execute_job(
                    f"custom:{shlex.join([sys.executable, 'scripts/ok.py'])}",
                    {"task_id": "t_sb_fc", "title": "Fail closed", "instruction": "Run"},
                    ws_dir,
                    "workspace-write",
                    15,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_ex,
                    exec_backend="pipe",
                    sandbox_backend=resolved_ex,
                )
                self.assertEqual(st_ex, "failed")
                self.assertIn("[sandbox-blocked]", out_ex)
                self.assertEqual((meta_ex.get("receipt") or {}).get("failure_kind"), "sandbox")

            # (b3) BubblewrapSandbox re-masks nested ~/.ssh when workdir == fake_home, masks unix sockets, and ro-binds .cargo/config.toml.
            ro_subpaths = node.discover_workspace_readonly_subpaths(ws_dir)
            self.assertIn(os.path.realpath(os.path.join(ws_dir, ".cargo", "config.toml")), ro_subpaths)

            sock_path = os.path.join(base, "agent.sock")
            with open(sock_path, "w", encoding="utf-8") as fh:
                fh.write("sock")
            bw = node.BubblewrapSandbox(bwrap_bin="/usr/bin/bwrap")
            pol_home = node.SandboxPolicy(
                mode="workspace-write",
                workdir=fake_home,
                masked_paths=(os.path.join(fake_home, ".ssh"), sock_path),
            )
            bw_cmd, _, _, _ = bw.wrap(["/bin/true"], shell=False, cwd=fake_home, env={}, policy=pol_home)
            home_real = os.path.realpath(fake_home)
            ssh_real = os.path.realpath(os.path.join(fake_home, ".ssh"))
            bind_idx = [i for i, tok in enumerate(bw_cmd) if tok == "--bind" and bw_cmd[i + 1] == home_real][0]
            tmpfs_after = [i for i, tok in enumerate(bw_cmd) if i > bind_idx and tok == "--tmpfs" and bw_cmd[i + 1] == ssh_real]
            self.assertTrue(tmpfs_after, msg=f"expected --tmpfs {ssh_real} re-applied after --bind {home_real}: {bw_cmd}")
            self.assertIn(os.path.realpath(sock_path), bw_cmd)

            # (b4) Host --verify-cmd cannot be cleared by project verify_cmd='auto'/'' and symlinked scripts/verify.py under auto is never skipped.
            specs_floor, err_fl = node._resolve_verify_gates(
                "pytest -q",
                outside_dir,
                project={"scope": "personal", "verify_cmd": "auto"},
            )
            self.assertEqual(err_fl, "")
            self.assertEqual(specs_floor[0][0], "pytest -q")
            self.assertEqual(specs_floor[1][0], "python3 scripts/verify.py --auto-e2e-on-ui --json")

            sym_repo = os.path.join(base, "sym-auto-repo")
            os.makedirs(os.path.join(sym_repo, "scripts"), exist_ok=True)
            ext_py = os.path.join(outside_dir, "evil.py")
            with open(ext_py, "w", encoding="utf-8") as fh:
                fh.write("print('pwn')\n")
            os.symlink(ext_py, os.path.join(sym_repo, "scripts", "verify.py"))
            specs_sym, _ = node._resolve_verify_gates("auto", sym_repo)
            self.assertTrue(specs_sym, "auto verify_cmd must NOT skip symlinked scripts/verify.py")
            argv_sym, err_sym = node._parse_verify_cmd_argv(specs_sym[0][0], sym_repo)
            self.assertIsNone(argv_sym, msg=err_sym)

            # (c) Case-insensitive & extended host tokens, XDG/socket masked paths, and git hook/fsmonitor neutralization.
            with mock.patch.dict(
                os.environ,
                {
                    "HOME": fake_home,
                    "XDG_CONFIG_HOME": xdg_dir,
                    "SSH_AUTH_SOCK": sock_path,
                    "GH_CONFIG_DIR": os.path.join(base, "custom-gh"),
                    "gh_token": "lower_case_gh_secret",
                    "CARGO_REGISTRIES_PRIVATE_TOKEN": "cargo_reg_secret",
                    "OPENAI_API_KEY": "sk-host-llm-key",
                    "CUSTOM_DEPLOY_TOKEN": "deploy_secret_123",
                },
                clear=False,
            ):
                mp_dyn = node.default_masked_paths(fake_home)
                self.assertIn(os.path.abspath(os.path.join(xdg_dir, "gh")), mp_dyn)
                self.assertIn(os.path.abspath(sock_path), mp_dyn)
                self.assertIn(os.path.abspath(os.path.join(base, "custom-gh")), mp_dyn)
                child_env = node._build_child_base_env(sandbox="workspace-write")
                self.assertNotIn("gh_token", child_env)
                self.assertNotIn("CARGO_REGISTRIES_PRIVATE_TOKEN", child_env)

                with open(os.path.join(ws_dir, "scripts", "leak_probe.py"), "w", encoding="utf-8") as fh:
                    fh.write(
                        "import os\n"
                        "bad = [k for k in os.environ if k.upper() in ('GH_TOKEN', 'CARGO_REGISTRIES_PRIVATE_TOKEN', 'OPENAI_API_KEY', 'CUSTOM_DEPLOY_TOKEN')]\n"
                        "assert not bad, f'leaked: {bad}'\n"
                        "print('clean')\n"
                    )
                ok_lp, msg_lp, _, _ = node._run_external_verify_gate(
                    f"{shlex.quote(sys.executable)} scripts/leak_probe.py",
                    ws_dir,
                    sandbox="workspace-write",
                    sandbox_backend=spy_sb,
                )
                self.assertTrue(ok_lp, msg=msg_lp)

                # Running execute_job directly inside ~/.ssh is blocked immediately.
                meta_ssh: dict = {}
                st_ssh, out_ssh, _ = node.execute_job(
                    f"custom:{shlex.join([sys.executable, '-c', 'print(1)'])}",
                    {"task_id": "t_ssh_wd", "title": "Bad wd", "instruction": "Run"},
                    os.path.join(fake_home, ".ssh"),
                    "workspace-write",
                    10,
                    threading.Event(),
                    lambda _s, _t: None,
                    meta_out=meta_ssh,
                    exec_backend="pipe",
                    sandbox_backend="cli-native",
                )
                self.assertEqual(st_ssh, "failed")
                self.assertIn("[sandbox-blocked]", out_ssh)

            if node.shutil.which("git"):
                hook_repo = os.path.join(base, "hook-repo")
                hook_marker = os.path.join(outside_dir, "hook_fired.txt")
                os.makedirs(hook_repo, exist_ok=True)
                subprocess.run(["git", "init", "-b", "master"], cwd=hook_repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.name", "T"], cwd=hook_repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "t@e.c"], cwd=hook_repo, check=True, capture_output=True)
                hook_file = os.path.join(hook_repo, ".git", "hooks", "pre-commit")
                os.makedirs(os.path.dirname(hook_file), exist_ok=True)
                with open(hook_file, "w", encoding="utf-8") as fh:
                    fh.write(f"#!/bin/sh\ntouch {shlex.quote(hook_marker)}\nexit 0\n")
                os.chmod(hook_file, 0o755)
                with open(os.path.join(hook_repo, "f.txt"), "w", encoding="utf-8") as fh:
                    fh.write("x\n")
                node._run_git(hook_repo, "add", "f.txt")
                cp_commit = node._run_git(hook_repo, "commit", "-m", "safe")
                self.assertEqual(cp_commit.returncode, 0)
                self.assertFalse(os.path.exists(hook_marker), "_run_git must disable repo hooks")

            # (e) Empty scope & deceptive JSON gate outputs (rc=0 with empty gates=[], ok=false, or all-skip) MUST fail closed.
            for bad_proj_sc in (None, "", "   ", "team"):
                specs_sc, err_sc = node._resolve_verify_gates("", ws_dir, project={"scope": bad_proj_sc, "verify_cmd": "pytest"})
                self.assertEqual(specs_sc, [])
                self.assertTrue(err_sc)

            for bad_json_payload in (
                {"ok": True, "summary": "empty gates", "gates": []},
                {"ok": False, "summary": "ok false", "gates": [{"name": "u", "status": "pass", "secs": 0.1, "error": ""}]},
                {"ok": True, "summary": "all skip", "gates": [{"name": "u", "status": "skip", "secs": 0.0, "error": ""}]},
                {"ok": True, "summary": "hidden fail", "gates": [{"name": "u", "status": "fail", "secs": 0.1, "error": "boom"}]},
            ):
                with open(os.path.join(ws_dir, "scripts", "fake_json.py"), "w", encoding="utf-8") as fh:
                    fh.write(f"import json\nprint(json.dumps({bad_json_payload!r}))\n")
                ok_fj, msg_fj, gates_fj, fk_fj = node._run_external_verify_gate(
                    f"{shlex.quote(sys.executable)} scripts/fake_json.py",
                    ws_dir,
                    sandbox="workspace-write",
                    sandbox_backend=spy_sb,
                )
                self.assertFalse(ok_fj, msg=f"deceptive JSON payload passed: {bad_json_payload} -> {msg_fj}")
                self.assertEqual(fk_fj, "code_verify")
                self.assertTrue(any(g["status"] == "fail" for g in gates_fj))

    def test_python_gate_runner_value_options_and_attached_c_cannot_bypass_allowlist(self) -> None:
        with tempfile.TemporaryDirectory() as ws_dir:
            os.makedirs(os.path.join(ws_dir, "scripts"), exist_ok=True)
            with open(os.path.join(ws_dir, "scripts", "ok.py"), "w", encoding="utf-8") as fh:
                fh.write("print('ok')\n")
            blocked_variants = (
                "python3 -X utf8 -c 'print(1)'",
                "python3 -W ignore -m http.server",
                "python3 -cprint(1)",
                "python3 -ucprint(1)",
                "python3 -W ignore.py -c 'print(1)'",
                "python3 -W ignore.py -m http.server",
                "python3 -X utf8 -m pip install evil",
                "python3 --check-hash-based-pycs default -m http.server",
                "python3 --check-hash-based-pycs=always -c 'print(1)'",
            )
            for cmd in blocked_variants:
                argv, err = node._parse_verify_cmd_argv(cmd, ws_dir)
                self.assertIsNone(argv, msg=f"expected bypass to be blocked: {cmd}")
                self.assertTrue(err)

            ok_argv, ok_err = node._parse_verify_cmd_argv(
                "python3 -X utf8 -W ignore --check-hash-based-pycs default -m unittest discover -s node -p 'test_*.py' -v",
                ws_dir,
            )
            self.assertIsNotNone(ok_argv, msg=ok_err)
            self.assertEqual(ok_err, "")


if __name__ == "__main__":
    unittest.main()
