# Upstream submission

State on 2026-12-25, against `torvalds/linux` master `a79543c10b20`:

* **The board entry is upstream.** Kuntay Keskin's `d9fce5c6e06b` added 8D24
  with `omen_v1_legacy_board_params`. It was merged for 7.5 and is tagged for
  stable.
* **The automatic fan mode is not.** Megh Rana's pending series for board 8D2F
  adds the mechanisms 8D24 needs: `0xff` as the automatic setpoint and a
  periodic profile refresh. 8D24 goes on top of that series instead of
  competing with it.

## The patches to send

Neither has been sent, and neither has been run on the laptop yet.

1. **[`8d24-no-power-limit-reset.patch`](8d24-no-power-limit-reset.patch)**
   applies to master on its own. In performance, hp-wmi answers a change of
   power source by writing 0 to PL1 and PL2, which 8D24's firmware stores as
   is. The flag that skips this (`no_power_limit_reset`, `5850637bc959`) is in
   master, but 8D24's entry does not set it. The patch does.
2. **[`8d24-automatic-fan-mode.patch`](8d24-automatic-fan-mode.patch)** depends
   on
   [Megh Rana's series](https://lore.kernel.org/platform-driver-x86/20261210051943.20472-1-meghrana2007@gmail.com/)
   and on patch 1. It moves 8D24 to that series'
   `omen_v1_legacy_ff_board_params`. The measurements behind it are in
   [`docs/research/ec-handover.md`](../../../docs/research/ec-handover.md).

Both pass `checkpatch.pl --strict` and compile without warnings against the
7.3.9 headers, with two helpers that only 7.5 has stubbed.

The series does not apply to master as posted: its patch 1 is already there in
another form, and patches 2 to 4 have context conflicts. Patch 2 was checked
on patches 2 to 4 carried over by hand, with their added and removed lines
unchanged. Check it again on the version that gets merged.

## The older series, kept as a record

`0000`, `0001` and `0002` are not to be sent.

* **`0001`** (the board entry) is superseded by `d9fce5c6e06b`.
* **`0002`** (automatic fan mode for all `omen_v1_legacy` boards) no longer
  applies to master and overlaps Megh Rana's series.

`../check-series.sh` builds these two on master, so it stops at them now. The
module that `install.sh` builds does not use any file in this directory: it
comes from `../add-board.sh` and `../fix-auto.sh`.

## Before sending

* **Run both patches on the laptop.** Patch 1: change the power source in
  performance and read PL1. Patch 2: `pwm1_enable = 2` under load, then
  performance for more than 120 s, reading EC `0x95`. Then replace "Compile-tested
  only" in the notes with the result.
* **Check two things the series changes.** It does not refresh the balanced
  profile, so EC `0x95` should still fall to 0 there after 120 s in automatic;
  what that costs on 8D24 has not been measured. And its refresh rewrites the
  profile hp-wmi knows, so it may end the Unleashed mode (`0x04`) that
  `omen-kbd-rgb` sets.
* **Read the changes and own them.** `Signed-off-by` certifies the Developer's
  Certificate of Origin. `submitting-patches.rst` asks for a known identity,
  not an anonymous one.
* **Say which tools helped.** `Documentation/process/generated-content.rst`
  asks for that in the changelog or cover letter when a tool, an AI assistant
  included, wrote a meaningful part of the change or its text.

## Where it goes

From `MAINTAINERS`, X86 PLATFORM DRIVERS:

| | |
|---|---|
| To | Hans de Goede `<hansg@kernel.org>` |
| To | Ilpo Järvinen `<ilpo.jarvinen@linux.intel.com>` |
| Cc | `platform-driver-x86@vger.kernel.org` |
| Cc | `linux-kernel@vger.kernel.org` |

Run `scripts/get_maintainer.pl` against the patch in a real kernel tree
before sending — the list above was read out of `MAINTAINERS` by hand and
may have moved. Patch 2 should also go to Megh Rana.

## Two findings worth reporting separately

Written before the patches above existed. Both affect other people's machines.

### `HP_FAN_SPEED_AUTOMATIC` does not hand the fans back

**Superseded by `8d24-automatic-fan-mode.patch`.** The mechanism has since been
measured, and Megh Rana reported the same on 8D2F, so this goes upstream as a
patch, not a report. What follows is kept as the record of what was known
before.

The report prepared at the time is in
[`report-pwm1-enable-auto.txt`](report-pwm1-enable-auto.txt): headers, the
measurements, how to reproduce, and the two questions only a sibling board
can answer.

`hp_wmi_fan_speed_reset()` writes a speed of 0 on the way back to automatic,
and the constant's name says that reverts to firmware control. On this board
it does not, at least not promptly: with `pwm1_enable = 2` the fans sat at
**0 RPM for twelve straight seconds** while the CPU climbed 78.6 → 85.5 °C
under load, and in an earlier unattended case 81 → 98 °C in seventy-six
seconds.

There does appear to be a watchdog — the omen-space project writes 120 to EC
`0x63` and warns its users that the handover to the BIOS can take up to two
minutes — so the EC probably does take over eventually. But "eventually" is
longer than it takes to overheat, and a user switching to automatic has no
way to know that.

Whether this is specific to 8D24 or affects every board using
`omen_v1_legacy` is unknown; it needs someone with a sibling board to check.

### The lighting group's brightness command is an on/off switch

Not part of hp-wmi today, but it is the same WMI interface and the mistake is
easy to repeat. Command group `0x20009`, sub-commands `0x04`/`0x05`, look
like a 0-100 brightness: the DSDT method assigns `LBRT = WBUF[0]` and the
read path has a dead `Local1 = 0x64` just before returning it.

It is a switch taking two values, `0xE4` on and `0x64` off. Writing a level
of 100 therefore sends the **off** value. Details and the measurements are in
[`docs/research/rgb-protocol.md`](../../docs/research/rgb-protocol.md) §2.

## Further out: the lighting group and the mux in hp-wmi

`omen-kbd-rgb` is the right shape for this repository and the wrong one for
upstream. It reaches the firmware through the legacy
`wmi_evaluate_method()` and creates a platform device of its own, and a
maintainer would ask why a second driver talks to the GUID hp-wmi already
uses. Moving it to the modern WMI API is not an option either: the
`5FB7F034` WMI device is bound to `hp-bioscfg`, so there is nothing left for
a `wmi_driver` to attach to.

What would be accepted is the same code inside hp-wmi, which already has the
query helper, the Omen board table and the platform device. As a series:

1. `hp-wmi: add the lighting command group` - `HPWMI_LIGHTING` (`0x20009`)
   next to `HPWMI_GM`, and LM01 as the capability check.
2. `hp-wmi: add 4-zone RGB keyboard backlight` - the multicolor LEDs, the
   on/off switch values (`0xE4`/`0x64`), the zone order, resume.
3. `hp-wmi: add the graphics mux` - through the firmware-attributes class
   with `pending_reboot`, the way asus-armoury does `gpu_mux_mode`, rather
   than as a private attribute.
4. `hp-wmi: expose the dGPU temperature` - EC `0xB7` on the Omen boards, as
   a second channel of the hwmon device hp-wmi already registers.

Each is independent of the 8D24 entry above and should follow it, not ride
with it. Until they land, `omen-kbd-rgb` keeps its name and sysfs paths:
renaming it now would move `/sys/devices/platform/omen-kbd-rgb` under
everything that reads it, for a module that is meant to disappear.
