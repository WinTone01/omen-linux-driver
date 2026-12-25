# OMEN Gaming Hub, read end to end (8D24, October 2026)

[hub-gap.md](hub-gap.md) took what the Hub's logs said and filled the gaps
they showed. This pass went the other way: every BIOS WMI call site in the
Hub's assemblies, every byte it sends, and every number in the platform
configuration it loads for this board, checked against what this project
sends. Same machine, same Hub (1101.2609.3.0), BIOS F.11.

As before, nothing of HP's code is reproduced here or in the tree. The facts
taken from it are command numbers, byte layouts, constants and the shape of
the decisions around them.

## How

* **REA 6.7.0** (`rea-agents`) for the inventory: `inspect-managed-members`
  over 37 of the Hub's assemblies - types, methods, call edges and the
  string literals each method loads. That is what found where the WMI calls
  are (`HP.Omen.Core.Common.OmenHsaClient`) and which classes matter.
* **ILSpy 11.1** (`ilspycmd`) for the method bodies, which REA's managed
  provider does not decompile; REA takes it as a bring-your-own
  reconstruction. Command numbers are integer constants in the IL, so this
  is where the table below comes from.
* **Ghidra 12.1.4 through REA** for the one native piece on the WMI path,
  `HpReadHWData.sys` (below).
* **The Hub's logs** for what actually ran on this machine:
  `%LOCALAPPDATA%\Packages\AD2F1837.OMENCommandCenter_v10z8vjag6ke6\LocalCache\Local\HPOMEN\`.
* **The registry**: the Hub caches the firmware's system design data in
  `HKCU\Software\HP\OMEN Ally\Settings\SystemDesignData`.

| Artifact | SHA-256 (prefix) | REA Evidence |
|---|---|---|
| `HP.Omen.Core.Model.Device.dll` | `feb984522d08b627` | `ev_b05142a0…819e` |
| `HP.Omen.Core.Common.dll` | `50de558636ed95de` | `ev_8bb2fa4d…08dc` |
| `HP.Omen.Background.PerformanceControl.dll` | `cb10cb067f219cab` | `ev_399d400f…4b8c` |
| `PerformanceControl.dll` | `0308e96a2623f0dc` | `ev_b9799d2d…52ec` |
| `HP.Omen.Background.FourZone.dll` | `77e387d307e89192` | `ev_4f02c7f2…b87b` |
| `HP.Omen.GraphicsSwitcherModule.dll` | `8cfe4715384e8159` | `ev_16f9bc54…bd3e` |
| `HpReadHWData.sys` (Ghidra) | `efe69719bf55ccdc` | `ev_c89c95d0…a183`, `ev_4d28fb8f…bea1` |

## The path to the firmware is the same one Linux uses

Every BIOS WMI call in the Hub goes through
`OmenHsaClient.ExecuteBiosWmiCommandThruDriver`. It builds the familiar
buffer - `"SECU"`, command, command type, input size rounded up to
4/128/1024/4096, the data - and hands it to its own kernel driver,
`HpReadHWData.sys`, through an IOCTL its wrapper calls `Rdmsr`. Only if that
fails does it fall back to WMI from user space.

Ghidra, through REA, shows what the driver does with it: `IoWMIOpenBlock` on
the GUID at `0x14000a080` - bytes `34 f0 b7 5f 63 2c e9 45 be 91 3d 44 e2 c7
07 e4`, that is **`5FB7F034-2C63-45E9-BE91-3D44E2C707E4`** - then
`IoWMIExecuteMethod` on instance `ACPI\PNP0C14\0_0` with the method ID the
output size selects. That is `WMAA`, the method hp-wmi and omen-kbd-rgb call
with `wmi_evaluate_method()`. No extra EC writes ride along. (The same driver
also reads and writes MSRs and I/O ports and runs an Intel watchdog; none of
that is on the WMI path, and none of it is used on AMD.)

So any difference between the Hub and this project is in *what* is sent,
never in how it gets there.

## Every command the Hub sends

All call sites, with what they are and what this project does about each.
`GM` is group `0x20008`, `LM` `0x20009`, BIOS read/write are commands 1 and 2.

| Command | Hub's name | Here |
|---|---|---|
| GM 0x01 | platform support (light bar bit) | - |
| GM 0x10 | `GetNumOfFan`, the 30 s heartbeat; byte 1 is BIOS protection (bit 0 OCP, bit 1 OTP) | hp-wmi calls it as the keep-alive; byte 1 unused |
| GM 0x18 / 0x19 | memory overclocking | logged "not support any Memory OC" on 8D24 |
| GM 0x1A | `SetFanMode` {FF, mode, fanControlByBios, 0} | hp-wmi, omen-kbd-rgb `unleashed` - **same bytes** |
| GM 0x21 / 0x22 | GPU status / `SetTgpPpab` | omen-kbd-rgb `gpu_ctgp`, `gpu_ppab` - **bytes 2-3 differed, fixed** |
| GM 0x23 | `GetSensorValue(index)`; 0 = IR | omen-kbd-rgb reads the same EC 0x48 directly |
| GM 0x26 / 0x27 | max fan get / set, one byte | hp-wmi `pwm1_enable = 0` - same |
| GM 0x28 | system design data | omen-kbd-rgb reads byte 7 (mux); the rest below |
| GM 0x29 | `SetPowerLimit` {PL2, PL1, FF, TPP} | omen-kbd-rgb - **same bytes** (PL2 = PL1 on AMD, see below) |
| GM 0x2A | `GetPowerData` | omen-kbd-rgb `gpu_tpp` - same byte 7 |
| GM 0x2C | `GetFanType` | - (byte 8 is reverse-fan capability: 0 here) |
| GM 0x2D | `GetFanLevel` | omen-kbd-rgb reads the same values from EC RAM |
| GM 0x2E | `SetSwFanControlLevel` {fan 1, fan 2} | hp-wmi `pwm1` - **fan 2 differs, see below** |
| GM 0x2F | `GetFanTable` | omen-kbd-rgb `fan_table` (new) |
| GM 0x31 | `SetIdleCommandOnOff`, from the power options module | - |
| GM 0x32 | `DtSetFanLevel` | desktops only |
| GM 0x33 / 0x34 | "easter egg" mode | - |
| GM 0x35 / 0x36 / 0x37 | OC capability / load line, IccMax, Curve Optimizer, two-byte PL4 | not offered through the firmware on this board (design data byte 9 = 0); the AMD tab goes through AMD's own SDK, see the fifth pass |
| LM 0x01-0x05 | lighting caps, colour, brightness | omen-kbd-rgb - **same bytes** (offset 25, 228 on / 100 off) |
| LM 0x06 / 0x07 | firmware LED animation | empty stubs in this DSDT; software effects are right |
| BIOS R 0x0F | smart adapter status (`GSAS`) | - see gaps |
| BIOS R/W 0x2C | "Clean Creek" (legacy reverse-fan scheduling) | - not on this board |
| BIOS R/W 0x52 | graphics mux | omen-kbd-rgb, and upstream hp-wmi since 2026-07 - **same bytes** |
| 0x2000B 0x01 | USB-C scenario | one desktop SKU only |

## The design data, decoded

The Hub reads GM 0x28 once and caches it. On this machine:

```
E6 00 2D 01 0B 00 01 07 2D 00 00 00 ...
```

| Byte | Value | The Hub reads it as |
|---|---|---|
| 0-1 | `0x00E6` = 230 | shipping adapter, watts (`IsEnableTgpPpab` wants ≥ 280 *or* the platform's `PpabOnInPerformanceMode`, which is true here) |
| 3 | 1 | thermal policy V1: Eco/Balanced → L2 (0x30), Performance → L7 (0x31), Cool → L4 (0x50) |
| 4 | `0x0B` | bit 0 software fan control, bit 1 Extreme mode, bit 2 Extreme *unlocked* (clear), bit 3 "DT BIOS control", bit 4 two-byte PL4 (clear) |
| 5 | 0 | default PL4 (none) |
| 6 | 1 | BIOS-defined OC: performance PL1 bound uses the "WithOC" value - also 60 here |
| 7 | `0x07` | mux: UMA, hybrid, discrete |
| 8 | `0x2D` = 45 | **default concurrent TDP** - the 45 W TPP base |
| 9 | 0 | load line levels / default |
| 10 | 0 | IR sensor is the IR sensor (not the board), no PCH, no VR sensor |
| 11 | 0 | no Fn+P / Fn+F1 hotkeys by this byte - but the Hub has Fn+P here all the same, see the fourth pass |

The Hub logged the same bytes, `IsEnableTgpPpab(), power = 230` and
`DefaultConcurrentTdpNoCache = 45`. The TPP base omend uses (`TPP_MIN_W =
45`) is therefore this byte, not a constant; it matches on 8D24, and would
not on a board whose byte 8 differs.

Cool mode (L4, 0x50) is supported by the BIOS (`IsBiosCoolModeSupported =
True` in every log), but the Hub's mode list for a board with software fan
control and Unleashed is Eco, Balanced, Performance, Unleashed - Cool is never
offered or sent here. Low-power staying on HPCM 0x30 is the Hub's behaviour,
not an omission.

## What was the same

Checked byte for byte, and left alone:

* **GM 0x1A**: `{0xFF, HPCM, 0, 0}`; the third byte (`fanControlByBios`) is 0
  in every call the Hub makes on this board.
* **GM 0x29**: `{PL2, PL1, 0xFF, 0xFF}` for PL1, `{0xFF, 0xFF, 0xFF, TPP}` for
  the shared limit. On AMD, when no separate PL2 is given, the Hub copies PL1
  into byte 0; the platform configuration for this board has no PL2 key, so
  that is what it sends. So does omen-kbd-rgb.
* **The fan algorithm** (`SwFanControl`): three tables of nine steps with
  separate up and down edges, the CPU smoothed with the per-mode weights, the
  palm-rest table looked up without hysteresis, one step per cycle
  (ten seconds, not five - see the fourth pass), the largest of the three. omend's `hubfan.rs` matches it, including
  the placement of the first step and the inclusive edges.
* **Lighting**: colours at offset 25 in the 128-byte block, brightness 228
  for on with the firmware's level, 100 for off.
* **Mux**: mode index in byte 0 of BIOS write 0x52; bit 7 means "takes
  effect without a reboot", which this static mux does not use.
* **Per-mode cTGP and Dynamic Boost**: Performance and Unleashed on, on;
  Balanced off, on; Eco off, off on mains. omen-core's `boost::for_profile`
  is the same.

## What differed, and what was done

### 1. GM 0x22's last two bytes

The Hub sends `{cTGP, PPAB, 1, 87}` every time: D-state 1 (full power) and a
GPU slowdown temperature of 87 °C (`GpsMaxTemperature`). It moves them only
inside its palm-rest loop, between 75 and 87, to throttle the GPU.

omen-kbd-rgb read all four bytes back from GM 0x21 and wrote the last two
unchanged. That does not round-trip: GM 0x21 takes the D-state from EC 0x91
(ECDO), GM 0x22 writes it to EC 0x90 (NVDO), and whatever the low nibble of
0x91 holds is sent as a notify of `0xD0 | nibble` - `0xD0` itself if it is 0,
a value the Hub never sends.

**Fixed** in omen-kbd-rgb 0.4.0: bytes 2 and 3 are now 1 and 87.

### 2. The second fan

The Hub never gives both fans the same setpoint. It sends fan 1's and works
out fan 2's from the firmware's fan table (GM 0x2F): the last row whose fan-1
speed is not above the target, and that row's difference. On 8D24 the table
is

| fan 1 | 18 | 21 | 24 | 26 | 28 | 29 | 33 | 36 | 42 | 45 | 48 |
|---|---|---|---|---|---|---|---|---|---|---|---|
| fan 2 | 16 | 19 | 21 | 24 | 26 | 32 | 35 | 39 | 44 | 47 | 51 |

(hundreds of RPM) so fan 2 runs two or three steps *below* fan 1 at the
bottom and two or three *above* from 2900 RPM up. The Hub's log agrees:
`38,41`, `44,46`, `21,19`, `24,21`.

hp-wmi up to 7.2 applies the first row's difference everywhere: fan 2 is
always 200 RPM under fan 1. Under load that is 400-500 RPM less on the GPU
side than the Hub runs (3800 → 3600 instead of 4100).

From 7.3 (`b461a88f2ee8`, "Add dual-channel PWM fan control") hp-wmi has
`pwm2`, and `pwm1` no longer moves fan 2 at all.

**Done**: omen-kbd-rgb 0.4.0 exposes the table as `fan_table` (read on first
use - the method starts with an SMI). omen-core writes `pwm2` wherever it
exists, with the Hub's lookup (`fan::second_fan_rpm`); `omenctl doctor` says
which. On 7.2 nothing changes - there is no way to set fan 2 separately
there.

### 3. Unleashed's surface limit

Two details of the Hub's loop (`CheckIfHandledByIrSensorV1` and the Unleashed
branch around it) that `SurfaceGuard` had differently:

* **The floor** is the balanced entry of `NbPL1LowerBound` - 30 W on this
  platform - or the configured PL1 if lower, not the slider's 25 W.
* **At the release point** the Hub stops handling the surface, and on its
  next pass the Unleashed branch writes the configured PL1 back,
  all at once. `SurfaceGuard` gave it back 5 W per 30-second cycle.

**Fixed** in omen-core: `SURFACE_PL1_FLOOR_W = 30`, and the configured PL1
comes back at once.

## The second pass: the loops, and kernel 7.3

Done after the first commit, with the machine on 7.3:

* **The palm-rest loop in every profile.** The Hub runs it in every mode on
  mains, with per-mode thresholds from the platform configuration
  (`IrOverheatThreshold` / `IrPl1Threshold` / `IrReleaseThreshold` and
  `NbPL1LowerBound`, indexed by mode: balanced and Eco 52/49/43 °C and
  30 W, performance 54/50/44 °C and 35 W). Between the PL1 threshold and the
  overheat one, while the surface is still rising, it takes 5 W per degree
  of rise (at most 15) off PL1. At the overheat threshold it holds the GPU
  back: Dynamic Boost off in performance and Unleashed
  (`PpabOffWhenIrOverheat`), and in balanced `{cTGP 0, PPAB 0, D1, 75}` -
  the slowdown temperature at `GpsMinTemperature`. omen-core's
  `SurfaceLimits`/`SurfaceGuard` and omend's powerctl now do the same;
  omen-kbd-rgb's `gpu_slowdown_c` carries the slowdown temperature. Only on
  mains, as in the Hub (its DC branch skips the IR check).
* **The battery drain** (`ProcessBatteryDrain`): on mains, a battery that
  discharges below `BatteryDrainThreshold` - 100 minus the minimum-battery
  setting in performance (90 %) and Unleashed (60 %), the platform's 0.9
  elsewhere - takes PL1 down a watt a pass to `BatteryLowerBound` (35 W),
  holds it in the 3 % above, and gives it back once the battery stops
  draining. The Hub also requires a GPU load over 30 %; the discharge on
  mains is taken as enough here. omen-core's `DrainGuard`.
* **The idle state** (`SwFanControl.IsIdleMode`): outside performance and
  Unleashed, the Hub stops stepping when every source is under its entry
  edge (the down edge of the first step - CPU average 62, GPU 49 - or the
  palm rest's second up edge, 36) and sends 0; it leaves at the third up
  edges, 74, 58 and 37, averaging the CPU at 0.1 per five-second pass
  meanwhile. `hubfan.rs` now has it.
* **Adapter status** (BIOS read 0x0F, `GSAS`): omen-kbd-rgb's `adapter`
  ("ok", "below", "battery", "faulty", "usb-c"), and a doctor warning when
  the firmware does not count the adapter as enough.
* **PL1 on a power change** is written again even when the EC already holds
  it, as the Hub's `NeedResetPL1` does.
* **pwm2 only when it changes**: on 7.3 a write to `pwm1` re-sends both
  fans, and each write is three firmware calls.

And in the hp-wmi this project builds (fix-auto.sh, revision 2, reported as
`hp_wmi.omen_fixes`), on 8D24 only:

* **A pwm of 0 stops the fans.** Stock hp-wmi, 7.2 and 7.3, clamps every
  pwm write to the fan table's lowest speed: the "fans off" at the bottom of
  omend's curve, and the Hub's idle state, were 1800 RPM on Linux. The Hub
  sends 0/0.
* **No 0 W PL1 on a power change.** In performance, hp-wmi's power-source
  notifier writes `{0, 0, FF, FF}` to GM 0x29 (for board 8C9C). On 8D24 that
  command stores both bytes straight into EC 0x38/0x37. The Hub writes the
  profile's own value instead; omend does that now.
* **Unleashed reads as performance.** 7.3 reads the thermal profile from the
  EC when it loads, and HPCM 0x04 is an error there - loaded with Unleashed
  on, hp-wmi silently registers no platform_profile.

## The third pass: what was left

* **The TPP base from the design data.** omen-kbd-rgb keeps byte 8 of the
  design data from the read it already makes for the mux, and offers it as
  `gpu_tpp_default`; omend adds the offsets to it, as the Hub adds them to
  `DefaultConcurrentTdp` (its `TppMinValue` when the platform file has none,
  as this one does). 45 W stays the fallback.
* **One mux interface.** Where upstream hp-wmi has `gpu_mux_mode` (7.3),
  omen-core reads and writes the mode there, as the index both drivers
  number alike; omen-kbd-rgb is kept for what hp-wmi does not say - the
  supported modes and whether one waits for a reboot - and for older
  kernels.
* **The Hub's automatic switches.** `automation.game_performance` (on, as in
  the Hub): while GameMode reports a game and no GameMode rule is set,
  performance - with the Hub's conditions, on mains, an adapter the firmware
  counts as enough, and not over performance or Unleashed.
  `automation.weak_adapter_is_battery` (off, as in the Hub): the battery
  rule applies on an adapter the firmware counts as too weak.

## The fourth pass: Hub 1101.2611.2.0

Done in December 2026 on the Hub version installed then, with its logs. 8D24's
platform file is unchanged and no new firmware command concerns this board, but
reading the loop again showed four things omend had wrong. All are fixed in
omen-core and omend, and checked by unit tests only - not on hardware.

* **A pass is two seconds, not one.** The platform file says
  `IntervalAlgoShort` 1000 and `AlgoSpeedX` 0.5; the Hub divides the first by
  the second and multiplies its counters by it. It logs the result at every
  start: `IntervalAlgoShort=2000, RecorderLong=15, RecorderShort=2,
  IrCycle=15`. So the CPU average takes its weight every two seconds, a fan
  step comes every ten (the log has no two fan writes closer than that), and
  the battery drain costs a watt every two seconds. The palm-rest cycle, 15
  passes, was right at 30 s. omend ran the first three twice as fast.
* **PL1 comes back slowly outside Unleashed.** The increase is only written on
  every fifteenth pass: 5 W per 30 s, 10 with the CPU under 85 °C, 1 over 90.
  omend gave it back at once after the palm rest and at 5 W a second after a
  drain. Unleashed does get it back at once, and has no 3 % buffer.
* **PL1 is written every 30 s even when it has not moved.** omend wrote it on
  changes only, so a PL1 changed by something else stayed.
* **8E35 has its own platform file.** `PerformancePlatformList.json` sends
  8D24 to the Strix Point file and 8E35 to the Dragon Range one
  (`Khalilah_DRG_N22X4X6`), with other PL1 and surface ranges, palm-rest
  thresholds, PL1 floors and fan tables. omend applied 8D24's to both; now
  `limits::Board` holds one set each. That file has a `TppMinValue` of 55, but
  8E35's design data says 45 and the Hub takes the smaller, so the shared limit
  runs from 45 to 72 W there.

Looked at, and nothing to do:

* **The CPU-temperature throttle** (`temperatureThrottlingBalance`: 103 °C on
  8D24, 95 on 8E35) lowers PL1 only while more than `UsageGaming` = 20 of the
  last `RecorderLong` readings were hot. With `AlgoSpeedX` that list holds
  15, so once it is full the branch cannot be reached; only PL1's rise pauses.
* **Fn+P.** The Hub logs `IsHotkeySupportFnP = True` (a platform list overrides
  byte 11) and opens a mode picker on WMI event 0x1B. Upstream hp-wmi handles
  that event itself with `platform_profile_cycle()`, which goes round the
  kernel's profiles and so never reaches Unleashed; the OMEN key's cycle does.
  Read from the source, not tried. Changed since, on 8D24: see the sixth pass.

Differences left as they are:

* **Eco on battery**: the Hub leaves Dynamic Boost on there and turns it off on
  mains only. omend turns it off on both, the more frugal choice.
* **Eco's frame rate cap**: the Hub sets the NVIDIA driver's maximum frame rate
  to 60 (or the user's own, if lower) and restores it afterwards. omend has no
  equivalent.

## Fifth pass: custom curves, Eco, and two things this got wrong

Corrected:

* **AMD CPU tuning (PBO, Curve Optimizer).** These notes read
  `IsSystemSupportedPBO = False` as "not offered". The property is false for
  every notebook whose processor *is* on HP's list for the board, and 8D24's
  list has the Ryzen AI 9 365. The tuning tab has its own check
  (`CPUAMDMainControlViewModel.InitializeSubViewData`), which that list
  passes, and the tab's code logs events on this machine. The tab itself was
  not looked at, and one query to AMD's service is logged as failed.
* **NVIDIA clock offsets** were not mentioned at all. The Hub shows the GPU tab
  wherever there is an NVIDIA GPU: core +0 to +200 MHz, memory +0 to +400 MHz,
  through NVAPI, reset to zero in Eco. Only the *automatic* overclock is
  unsupported here. Not implemented: NVML has clock offsets on Linux, but
  nothing has been tried on this machine.

The custom fan curve, from the platform files and
`PerformanceControlV2ViewModel` (hundreds of RPM):

| 8D24 | first five points | last four | lower bound |
|---|---|---|---|
| CPU, 50-90 °C | 18 18 18 18 24 | 24 24 24 33 | 18, and 29 from 75 °C |
| GPU, 50-90 °C | 18 18 18 18 24 | 24 33 33 33 | 18, and 29 from 75 °C |
| palm rest, 30-70 °C | 18 18 18 18 24 | 30 33 33 33 | 18, and 29 from 50 °C |

8E35 has the same shape with 19 at the bottom and the same 29. The bound is
applied by the editor, to a point somebody drags. The table as shipped is under
it (24 at 75-85 °C on the CPU) and runs that way until it is edited.

Done about it:

* A curve somebody draws is raised to those bounds when it is saved; the
  built-in ones are left as they are. A curve written into the file by hand is
  not touched.
* `gpu_curve` and `surface_curve`: a curve each for the GPU and the palm rest,
  off by default. The fans stop below 50 °C, where the Hub holds 1800 RPM.
  There is no smoothing of the readings, as the Hub has; the hysteresis and the
  dwell time are the main curve's.
* `eco_refresh_hz`: the panel's rate in low-power. The Hub always sets 60 Hz in
  Eco; here it is off until asked for.
* Keyboard colours on an application profile, which the Hub keeps per profile.

Two faults of our own turned up on the way. With a steady temperature the curve
never reached the ten-second re-assertion of the setpoint, nor the rewrite after
a setpoint that did not stick. And a re-read of the configuration, which a
resume is, dropped the curve a running game had asked for.

The modules left over from the first pass were read afterwards.
`RefreshRateBg` raises an external OMEN monitor to its top rate for a game,
`PowerOptionBg` is for desktops, `FanControlBg` for models with their own fan
module, `HidMailroom` for USB accessories, `EasterEggBg` sets a wallpaper, and
`OmenKey` opens the Hub. The Accelerator and LightStudio modules are pages with
no hardware behind them. None of it is something this laptop has and Linux
lacks.

## Sixth pass: the small things that were left

None of this has been tried on the machine yet.

* **Fn+P reaches Unleashed** on 8D24. The DSDT's `_Q65` sends event 0x1B with
  7. fix-auto.sh (revision 3) has hp-wmi write HPCM 0x04 when that comes in
  performance, while its `fn_p_unleashed` attribute is 1; omend sets it while
  it runs, because the palm-rest limit is omend's.
* **Fn+F4 is seen within 250 ms** instead of 2 s: LBRT is read from the mapped
  EC RAM (rgb-protocol.md §5).
* **Key assignment and macros** (`KeyboardRemapBg`): the Hub gives a key
  another key, a shortcut, a sequence with waits, or nothing, through a keyboard
  hook in the session. `omenctl keys map` does the same through the kernel's
  keymap and a virtual keyboard, without grabbing the real one. No page in the
  window, and no recording of a macro by typing it.
* **The window has the GPU and palm-rest curves**, the low-power refresh rate,
  the weak-adapter switch and performance-for-a-game, which only omenctl had.
* **The network trigger works without NetworkManager**, through `iw`.

Left out on purpose, as changes that can hurt a machine or its stability: GPU
overclocking, the CPU's Curve Optimizer and PBO. The 60 FPS cap in Eco is left
out too.

## Not taken, and why

1. **GM 0x10's BIOS protection byte** (over-current, over-temperature). On
   8D24 GM10 builds a four-byte reply with 2 in byte 0 and nothing else, so
   there is no protection state to read; and the call itself sets OMCC, the
   "software is driving the fans" flag, which a read-only attribute must not
   do as a side effect.
2. **GPU slowdown tuning in the Hub's L0/L1 modes** (`IrGpsThreshold`): the
   Hub moves the slowdown temperature with the palm rest only in those two
   modes, which it does not offer on a board with Unleashed.

## Not on this machine

* **Reverse fans ("Clean Creek")**: GM 0x2C byte 8 is 0, and the platform
  configuration has no clean-creek temperatures. `IsCleanCreekSupport` was
  logged false.
* **Firmware lighting animation**: LM 0x06/0x07 are stubs.
* **Extreme mode**: supported but locked (design data byte 4 bit 2 clear);
  how it unlocks is still not known.
* **CPU memory OC / load line**: the Hub does not offer them here.
* **Desktop-only paths** (`DtSetFanLevel`, `IsDTBiosControl` handling,
  USB-C scenario): the code is there, gated on desktop SKUs.
