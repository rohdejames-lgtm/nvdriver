# mVolt+ controls and the bridge to the card

Source: mVolt+ v0.50.13 (closed source) driven read-only on an RTX 3080 and an RTX 4070 SUPER, driver 582.78.
UI captured by scrolling every section on both cards. Nothing was written to either GPU.

## How mVolt+ reaches the hardware

| Layer | Used for | Status |
|---|---|---|
| NVML (`nvml.dll`) | clock lock range, power limit, telemetry, clock offsets | documented; GpuTune already uses it |
| NVAPI private interface via `nvapi_QueryInterface(id)` | voltage limits/offsets, OCP, voltage boost, V/F curve, fans | undocumented numeric IDs; **not yet confirmed per control** |
| PawnIO driver | CPU/RAM sensors only | not relevant to GPU tuning |

Attempt to log the exact IDs: a pass-through `nvapi64.dll` placed beside a copy of mVolt+ logged 0 calls, so mVolt+
does not load a local copy. Next options: hook `nvapi_QueryInterface` inside the process (needs injection, only on a
copy, never on the user's running instance), or read the disassembly for the ID constants. Candidate IDs from the
community table are in `nvapi-ids-community.csv` (voltage boost, VFP curve, clock boost table/mask/lock, voltage
domains status, power policies/topology, thermal policies, Pstates20, cooler). **Do not call any ID with a write
until its struct layout is confirmed against a read that matches mVolt+'s displayed value.**

## Controls (per card)

| Control | RTX 3080 | RTX 4070 SUPER | What it does |
|---|---|---|---|
| Core voltage limits (NVVDD min/max) | 725–1081.25 mV, allowed ≤1150 | 870–1100 mV, allowed ≤1150 | Bounds on the core rail the boost algorithm may pick |
| Core voltage offset | bounds unknown | bounds unknown | Shifts the V/F curve voltage |
| Core clock offset | ±1000 MHz | ±1000 MHz | Shifts boost clocks (NVML new API works) |
| GPU clock range lock | 0–2100 MHz | 0–3105 MHz | Locks min/max core clock (NVML) |
| OCP limit | 1–205 A | 1–189 A | Over-current protection ceiling |
| MSVDD limits | 756.25–1081.25 mV | unavailable | Secondary/fabric rail bounds |
| XBAR / SYS / Video clock offset | ±1000 MHz | ±1000 MHz | Fabric/system/video domain clocks |
| XBAR / Video voltage offset | XBAR avail; SYS, Video unavailable | XBAR, Video avail; SYS unavailable | Voltage for those domains |
| NVVDD/MSVDD clock ratio | 0.95 | unavailable | Ratio between rails |
| Memory clock offset | −1000..3000 MHz (NVML units are 2×) | same | Memory transfer rate |
| Power limit | 29–110 % | 45–100 % | Board power target (NVML) |
| Power cap (W) | 1–375 | 1–220 | Absolute watt cap |
| Voltage boost | 0–100 % | 0–100 % | Raises voltage available to boost |
| Thermal limits / inputs | partly unavailable | same | Temperature targets |
| Fans | all/Fan1/Fan2 | same | Manual fan control |

Not captured: V/F Curve, Fan Curve, Telemetry, Overview, Boost lock tabs (message clicks on tab buttons had no effect).

## Safety policy for GpuTune

No official safe maximum is published. Community sources: stock 4070 SUPER ≈1.10 V, Ampere 3080 typically 0.8–1.025 V;
undervolting is generally safe, overvoltage plus heat accelerates electromigration. mVolt+ itself warns of damage;
driver 621.01+ no longer enforces voltage limits.

1. Hard ceiling = the card's own "allowed" limit (≤1150 mV core). Never exceed it.
2. Default direction is undervolt / efficiency; overvoltage is a separate switch, off by default, with a warning.
3. Every write is journalled and restored on exit/crash (existing crash journal), temperature limit 85 °C.
4. Start at small steps, verify with the existing memory/tensor correctness test after each step.
