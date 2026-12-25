# Benchmarks & Empirical Evaluation

Model-driven desktop tasks (`benchmarks/`) on **`wayagent`** and on a **regular vision-only X11 desktop** (`Xvfb 1280x720 + openbox + scrot + xdotool`), plus a **3-way Inkscape poster experiment** for small models. Tasks 1 to 8 are listed below; [`advanced.py`](../benchmarks/advanced.py) defines 9 to 32.

---

## 1. Benchmark Tasks (`benchmarks/tasks_ab.json`)

| Tier | Task ID | App | What It Tests | Ground-Truth Grader |
| --- | --- | --- | --- | --- |
| **T1** | `t1_semantic_click` | `gtk4-fixture` | Discover `"Save"` button, click, satisfy file save dialog | Output file equals `"initial-content"` |
| **T2** | `t2_edit_and_save` | `gtk4-fixture` | Replace pre-filled `"Document"` field with `"WayAgent-Bench-42"`, save | Output file equals `"WayAgent-Bench-42"` |
| **T3** | `t3_multi_step_form` | `bench_app.py --mode form` | Switch to `"Config"` tab, check `"Strict Mode"`, select `"High"`, type `"ALPHA-99"`, export | Valid JSON `{"strict": true, "priority": "High", "token": "ALPHA-99"}` |
| **T4** | `t4_canvas_som_grid` | `bench_app.py --mode canvas` | Zero-a11y `GtkDrawingArea` with Red/Green/Blue boxes; locate & click Green visually | Output file equals `"HIT:GREEN"` |
| **T5** | `t5_race_modal_recovery` | `bench_app.py --mode chaos` | Click `"Start Check"` → handle async `"Security Check"` modal (`7492`) + `state_rev` bump → enter `"RECOVERED-OK"` → `"Submit & Save"` | Output file equals `"RECOVERED-OK:7492"` |
| **T6** | `t6_dynamic_audit_filter` | `bench_app.py --mode audit` | Cross-tab ledger lookup: filter `[APPROVED]` rows, sum USD (`3`, `$900`), switch to `"Reconcile"`, reveal dynamic code (`AUD-8841`), fill 3 fields + sign-off, export | Valid JSON `{"approved_count": 3, "approved_total": 900, "audit_code": "AUD-8841", "signed_off": true}` |
| **T7** | `t7_validation_error_recovery` | `bench_app.py --mode deploy` | Click `"Validate & Deploy"` → read runtime `"Validation Failed"` modal rules (`-prod`, port `>= 8443` + TLS) → dismiss, fix pre-filled fields, re-deploy | Valid JSON `{"service": "api-prod", "port": 8443, "region": "us-east", "tls": true}` |
| **T8** | `t8_nested_workflow_chain` | `bench_app.py --mode chain` | 3-stage chained workflow: Modal 1 reversed digits (`4921` → `1294`), Modal 2 SLA checkbox override, read dynamic token (`CHAIN-77X`), finalize & save | Output file equals `"CHAIN-77X:1294:SLA_OK"` |

---

## 2. Results (December 2026)

408 scored attempts: 32 tasks on both desktops with `qwen4-35b-a3b`, and the 24 tasks that need no vision on `wayagent` with three other models, three repetitions each. Raw logs: [`benchmarks/results/`](../benchmarks/results). Per-task tables: [`SUMMARY.md`](../benchmarks/SUMMARY.md).

| Model | Desktop | Passed | Over the limit | Median standard s | Median generated tokens | Screenshots |
| --- | --- | :---: | :---: | :---: | :---: | :---: |
| `qwen4-35b-a3b` | `wayagent` | **92 / 96 (96%)** | 4 | **23.7** | 2,192 | 83 |
| `qwen4-35b-a3b` | regular | 84 / 96 (88%) | 12 | 38.2 | 2,473 | 592 |
| `deepseek-flash` | `wayagent` | 72 / 72 (100%) | 0 | 14.1 | 1,092 | 35 |
| `nemochonk-nano` | `wayagent` | 70 / 72 (97%) | 1 | 23.4 | 910 | 12 |
| `nanbeige-3b` | `wayagent` | 6 / 72 (8%) | 59 | 95.7 | 7,935 | 281 |

Of the 96 pairs, 82 passed on both desktops, 10 only on `wayagent`, 2 only on the regular desktop and 2 on neither. All 16 `qwen4-35b-a3b` failures ran over the limit. The largest differences: approval workflow 3–0 for `wayagent`; image export 0–3 against 1–3, where all three `wayagent` attempts produced a correct file but too late.

### Standard seconds

A real-time limit mostly measures how fast a model is served. Attempts are limited in *standard seconds* instead: the time desktop tools really took, plus generated tokens (output and reasoning) at a fixed 100 per second. The limit is 90, or 240 for long tasks. A real-time stop at ten times the limit catches stalled endpoints.

### What happens with more time

The eight tasks with the most earlier failures ran again with ten times the limit ([`extra-time`](../benchmarks/results/extra-time)), three times per desktop with `qwen4-35b-a3b`.

| Task | `wayagent` | Median s | Regular | Median s |
| --- | :---: | :---: | :---: | :---: |
| T5 modal recovery | 3 / 3 | 28 | 3 / 3 | 69 |
| T6 audit filter | 3 / 3 | 39 | 3 / 3 | 111 |
| T13 review | 3 / 3 | 66 | 3 / 3 | 93 |
| T23 delay | 3 / 3 | 22 | 3 / 3 | 30 |
| T24 approval | 3 / 3 | 53 | 3 / 3 | 138 |
| T25 rectangle (Inkscape) | 3 / 3 | 65 | 2 / 3 | 45 |
| T26 export (Inkscape) | 3 / 3 | 137 | 3 / 3 | 106 |
| T28 sheet (Calc) | 3 / 3 | 88 | 3 / 3 | 32 |

With enough time the model completes nearly all of them on either desktop. `wayagent` is faster in windows with good accessibility trees, and slower in Inkscape and Calc.

### Limits of these results

- One model ran on both desktops, and most tasks are small GTK apps written for this benchmark. The comparison does not show that `wayagent` is better by the same margin with other models or apps.
- Prompts differ per desktop because each explains its own tools.
- The results describe commit `7c2f0f3` with the regular desktop's adapter from `ab2e3bb`. Two later fixes are not included: clicks that missed when an earlier action of the same batch had moved the page, and lost letters in WebKitGTK pages.
- The time a model needed to write a tool call was counted twice, as tokens and as desktop time. This added about 0.3 to 0.7 s per run for `qwen4-35b-a3b`, and 15 to 30 s for models on slow endpoints. It is fixed in the benchmark runner; new figures will follow.
- Earlier campaigns, including the figures published here before, are withdrawn. The regular desktop's click tool hung for ten seconds and did nothing when the pointer was already on the target, which made that desktop look worse than it is. They also used real-time limits and older builds.

---

## 3. Everyday tasks

Twelve tasks in applications people use, added after the tasks above to check that improvements are not specific to them: [`benchmarks/everyday`](../benchmarks/everyday), raw logs in [`results/everyday`](../benchmarks/results/everyday). Limit 240 standard seconds, three repetitions.

| Task | Application | `wayagent` | Median s | Regular | Median s |
| --- | --- | :---: | :---: | :---: | :---: |
| Filter a shop, order, check out | Chromium | 3 / 3 | 28 | 3 / 3 | 43 |
| Find a fact in a long article | Firefox | 3 / 3 | 14 | 3 / 3 | 24 |
| Compare orders across four pages | Chromium | 3 / 3 | 36 | 3 / 3 | 50 |
| Submit an expense with a file | Firefox | 3 / 3 | 43 | 3 / 3 | 27 |
| Drag cards on a board | Chromium | 3 / 3 | 35 | 3 / 3 | 22 |
| Change settings, confirm with a PIN | Epiphany | 2 / 3 | 49 | 3 / 3 | 32 |
| Count log lines | Xfce Terminal | 3 / 3 | 23 | 3 / 3 | 31 |
| Edit a configuration file | GNOME Text Editor | 3 / 3 | 26 | 3 / 3 | 44 |
| Edit a list | KWrite | 3 / 3 | 32 | 3 / 3 | 82 |
| Rename and delete files | Nautilus | 3 / 3 | 30 | 3 / 3 | 24 |
| Write and save a letter | LibreOffice Writer | 3 / 3 | 62 | 3 / 3 | 54 |
| Read a PDF invoice, note the total | Evince, Mousepad | 3 / 3 | 32 | 3 / 3 | 47 |
| **Total** (`qwen4-35b-a3b`) | | **35 / 36** | 32 | **36 / 36** | 36 |

On `wayagent` only: `deepseek-flash` 36 / 36, `nemochonk-nano` 35 / 36, `nanbeige-3b` 17 / 36.

The one `qwen4-35b-a3b` failure was a bug in `wayagent`: a click overtook the last typed letters. It is fixed, and the [browser suite](../tests/browser/README.md) now covers the case.

---

## 4. 3-Way Inkscape Poster Study (Small Model: `nemotron-3.5-lightning-free`)

Raw data: [`benchmarks/poster_out/poster_results.json`](../benchmarks/poster_out/poster_results.json).

| Condition | Completed? | Elapsed | Steps | Tool Calls | Total Tokens (`in+out+reas`) | Cache Read Tokens | Output |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | --- |
| **B. Direct SVG Generation** | **YES** | **17.2 s** | **1** | **0** | **7,646** | **0** | Clean 800×600 SVG (`1,021 B`) |
| **A. `wayagent` + Inkscape** | No | 39.4 s | 6 | 5 | **16,642** (2.2× Direct) | 33,792 | Unmodified starter SVG (`204 B`) |
| **C. Regular Desktop + Inkscape** | No (timeout) | 120.0 s | 44 | 44 | **56,679** (**7.4× Direct**, **3.4× `wayagent`**) | **407,616** (**12× `wayagent`**) | Unmodified starter SVG (`204 B`) |

### Direct SVG Output (`nemotron-3.5-lightning-free`)

![Direct SVG Poster](../benchmarks/poster_out/poster_direct.png)

---

## 5. Reproducing Benchmarks

```bash
# Run A/B benchmark (wayagent vs regular Xvfb desktop)
python3 benchmarks/run_ab_bench.py \
  --backends wayagent regular \
  --models opencode/deepseek-v4.1-flash-free opencode/mimo-v2.6-flash-free \
  --timeout 65 \
  --out ab_results.json

# Run 3-way Inkscape poster experiment
python3 benchmarks/run_poster_exp.py \
  --model opencode/nemotron-3.5-lightning-free \
  --timeout 120 \
  --out-dir benchmarks/poster_out
```

## 6. Advanced study

[Explore the testing page](https://hnasheralneam.github.io/wayagent/testing.html) · [Snapshot totals](../benchmarks/SUMMARY.md) · [Scenario instructions](../benchmarks/advanced.py) · [Prompt builder](../benchmarks/campaign.py)

The advanced study repeats fixed tasks three times. Desktop order alternates by task and repetition. A pair requires the same model, task and repetition. One-sided outcomes remain visible in the unmatched view. A correct artifact finished after the limit counts as a timeout. Launch, provider and transport errors classified as infrastructure are logged separately and retried after the first sweep. The worker stops after six consecutive infrastructure errors.

The two-color tool probe tests a narrow capability. A route that passes the basic call but misses either color is assigned the Wayagent-only track. That track omits the four canvas and four application tasks. Unlisted models and failed tool probes are recorded in the route manifest. Only the intersection of configured OpenCode aliases and the advertised LiteLLM inventory is probed. No cost conversion is applied because the proxy supplies no verified per-route price schedule.

### Run from the repository root

Use an isolated disposable benchmark VM. The MCP launchers run the agent's requested applications on it. Use the same layout as the original suite, with matching fixture, daemon and MCP builds, both GTK scripts and the Xvfb MCP adapter in place. Install GTK4 GI bindings, python3-gi-cairo, Xvfb, Openbox, scrot, xdotool, Mousepad, LibreOffice Calc and Inkscape. Set WAYAGENT_BENCH_HOST to the SSH destination. Use an OpenCode LiteLLM provider configured with a base URL, API key and model map. The Python probe reads that provider from the local OpenCode JSON configuration. Keep the raw log private.

```bash
python3 -m pip install pillow playwright
python3 -m playwright install chromium
python3 -m unittest discover -s benchmarks -p test_lab.py
scp benchmarks/advanced.py "$WAYAGENT_BENCH_HOST:wayagent/benchmarks/"
# Only refresh eligibility before a new campaign.
python3 benchmarks/probe.py
env -u LITELLM_API_KEY python3 benchmarks/campaign.py
python3 benchmarks/report.py
python3 benchmarks/check_site.py
# Everyday tasks, and runs with ten times the limit; each needs its own log.
python3 benchmarks/campaign.py --mode podman --suite everyday --image localhost/wayagent-everyday --log everyday.jsonl
python3 benchmarks/campaign.py --mode podman --limit-scale 10 --log extra-time.jsonl
```

Re-run the campaign command to resume from the log given with `--log`. It locks the file, checks the remote fixture and binary hashes, and skips scored attempts. Archive the log and route manifest together before changing versions. A report can be generated between attempts. Use the original log when regenerating a published snapshot. The public downloads exclude prompts, transcripts and raw output details. GitHub Pages serves static files after site changes land on main. CI validates saved results without credentials or inference.

### Grading and measurement

- T1–T8 retain the earlier text and JSON graders. T9–T24 and T29–T32 require the GTK scenario to reach its final stage. The reference sheet for the transfer task opens in a separate Mousepad process.
- T25 checks a positive-size SVG rectangle. T26 checks a decodable PNG with visible pixels. T27 checks trimmed text. T28 checks the first ODS row for 15, 27 and 42 plus a SUM formula. These structural checks do not measure aesthetics.
- Standard seconds exclude desktop startup, grading and teardown. Median and nearest-rank p95 include failed attempts. First tool latency starts at the first timestamped agent event. Token totals follow the original input + output + reasoning convention, with cache reads separate.
- OpenCode may batch operations inside a code tool. Interaction counts are estimates from submitted operation names and action arguments. Unknown counters stay blank. The Wilson interval is descriptive and does not model within-model correlation.
