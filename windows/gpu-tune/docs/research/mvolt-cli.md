# Building on mVolt+ through its documented command line

Source: mVolt+ v0.50.13 `--help` run on this PC, and the [mVolt+ guide](https://github.com/b00nz/mVolt/blob/main/docs/guide.md)
(section "Command line and automation"). No reverse engineering is needed: mVolt+ exposes every control as a CLI option.

Read-only (no elevation): `--status` (JSON), `--list-gpus` (JSON with stable `adapter_id`), `--version`, `--diagnostic`.
Tuning (applies immediately, needs administrator, unspecified controls untouched), select the card with `--gpu-id <adapter_id>`:

| GpuTune knob | mVolt+ option |
|---|---|
| core / memory clock offset | `--core MHZ`, `--mem MHZ` |
| power limit | `--power PERCENT`, `--power-cap-watts W` |
| core / fabric rail voltage offsets | `--nvvdd-offsets VMIN,REL,ALT[,OV]`, `--msvdd-offsets ...` (signed mV) |
| over-current limits | `--nvvdd-ocp A`, `--msvdd-ocp A` |
| voltage boost | `--boost PERCENT` |
| XBAR / SYS / Video clock offsets | `--xbar-offset`, `--sys-offset`, `--video-offset` |
| per-domain voltage demand | `--core-vdemand`, `--xbar-vdemand`, `--sys-vdemand`, `--video-vdemand` |
| NVVDD/MSVDD clock ratio | `--msvdd-clock-ratio` |
| clock range lock | `--clock-range MIN,MAX|default` |
| V/F curve (xbar/sys/video) | `--vf-curve`, `--vf-offset`, `--vf-points`, `--vf-reset` |
| saved settings | `--profile NAME` (not combinable with direct options) |
| ceiling above standard | `--xoc` (off unless requested) |
| recovery | `--recover-limits`, `--remove-bios-override` |

`--status` on the RTX 3080 returns the full picture, read-only: NVVDD 737–1081 mV, MSVDD 756–1081 mV, device range
300000–1300000 uV in 6250 uV steps, NVVDD OCP 205 A (limit 0–205), core offset ±1000, memory −1000..3000, power 29–110 %,
voltage boost 0, XBAR/SYS/Video offsets ±1000, fans 0–3000 rpm. These are the exact values the GUI shows, so the CLI is
the reliable, versioned bridge. It also returns every limit GpuTune needs to stay inside.

## Design: GpuTune as a front end for mVolt+
- GpuTune keeps NVML for telemetry, power and clock offsets it already does, and calls `mVolt+.exe` for the voltage controls.
- The user installs mVolt+ themselves; GpuTune finds it (setting/path) and does not bundle or redistribute it. The mVolt+
  repository publishes no license file, so redistribution is not assumed.
- Before every trial: `--status` to read limits and current values; after: restore with the same options (offsets back to 0,
  or the baseline values read before). Ceiling for any voltage option = the limit `--status` reports; `--xoc` never passed
  by default.
- Tuning needs administrator rights; GpuTune must run elevated for those steps (it already uses an elevated startup task).
- Version check: `--version`/`--help` at start; refuse unknown versions.
