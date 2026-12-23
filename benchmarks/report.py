"""Build the public results from the campaign logs, using allowlisted fields only."""

import csv
import json
from statistics import median

from campaign import RESULTS, ROOT, key, matrix, tasks

SITE = ROOT.parent / "site"
FIELDS = "campaign model backend task_id category difficulty rep status standard_s desktop_s generated_tokens elapsed_s total_tokens input_tokens output_tokens reasoning_tokens cache_read_tokens steps tool_calls screenshots semantic coordinates first_tool_s stale tool_errors limit_s stopped version".split()
CAMPAIGNS = {"paired": "Both desktops", "semantic": "Wayagent only"}


def collect(log):
    catalog = {t["id"]: t for t in tasks()}
    scored = [r for r in log if r["status"] != "infrastructure"]
    keys = {key(r) for r in scored}
    if len(keys) != len(scored):
        raise ValueError("Duplicate scored attempt")
    for r in sorted(scored, key=lambda r: (r["mode"], r["model"], r["rep"], int(r["task_id"][1:].split("_")[0]), r["backend"])):
        t = catalog[r["task_id"]]
        other = "regular" if r["backend"] == "wayagent" else "wayagent"
        campaign = CAMPAIGNS[r["mode"]]
        if r["mode"] == "paired" and (r["model"], other, r["task_id"], r["rep"]) not in keys:
            campaign += " (unmatched)"
        data = {**r, "campaign": campaign, "category": t["category"], "difficulty": t["difficulty"]}
        yield {k: data.get(k) for k in FIELDS}


def planned(routes, rows):
    """Every attempt of the schedule, with as many repetitions as each model was given."""
    jobs = []
    for model, mode in routes.items():
        reps = max((r["rep"] for r in rows if r["model"] == model), default=0)
        jobs += [meta for _, meta in matrix({model: mode}, reps=reps)]
    return jobs


def passes(rows):
    return sum(r["status"] == "pass" for r in rows)


def share(rows):
    return f"{passes(rows)}/{len(rows)} ({100 * passes(rows) / len(rows):.0f}%)"


def markdown(rows, summary):
    lines = ["# Desktop benchmark results", "", summary, ""]
    lines += [
        "| Model | Desktop | Passed | Over the limit | Median standard s | Median desktop s | Median generated tokens | Screenshots |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    for model, backend in sorted({(r["model"], r["backend"]) for r in rows}):
        g = [r for r in rows if (r["model"], r["backend"]) == (model, backend)]
        m = {k: median(r[k] for r in g) for k in ("standard_s", "desktop_s", "generated_tokens")}
        lines.append(
            f"| {model.removeprefix('litellm/')} | {backend} | {share(g)} | {sum(r['status'] == 'timeout' for r in g)} "
            f"| {m['standard_s']:.1f} | {m['desktop_s']:.1f} | {m['generated_tokens']:.0f} | {sum(r['screenshots'] for r in g)} |"
        )
    paired = [r for r in rows if r["campaign"] == CAMPAIGNS["paired"]]
    if paired:
        by = {key(r): r["status"] == "pass" for r in paired}
        pairs = [(by[k], by[(k[0], "regular", *k[2:])]) for k in by if k[1] == "wayagent"]
        lines += [
            "",
            f"Of {len(pairs)} pairs, {sum(a and b for a, b in pairs)} passed on both desktops, "
            f"{sum(a and not b for a, b in pairs)} only on wayagent, {sum(b and not a for a, b in pairs)} only on the regular desktop "
            f"and {sum(not a and not b for a, b in pairs)} on neither.",
        ]
        for title, field in [("Category", "category"), ("Task", "task_id")]:
            lines += ["", f"| {title} | wayagent | Median s | regular | Median s |", "|---|---:|---:|---:|---:|"]
            for name in dict.fromkeys(r[field] for r in sorted(paired, key=lambda r: int(r["task_id"][1:].split("_")[0]))):
                w, x = ([r for r in paired if r[field] == name and r["backend"] == b] for b in ("wayagent", "regular"))
                times = [median(r["standard_s"] for r in side) for side in (w, x)]
                lines.append(f"| {name} | {share(w)} | {times[0]:.1f} | {share(x)} | {times[1]:.1f} |")
    return "\n".join(lines) + "\n"


def main():
    log = [json.loads(line) for p in sorted(RESULTS.glob("*.jsonl")) for line in p.read_text().splitlines()]
    if not log:
        raise SystemExit("No campaign logs in " + str(RESULTS))
    if len({r["version"] for r in log}) > 1:
        raise SystemExit("The logs come from different builds")
    routes = json.loads((ROOT / "routes.json").read_text())
    rows = list(collect(log))
    summary = f"{len(rows)} of {len(planned(routes, log))} scheduled attempts scored · {len(log) - len(rows)} infrastructure errors excluded and retried"
    data = dict(summary=summary, rows=rows, routes=routes, tasks={t["id"]: t["category"] for t in tasks()})
    (SITE / "results.json").write_text(json.dumps(data, ensure_ascii=False) + "\n")
    with (SITE / "results.csv").open("w", newline="") as f:
        w = csv.DictWriter(f, FIELDS, lineterminator="\n")
        w.writeheader()
        w.writerows(rows)
    (ROOT / "SUMMARY.md").write_text(markdown(rows, summary))
    print(summary)


if __name__ == "__main__":
    main()
