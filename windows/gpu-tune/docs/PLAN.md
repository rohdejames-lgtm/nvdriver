# Plan: voltage tuning and the depth 1–10 scale

## Phase 0 – bridge (superseded: use the mVolt+ CLI, see docs/research/mvolt-cli.md)
1. Confirm exact NVAPI IDs: in-process hook on a *copy* of mVolt+, or disassembly of ID constants.
2. New `nvapi.rs`: `nvapi_QueryInterface` wrapper, read-only getters only.
3. Verify against mVolt+'s displayed values (3080: 725–1081.25 mV, 205 A; 4070 SUPER: 870–1100 mV, 189 A).
   No write is added until this matches on both cards.

## Phase 1 – guarded writes
Undervolt first (core voltage offset / limits), then OCP, voltage boost, XBAR/Video offsets. Each write: journal entry,
restore on exit, temperature and correctness checks, hard ceiling from the card's "allowed" limit.

## Phase 2 – depth scale (each depth includes the ones below)
| Depth | Settings explored |
|---|---|
| 1 | power limit, memory offset |
| 2 | + core clock offset |
| 3 | + clock cap (efficiency) |
| 4 | + core voltage offset (undervolt only) |
| 5 | + core voltage limits |
| 6 | + OCP limit, power cap |
| 7 | + voltage boost |
| 8 | + XBAR/SYS/Video clock and voltage offsets |
| 9 | + MSVDD limits and NVVDD/MSVDD ratio (where available) |
| 10 | + V/F curve points, joint refinement; overvoltage only if the user enabled it |

Goals: **Max tokens/sec** (score = weighted geometric mean of bandwidth and tensor vs baseline) and **Efficiency
tokens/watt** (score / power ratio). Existing trial length, step counts and soak time scale with depth; settings a card
reports as unavailable are skipped. Higher depth ⇒ more trials; each trial is verified for correctness before kept.

## Open items
- Exact NVAPI IDs/struct layouts (Phase 0).
- No tuning run has been done on the user's GPUs; needs the user's go-ahead.


## Implemented (mVolt+ route)
Depth table above is superseded by the one in README "Voltage tuning (through mVolt+)":
depth 4 core voltage limits, 6 XBAR offset, 8 fabric voltage limits, 10 voltage boost (overvoltage switch only).
Not yet verified on a real card.
