import csv
import io
import json
import tempfile
import time
import unittest
import zipfile
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import patch

from campaign import RESULTS, ROOT, key, matrix, tasks
from PIL import Image
from report import FIELDS, SITE, collect, markdown, planned
from run_ab_bench import grade_task, parse_opencode_json, run_agent, step_cost, with_real_start


class Lab(unittest.TestCase):
    def test_design(self):
        from collections import Counter

        self.assertEqual(len(set(t["id"] for t in tasks())), 32)
        self.assertEqual(
            list(Counter(t["category"] for t in tasks()).values()), [4] * 8
        )
        routes = json.loads((ROOT / "routes.json").read_text())
        jobs = list(matrix(routes))
        self.assertEqual(len({key(m) for t, m in jobs}), len(jobs))
        for task, meta in jobs:
            self.assertIn(
                "/tmp/result",
                task["prompt_" + meta["backend"]].format(out="/tmp/result"),
            )
            if meta["mode"] == "semantic":
                self.assertEqual(meta["backend"], "wayagent")
                self.assertNotIn(task["category"], ["Visual", "Applications"])

    def test_graders(self):
        import base64

        png = io.BytesIO()
        Image.new("RGB", (4, 4), "red").save(png, "PNG")
        ods = io.BytesIO()
        with zipfile.ZipFile(ods, "w") as archive:
            archive.writestr(
                "content.xml",
                """<table-row xmlns="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:o="urn:oasis:names:tc:opendocument:xmlns:office:1.0"><cell o:value="15"/><cell o:value="27"/><cell o:value="42" o:formula="of:=SUM([.A1:.B1])"/></table-row>""",
            )
        samples = {
            "png": png.getvalue(),
            "ods": ods.getvalue(),
            "rect": b'<svg xmlns="http://www.w3.org/2000/svg"><rect width="5" height="7"/></svg>',
        }
        for task in tasks():
            with self.subTest(task=task["id"]):
                target = "run_ab_bench.ssh_run"
                good = task.get("expected_exact", json.dumps(task.get("expected_json")))
                bad = "wrong"
                if "artifact" in task:
                    target = "campaign.ssh_run"
                    good = base64.b64encode(samples[task["artifact"]]).decode()
                    bad = "YWJj"
                for data, expected in [(good, True), (bad, False), ("", False)]:
                    with patch(
                        target, return_value=CompletedProcess([], 0, stdout=data)
                    ):
                        self.assertEqual(grade_task(task, "/tmp/test")[0], expected)

    def test_metrics(self):
        ev = dict(
            type="tool_use",
            timestamp=200,
            part=dict(
                state=dict(
                    status="completed",
                    input=dict(
                        code="desktop_state(); computer_screenshot(); computer_click()"
                    ),
                )
            ),
        )
        result = parse_opencode_json('bad\n{"timestamp":100}\n' + json.dumps(ev))
        self.assertEqual(
            [
                result[k]
                for k in ("semantic", "coordinates", "screenshots", "first_tool_s")
            ],
            [1, 1, 1, 0.1],
        )

    def test_standard_time_ignores_endpoint_speed(self):
        def tool(ms, at):
            return dict(type="tool_use", timestamp=at, part=dict(state=dict(status="completed", time=dict(start=at, end=at + ms))))

        def step(out, reasoning, at):
            return dict(type="step_finish", timestamp=at, part=dict(tokens=dict(input=5000, output=out, reasoning=reasoning)))

        for pace in (1, 50):  # the same run on a fast and on a slow endpoint
            events = [tool(2000, 10 * pace), step(100, 200, 20 * pace), step(400, 0, 90 * pace)]
            m = parse_opencode_json("\n".join(map(json.dumps, events)))
            self.assertEqual(
                [m[k] for k in ("desktop_s", "generated_tokens", "standard_s", "work_s")],
                [2.0, 700, 9.0, 5.0],
            )

    def test_tool_time_excludes_writing_the_call(self):
        import sqlite3
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as d:
            db = Path(d) / "opencode.db"
            con = sqlite3.connect(db)
            con.execute("create table session_part (session_id, data)")
            con.execute(
                "insert into session_part values ('s', ?)",
                (json.dumps(dict(id="c1", time=dict(created=1000, ran=9000, completed=10000))),),
            )
            con.commit()
            con.close()

            def event(call, status):
                state = dict(status=status, time=dict(start=1000, end=10000))
                return dict(type="tool_use", sessionID="s", part=dict(id=call, state=state))

            self.assertEqual(step_cost(with_real_start(event("c1", "completed"), db)), (1.0, 0))
            self.assertEqual(step_cost(with_real_start(event("refused", "error"), db)), (0.0, 0))
            with self.assertRaises(RuntimeError):
                with_real_start(event("unknown", "completed"), db)

    def test_agent_is_stopped_at_the_limit(self):
        import sys

        step = json.dumps(dict(type="step_finish", part=dict(tokens=dict(output=60))))
        loop = f"import time\nwhile True: print({step!r}, flush=True); time.sleep(.01)"
        out, _, stopped = run_agent([sys.executable, "-c", loop], ".", 1)
        self.assertEqual((stopped, out.count("step_finish")), ("limit", 2))
        out, code, stopped = run_agent([sys.executable, "-c", f"print({step!r})"], ".", 1)
        self.assertEqual((stopped, code), (None, 0))
        out, _, stopped = run_agent([sys.executable, "-c", "import time; time.sleep(30)"], ".", 0.05)
        self.assertEqual(stopped, "wall")

    def test_a_run_leaves_no_process_behind(self):
        import sys

        # Like OpenCode's server: a session of its own, which outlives its parent.
        child = "import subprocess,sys; print(subprocess.Popen(['sleep','60'],start_new_session=True,stdout=subprocess.DEVNULL).pid, file=open(sys.argv[1],'w'))"
        for after in ("", "; import time; time.sleep(30)"):
            with tempfile.TemporaryDirectory() as d:
                run_agent([sys.executable, "-c", child + after, f"{d}/pid"], ".", 0.2)
                pid = Path(d, "pid").read_text().strip()
            for _ in range(50):
                try:
                    state = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0]
                except (FileNotFoundError, ProcessLookupError):
                    break
                if state == "Z":
                    break
                time.sleep(0.05)
            else:
                self.fail("the child still runs")

    def test_public_snapshot(self):
        data = json.loads((SITE / "results.json").read_text())
        rows = data["rows"]
        log = [json.loads(x) for p in sorted(RESULTS.glob("*.jsonl")) for x in p.read_text().splitlines()]
        self.assertEqual(list(collect(log)), rows)
        self.assertEqual((ROOT / "SUMMARY.md").read_text(), markdown(rows, data["summary"]))
        # The snapshot carries the routes it was run with; routes.json may be newer.
        with (SITE / "results.csv").open() as f:
            self.assertEqual(
                list(csv.DictReader(f)),
                [
                    {k: str(v) if v is not None else "" for k, v in r.items()}
                    for r in rows
                ],
            )
        self.assertTrue(all(set(r) == set(FIELDS) for r in rows))
        self.assertEqual(set(map(key, rows)), {key(m) for m in planned(data["routes"], rows)})

    def test_infrastructure_and_duplicates(self):
        r = dict(
            rep=1,
            mode="paired",
            model="m",
            backend="wayagent",
            task_id=tasks()[0]["id"],
            status="pass",
        )
        self.assertEqual(
            len(list(collect([dict(r, status="infrastructure"), r]))), 1
        )
        with self.assertRaises(ValueError):
            list(collect([r, r]))
