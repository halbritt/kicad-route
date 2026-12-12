# Reproducing RSI comparisons

The experimental arms are opt-in. The live board list, scoring inputs and incumbent remain independent. Use an isolated campaign directory and do not share protected results with the proposer.

## Controller and evidence

Each measured result has a private `comparisons` section keyed by parent, retained research, incumbent and initial anchor. Equivalent references reuse the measurement. The full decision is made against the incumbent. A full gain needs the ordinary anchor, partial and repair protections. Only fallback research can earn checkpoint credit. A disagreement between retained and actual parent credit cannot displace retained work. A new measurement identity resets the anchor and research lineage. Vetoes, multiset differences and stage durations stay in the private ledger.

| Evidence | Required | When absent |
|---|---|---|
| Native request | Every comparison, including a clean completion | Reject missing or changed digest |
| Native physical grade | Complete outputs | Require geometry, description counts and stable item IDs with positions. A clean completion supersedes its partial grades |
| Development frontier | Enabled, exhausted search with positive expansions | Reject unavailable grade, added findings, lost geometry or more opens |
| Development net probes | Enabled on unsuccessful whole requests without explicit net filters | Require matching nets, hashes and initial opens. Retain clean probe gains |
| Repair, fresh and continued | Both arms on every case when enabled | Reject even identical skips, including unsupported flags or pooled budgets. Neither arm may introduce any findings |
| Protected boards | Whole and repair decisions only | Never requested as development probes or history |

The physical guard compares native error item identities and coordinates as multisets. It is conservative when generated item UUIDs change. Missing files block a decision. The existing evaluator still grades original geometry, sidecars, refill and cost. Its input hash has not been changed to run these studies.

### Proposal settings

* `source_policy: "execution"` puts complete implicated production modules first. Default is `classic`. Each subscription attempt records model, source selector hash, prompt hash, target and file selection.
* `balanced_targets: true` schedules each parent's served calls in blocks of eight. Four are existing failures, two are visible `challenge_cases`, one is passing quality and one uses additional evidence. Empty pools fall back to failures or all visible cases. Counts balance status and target separately. A fourth served start regularly returns to the incumbent. A rejected quota check consumes no slot.
* `observations: true` accepts only an empty edit list with one literal hypothesis, `[observe:contact]`, `[observe:joins]`, `[observe:blockers]` or `[observe:work]`. Responses use existing preflight facts or matched trace readings. A repeated net among three leaders is a lower bound. Sampled probes do not establish removability. No model-generated commands or routing interventions run. Requests are scoped by parent, policy, inputs including tools and budgets, native request and observed evidence. The next served call on the same parent consumes the result.
* `correct_once: true` lets the next proposal see bounded Rust compiler codes or a test failure category. A correction consumes a normal call. It cannot request a further correction. The history excludes supplied patches, mismatched policy or inputs and unrelated parents. Only the transition onto a new measured parent carries forward.

## Continuing across distinct gaps

Run from the repository root with a verified development measurement and a new output path.

```sh
mise run host:exec --timeout 40m --weight 1 -- /usr/bin/python3 -B lab/rsi_gaps.py "$config" "$measurement" "$output" esp32_devkit_lipo tigard
```

The controls use the existing paired experiment. Regrade the same starting copper. For the second slice, choose one endpoint on the net with most remaining gaps, break ties by name and never repeat that net. Recompute the gaps on accepted copper. Stop after eight attempts, an empty pool, an unknown charge or the first exhausted limit. The sweep subtracts actual native work and expansions including failures. It uses a single monotonic deadline and separately reports diagnostic replay and grading. No generated copper is deliberately lifted for this experiment. All trials use disposable copies.

Two runs of revision `6052facfc2d38fd2eb495bf018ef05bb58522dfd` reproduced each physical grade and the same charged counters. Per slice the ceilings were 100 million work, 100,000 expansions and 900 seconds. The pooled fresh route has both slices. All rows passed geometry with zero new DRC errors. None finished the board.

| Board | Arm | Opens | Vias | Length (mm) |
|---|---|---:|---:|---:|
| ESP32 DevKit LiPo | Initial and single gap | 30 | 50 | 910.39 |
| ESP32 DevKit LiPo | Two distinct attempts | 30 | 50 | 910.39 |
| ESP32 DevKit LiPo | Fresh | 29 | 56 | 968.33 |
| TIGARD | Initial and single gap | 18 | 133 | 1686.35 |
| TIGARD | Eight distinct attempts | 15 | 135 | 1788.49 |
| TIGARD | Fresh | 17 | 149 | 1760.05 |

TIGARD used 11,398,712 work and 32,747 expansions in 15.58 and 12.61 seconds. ESP32 used 52,368,791 work and all 100,000 expansions in 11.87 and 10.56 seconds. First-run grading took 3.73 and 2.25 seconds respectively. Only ESP32 needed diagnostic replay, with 39,277,159 replay work in 1.43 seconds. Retain the partial result as a research finding only. The original-input comparisons do not support a promotion.


## Retrospective comparison coverage

Across the 40 measured candidates from iterations 64 through 295, one lacked an expected partial grade. Twelve checkpoint comparisons differed between actual parent and incumbent. The retained research reference differed from the actual parent on 21 starts. Nineteen candidates had complete cached, policy-matched repair comparisons against both parent and retained reference. Six of these produced different repair vetoes. The remaining 21 lack the paired evidence for that comparison. No missing arm is inferred from the other arm.

With the visible six cases in the measured snapshot, 100 simulated slots, a quota failure on every fifth attempt, reversed ordering and ledger reload on every step, both parents saw all six targets. The 80 served calls divided into 60 research and 20 incumbent starts. This checks schedule coverage only. The selector, observer, scheduling and correction policies each require a separate matched physical comparison before adoption.

## Local conflict probes

Run `python3 -B -m lab.rsi_conflicts PARENT_JSON CANDIDATE_JSON BENCH_DIR NEW_OUTPUT DEVELOPMENT_NAME --size 4` under host admission, using trusted local archives. Repeat with size 16 and a different output directory. The parent checkpoint selects a net with the most remaining gaps, then neighboring nets by pad distance to its unconnected endpoints. Filters must be literal and unambiguous. The same scope runs on both binaries, against the original, unmodified project. The study is separate from the evaluator so it cannot grant credit or veto a candidate.

From the 40 historical comparisons select the most recent occurrence per family and available outcome class. These were 287 (ESP32 tie and TIGARD regression), 277 (TIGARD tie) and 274 (both gained). Outcomes here are whole-request **checkpoint** opens and errors, with native refill and geometry. These were exhausted requests, so the data do not establish sensitivity to a successful completion.

| Scope | Ties | Ungraded pairs | Scope mismatch | Missed gains among graded pairs | Missed losses among graded pairs |
|---|---:|---:|---:|---:|---:|
| Existing 4 | 5 | 0 | 0 | 2 | 1 |
| Local 4 | 5 | 0 | 0 | 2 | 1 |
| Existing 16 | 3 | 2 | 0 | 1 | 1 |
| Local 16 | 2 | 3 | 0 | 0 | 1 |

The two ungraded legacy scopes include one gain. The three ungraded local scopes include both gains. Across 20 calls per method, archived native wall time was 46.30 s and the new run took 63.60 s (89.06 s including staging and grading). These times are from different runs under different load. Keep local probes diagnostic only.
