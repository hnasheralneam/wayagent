# Desktop benchmark results

408 of 408 scheduled attempts scored · 0 infrastructure errors excluded and retried

| Model | Desktop | Passed | Over the limit | Median standard s | Median desktop s | Median generated tokens | Screenshots |
|---|---|---:|---:|---:|---:|---:|---:|
| deepseek-flash | wayagent | 72/72 (100%) | 0 | 14.1 | 3.1 | 1092 | 35 |
| nanbeige-3b | wayagent | 6/72 (8%) | 59 | 95.7 | 16.5 | 7935 | 281 |
| nemochonk-nano | wayagent | 70/72 (97%) | 1 | 23.4 | 13.3 | 910 | 12 |
| qwen4-35b-a3b-intel | regular | 84/96 (88%) | 12 | 38.2 | 9.6 | 2473 | 592 |
| qwen4-35b-a3b-intel | wayagent | 92/96 (96%) | 4 | 23.7 | 2.1 | 2192 | 83 |

Of 96 pairs, 82 passed on both desktops, 10 only on wayagent, 2 only on the regular desktop and 2 on neither.

| Category | wayagent | Median s | regular | Median s |
|---|---:|---:|---:|---:|
| Basic | 12/12 (100%) | 14.3 | 11/12 (92%) | 24.8 |
| Forms | 12/12 (100%) | 34.0 | 12/12 (100%) | 50.7 |
| Visual | 12/12 (100%) | 21.3 | 12/12 (100%) | 13.2 |
| Recovery | 12/12 (100%) | 18.7 | 10/12 (83%) | 46.8 |
| Reasoning | 12/12 (100%) | 12.4 | 11/12 (92%) | 17.9 |
| Workflow | 12/12 (100%) | 25.3 | 7/12 (58%) | 58.7 |
| Applications | 8/12 (67%) | 72.5 | 9/12 (75%) | 41.6 |
| Long horizon | 12/12 (100%) | 46.8 | 12/12 (100%) | 48.0 |

| Task | wayagent | Median s | regular | Median s |
|---|---:|---:|---:|---:|
| t1_semantic_click | 3/3 (100%) | 14.9 | 2/3 (67%) | 65.2 |
| t2_edit_and_save | 3/3 (100%) | 18.1 | 3/3 (100%) | 40.4 |
| t3_multi_step_form | 3/3 (100%) | 26.8 | 3/3 (100%) | 54.2 |
| t4_canvas_som_grid | 3/3 (100%) | 36.3 | 3/3 (100%) | 7.8 |
| t5_race_modal_recovery | 3/3 (100%) | 22.6 | 2/3 (67%) | 64.7 |
| t6_dynamic_audit_filter | 3/3 (100%) | 40.5 | 2/3 (67%) | 93.1 |
| t7_validation_error_recovery | 3/3 (100%) | 30.8 | 2/3 (67%) | 50.0 |
| t8_nested_workflow_chain | 3/3 (100%) | 37.6 | 2/3 (67%) | 64.3 |
| t9_keyboard | 3/3 (100%) | 10.5 | 3/3 (100%) | 14.4 |
| t10_unicode | 3/3 (100%) | 13.8 | 3/3 (100%) | 15.8 |
| t11_options | 3/3 (100%) | 32.8 | 3/3 (100%) | 26.1 |
| t12_address | 3/3 (100%) | 35.3 | 3/3 (100%) | 50.0 |
| t13_review | 3/3 (100%) | 77.2 | 3/3 (100%) | 63.3 |
| t14_filter | 3/3 (100%) | 19.9 | 3/3 (100%) | 21.1 |
| t15_balance | 3/3 (100%) | 7.7 | 3/3 (100%) | 16.0 |
| t16_route | 3/3 (100%) | 10.7 | 3/3 (100%) | 13.3 |
| t17_revision | 3/3 (100%) | 13.5 | 3/3 (100%) | 49.7 |
| t18_interrupt | 3/3 (100%) | 12.9 | 3/3 (100%) | 17.8 |
| t19_sequence | 3/3 (100%) | 19.1 | 3/3 (100%) | 12.8 |
| t20_position | 3/3 (100%) | 21.1 | 3/3 (100%) | 17.9 |
| t21_drag | 3/3 (100%) | 21.5 | 3/3 (100%) | 12.5 |
| t22_windows | 3/3 (100%) | 16.2 | 3/3 (100%) | 39.2 |
| t23_delay | 3/3 (100%) | 25.3 | 2/3 (67%) | 39.3 |
| t24_approval | 3/3 (100%) | 25.3 | 0/3 (0%) | 93.7 |
| t25_rectangle | 3/3 (100%) | 61.0 | 2/3 (67%) | 62.2 |
| t26_export | 0/3 (0%) | 99.5 | 1/3 (33%) | 90.6 |
| t27_document | 3/3 (100%) | 28.9 | 3/3 (100%) | 30.6 |
| t28_sheet | 2/3 (67%) | 79.8 | 3/3 (100%) | 37.3 |
| t29_reconcile | 3/3 (100%) | 17.9 | 3/3 (100%) | 32.7 |
| t30_migration | 3/3 (100%) | 35.3 | 3/3 (100%) | 56.5 |
| t31_transfer | 3/3 (100%) | 94.6 | 3/3 (100%) | 80.8 |
| t32_resume | 3/3 (100%) | 75.9 | 3/3 (100%) | 34.4 |
