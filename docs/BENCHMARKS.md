# Benchmarks & Empirical Evaluation

This repository includes a historical eight-task desktop automation suite (`benchmarks/`) designed to evaluate LLM agents across both **`wayagent`** and a **regular vision-only X11 desktop** (`Xvfb 1280x720 + openbox + scrot + xdotool`), plus a **3-way Inkscape poster experiment** for small models.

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

## 2. Paired Campaigns (current headline)

Each pair is the same model, task and repetition on both desktops. Models: `qwen4-35b-a3b` and its abliterated variant (remote VM), `qwen4-35b-a3b` (containers).

| Campaign | Pairs | `wayagent` | Regular | Median attempt | Mean tokens |
| --- | :---: | :---: | :---: | :---: | :---: |
| Remote VM ([published rows](../site/results.csv)) | 86 | 63 (73%) | 52 (60%) | 36 s vs 58 s | 16.5k vs 22.7k |
| Containers ([`live_podman.jsonl`](../benchmarks/live_podman.jsonl)) | 96 | 59 (61%) | 57 (59%) | 60 s vs 72 s | 17.7k vs 15.1k |

Tasks where the container campaign differed (passes out of 3, `wayagent`–regular): modal recovery 3–0, nested workflow 2–0, edit and save 3–2, form 3–2, audit filter 3–2, windows 2–1, options 0–3, document 0–2, sheet 0–2.

What we know about the losses:

- **Options**: caused by `wayagent`. Pointer input never reached popups, and `click_ref` on a list item ran an unrelated accessibility action and reported success. Both are fixed.
- **Sheet**: invalid for `wayagent`. The image lacked `libreoffice-gtk3`, so LibreOffice could not open without X11. The image is fixed. Separately, `desktop_state` used to hang on Calc, which is also fixed.
- **Document**: Mousepad draws its own Save dialog instead of using the file portal, while the agent guide and prompt said to wait for a portal request. Both now cover this case. The logs hold no transcripts, so this is the likely cause rather than a proven one.

All three tasks have since been completed by a scripted replay through `wayagent` (options locally, document and sheet in the benchmark image). That shows they are possible, not how often a model will succeed.

All figures predate these fixes and have not been re-run.

---

## 3. Historical A/B Study (40 Runs)

An early exploratory study with small models, one attempt per cell and a 65 s limit. Superseded by section 2.

Fresh `opencode v2.4.4` sessions (`--standalone --archived --auto`, `bash`/`read`/`write`/`edit` denied, 65 s timeout per task). Raw data: [`benchmarks/ab_results.json`](../benchmarks/ab_results.json).

### Summary by Model

| Model | `wayagent` Pass Rate | Regular Desktop Pass Rate | `wayagent` Avg Pass Latency | Regular Avg Pass Latency |
| --- | :---: | :---: | :---: | :---: |
| **`deepseek-v4.1-flash-free`** | **4 / 5 (80%)** (T1, T2, T3, T5) | **3 / 5 (60%)** (T1, T2, T5) | **23.8 s** | 45.4 s |
| **`mimo-v2.6-flash-free`** | **4 / 5 (80%)** (T1, T2, T3, T5) | **0 / 5 (0%)** | **44.3 s** | — |
| **`nemotron-3.5-super-vl-free`** | **1 / 5 (20%)** (T1) | **0 / 5 (0%)** | 56.9 s | — |
| **`nemotron-3.5-lightning-free`** | **1 / 5 (20%)** (T1) | **0 / 5 (0%)** | 65.0 s | — |
| **All 4 Models Combined** | **10 / 20 (50%)** | **3 / 20 (15%)** | **3.33× higher pass rate** | — |

### Per-Task Metrics (`deepseek-v4.1-flash-free` & `mimo-v2.6-flash-free`)

| Task | Model | `wayagent` | Regular Desktop |
| --- | --- | --- | --- |
| **T1** Simple | `deepseek` | **PASS** · 27.4 s · 6 tools · 15,236 tok | **PASS** · 31.5 s · 9 tools · 12,377 tok |
| **T1** Simple | `mimo` | **PASS** · 51.1 s · 12 tools · **5,235 tok** | FAIL (65s) · 7 tools · 6,913 tok |
| **T2** Edit & Save | `deepseek` | **PASS** · **13.5 s** · 9 tools · 15,835 tok | **PASS** · 50.8 s · 9 tools · 13,475 tok |
| **T2** Edit & Save | `mimo` | **PASS** · 32.1 s · 8 tools · **9,919 tok** | FAIL (65s) · 8 tools · 12,600 tok |
| **T3** Multi-Tab Form | `deepseek` | **PASS** · **26.8 s** · 10 tools · 15,493 tok | FAIL (65s) · 13 tools · 15,946 tok |
| **T3** Multi-Tab Form | `mimo` | **PASS** · 39.6 s · 9 tools · **9,385 tok** | FAIL (65s) · 9 tools · 16,521 tok |
| **T4** Canvas Grid | `deepseek` | FAIL (65s) · 13 tools · 27,707 tok | FAIL (65s) · 9 tools · 12,887 tok |
| **T4** Canvas Grid | `mimo` | FAIL (65s) · 11 tools · 16,355 tok | FAIL (MISS) · 6 tools · 8,402 tok |
| **T5** Modal Recovery | `deepseek` | **PASS** · **27.4 s** · 10 tools · **13,665 tok** | **PASS** · 54.0 s · 13 tools · 16,939 tok |
| **T5** Modal Recovery | `mimo` | **PASS** · 54.2 s · 12 tools · **11,002 tok** | FAIL (65s) · 8 tools · 8,671 tok |

### Expanded 14-Model & Hard-Task (T1–T8) Evaluation (179 Runs)

Raw merged data: [`benchmarks/ab_results_all.json`](../benchmarks/ab_results_all.json). Includes 10 additional models from LiteLLM (`lfm3`, `nanbeige-3b`, `qwen4-35b-a3b`, `qwen4-35b-a3b-abliterated`, `qwen3.8-flash-next`, `deepseek-flash`) and OpenCode free tier (`big-pickle`, `flint-v1.1-free`, `hy4-flash-free`, `subq-savant-1.4-free`), plus the 3 hard human-level tasks (T6–T8).

| Model | `wayagent` Score | `wayagent` Total Tokens | `wayagent` Avg Pass Time | Regular Score | Regular Total Tokens | Regular Avg Pass Time | Notes |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | --- |
| **`litellm/qwen4-35b-a3b`** | **6 / 8 (75%)** | 102,809 | **33.9 s** | 3 / 8 (37.5%) | 98,293 | 59.8 s | Passed T1, T2, T3, T5, **T6**, **T7** on `wayagent` (2× pass rate, 1.76× faster) |
| **`opencode/deepseek-v4.1-flash-free`** | **4 / 5 (80%)** | 87,936 | **23.8 s** | 3 / 5 (60%) | 71,624 | 45.4 s | Baseline T1–T5 |
| **`opencode/mimo-v2.6-flash-free`** | **4 / 5 (80%)** | 51,896 | **44.3 s** | 0 / 5 (0%) | 53,107 | — | Baseline T1–T5 |
| **`opencode/big-pickle`** | **4 / 8 (50%)** | 109,973 | **42.8 s** | 0 / 5 (0%) | 26,541 | — | 4/5 on T1–T5 (`wayagent`); rate-limited on T6–T8 |
| **`litellm/deepseek-flash`** | **1 / 8 (12.5%)** | 33,211 | **12.3 s** | 0 / 5 (0%) | 7,582 | — | Passed T2 on `wayagent` (6,414 tok) |
| **`litellm/qwen3.8-flash-next`** | **1 / 8 (12.5%)** | 67,506 | 60.4 s | 0 / 5 (0%) | 40,957 | — | Passed T1 on `wayagent` |
| **`litellm/nanbeige-3b`** | **1 / 8 (12.5%)** | 940,786 | 65.0 s | 0 / 8 (0%) | 759,762 | — | Passed T2 on `wayagent` (96,269 tok) |
| **`opencode/nemotron-3.5-super-vl-free`** | **1 / 5 (20%)** | 207,168 | 56.9 s | 0 / 5 (0%) | 188,963 | — | Baseline T1–T5 |
| **`opencode/nemotron-3.5-lightning-free`** | **1 / 5 (20%)** | 239,806 | 65.0 s | 0 / 5 (0%) | 170,571 | — | Baseline T1–T5 |
| **`litellm/lfm3`** | 0 / 8 (0%) | 145,953 | — | 0 / 8 (0%) | 141,025 | — | Timed out on all 8 tasks |
| **`litellm/qwen4-35b-a3b-abliterated`** | 0 / 8 (0%) | 50,732 | — | 0 / 5 (0%) | 29,535 | — | Timed out on all tasks |
| **`opencode/flint-v1.1-free`** | 0 / 8 (0%) | 9,570 | — | 0 / 5 (0%) | 0 | — | Free-tier API rate-limited |
| **`opencode/hy4-flash-free`** | 0 / 8 (0%) | 0 | — | 0 / 5 (0%) | 0 | — | Free-tier API rate-limited |
| **`opencode/subq-savant-1.4-free`** | 0 / 8 (0%) | 0 | — | 0 / 5 (0%) | 0 | — | Free-tier API rate-limited |
| **Combined (14 Models, 179 Runs)** | **23 / 100 (23.0%)** | — | — | **6 / 79 (7.6%)** | — | — | **3.03× higher overall pass rate** |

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
  --out benchmarks/ab_results.json

# Run 3-way Inkscape poster experiment
python3 benchmarks/run_poster_exp.py \
  --model opencode/nemotron-3.5-lightning-free \
  --timeout 120 \
  --out-dir benchmarks/poster_out
```

## 6. Advanced study

[Explore the testing page](https://hnasheralneam.github.io/wayagent/testing.html) · [Snapshot totals](../benchmarks/SUMMARY.md) · [Scenario instructions](../benchmarks/advanced.py) · [Prompt builder](../benchmarks/campaign.py)

The historical dataset includes 21 Wayagent runs without Xvfb counterparts. Matching by model and task leaves 23/79 Wayagent passes and 6/79 Xvfb passes. The original 40 observations are already in the 179-row file. Do not add them again.

The advanced study repeats fixed tasks three times. Desktop order alternates by task and repetition. A pair requires the same model, task and repetition. One-sided outcomes remain visible in the unmatched view. Failure to produce a correct artifact counts as a failure, including timeouts. Launch, provider and transport errors classified as infrastructure are logged separately and retried after the first sweep. The worker stops after six consecutive infrastructure errors.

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
```

Re-run the campaign command to resume from the ignored live.jsonl log. It locks the file, checks the remote fixture and binary hashes, and skips scored attempts. Archive the log and route manifest together before changing versions. A report can be generated between attempts. Use the original log when regenerating a published snapshot. The public downloads exclude prompts, transcripts and raw output details. GitHub Pages serves static files after site changes land on main. CI validates saved results without credentials or inference.

### Grading and measurement

- T1–T8 retain the earlier text and JSON graders. T9–T24 and T29–T32 require the GTK scenario to reach its final stage. The reference sheet for the transfer task opens in a separate Mousepad process.
- T25 checks a positive-size SVG rectangle. T26 checks a decodable PNG with visible pixels. T27 checks trimmed text. T28 checks the first ODS row for 15, 27 and 42 plus a SUM formula. These structural checks do not measure aesthetics.
- Latency measures the OpenCode process, excluding desktop startup, grading and teardown. Median and nearest-rank p95 include failed attempts. First tool latency starts at the first timestamped agent event. Token totals follow the original input + output + reasoning convention, with cache reads separate.
- OpenCode may batch operations inside a code tool. Interaction counts are estimates from submitted operation names and action arguments. Unknown counters stay blank. The Wilson interval is descriptive and does not model within-model correlation.
