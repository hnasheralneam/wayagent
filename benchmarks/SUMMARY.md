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

| Category | wayagent | regular |
|---|---:|---:|
| Basic | 12/12 (100%) | 11/12 (92%) |
| Forms | 12/12 (100%) | 12/12 (100%) |
| Visual | 12/12 (100%) | 12/12 (100%) |
| Recovery | 12/12 (100%) | 10/12 (83%) |
| Reasoning | 12/12 (100%) | 11/12 (92%) |
| Workflow | 12/12 (100%) | 7/12 (58%) |
| Applications | 8/12 (67%) | 9/12 (75%) |
| Long horizon | 12/12 (100%) | 12/12 (100%) |

| Task | wayagent | regular |
|---|---:|---:|
| t1_semantic_click | 3/3 (100%) | 2/3 (67%) |
| t2_edit_and_save | 3/3 (100%) | 3/3 (100%) |
| t3_multi_step_form | 3/3 (100%) | 3/3 (100%) |
| t4_canvas_som_grid | 3/3 (100%) | 3/3 (100%) |
| t5_race_modal_recovery | 3/3 (100%) | 2/3 (67%) |
| t6_dynamic_audit_filter | 3/3 (100%) | 2/3 (67%) |
| t7_validation_error_recovery | 3/3 (100%) | 2/3 (67%) |
| t8_nested_workflow_chain | 3/3 (100%) | 2/3 (67%) |
| t9_keyboard | 3/3 (100%) | 3/3 (100%) |
| t10_unicode | 3/3 (100%) | 3/3 (100%) |
| t11_options | 3/3 (100%) | 3/3 (100%) |
| t12_address | 3/3 (100%) | 3/3 (100%) |
| t13_review | 3/3 (100%) | 3/3 (100%) |
| t14_filter | 3/3 (100%) | 3/3 (100%) |
| t15_balance | 3/3 (100%) | 3/3 (100%) |
| t16_route | 3/3 (100%) | 3/3 (100%) |
| t17_revision | 3/3 (100%) | 3/3 (100%) |
| t18_interrupt | 3/3 (100%) | 3/3 (100%) |
| t19_sequence | 3/3 (100%) | 3/3 (100%) |
| t20_position | 3/3 (100%) | 3/3 (100%) |
| t21_drag | 3/3 (100%) | 3/3 (100%) |
| t22_windows | 3/3 (100%) | 3/3 (100%) |
| t23_delay | 3/3 (100%) | 2/3 (67%) |
| t24_approval | 3/3 (100%) | 0/3 (0%) |
| t25_rectangle | 3/3 (100%) | 2/3 (67%) |
| t26_export | 0/3 (0%) | 1/3 (33%) |
| t27_document | 3/3 (100%) | 3/3 (100%) |
| t28_sheet | 2/3 (67%) | 3/3 (100%) |
| t29_reconcile | 3/3 (100%) | 3/3 (100%) |
| t30_migration | 3/3 (100%) | 3/3 (100%) |
| t31_transfer | 3/3 (100%) | 3/3 (100%) |
| t32_resume | 3/3 (100%) | 3/3 (100%) |
