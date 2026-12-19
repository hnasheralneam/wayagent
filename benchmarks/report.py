"""Generate public data from allowlisted fields only."""

import csv
import json

from campaign import LOG, ROOT, key, matrix, tasks

SITE = ROOT.parent / "site"
FIELDS = "campaign model backend task_id category difficulty rep status elapsed_s total_tokens input_tokens output_tokens reasoning_tokens cache_read_tokens steps tool_calls screenshots semantic coordinates first_tool_s stale tool_errors timeout_s version".split()


def collect(history, live):
    catalog = {t["id"]: t for t in tasks()}
    for label, rows in [
        ("Historical", history),
        ("Advanced pairs", [r for r in live if r["mode"] == "paired"]),
        ("Semantic only", [r for r in live if r["mode"] == "semantic"]),
    ]:
        valid = [r for r in rows if r.get("status") != "infrastructure"]
        keys = {key({"rep": 0, **r}) for r in valid}
        if len(keys) != len(valid):
            raise ValueError("Duplicate scored attempt")
        for r in valid:
            t = catalog[r["task_id"]]
            model, b, tid, rep = key({"rep": 0, **r})
            other = "regular" if b == "wayagent" else "wayagent"
            campaign = label
            if label != "Semantic only" and (model, other, tid, rep) not in keys:
                campaign += " unmatched"
            status = r.get("status") or (
                "pass"
                if r["passed"]
                else "timeout"
                if "TIMEOUT" in r["detail"]
                else "fail"
            )
            data = {
                **r,
                "status": status,
                "category": t["category"],
                "difficulty": t["difficulty"],
                "campaign": campaign,
            }
            if not r.get("counter_version"):
                for k in ("screenshots", "semantic", "coordinates"):
                    data.pop(k, None)
            yield {k: data.get(k) for k in FIELDS}


def main():
    routes = json.loads((ROOT / "routes.json").read_text())
    history = json.loads((ROOT / "ab_results_all.json").read_text())
    live = (
        [json.loads(line) for line in LOG.read_text().splitlines()]
        if LOG.exists()
        else []
    )
    rows = list(collect(history, live))
    done = len(rows) - len(history)
    planned = len(list(matrix(routes)))
    if not live and (SITE / "results.json").exists():
        previous = json.loads((SITE / "results.json").read_text())
        if len(previous["rows"]) > len(history):
            raise SystemExit("Missing live log. Refusing to discard published trials.")
    errors = len(live) - done
    summary = f"{done} of {planned} scheduled attempts scored · {errors} infrastructure errors excluded"
    data = dict(
        summary=summary,
        rows=rows,
        routes=routes,
        tasks={t["id"]: t["category"] for t in tasks()},
    )
    (SITE / "results.json").write_text(json.dumps(data, ensure_ascii=False) + "\n")
    with (SITE / "results.csv").open("w", newline="") as f:
        w = csv.DictWriter(f, FIELDS, lineterminator="\n")
        w.writeheader()
        w.writerows(rows)
    lines = [
        "# Desktop benchmark snapshot",
        "",
        summary,
        "",
        "| Campaign | Backend | Passed | Attempts |",
        "|---|---|---:|---:|",
    ]
    for label, b in sorted({(r["campaign"], r["backend"]) for r in rows}):
        group = [r for r in rows if (r["campaign"], r["backend"]) == (label, b)]
        lines.append(
            f"| {label} | {b} | {sum(r['status'] == 'pass' for r in group)} | {len(group)} |"
        )
    (ROOT / "SUMMARY.md").write_text("\n".join(lines) + "\n")
    print(summary)


if __name__ == "__main__":
    main()
