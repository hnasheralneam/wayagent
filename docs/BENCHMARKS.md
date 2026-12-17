# Benchmarks & Empirical Evaluation

This repository includes a reproducible 5-tier desktop automation benchmark suite (`benchmarks/`) designed to evaluate LLM agents across both **`wayagent`** and a **regular vision-only X11 desktop** (`Xvfb 1280x720 + openbox + scrot + xdotool`), plus a **3-way Inkscape poster experiment** for small models.

---

## 1. Benchmark Tasks (`benchmarks/tasks_ab.json`)

| Tier | Task ID | App | What It Tests | Ground-Truth Grader |
| --- | --- | --- | --- | --- |
| **T1** | `t1_semantic_click` | `gtk4-fixture` | Discover `"Save"` button, click, satisfy file save dialog | Output file equals `"initial-content"` |
| **T2** | `t2_edit_and_save` | `gtk4-fixture` | Replace pre-filled `"Document"` field with `"WayAgent-Bench-42"`, save | Output file equals `"WayAgent-Bench-42"` |
| **T3** | `t3_multi_step_form` | `bench_app.py --mode form` | Switch to `"Config"` tab, check `"Strict Mode"`, select `"High"`, type `"ALPHA-99"`, export | Valid JSON `{"strict": true, "priority": "High", "token": "ALPHA-99"}` |
| **T4** | `t4_canvas_som_grid` | `bench_app.py --mode canvas` | Zero-a11y `GtkDrawingArea` with Red/Green/Blue boxes; locate & click Green visually | Output file equals `"HIT:GREEN"` |
| **T5** | `t5_race_modal_recovery` | `bench_app.py --mode chaos` | Click `"Start Check"` → handle async `"Security Check"` modal (`7492`) + `state_rev` bump → enter `"RECOVERED-OK"` → `"Submit & Save"` | Output file equals `"RECOVERED-OK:7492"` |

---

## 2. Controlled A/B Results: `wayagent` vs. Regular Desktop (40 Runs)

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

---

## 3. 3-Way Inkscape Poster Study (Small Model: `nemotron-3.5-lightning-free`)

Raw data: [`benchmarks/poster_out/poster_results.json`](../benchmarks/poster_out/poster_results.json).

| Condition | Completed? | Elapsed | Steps | Tool Calls | Total Tokens (`in+out+reas`) | Cache Read Tokens | Output |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | --- |
| **B. Direct SVG Generation** | **YES** | **17.2 s** | **1** | **0** | **7,646** | **0** | Clean 800×600 SVG (`1,021 B`) |
| **A. `wayagent` + Inkscape** | No | 39.4 s | 6 | 5 | **16,642** (2.2× Direct) | 33,792 | Unmodified starter SVG (`204 B`) |
| **C. Regular Desktop + Inkscape** | No (timeout) | 120.0 s | 44 | 44 | **56,679** (**7.4× Direct**, **3.4× `wayagent`**) | **407,616** (**12× `wayagent`**) | Unmodified starter SVG (`204 B`) |

### Direct SVG Output (`nemotron-3.5-lightning-free`)

![Direct SVG Poster](../benchmarks/poster_out/poster_direct.png)

---

## 4. Reproducing Benchmarks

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
