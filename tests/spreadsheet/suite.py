#!/usr/bin/env python3
"""Type into LibreOffice Calc through wayagent-mcp and check which cells received the text.

Run it in a container that has wayagent and LibreOffice, without a network:
    podman run --rm --network=none -v "$PWD/tests/spreadsheet:/suite:ro,z" \\
        --entrypoint python3 localhost/wayagent-everyday -B /suite/suite.py
"""

import json
import os
import re
import subprocess
import sys
import time

RUNTIME = "/tmp/wayagent-spreadsheet-suite"
LONG = "A line of text, with commas and more than sixteen characters"


class Mcp:
    def __init__(self):
        command = ["wayagent-mcp", "--transport", "stdio", "--socket", f"{RUNTIME}/wayagent.sock"]
        self.server = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def __call__(self, tool, **arguments):
        call = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}
        print(json.dumps(call), file=self.server.stdin, flush=True)
        result = json.loads(self.server.stdout.readline())["result"]
        assert not result["isError"], result
        return json.loads(result["content"][0]["text"])


def main():
    os.makedirs(RUNTIME, mode=0o700)
    with open(f"{RUNTIME}/log", "w") as log:
        daemon = subprocess.Popen(["wayagentd", "--runtime-dir", RUNTIME], stdout=log, stderr=log)
    while not os.path.exists(f"{RUNTIME}/wayagent.sock"):
        assert daemon.poll() is None, "wayagentd did not start"
        time.sleep(0.1)
    mcp = Mcp()
    mcp("desktop_launch", cmd=["libreoffice", "--calc", "--norestore"])
    trees = {t["window_id"]: t["compact_text"] for t in mcp("desktop_state")["trees"]}
    window = next(w for w, tree in trees.items() if "Untitled" in tree)
    for other in trees.keys() - {window}:
        mcp("desktop_act", window_id=other, actions=[{"op": "click_ref", "ref_id": "Close"}])
    sheet = re.search(r"\[(r\d+)\] table", trees[window])[1]
    name_box = re.search(r'\[(r\d+)\] text editable value="A1"', trees[window])[1]

    def go(cell):
        return {"op": "type_text", "ref_id": name_box, "text": cell, "submit": True}

    def write(text, **more):
        return {"op": "type_text", "ref_id": sheet, "text": text, **more}

    def focused(text, **more):
        return {"op": "type_text", "text": text, **more}

    # What to do, and the line of the sheet afterwards.
    steps = [
        ("tabs and a line break", [write("15\t27\t=SUM(A1:B1)\n")], ["A1=15 ", "B1=27 ", "C1=42", "active=A2"]),
        ("name box, then the sheet", [go("D4"), write("7", submit=True)], ["D4=7", "active=D5"]),
        ("replace only means the cell", [go("A1"), write("16", replace=True, submit=True)], ["A1=16 ", "C1=43", "D4=7"]),
        ("from the name box", [go("A6"), {"op": "click_ref", "ref_id": name_box}, write("5\n")], ["A6=5", "active=A7"]),
        ("long text", [go("A8"), write(f"{LONG}\tnext\n")], [f"A8={LONG} ", "B8=next"]),
        ("long text at the focus", [go("A9"), focused(f"{LONG}\tnext\n")], [f"A9={LONG} ", "B9=next"]),
        ("text that is pasted", [go("A10"), write("Größe\tØre\n")], ["A10=Größe ", "B10=Øre"]),
        ("pasted over a value", [go("A6"), write("Zürich", submit=True)], ["A6=Zürich ", "active=A7"]),
        ("lines at the focus", [go("E1"), focused("1\n2\n3\n")], ["E1=1 ", "E2=2 ", "E3=3 ", "active=E4"]),
    ]
    failed = 0
    for name, actions, expected in steps:
        mcp("desktop_act", window_id=window, actions=actions)
        tree = mcp("desktop_state", window_id=window)["trees"][0]["compact_text"]
        line = next(line for line in tree.splitlines() if "] table" in line).replace('"', " ")
        missing = [e for e in expected if e not in line]
        failed += bool(missing)
        print("FAIL" if missing else "PASS", name, f"missing {missing} in {line.strip()}" if missing else "")
    daemon.terminate()
    return failed


if __name__ == "__main__":
    sys.exit(main())
