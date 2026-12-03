# NVAPI private interface: verified read-only layouts (driver 582.78)

Method: `nvapi_QueryInterface(id)` from `nvapi64.dll`, handle from `NvAPI_EnumPhysicalGPUs` (ids 0x0150E828 init,
0xE5AC921F enum). The struct header word is `size | (version << 16)`; a wrong word returns -9, so size/version were
found by scanning sizes 4..0x1800 and versions 1..4 with **read-only getters only**. Nothing was written to either card.
GPU index 0 = RTX 3080, index 1 = RTX 4070 SUPER (confirmed by the values below).

| Function (id) | Header word | Result | Cross-check against mVolt+ |
|---|---|---|---|
| GetCurrentVoltage (465f9bcf) | 0x0001004c | u32 at byte offset 0x28 = microvolts | 3080 idle 0xb40dc = 0.7375 V (mVolt+ 0.742 V); 4070 0xd59f8 = 0.874 V (mVolt+ 0.873–0.877 V) |
| ClientPowerPoliciesGetInfo (34206d86) | 0x000100b8 (v1) or 0x000208c8 (v2) | min/default/max power in 1/1000 %: 3080 29412 / 100000 / 110294; 4070 45455 / 100000 / 100000 | matches mVolt+ power limit 29–110 % and 45–100 % |
| ClientPowerTopologyGetInfo (a4dfd3f2) | 0x00010018 | works, fields not decoded | – |
| GetCoreVoltageBoostPercent (9df23ca1) | 0x00010028 | works, value 0 at default | mVolt+ voltage boost default 0 % |
| GetClockBoostRanges (64b43a6a) | 0x00010928 | rc 0, first field 3, ranges zero | needs mask first; not decoded |
| GetVoltageDomainsStatus (c16c7e2c) | 0x0001008c | rc -104 (not supported) | voltage limits must come from another id |
| GetVFPCurve (21537ad4) | none found up to 0x1800 | always -9 | larger struct or different layout |
| GetPstates20 (6ff81213) | none found up to 0x1800 | always -9 | – |

## Still unknown
Voltage limits (NVVDD min/max), core voltage offset, OCP limit, XBAR/Video offsets, V/F curve. None are exposed by the
ids above; they need either the right ids (observe mVolt+ in-process) or struct layouts beyond the scan range.
No setter has been called. Setters stay off until each has a getter that matches mVolt+ and a restore path.

## Static ID search in mVolt+.exe (4,530,176 bytes)
Searched the exe for the 4-byte little-endian value of 78 community ids (voltage, clock boost, VFP, Pstates20, power
policy/topology, thermal, cooler, GPS and identity ids). Present: Initialize (0150e828), EnumPhysicalGPUs (e5ac921f),
GPU_GetFullName (ceee8e9f), GPU_GetPCIIdentifiers (2ddfb66e), GPU_GetVbiosVersionString (a561fd7d),
SYS_GetDriverAndBranchVersion (2926aaad). **Absent: every voltage, VFP, clock-boost, power-policy and Pstates20 id.**

Conclusion: mVolt+ does not use the community ids for voltage/OCP/curve control. Either it uses ids not in the public
table (newer Ada/Ampere private interfaces), or it builds them at runtime (not stored as plain constants). So the
decoded GetCurrentVoltage/power-policy getters are real but are not what mVolt+ writes voltage with.
Next: in-process observation of `nvapi_QueryInterface` on a copy of mVolt+ (hook), or follow the three call sites of
the init id in the exe (0x204a72 region) to the id table.

## Whole-file scan and debugger attempt
- Testing every 4-byte window of mVolt+.exe with `nvapi_QueryInterface` (null = unknown id) gives only 12 valid ids:
  identity/PCI/VBIOS/arch getters, init, enum, driver version, plus two unnamed (a38acf9d at 0x204b1a, d9930b07 at 0x14d06).
  No voltage/OCP/curve id is stored as a plain constant, so it is computed or obfuscated at runtime.
- A breakpoint-based logger on a copy of mVolt+ (launched under a debugger, PEB debug flags cleared) exits at once with
  code 5 before loading any NVIDIA module, i.e. it detects the debugger. Defeating that is out of scope; abandoned.
- Replacement approach: enumerate every id the installed driver accepts (QueryInterface is a table lookup), subtract the
  known community ids, and probe the unnamed ones read-only with the size/version scan, matching results to the mVolt+
  display values (3080: NVVDD 725–1081.25 mV, OCP 205 A; 4070 SUPER: 870–1100 mV, 189 A).

## Full table of the installed driver (nvapi64.dll)
Every 4-byte value in `C:\Windows\System32\nvapi64.dll` was tested with `nvapi_QueryInterface`: **2,257 valid function ids**
(list kept on the PC at `X:\NVDriver-Win\V100Unlock\nvprobe\nvapi-ids-result.txt`, with the file offset of each id).
The community table names 570 of them, so about 1,700 are unnamed. The voltage/OCP/curve controls mVolt+ uses are among
those, but nothing in the id list says which.

**Rule: unnamed ids are not called.** An id may be a setter, and the read-only size/version scan sends a zeroed struct
with a GPU handle at every plausible size, which would execute a setter at its correct size. Probing therefore stays limited
to ids with a known Get name. Safe ways to name the rest: public NVAPI id lists beyond the community table, the table's
own grouping (ids are stored in feature order), or an observation of mVolt+ that does not need a debugger.

## Public id lists checked
- dxvk-nvapi `nvapi_interface.cpp` (public functions only) and NVFC `src/nvapi.cpp` (about 26 ids, all already in the community
  table: Pstates20, power policies, thermal, cooler). Neither names a voltage-limit, OCP or V/F-curve id for Ampere/Ada.
- The `nvapi-sys` crate private power module lists the structs (voltage boost, volt status, volt table) but no extra ids.
So the remaining ~1,700 ids have no public name; mapping them needs either observing mVolt+ or a risk decision (see README).

## Guarded probe of unnamed ids (RTX 4070 SUPER only, user-approved)
Scope: 45 unnamed ids stored within 0x120 bytes of known voltage/clock/power ids. GPU name verified before the run;
power limit, application clocks, fan, voltage-boost and power-policy readings compared after every id (restore on change).
Result: **no state change on any call; run finished.** 21 candidates crash the probe (different call signature, e.g. no GPU
handle argument) and were skipped: 0678af11 09d52986 09f22adf 1de221dd 286add77 2d27ef9c 5a7f41a1 5d273987 633d88e1
68dfc3ce 71fc0ff2 73a2249a 75b8e639 988775c0 abf292f1 b911b66c c663ba92 ccfffc10 d3b24d2d f080c99c fd9b0935.

Accepted a versioned struct (zeroed input returns zeroed output, so inputs/masks are still unknown):
| id | file offset | header word | rc |
|---|---|---|---|
| bd9a05f0, 2c317328, adeeaf67 | bbf02, bc102, bc2d2 (next to Pstates20/SetPstates) | 0x000100e0 | 0 |
| f9833206 | c7c72 (next to VFP curve / clock boost) | 0x00010c48 | 0 |
| cc727b22 | bd8c2 | 0x00010044 | -104 (not supported on this card) |
Others returned an error code at the first size tried (-3/-4/-5/-14/-102): unversioned or different signature, not decoded.

None of these returned voltage limits, OCP or curve data. They are the best next candidates: they need real input
(a clock-domain mask or similar) to return anything, which means calling unknown functions with non-zero input. That
is a separate risk decision and has not been done.
