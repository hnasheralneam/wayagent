#!/usr/bin/env python3
"""Controlled A/B benchmark runner: wayagent vs regular Xvfb desktop across models.

Tracks exact input/output/reasoning/cache tokens, LLM step count, tool calls, latency, and pass rate.
"""
import argparse
import contextlib
import uuid
import json
import os
import re
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import threading
import time
from pathlib import Path

VM_HOST = os.environ.get("WAYAGENT_BENCH_HOST", "sysadmin@10.0.0.223")
SSH_OPTS = ["-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR"]
BENCH_MODE = os.environ.get("WAYAGENT_BENCH_MODE", "ssh")
PODMAN_IMAGE = os.environ.get("WAYAGENT_BENCH_IMAGE", "localhost/wayagent-bench:latest")

DEFAULT_MODELS = [
    "opencode/nemotron-3.5-lightning-free",
    "opencode/nemotron-3.5-super-vl-free",
    "opencode/mimo-v2.6-flash-free",
    "opencode/deepseek-v4.1-flash-free",
]

# Set in the environment of each run, to find all of its processes.
RUN_TAG = "WAYAGENT_BENCH_RUN"


def ssh_run(cmd: str, timeout: int = 30) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["ssh", *SSH_OPTS, VM_HOST, cmd],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def podman_exec(container: str, cmd: str, timeout: int = 30) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["podman", "exec", container, "/bin/sh", "-lc", cmd],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def grade_task(task: dict, out_file: str, exec_fn=None) -> tuple[bool, str]:
    if task.get("artifact"):
        from campaign import grade_artifact
        return grade_artifact(task["artifact"], out_file, exec_fn=exec_fn)
    collect = task.get("collect", f"cat {out_file}")
    res = (exec_fn or ssh_run)(f"({collect}) 2>/dev/null || echo __MISSING__")
    res.check_returncode()
    content = res.stdout.strip()
    if content == "__MISSING__":
        return False, "output file not created"
    if "expected_exact" in task:
        ok = content == task["expected_exact"]
        return ok, f"got={content!r}"
    if "expected_json" in task:
        try:
            parsed = json.loads(content)
            ok = parsed == task["expected_json"]
            return ok, f"got={parsed}"
        except Exception as exc:
            return False, f"invalid json ({exc}): {content!r}"
    return False, "no grader configured"


# Runs are limited in standard seconds: the time desktop tools really took, plus
# generated tokens (output and reasoning) at this rate. The speed of the endpoint
# that serves the model therefore does not affect the result.
REFERENCE_TOKENS_PER_S = 100
# Real-time backstop for a stalled endpoint or tool: a route that sustains 10 tokens/s
# never reaches it before the standard limit.
WALL_FACTOR = 10
FIRST_ANSWER_S = 120


def step_cost(ev: dict) -> tuple[float, int]:
    """Desktop seconds and generated tokens that one OpenCode event adds."""
    part = ev.get("part") or {}
    if ev.get("type") == "tool_use":
        span = (part.get("state") or {}).get("time") or {}
        if span.get("start") and span.get("end"):
            return max(0, span["end"] - span["start"]) / 1000, 0
    elif ev.get("type") == "step_finish":
        tok = part.get("tokens") or {}
        return 0.0, int(tok.get("output") or 0) + int(tok.get("reasoning") or 0)
    return 0.0, 0


def opencode_db() -> Path:
    data = os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share"
    return Path(data) / "opencode/opencode.db"


def with_real_start(ev: dict, db: Path) -> dict:
    """Let a tool event start when the tool did.

    The event says when the model began to write the call. That is already counted as
    generated tokens, and takes long on a slow endpoint. Only OpenCode's database has both.
    """
    part = ev.get("part") or {}
    span = (part.get("state") or {}).get("time") or {}
    if ev.get("type") != "tool_use" or not span.get("start") or not part.get("id"):
        return ev
    query = """select json_extract(data, '$.time.ran') from session_part
        where session_id = ? and json_extract(data, '$.id') = ?"""
    for _ in range(20):
        with contextlib.closing(sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=10)) as con:
            row = con.execute(query, (ev.get("sessionID"), part["id"])).fetchone()
        if row and row[0]:
            span["start"] = row[0]
            return ev
        time.sleep(0.05)
    # A call that was refused before it ran took no time.
    if part["state"].get("status") == "error":
        span["start"] = span.get("end")
        return ev
    raise RuntimeError("OpenCode did not record when the tool started")


def standard_seconds(desktop_s: float, generated: int) -> float:
    return desktop_s + generated / REFERENCE_TOKENS_PER_S


def wait_for_tools(mcp_cmd: list[str]) -> None:
    """Have the desktop's tool server answer once. OpenCode waits only a few seconds for it
    and then sends the task without any tools, which a first start from a cold disk exceeds."""
    hello = {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}},
    }
    answer = subprocess.run(mcp_cmd, input=json.dumps(hello) + "\n", capture_output=True, text=True, timeout=60)
    if '"result"' not in answer.stdout:
        raise RuntimeError(f"the desktop's tools do not answer: {answer.stderr[-300:]}")


def tagged(tag: str) -> list[int]:
    """The processes of one run. OpenCode's server has its own session, and can outlive OpenCode."""
    found = []
    for environ in Path("/proc").glob("[0-9]*/environ"):
        try:
            if f"{RUN_TAG}={tag}".encode() in environ.read_bytes().split(b"\0"):
                found.append(int(environ.parent.name))
        except OSError:
            continue
    return found


def describe(pids: list[int]) -> str:
    """What the processes wait for, to explain a run that never started."""
    out = []
    for pid in pids:
        proc = Path(f"/proc/{pid}")
        try:
            name = proc.joinpath("cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")[:80]
            threads = [
                f"{(t / 'comm').read_text().strip()}:{(t / 'wchan').read_text()}" for t in proc.glob("task/*")
            ]
            out.append(f"  {pid} {name} [{' '.join(threads)}]")
        except OSError:
            continue
    return "\n".join(out)


def run_agent(cmd: list[str], cwd: str, limit_s: float) -> tuple[str, int | None, str | None]:
    """Run OpenCode until it ends or a finished step takes it past the limit.

    Returns its output, its exit code and why it was stopped: None, "limit" or "wall".
    """
    tag = uuid.uuid4().hex
    proc = subprocess.Popen(
        cmd, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        env={**os.environ, RUN_TAG: tag},
    )
    stopped = []

    def wall():
        stopped.append("wall")
        proc.kill()

    def no_answer():
        try:
            print(f"no first answer; processes:\n{describe(tagged(tag))}", flush=True)
        finally:
            wall()

    db = opencode_db()
    timer = threading.Timer(limit_s * WALL_FACTOR, wall)
    timer.start()
    # An endpoint can lose a request; the run then waits for ever.
    first_answer = threading.Timer(FIRST_ANSWER_S, no_answer)
    first_answer.start()
    lines, desktop, generated = [], 0.0, 0
    try:
        for line in proc.stdout:
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            if not isinstance(ev, dict):
                continue
            lines.append(json.dumps(with_real_start(ev, db)) + "\n")
            d, g = step_cost(ev)
            desktop, generated = desktop + d, generated + g
            if ev.get("type") == "step_finish":
                first_answer.cancel()
            if ev.get("type") == "step_finish" and standard_seconds(desktop, generated) > limit_s:
                stopped.append("limit")
                proc.kill()
                break
        returncode = proc.wait()
    finally:
        timer.cancel()
        first_answer.cancel()
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        for pid in tagged(tag):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
        proc.stdout.close()
    return "".join(lines), returncode, stopped[0] if stopped else None


def parse_opencode_json(stdout: str) -> dict:
    metrics = {
        "steps": 0,
        "tool_calls": 0,
        "input_tokens": 0,
        "output_tokens": 0,
        "reasoning_tokens": 0,
        "cache_read_tokens": 0,
        "total_tokens": 0,
    }
    metrics.update(counter_version=2,screenshots=0,semantic=0,coordinates=0,stale=0,tool_errors=0,first_tool_s=None,provider_error=False)
    metrics.update(desktop_s=0.0,generated_tokens=0,standard_s=0.0,work_s=0.0)
    start=None
    used_tool=False
    for line in stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        t = ev.get("type")
        d, g = step_cost(ev)
        metrics["desktop_s"] += d
        metrics["generated_tokens"] += g
        if t=="error":
            metrics["provider_error"]=True
        if start is None:
            start=ev.get("timestamp")
        if t == "tool_use":
            part=ev.get("part",{})
            tool=part.get("tool","")
            state=part.get("state",{})
            code=state.get("input",{}).get("code","")
            metrics["screenshots"]+=len(re.findall(r"(?:desktop_snapshot|computer_screenshot)\b",code))
            metrics["semantic"]+=len(re.findall(r"(?:desktop_state|ref_id)\b",code))
            metrics["coordinates"]+=len(re.findall(r"(?:computer_click|computer_drag|click_xy)\b",code))
            metrics["screenshots"]+=tool.endswith(("desktop_snapshot","computer_screenshot"))
            metrics["semantic"]+=tool.endswith("desktop_state")
            metrics["coordinates"]+=tool.endswith(("computer_click","computer_drag"))
            for action in state.get("input",{}).get("actions",[]) or []:
                if isinstance(action,dict):
                    metrics["semantic"]+="ref_id" in action
                    metrics["coordinates"]+="x" in action or "x1" in action
            metrics["stale"]+="ERR_STALE_STATE" in str(state.get("output",""))
            metrics["tool_errors"]+=state.get("status")=="error"
            if start and metrics["first_tool_s"] is None and state.get("status")=="completed":
                metrics["first_tool_s"]=(ev["timestamp"]-start)/1000
            metrics["tool_calls"] += 1
            used_tool = True
        elif t == "step_finish":
            metrics["steps"] += 1
            if used_tool:
                metrics["work_s"] = standard_seconds(metrics["desktop_s"], metrics["generated_tokens"])
            used_tool = False
            tok = (ev.get("part") or {}).get("tokens") or {}
            inp = int(tok.get("input") or 0)
            out = int(tok.get("output") or 0)
            reas = int(tok.get("reasoning") or 0)
            cache = int((tok.get("cache") or {}).get("read") or 0)
            metrics["input_tokens"] += inp
            metrics["output_tokens"] += out
            metrics["reasoning_tokens"] += reas
            metrics["cache_read_tokens"] += cache
            metrics["total_tokens"] += inp + out + reas
    metrics["standard_s"] = standard_seconds(metrics["desktop_s"], metrics["generated_tokens"])
    for k in ("desktop_s", "standard_s", "work_s"):
        metrics[k] = round(metrics[k], 2)
    return metrics


def run_single(
    backend: str,
    model: str,
    task: dict,
    limit_s: int,
    disp_num: int,
    mode: str | None = None,
    podman_image: str | None = None,
) -> dict:
    run_mode = mode or BENCH_MODE
    image = podman_image or PODMAN_IMAGE
    run_id = "ab-" + uuid.uuid4().hex
    disp_num = 10000 + int(uuid.uuid4().hex[:4], 16) % 40000
    rt_dir = "/home/wayagent/rt" if run_mode == "podman" else f"/tmp/{run_id}"
    ext = Path(task["output_file"]).suffix
    out_file = f"/tmp/{run_id}-out{ext}"
    prompt_key = "prompt_" + backend
    prompt = task[prompt_key].format(out=out_file)

    cleanup_pids = []
    container_name = None
    exec_fn = ssh_run

    try:
        if run_mode == "podman":
            container_name = f"wayagent-bench-{run_id[:16]}"
            exec_fn = lambda cmd, timeout=30: podman_exec(container_name, cmd, timeout=timeout)
            if backend == "wayagent":
                sock_path = f"{rt_dir}/wayagent.sock"
                start_res = subprocess.run(
                    [
                        "podman", "run", "-d", "--rm",
                        "--name", container_name,
                        f"--shm-size={task.get('shm', '256m')}",
                        "-e", f"XDG_RUNTIME_DIR={rt_dir}",
                        image,
                        "--runtime-dir", rt_dir,
                        "--wayland-display", "wayagent-0",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                start_res.check_returncode()
                for _ in range(50):
                    if "OK" in exec_fn(f"test -S {sock_path} && echo OK || echo WAIT").stdout:
                        break
                    time.sleep(0.15)
                else:
                    raise RuntimeError("wayagent socket did not become ready in container")
                mcp_cmd = [
                    "podman", "exec", "-i", container_name,
                    "/usr/local/bin/wayagent-mcp",
                    "--transport", "stdio", "--socket", sock_path,
                ]
                mcp_name = "wayagent"
            else:
                display = ":99"
                start_res = subprocess.run(
                    [
                        "podman", "run", "-d", "--rm",
                        "--name", container_name,
                        f"--shm-size={task.get('shm', '256m')}",
                        "-e", f"XDG_RUNTIME_DIR={rt_dir}",
                        "--entrypoint", "/bin/sh",
                        image,
                        "-lc", f"mkdir -p {rt_dir} && chmod 700 {rt_dir} && sleep infinity",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                start_res.check_returncode()
                if backend == "playwright":
                    mcp_cmd = [
                        "podman", "exec", "-i", container_name,
                        "playwright-mcp", "--headless", "--isolated", "--no-sandbox",
                        "--executable-path", "/usr/bin/chromium", "--viewport-size", "1280x720",
                        "--allow-unrestricted-file-access",
                    ]
                    mcp_name = "browser"
                else:
                    exec_fn(
                        f"nohup Xvfb {display} -screen 0 1280x720x24 -nolisten tcp >/tmp/xvfb.log 2>&1 </dev/null & "
                        f"sleep 0.4; "
                        f"nohup env DISPLAY={display} openbox >/tmp/ob.log 2>&1 </dev/null & "
                        f"sleep 0.4"
                    ).check_returncode()
                    mcp_cmd = [
                        "podman", "exec", "-i", container_name,
                        "python3", "/home/sysadmin/wayagent/benchmarks/regular_desktop_mcp.py",
                        "--display", display,
                    ]
                    mcp_name = "computer"
        elif backend == "wayagent":
            sock_path = f"{rt_dir}/wayagent.sock"
            start_cmd = (
                f"rm -f {out_file}; rm -rf {rt_dir}; mkdir -p {rt_dir} && chmod 700 {rt_dir}; "
                f"nohup env -u DISPLAY -u WAYLAND_DISPLAY "
                f"/home/sysadmin/wayagent/target/debug/wayagentd "
                f"--runtime-dir {rt_dir} --wayland-display wayagent-0 "
                f">{rt_dir}/wayagentd.log 2>&1 </dev/null & echo $!"
            )
            dpid = ssh_run(start_cmd).stdout.strip().splitlines()[-1]
            cleanup_pids.append(dpid)
            for _ in range(40):
                if "OK" in ssh_run(f"test -S {sock_path} && echo OK || echo WAIT").stdout:
                    break
                time.sleep(0.15)
            mcp_cmd = [
                "ssh", *SSH_OPTS, VM_HOST,
                "/home/sysadmin/wayagent/target/debug/wayagent-mcp",
                "--transport", "stdio", "--socket", sock_path,
            ]
            mcp_name = "wayagent"
        else:
            display = f":{disp_num}"
            start_cmd = (
                f"rm -f {out_file}; rm -rf {rt_dir}; mkdir -p {rt_dir}; "
                f"nohup Xvfb {display} -screen 0 1280x720x24 -nolisten tcp >{rt_dir}/xvfb.log 2>&1 </dev/null & XPID=$!; "
                f"sleep 0.4; "
                f"nohup env DISPLAY={display} openbox >{rt_dir}/ob.log 2>&1 </dev/null & OPID=$!; "
                f"echo \"$XPID $OPID\""
            )
            pids_line = ssh_run(start_cmd).stdout.strip().splitlines()[-1]
            cleanup_pids.extend(pids_line.split())
            time.sleep(0.4)
            mcp_cmd = [
                "ssh", *SSH_OPTS, VM_HOST,
                "python3", "/home/sysadmin/wayagent/benchmarks/regular_desktop_mcp.py",
                "--display", display,
            ]
            mcp_name = "computer"

        if task.get("setup"):
            exec_fn(task["setup"].replace("{out}", out_file)).check_returncode()
        wait_for_tools(mcp_cmd)

        workdir = tempfile.mkdtemp(prefix=f"oc-{run_id}-")
        try:
            oc_cfg = {
                "$schema": "https://opencode.ai/config.json",
                "mcp": {
                    mcp_name: {
                        "type": "local",
                        "command": mcp_cmd,
                        "enabled": True,
                    }
                },
                # Only the desktop under test. OpenCode's own tools include shell automations,
                # sessions and file access on the host. The last matching rule wins.
                "permission": {
                    "*": "deny",
                    "execute": "allow",
                    f"{mcp_name}_*": "allow",
                },
            }
            with open(os.path.join(workdir, "opencode.json"), "w", encoding="utf-8") as f:
                json.dump(oc_cfg, f, indent=2)

            t0 = time.monotonic()
            stdout, returncode, stopped = run_agent(
                [
                    "opencode", "run", "--standalone", "--archived", "--auto",
                    "--format", "json", "-m", model, prompt,
                ],
                workdir,
                limit_s,
            )
            elapsed = round(time.monotonic() - t0, 2)
            metrics = parse_opencode_json(stdout)
            correct, detail = grade_task(task, out_file, exec_fn=exec_fn)
            # Work finished after the limit does not count. The closing message is not work.
            in_time = metrics["work_s"] <= limit_s
            passed = correct and in_time
            over = bool(stopped) or not in_time
            if over and not passed:
                detail = f"TIMEOUT ({stopped or 'limit'}); {detail}"

            return {
                "status": "pass" if passed else "infrastructure" if metrics["provider_error"] or (not stopped and returncode) else "timeout" if over else "fail",
                "stopped": stopped,
                "backend": backend,
                "model": model,
                "task_id": task["id"],
                "difficulty": task["difficulty"],
                "passed": passed,
                "elapsed_s": elapsed,
                **metrics,
                "detail": detail,
            }
        finally:
            shutil.rmtree(workdir, ignore_errors=True)
    finally:
        if container_name:
            subprocess.run(
                ["podman", "rm", "-f", container_name],
                capture_output=True,
                text=True,
                timeout=20,
            )
        elif cleanup_pids:
            pid_str = " ".join(p for p in cleanup_pids if p.isdigit())
            ssh_run(
                f"kill -TERM {pid_str} 2>/dev/null || true; "
                f"for p in {pid_str}; do timeout 10 tail --pid=$p -f /dev/null 2>/dev/null; done; "
                f"kill -KILL {pid_str} 2>/dev/null || true; rm -rf {rt_dir} {out_file} {out_file}.txt"
            )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--backends", nargs="+", default=["wayagent", "regular"])
    parser.add_argument("--models", nargs="+", default=DEFAULT_MODELS)
    parser.add_argument("--tasks", nargs="+", default=None)
    parser.add_argument("--limit", type=int, default=90, help="standard seconds per run")
    parser.add_argument("--out", default="benchmarks/ab_results.json")
    args = parser.parse_args()

    tasks = json.loads((Path(__file__).parent / "tasks_ab.json").read_text(encoding="utf-8"))
    if args.tasks:
        tasks = [t for t in tasks if t["id"] in args.tasks]

    results = []
    disp_num = 50
    for backend in args.backends:
        for model in args.models:
            for task in tasks:
                disp_num += 1
                print(f"==> [{backend}] [{model}] {task['id']}...", flush=True)
                res = None
                for attempt in range(2):
                    res = run_single(backend, model, task, args.limit, disp_num)
                    # Retry once if free-tier API burst rate-limited (0 steps in < 3s)
                    if res["steps"] == 0 and res["elapsed_s"] < 4.0 and attempt == 0:
                        print("    [RETRY] transient 0-step API failure; sleeping 5s...", flush=True)
                        time.sleep(5)
                        disp_num += 1
                        continue
                    break
                status = "PASS" if res["passed"] else "FAIL"
                print(
                    f"    [{status}] {res['elapsed_s']}s | steps={res['steps']} | tools={res['tool_calls']} | "
                    f"tokens={res['total_tokens']} (in={res['input_tokens']}, out={res['output_tokens']}) | {res['detail']}",
                    flush=True,
                )
                results.append(res)
                # Persist incrementally so partial progress is never lost
                Path(args.out).write_text(json.dumps(results, indent=2), encoding="utf-8")
                time.sleep(1.5)

    print(f"\nSaved {len(results)} A/B results to {args.out}")


if __name__ == "__main__":
    main()
