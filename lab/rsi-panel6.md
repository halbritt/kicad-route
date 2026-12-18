# Panel6 routing result, cycle 20

On 18 December 2026 the campaign accepted a gain from 7/12 to 8/12 development boards. Both holdouts still passed. The nine prior successes produced identical PCB bytes. The new pass was MAX2771. KiCad 10.0.9 reported zero opens, zero added errors and unchanged placement and pad geometry. Re-reading the ten passing outputs confirmed that all 2,157 original tracks and 424 original vias retained their identities, geometry, nets, layers and lock state.

## What changed

On boards with multilayer pours, the bank-skew strategy protects space for surface pad exits before sampling. It can follow connected branches, detour around obstacles on one layer, or move a generated via and reconnect the affected nets in a transaction. The grid considers both imported and generated copper. The engine checks each proposed edge against continuous geometry. Short leads to vias can reconnect pads at risk of isolation after refill. The search also removes redundant generated copper and trims overhangs while checking that required connections remain intact.

These steps address different failures. The development experiments reached internal connectivity with one native open and 19 dangling items. Stitching and pruning removed the open and all but four warnings. Trimming the remaining overhangs allowed native publication. Native validation and the independent refill grade remain mandatory.

## Measurement

Each board had one scored whole-board run on the original input with existing copper protected. The limits were 100,000 expansions, 100,000,000 work units and 900,000 ms. MAX2771 used 95,626 expansions, 75,596,502 work units and 7,353 ms. It had 41 vias, 287 track segments and 613.87 mm of track. The controller separately checked partial routes, scoped probes and fresh and continued repair runs. The retained TIGARD checkpoint stayed at 16 opens. The other incomplete cases were ESP32 DevKit LiPo, ESP-Prog and JML.

| Identity | Value |
|---|---|
| Baseline | `af82722b25da05fd9f3ffd2bac5665a6e009f4ca` |
| Retained research | `68b78dab196baf75085472729279a1bd284f9b07` |
| Campaign candidate | `5dea2fcb332684341fe84edf094e5297f7ac1923` |
| Measured rust-engine tree | `33137118d54e5cf2128b3073b10fbf9e559fc34e` |
| Campaign input digest | `8f64610ed08600092453dc19c92f61ded946fb62c8bb01bb2ff654918028b6b4` |
| Proposal SHA-256 | `6ae44e84bff755e935542270926a902b0624fa3bd9bd5ca448ddc5a57e29c30a` |
| MAX2771 PCB SHA-256 | `c34c491b0be38784b1808e3361c6194e38e89c158c211eeb137a9b38b403284f` |

## Verification

Run `mise run test:rust-engine` from the repository for the Rust and native tests. Six synthetic tests in `rust-engine/src/search/sampled_connections/channel_tests.rs` cover via displacement, rollback, scope and budgets, obstacle detours and protected branch cleanup. They use generated fixtures.

The full comparison requires the original private panel and campaign ledger. In the campaign state directory, inspect `runs/00000020/result.json`, `candidate.json`, `candidate/build.json` and `cargo-test.log` under that run. Verify the input digest and proposal hash, then compare `candidate.json` against the initial baseline and cycle 3 research measurement. Check the separate checkpoint, evidence and repair results for each reference as described in [RSI comparisons](rsi-experiments.md). Each repair audit covers both arms on all 14 cases.

To reproduce the engine state, use the campaign repository and the measured revision above. Check `git rev-parse HEAD:rust-engine` against the measured tree before adding the test module. Use the locked offline Cargo build and the original configuration in an isolated copy of the pre-cycle campaign as described in [the controller guide](rsi.md). Keep private case details in the local ledger.

### Integration check

The measured bridge SHA-256 was `ef2d8d30454360df45c83ec43e90276d9b414f0e7e1285eb2a2651f489a9027a`. Use the copy in the cycle 20 candidate directory for exact reproduction. The integration suite exposed a separate input validation defect on both the previous trunk and the new router. KiCad 10.0.9 converted a folded graphic arc to a segment during board loading, dropping the midpoint. The updated bridge checks source arc points before loading, using the same degeneracy check as the decoded geometry. All 14 original boards and all ten passing outputs passed that validation. The controller detects the changed bridge digest and remeasures its incumbent on the next cycle.

A separate native shape test exposed the same conversion for a noncollinear, nearly full copper arc. For a converted track with a matching UUID and endpoints, the bridge preserves the original midpoint in the request so the engine can reject unsupported extents. Applying edits to a board with a flattened copper arc is refused.

The frozen campaign uses the measured native bridge for routing. With a different hash the frozen engine would force Python export, which changes one of the five requests that used Rust export. The checkpoint observer uses the current trunk bridge independently.
