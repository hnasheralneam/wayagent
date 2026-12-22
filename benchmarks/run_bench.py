#!/usr/bin/env python3
"""Parallel benchmark runner for wayagent using fresh opencode sessions across models."""
import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

VM_HOST = os.environ.get("WAYAGENT_BENCH_HOST", "sysadmin@10.0.0.223")
SSH_OPTS = ["-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR"]

DEFAULT_MODELS = [
    "opencode/nemotron-3.5-lightning-free",
    "opencode/nemotron-3.5-super-vl-free",
    "opencode/mimo-v2.6-flash-free",
    "opencode/deepseek-v4.1-flash-free",
]


def ssh_run(cmd: str, timeout: int = 30) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["ssh", *SSH_OPTS, VM_HOST, cmd],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def grade_task(task: dict, out_file: str) -> tuple[bool, str]:
    res = ssh_run(f"cat {out_file} 2>/dev/null || echo __MISSING__")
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


def run_single(model: str, task: dict, timeout_s: int) -> dict:
    slug = re.sub(r"[^a-zA-Z0-9]+", "-", model.split("/")[-1]).strip("-")
    run_id = f"bench-{slug}-{task['id']}-{int(time.time() * 1000) % 100000}"
    rt_dir = f"/tmp/{run_id}"
    sock_path = f"{rt_dir}/wayagent.sock"

    # Unique per-run output file so parallel models never collide
    orig_out = task["output_file"]
    ext = Path(orig_out).suffix
    out_file = f"/tmp/{run_id}-out{ext}"
    prompt = task["prompt"].replace(orig_out, out_file)

    start_cmd = (
        f"rm -f {out_file}; rm -rf {rt_dir}; mkdir -p {rt_dir} && chmod 700 {rt_dir}; "
        f"nohup env -u DISPLAY -u WAYLAND_DISPLAY "
        f"/home/sysadmin/wayagent/target/debug/wayagentd "
        f"--runtime-dir {rt_dir} --wayland-display wayagent-0 "
        f">{rt_dir}/wayagentd.log 2>&1 </dev/null & echo $!"
    )
    dpid = ssh_run(start_cmd).stdout.strip().splitlines()[-1]

    for _ in range(40):
        chk = ssh_run(f"test -S {sock_path} && echo OK || echo WAIT")
        if "OK" in chk.stdout:
            break
        time.sleep(0.15)

    workdir = tempfile.mkdtemp(prefix=f"oc-{run_id}-")
    try:
        oc_cfg = {
            "$schema": "https://opencode.ai/config.json",
            "mcp": {
                "wayagent": {
                    "type": "local",
                    "command": [
                        "ssh",
                        *SSH_OPTS,
                        VM_HOST,
                        "/home/sysadmin/wayagent/target/debug/wayagent-mcp",
                        "--transport",
                        "stdio",
                        "--socket",
                        sock_path,
                    ],
                    "enabled": True,
                }
            },
            "permission": {
                "bash": "deny",
                "read": "deny",
                "write": "deny",
                "edit": "deny",
                "execute": "allow",
                "wayagent_*": "allow",
            },
        }
        with open(os.path.join(workdir, "opencode.json"), "w", encoding="utf-8") as f:
            json.dump(oc_cfg, f, indent=2)

        t0 = time.monotonic()
        timed_out = False
        tool_calls = 0
        try:
            proc = subprocess.run(
                [
                    "opencode",
                    "run",
                    "--standalone",
                    "--archived",
                    "--auto",
                    "--format",
                    "json",
                    "-m",
                    model,
                    prompt,
                ],
                cwd=workdir,
                capture_output=True,
                text=True,
                timeout=timeout_s,
            )
            for line in proc.stdout.splitlines():
                try:
                    ev = json.loads(line)
                    if ev.get("type") == "tool_use":
                        tool_calls += 1
                except Exception:
                    pass
        except subprocess.TimeoutExpired:
            timed_out = True

        elapsed = round(time.monotonic() - t0, 2)
        passed, detail = grade_task(task, out_file)
        if timed_out and not passed:
            detail = f"TIMEOUT ({timeout_s}s); {detail}"

        return {
            "model": model,
            "task_id": task["id"],
            "difficulty": task["difficulty"],
            "passed": passed,
            "elapsed_s": elapsed,
            "tool_calls": tool_calls,
            "detail": detail,
        }
    finally:
        shutil.rmtree(workdir, ignore_errors=True)
        ssh_run(
            f"kill -TERM {dpid} 2>/dev/null || true; "
            f"timeout 10 tail --pid={dpid} -f /dev/null 2>/dev/null; "
            f"kill -KILL {dpid} 2>/dev/null || true; rm -rf {rt_dir} {out_file}"
        )


def run_model_suite(model: str, tasks: list[dict], timeout_s: int) -> list[dict]:
    out = []
    for task in tasks:
        print(f"==> [{model}] {task['id']} ({task['difficulty']})...", flush=True)
        res = run_single(model, task, timeout_s)
        status = "PASS" if res["passed"] else "FAIL"
        print(
            f"    [{status}] [{model}] {task['id']}: {res['elapsed_s']}s | tools={res['tool_calls']} | {res['detail']}",
            flush=True,
        )
        out.append(res)
    return out


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--models", nargs="+", default=DEFAULT_MODELS)
    parser.add_argument("--tasks", nargs="+", default=None)
    parser.add_argument("--timeout", type=int, default=90)
    parser.add_argument("--out", default="benchmarks/results.json")
    args = parser.parse_args()

    tasks_path = Path(__file__).parent / "tasks.json"
    tasks = json.loads(tasks_path.read_text(encoding="utf-8"))
    if args.tasks:
        tasks = [t for t in tasks if t["id"] in args.tasks]

    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(args.models)) as pool:
        futs = [pool.submit(run_model_suite, m, tasks, args.timeout) for m in args.models]
        for f in concurrent.futures.as_completed(futs):
            results.extend(f.result())

    # Sort deterministically by model order then task order
    model_idx = {m: i for i, m in enumerate(args.models)}
    task_idx = {t["id"]: i for i, t in enumerate(tasks)}
    results.sort(key=lambda r: (model_idx.get(r["model"], 99), task_idx.get(r["task_id"], 99)))

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(results, indent=2), encoding="utf-8")
    print(f"\nSaved {len(results)} results to {out_path}")


if __name__ == "__main__":
    main()
