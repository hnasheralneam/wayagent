"""Run from repository root. One serial worker per VM."""

import base64
import hashlib
import io
import json
import os
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
import zipfile
from pathlib import Path
from xml.etree import ElementTree as ET

import everyday
from everyday import heldout
from advanced import cases
from run_ab_bench import run_single, ssh_run

ROOT = Path(__file__).parent
REMOTE = "/home/sysadmin/wayagent/benchmarks"
RESULTS = ROOT / "results"
LOG = RESULTS / "campaign.jsonl"


def tasks():
    items = json.loads((ROOT / "tasks_ab.json").read_text())
    for t, c in zip(
        items,
        [
            "Basic",
            "Basic",
            "Forms",
            "Visual",
            "Recovery",
            "Reasoning",
            "Recovery",
            "Workflow",
        ],
    ):
        t["category"] = c
    for i, (group, name, stages) in enumerate(cases, 9):
        t = dict(
            id=f"t{i}_{name}",
            category=group,
            difficulty="Advanced",
            output_file="result.txt",
            expected_exact=name + ":complete",
        )
        goal = f"Launch `python3 {REMOTE}/advanced.py {name} {{out}}`. Complete every instruction shown until Complete appears. The app records completion automatically."
        if group == "Applications":
            goal = (
                stages[0][0]
                + " to {out} using only the application's graphical interface."
            )
            del t["expected_exact"]
            if name == "document":
                t["expected_exact"] = "Project Atlas"
            else:
                t["artifact"] = stages[0][1]
                t["output_file"] = "result." + (
                    "svg" if name == "rectangle" else t["artifact"]
                )
        for backend, tip in [
            (
                "wayagent",
                "",
            ),
            (
                "regular",
                "Use screenshots and mouse or keyboard. Use Ctrl+L in file dialogs.",
            ),
        ]:
            t["prompt_" + backend] = (
                f"Use only {backend} desktop MCP tools. "
                + goal
                + (" " + tip if tip else "")
                + " Do not run commands other than launching the requested app. Reply DONE."
            )
        items.append(t)
    return items


def validate(kind, data):
    if kind == "rect":
        return any(
            float(r.get("width", "0")) > 0 and float(r.get("height", "0")) > 0
            for r in ET.fromstring(data).iter("{http://www.w3.org/2000/svg}rect")
        )
    if kind == "png":
        from PIL import Image

        im = Image.open(io.BytesIO(data), formats=["PNG"])
        return bool(im.convert("RGBA").getchannel("A").getbbox())
    if kind == "ods":
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            if z.getinfo("content.xml").file_size > 5000000:
                return False
            row = next(
                ET.fromstring(z.read("content.xml")).iter(
                    "{urn:oasis:names:tc:opendocument:xmlns:table:1.0}table-row"
                )
            )
            return [
                c.get("{urn:oasis:names:tc:opendocument:xmlns:office:1.0}value")
                for c in row[:3]
            ] == ["15", "27", "42"] and any(
                k.endswith("}formula") and "SUM" in v.upper() for k, v in row[2].items()
            )
    return False


def grade_artifact(kind, path, exec_fn=None):
    exec_fn = exec_fn or ssh_run
    res = exec_fn(f"if test -f {path}; then head -c 8388608 {path} | base64; fi")
    res.check_returncode()
    try:
        ok = validate(kind, base64.b64decode(res.stdout))
    except (
        ValueError,
        ET.ParseError,
        zipfile.BadZipFile,
        KeyError,
        StopIteration,
        OSError,
    ):
        ok = False
    return ok, "verified" if ok else "missing or invalid artifact"


def matrix(routes, items=None, reps=3, only_backends=None):
    for rep in range(1, reps + 1):
        for i, t in enumerate(items or tasks()):
            for model, mode in sorted(routes.items(), key=lambda x: x[1]):
                if only_backends:
                    turn = (i + rep) % len(only_backends)
                    backends = only_backends[turn:] + only_backends[:turn]
                elif mode == "paired":
                    backends = ["wayagent", "regular"][:: 1 if (i + rep) % 2 else -1]
                elif mode == "semantic" and t["category"] not in (
                    "Visual",
                    "Applications",
                ):
                    backends = ["wayagent"]
                else:
                    continue
                for b in backends:
                    yield (
                        t,
                        dict(
                            model=model, backend=b, task_id=t["id"], rep=rep, mode=mode
                        ),
                    )


def key(row):
    return tuple(row[k] for k in ("model", "backend", "task_id", "rep"))


def never_answered(row):
    """The endpoint stalled: the run says nothing about the model or the desktop."""
    return row.get("stopped") == "wall" and not row.get("steps") and not row.get("generated_tokens")


def main():
    import argparse
    import fcntl

    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--mode",
        choices=("ssh", "podman"),
        default=os.environ.get("WAYAGENT_BENCH_MODE", "ssh"),
    )
    parser.add_argument(
        "--image",
        default=os.environ.get("WAYAGENT_BENCH_IMAGE", "localhost/wayagent-bench:latest"),
    )
    parser.add_argument(
        "--workers",
        type=int,
        default=int(os.environ.get("WAYAGENT_BENCH_WORKERS", "4")),
    )
    parser.add_argument("--log", type=Path, default=LOG)
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--models", nargs="+", default=None)
    parser.add_argument("--suite", choices=("core", "everyday", "heldout"), default="core")
    parser.add_argument("--tasks", nargs="+", default=None)
    parser.add_argument(
        "--limit-scale",
        type=int,
        default=1,
        help="multiply the time limits, to see how runs end when they are not cut off (use a separate --log)",
    )
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument(
        "--backends",
        nargs="+",
        choices=("wayagent", "regular", "playwright"),
        help="run every task with these instead of those in routes.json (use a separate --log; playwright: browser tasks only)",
    )
    parser.add_argument("--report", action="store_true", help="rebuild the public results afterwards")
    args = parser.parse_args()

    items = {"core": tasks, "everyday": everyday.tasks, "heldout": heldout.tasks}[args.suite]()
    items = list(items)
    routes = json.loads((ROOT / "routes.json").read_text())
    if args.models:
        routes = {m: v for m, v in routes.items() if m in args.models}
    log_path = args.log
    log_path.parent.mkdir(parents=True, exist_ok=True)

    with log_path.open("a+") as f:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        f.seek(0)
        old = [json.loads(line) for line in f if line.strip()]
        if any(r["limit_s"] not in (90 * args.limit_scale, 240 * args.limit_scale) for r in old):
            raise RuntimeError("Use a separate --log for each --limit-scale")
        done = {key(r) for r in old if r["status"] != "infrastructure"}
        preflight = (
            f"set -e; cd {REMOTE}; "
            "for cmd in Xvfb openbox scrot xdotool mousepad libreoffice inkscape; do command -v $cmd >/dev/null; done; "
            "python3 -c 'import gi._gi_cairo'; "
            "sha256sum advanced.py regular_desktop_mcp.py ../target/debug/wayagentd ../target/debug/wayagent-mcp"
        )
        if args.mode == "podman":
            check = subprocess.run(
                ["podman", "run", "--rm", "--entrypoint", "/bin/sh", args.image, "-lc", preflight],
                capture_output=True,
                text=True,
                timeout=30,
            )
        else:
            check = ssh_run(preflight)
        check.check_returncode()
        assert (
            check.stdout.split()[0]
            == hashlib.sha256((ROOT / "advanced.py").read_bytes()).hexdigest()
        )
        version = hashlib.sha256(
            check.stdout.encode()
            + (ROOT / "tasks_ab.json").read_bytes()
            + (everyday.fingerprint() if args.suite != "core" else b"")
        ).hexdigest()[:16]
        if any(r["version"] != version for r in old):
            raise RuntimeError("Archive previous campaign before changing fixtures")

        def execute(job):
            t, meta = job
            limit = (240 if t["category"] in ("Long horizon", "Everyday", "Held out") else 90) * args.limit_scale
            print(meta, flush=True)
            try:
                row = run_single(
                    meta["backend"],
                    meta["model"],
                    t,
                    limit,
                    81,
                    mode=args.mode,
                    podman_image=args.image,
                )
            except (OSError, subprocess.SubprocessError, IndexError, RuntimeError) as exc:
                row = dict(status="infrastructure", detail=f"{type(exc).__name__}: {exc}")
            if never_answered(row):
                row.update(status="infrastructure", detail="no first answer: OpenCode did not start, or the model endpoint did not reply")
            row.update(meta, version=version, limit_s=limit, runner=args.mode)
            print(
                f"  -> {row.get('status')} {meta['backend']} {meta['model']} {meta['task_id']} "
                f"({row.get('standard_s', '?')} standard s, {row.get('elapsed_s', '?')} s, steps={row.get('steps', '?')}, detail={row.get('detail', '')})",
                flush=True,
            )
            return row

        pending = [
            (t, meta)
            for t, meta in matrix(routes, items, args.reps, args.backends)
            if key(meta) not in done and (not args.tasks or meta["task_id"] in args.tasks)
        ]
        if args.limit > 0:
            pending = pending[: args.limit]
        print(
            f"Starting {len(pending)} jobs (mode={args.mode}, workers={args.workers}, version={version}, log={log_path})",
            flush=True,
        )
        with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
            for future in as_completed([pool.submit(execute, job) for job in pending]):
                f.write(json.dumps(future.result()) + "\n")
                f.flush()
                os.fsync(f.fileno())
        if args.report:
            from report import main as generate_report

            generate_report()


if __name__ == "__main__":
    main()
