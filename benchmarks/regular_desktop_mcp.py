#!/usr/bin/env python3
"""Standard vision-only Computer-Use MCP server on a regular Xvfb + Openbox desktop.

Used as the controlled baseline to compare against `wayagent` (semantic AT-SPI2 + portal + batched macros).
"""
import argparse
import base64
import json
import os
import subprocess
import sys
import tempfile
import time


TOOLS = [
    {
        "name": "computer_launch",
        "description": "Launch a GUI application on the X11 desktop.",
        "inputSchema": {
            "type": "object",
            "required": ["cmd"],
            "properties": {
                "cmd": {"type": "array", "items": {"type": "string"}}
            },
        },
    },
    {
        "name": "computer_screenshot",
        "description": "Capture a 1280x720 PNG screenshot of the entire X11 desktop.",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "computer_click",
        "description": "Move mouse to (x, y) and click a mouse button. Use count 2 for a double click.",
        "inputSchema": {
            "type": "object",
            "required": ["x", "y"],
            "properties": {
                "x": {"type": "integer"},
                "y": {"type": "integer"},
                "button": {"type": "string", "enum": ["left", "middle", "right"], "default": "left"},
                "count": {"type": "integer", "minimum": 1, "maximum": 3, "default": 1},
            },
        },
    },
    {
        "name": "computer_scroll",
        "description": "Move mouse to (x, y) and turn the wheel by a number of notches.",
        "inputSchema": {
            "type": "object",
            "required": ["x", "y", "direction"],
            "properties": {
                "x": {"type": "integer"},
                "y": {"type": "integer"},
                "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                "notches": {"type": "integer", "minimum": 1, "maximum": 50, "default": 3},
            },
        },
    },
    {
        "name": "computer_drag",
        "description": "Drag mouse from (x1, y1) to (x2, y2) holding left button.",
        "inputSchema": {
            "type": "object",
            "required": ["x1", "y1", "x2", "y2"],
            "properties": {
                "x1": {"type": "integer"},
                "y1": {"type": "integer"},
                "x2": {"type": "integer"},
                "y2": {"type": "integer"},
            },
        },
    },
    {
        "name": "computer_type",
        "description": "Type text into the currently focused window.",
        "inputSchema": {
            "type": "object",
            "required": ["text"],
            "properties": {"text": {"type": "string"}},
        },
    },
    {
        "name": "computer_key",
        "description": "Press a key or key combination (e.g. 'Return', 'ctrl+a', 'ctrl+s', 'BackSpace', 'Tab').",
        "inputSchema": {
            "type": "object",
            "required": ["key"],
            "properties": {"key": {"type": "string"}},
        },
    },
    {
        "name": "computer_wait",
        "description": "Sleep for ms milliseconds (max 5000).",
        "inputSchema": {
            "type": "object",
            "required": ["ms"],
            "properties": {"ms": {"type": "integer", "maximum": 5000}},
        },
    },
]


def xenv(display: str) -> dict:
    env = os.environ.copy()
    env["DISPLAY"] = display
    env.pop("WAYLAND_DISPLAY", None)
    env["GDK_BACKEND"] = "x11"
    env.pop("GDK_DEBUG", None)
    env.pop("GTK_USE_PORTAL", None)
    return env


def call_tool(name: str, args: dict, display: str, procs: list) -> dict:
    env = xenv(display)
    if name == "computer_launch":
        cmd = args.get("cmd") or []
        if not cmd:
            return {"isError": True, "content": [{"type": "text", "text": "empty cmd"}]}
        p = subprocess.Popen(
            cmd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p)
        return {"isError": False, "content": [{"type": "text", "text": json.dumps({"pid": p.pid})}]}

    if name == "computer_screenshot":
        fd, path = tempfile.mkstemp(suffix=".png", prefix="reg-shot-")
        os.close(fd)
        try:
            subprocess.run(["scrot", "-o", path], env=env, check=True, timeout=10)
            with open(path, "rb") as f:
                data = f.read()
            return {
                "isError": False,
                "content": [
                    {"type": "text", "text": json.dumps({"width": 1280, "height": 720, "bytes": len(data)})},
                    {"type": "image", "mimeType": "image/png", "data": base64.b64encode(data).decode("ascii")},
                ],
            }
        finally:
            if os.path.exists(path):
                os.unlink(path)

    if name == "computer_click":
        x = int(args["x"])
        y = int(args["y"])
        btn_map = {"left": "1", "middle": "2", "right": "3"}
        btn = btn_map.get(args.get("button", "left"), "1")
        count = min(max(int(args.get("count", 1)), 1), 3)
        # Not `mousemove --sync`: it waits for the pointer to move, so it hangs when it is already there.
        subprocess.run(
            ["xdotool", "mousemove", str(x), str(y), "click", "--repeat", str(count), "--delay", "60", btn],
            env=env, check=True, timeout=10,
        )
        return {"isError": False, "content": [{"type": "text", "text": f"clicked ({x},{y})"}]}

    if name == "computer_scroll":
        x, y = int(args["x"]), int(args["y"])
        notches = min(max(int(args.get("notches", 3)), 1), 50)
        btn = {"up": "4", "down": "5", "left": "6", "right": "7"}[args["direction"]]
        subprocess.run(
            ["xdotool", "mousemove", str(x), str(y), "click", "--repeat", str(notches), "--delay", "15", btn],
            env=env, check=True, timeout=10,
        )
        return {"isError": False, "content": [{"type": "text", "text": f"scrolled {args['direction']} {notches}"}]}

    if name == "computer_drag":
        x1, y1, x2, y2 = int(args["x1"]), int(args["y1"]), int(args["x2"]), int(args["y2"])
        steps = 10
        path = [(x1 + (x2 - x1) * i // steps, y1 + (y2 - y1) * i // steps) for i in range(1, steps + 1)]
        cmd = ["xdotool", "mousemove", str(x1), str(y1), "mousedown", "1", "sleep", "0.05"]
        for x, y in path:
            cmd += ["mousemove", str(x), str(y), "sleep", "0.02"]
        subprocess.run([*cmd, "sleep", "0.05", "mouseup", "1"], env=env, check=True, timeout=10)
        return {"isError": False, "content": [{"type": "text", "text": f"dragged ({x1},{y1})->({x2},{y2})"}]}

    if name == "computer_type":
        text = str(args.get("text", ""))
        subprocess.run(["xdotool", "type", "--clearmodifiers", "--delay", "12", "--", text], env=env, check=True, timeout=15)
        return {"isError": False, "content": [{"type": "text", "text": f"typed {len(text)} chars"}]}

    if name == "computer_key":
        key = str(args.get("key", ""))
        subprocess.run(["xdotool", "key", "--clearmodifiers", key], env=env, check=True, timeout=10)
        return {"isError": False, "content": [{"type": "text", "text": f"pressed {key}"}]}

    if name == "computer_wait":
        ms = min(max(int(args.get("ms", 100)), 0), 5000)
        time.sleep(ms / 1000.0)
        return {"isError": False, "content": [{"type": "text", "text": f"waited {ms}ms"}]}

    return {"isError": True, "content": [{"type": "text", "text": f"unknown tool: {name}"}]}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--display", required=True)
    args = parser.parse_args()
    procs = []

    try:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
            except Exception as exc:
                sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": str(exc)}}) + "\n")
                sys.stdout.flush()
                continue

            if "id" not in req or req["id"] is None:
                continue

            rid = req["id"]
            method = req.get("method", "")
            params = req.get("params") or {}

            if method == "initialize":
                resp = {
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "regular-desktop-mcp", "version": "0.1.0"},
                    },
                }
            elif method == "ping":
                resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
            elif method == "tools/list":
                resp = {"jsonrpc": "2.0", "id": rid, "result": {"tools": TOOLS}}
            elif method == "tools/call":
                try:
                    res = call_tool(params.get("name", ""), params.get("arguments") or {}, args.display, procs)
                except Exception as exc:
                    res = {"isError": True, "content": [{"type": "text", "text": str(exc)}]}
                resp = {"jsonrpc": "2.0", "id": rid, "result": res}
            else:
                resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"method not found: {method}"}}

            sys.stdout.write(json.dumps(resp) + "\n")
            sys.stdout.flush()
    finally:
        for p in procs:
            try:
                p.terminate()
            except Exception:
                pass


if __name__ == "__main__":
    main()
