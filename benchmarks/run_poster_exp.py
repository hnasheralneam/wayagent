#!/usr/bin/env python3
"""3-Way Inkscape Poster Experiment with a small model:
  A) wayagent + Inkscape (semantic AT-SPI2 + batched actions + grid snapshot)
  B) Direct SVG generation (zero GUI, pure SVG code -> rsvg-convert PNG)
  C) Regular Desktop + Inkscape (Xvfb + Openbox + scrot screenshots + xdotool)
"""
import argparse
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

STARTER_SVG = """<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="800" height="600" viewBox="0 0 800 600">
  <rect id="bg" x="0" y="0" width="800" height="600" fill="#ffffff"/>
</svg>
"""

POSTER_BRIEF = (
    "Design a clean, modern 800x600 tech conference poster for 'WAYAGENT SUMMIT 2026': "
    "1) dark navy background (#0f172a), "
    "2) bold teal/cyan top accent banner (#06b6d4), "
    "3) large title 'WAYAGENT SUMMIT 2026', "
    "4) subtitle 'Headless AI-Native Wayland Desktops', "
    "5) three highlight badges: '0% Idle CPU', 'AT-SPI2 Semantic', 'Privacy Curtain'."
)


def ssh_run(cmd: str, timeout: int = 30) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["ssh", *SSH_OPTS, VM_HOST, cmd],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def scp_from_vm(remote_path: str, local_path: Path):
    subprocess.run(
        ["scp", *SSH_OPTS, f"{VM_HOST}:{remote_path}", str(local_path)],
        check=True,
        capture_output=True,
    )


def parse_opencode_json(stdout: str) -> tuple[dict, str]:
    metrics = {
        "steps": 0,
        "tool_calls": 0,
        "input_tokens": 0,
        "output_tokens": 0,
        "reasoning_tokens": 0,
        "cache_read_tokens": 0,
        "total_tokens": 0,
    }
    texts = []
    for line in stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        t = ev.get("type")
        if t == "tool_use":
            metrics["tool_calls"] += 1
        elif t == "text":
            txt = (ev.get("part") or {}).get("text")
            if txt:
                texts.append(txt)
        elif t == "step_finish":
            metrics["steps"] += 1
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
    return metrics, "\n".join(texts)


def ensure_inkscape_prefs():
    # Disable Inkscape first-run welcome dialog so Inkscape opens directly onto the canvas
    prefs = """<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<inkscape version="1">
  <group id="options">
    <group id="boot" enabled="0"/>
  </group>
</inkscape>
"""
    ssh_run(
        "mkdir -p ~/.config/inkscape && cat > ~/.config/inkscape/preferences.xml << 'EOF'\n"
        + prefs
        + "EOF"
    )


def run_direct_svg(model: str, out_dir: Path, timeout_s: int) -> dict:
    prompt = (
        f"{POSTER_BRIEF}\n\n"
        "Output ONLY a complete, valid standalone SVG document starting with `<svg` and ending with `</svg>` "
        "with `width=\"800\" height=\"600\" viewBox=\"0 0 800 600\"`. Do not include markdown fences or extra prose."
    )
    workdir = tempfile.mkdtemp(prefix="oc-poster-direct-")
    try:
        oc_cfg = {
            "$schema": "https://opencode.ai/config.json",
            "permission": {"bash": "deny", "read": "deny", "write": "deny", "edit": "deny"},
        }
        with open(os.path.join(workdir, "opencode.json"), "w", encoding="utf-8") as f:
            json.dump(oc_cfg, f)

        t0 = time.monotonic()
        proc = subprocess.run(
            ["opencode", "run", "--standalone", "--archived", "--auto", "--format", "json", "-m", model, prompt],
            cwd=workdir,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        elapsed = round(time.monotonic() - t0, 2)
        metrics, full_text = parse_opencode_json(proc.stdout)

        m = re.search(r"<svg[\s\S]*?</svg>", full_text, re.IGNORECASE)
        svg_ok = m is not None
        svg_path = out_dir / "poster_direct.svg"
        png_path = out_dir / "poster_direct.png"
        if svg_ok:
            svg_code = m.group(0)
            svg_path.write_text(svg_code, encoding="utf-8")
            # Render via rsvg-convert on VM
            subprocess.run(
                ["scp", *SSH_OPTS, str(svg_path), f"{VM_HOST}:/tmp/poster_direct.svg"],
                check=True,
                capture_output=True,
            )
            ssh_run("rsvg-convert -w 800 -h 600 /tmp/poster_direct.svg -o /tmp/poster_direct.png")
            scp_from_vm("/tmp/poster_direct.png", png_path)

        return {
            "condition": "B_direct_svg",
            "model": model,
            "svg_saved": svg_ok,
            "svg_bytes": svg_path.stat().st_size if svg_path.exists() else 0,
            "png_path": str(png_path) if png_path.exists() else None,
            "elapsed_s": elapsed,
            **metrics,
        }
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


def run_gui_inkscape(condition: str, model: str, out_dir: Path, timeout_s: int) -> dict:
    is_wayagent = condition == "A_wayagent_inkscape"
    run_id = f"poster-{'wa' if is_wayagent else 'reg'}-{int(time.time()) % 10000}"
    rt_dir = f"/tmp/{run_id}"
    remote_svg = f"/tmp/{run_id}.svg"
    remote_png = f"/tmp/{run_id}.png"
    remote_screen = f"/tmp/{run_id}_screen.png"

    # Write starter SVG on VM
    ssh_run(f"cat > {remote_svg} << 'EOF'\n{STARTER_SVG}EOF")

    cleanup_pids = []
    if is_wayagent:
        sock_path = f"{rt_dir}/wayagent.sock"
        dpid = ssh_run(
            f"rm -rf {rt_dir}; mkdir -p {rt_dir} && chmod 700 {rt_dir}; "
            f"nohup env -u DISPLAY -u WAYLAND_DISPLAY "
            f"/home/sysadmin/wayagent/target/debug/wayagentd "
            f"--runtime-dir {rt_dir} --wayland-display wayagent-0 "
            f">{rt_dir}/wayagentd.log 2>&1 </dev/null & echo $!"
        ).stdout.strip().splitlines()[-1]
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
        prompt = (
            f"Using ONLY the wayagent MCP tools: launch `inkscape {remote_svg}`. "
            f"{POSTER_BRIEF} "
            "Use `desktop_state`, `desktop_snapshot` (`mode: \"grid\"`), and `desktop_act` (`click_ref`, `click_pos`, `drag`, `type_text`, `press_key` e.g. `r` for Rectangle tool, `t` for Text tool, `s` for Select, `ctrl+s` to save). "
            f"Make sure to save the document with `ctrl+s` to `{remote_svg}` before finishing. Reply DONE when finished."
        )
    else:
        display = ":77"
        pids_line = ssh_run(
            f"rm -rf {rt_dir}; mkdir -p {rt_dir}; "
            f"nohup Xvfb {display} -screen 0 1280x720x24 -nolisten tcp >{rt_dir}/xvfb.log 2>&1 </dev/null & XPID=$!; "
            f"sleep 0.4; "
            f"nohup env DISPLAY={display} openbox >{rt_dir}/ob.log 2>&1 </dev/null & OPID=$!; "
            f"echo \"$XPID $OPID\""
        ).stdout.strip().splitlines()[-1]
        cleanup_pids.extend(pids_line.split())
        time.sleep(0.4)
        mcp_cmd = [
            "ssh", *SSH_OPTS, VM_HOST,
            "python3", "/home/sysadmin/wayagent/benchmarks/regular_desktop_mcp.py",
            "--display", display,
        ]
        mcp_name = "computer"
        prompt = (
            f"Using ONLY the regular desktop computer-use MCP tools: launch `inkscape {remote_svg}`. "
            f"{POSTER_BRIEF} "
            "Use `computer_screenshot`, `computer_click`, `computer_drag`, `computer_type`, and `computer_key` (e.g. `r` for Rectangle tool, `t` for Text tool, `ctrl+s` to save). "
            f"Make sure to save the document with `ctrl+s` to `{remote_svg}` before finishing. Reply DONE when finished."
        )

    workdir = tempfile.mkdtemp(prefix=f"oc-{run_id}-")
    try:
        oc_cfg = {
            "$schema": "https://opencode.ai/config.json",
            "mcp": {mcp_name: {"type": "local", "command": mcp_cmd, "enabled": True}},
            "permission": {
                "bash": "deny", "read": "deny", "write": "deny", "edit": "deny",
                "execute": "allow", f"{mcp_name}_*": "allow",
            },
        }
        with open(os.path.join(workdir, "opencode.json"), "w", encoding="utf-8") as f:
            json.dump(oc_cfg, f)

        t0 = time.monotonic()
        timed_out = False
        stdout = ""
        try:
            proc = subprocess.run(
                ["opencode", "run", "--standalone", "--archived", "--auto", "--format", "json", "-m", model, prompt],
                cwd=workdir,
                capture_output=True,
                text=True,
                timeout=timeout_s,
            )
            stdout = proc.stdout
        except subprocess.TimeoutExpired as exc:
            timed_out = True
            raw = exc.stdout or ""
            stdout = raw.decode("utf-8", "replace") if isinstance(raw, bytes) else raw

        elapsed = round(time.monotonic() - t0, 2)
        metrics, _ = parse_opencode_json(stdout)

        # Capture final screenshot before teardown
        if is_wayagent:
            ssh_run(
                f"/home/sysadmin/wayagent/target/debug/wayagent --socket {rt_dir}/wayagent.sock "
                f"ctl snapshot w1 --mode full --out {remote_screen} || true"
            )
        else:
            ssh_run(f"DISPLAY=:77 scrot -o {remote_screen} || true")

        # Render the SVG on disk to PNG
        ssh_run(f"rsvg-convert -w 800 -h 600 {remote_svg} -o {remote_png} || true")

        prefix = "poster_wayagent" if is_wayagent else "poster_regular"
        local_svg = out_dir / f"{prefix}.svg"
        local_png = out_dir / f"{prefix}.png"
        local_screen = out_dir / f"{prefix}_screen.png"
        try:
            scp_from_vm(remote_svg, local_svg)
        except Exception:
            pass
        try:
            scp_from_vm(remote_png, local_png)
        except Exception:
            pass
        try:
            scp_from_vm(remote_screen, local_screen)
        except Exception:
            pass

        svg_text = local_svg.read_text(encoding="utf-8", errors="replace") if local_svg.exists() else ""
        modified = svg_text.strip() != STARTER_SVG.strip()

        return {
            "condition": condition,
            "model": model,
            "timed_out": timed_out,
            "svg_modified": modified,
            "svg_bytes": len(svg_text.encode("utf-8")),
            "png_path": str(local_png) if local_png.exists() else None,
            "screen_path": str(local_screen) if local_screen.exists() else None,
            "elapsed_s": elapsed,
            **metrics,
        }
    finally:
        shutil.rmtree(workdir, ignore_errors=True)
        pid_str = " ".join(p for p in cleanup_pids if p.isdigit())
        ssh_run(
            f"kill -TERM {pid_str} 2>/dev/null || true; "
            f"for p in {pid_str}; do timeout 10 tail --pid=$p -f /dev/null 2>/dev/null; done; "
            f"kill -KILL {pid_str} 2>/dev/null || true; rm -rf {rt_dir}"
        )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--model", default="opencode/nemotron-3.5-lightning-free")
    parser.add_argument("--timeout", type=int, default=120)
    parser.add_argument("--out-dir", default="benchmarks/poster_out")
    args = parser.parse_args()

    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    ensure_inkscape_prefs()

    results = []
    print(f"==> [B_direct_svg] Running {args.model}...", flush=True)
    r_b = run_direct_svg(args.model, out_dir, args.timeout)
    print("   ", r_b, flush=True)
    results.append(r_b)

    print(f"==> [A_wayagent_inkscape] Running {args.model}...", flush=True)
    r_a = run_gui_inkscape("A_wayagent_inkscape", args.model, out_dir, args.timeout)
    print("   ", r_a, flush=True)
    results.append(r_a)

    print(f"==> [C_regular_inkscape] Running {args.model}...", flush=True)
    r_c = run_gui_inkscape("C_regular_inkscape", args.model, out_dir, args.timeout)
    print("   ", r_c, flush=True)
    results.append(r_c)

    (out_dir / "poster_results.json").write_text(json.dumps(results, indent=2), encoding="utf-8")
    print(f"\nSaved 3-way poster experiment results to {out_dir / 'poster_results.json'}")


if __name__ == "__main__":
    main()
