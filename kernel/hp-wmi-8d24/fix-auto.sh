#!/usr/bin/env bash
# Makes hp-wmi's "automatic" fan mode hand the fans to the EC on 8D24, instead
# of stopping them for two minutes.
#
# Measured (docs/research/ec-handover.md): hp-wmi's PWM_MODE_AUTO renews the
# firmware's user-defined state (WMI 0x10) and then writes a setpoint of 0.
# The EC obeys the 0 - fans stopped - until that state times out 120 s later,
# and when it does it also resets the thermal profile. The firmware's own
# "automatic" setpoint is 0xff: written through the same WMI 0x2E, the EC's
# curve takes over within two seconds, and keeping the state renewed keeps
# the profile.
#
# So on 8D24, and only there, this changes three things:
#   - the setpoint written when returning to automatic is 0xff, not 0;
#   - the keep-alive keeps running in automatic, re-asserting it every 90 s;
#   - a manual pwm of 0 reaches the firmware as 0, fans stopped. Stock hp-wmi
#     (7.2 and 7.3) clamps every pwm write to the fan table's lowest speed,
#     so 0 became 1800 RPM and omend's silent idle never was. OMEN Gaming
#     Hub's own idle sends 0/0 (its balanced table starts at 0);
#   - on a change of power source in performance, hp-wmi "actualises" the
#     power limits by writing 0 to PL1 and PL2 (WMI 0x29, for board 8C9C).
#     On 8D24 that command stores both bytes straight into the EC's PL1 and
#     PL2 registers - a 0 W limit the vendor never sends: OMEN Gaming Hub
#     writes the profile's own value (60 W) on a power change. Skipped here;
#     omend writes the profile's PL1 on every change of power source;
#   - HPCM 0x04, OMEN Gaming Hub's Unleashed (which omen-kbd-rgb offers), is
#     read as performance - the mode it sits above. Stock hp-wmi reads it as
#     an error, and at load that silently leaves the machine without a
#     platform_profile until the module is loaded again;
#   - Fn+P goes on from performance to Unleashed, as it does under OMEN Gaming
#     Hub, instead of back to low-power. hp-wmi answers that key itself with
#     platform_profile_cycle(), which knows only the kernel's profiles. Only
#     while hp-wmi's fn_p_unleashed attribute says 1, which omend sets while
#     it runs: Unleashed's palm-rest limit is omend's, so without it the key
#     does what upstream does. The key is also announced as MSC_SCAN 0x1b0007
#     on the hotkey device, so omend knows a person changed the profile.
# hp_wmi.firmware_auto=0 turns all six off.
#
# Works on every shape of hp-wmi.c the build meets (7.2 to 7.5): it anchors
# on lines they all have, and refuses rather than guessing if one is missing.
#
# Usage: bash fix-auto.sh /path/to/hp-wmi.c
# Exit codes: 0 applied, 2 an anchor is missing, 3 already applied.

set -euo pipefail

SRC="${1:?usage: fix-auto.sh <path to hp-wmi.c>}"
[ -f "$SRC" ] || { echo "ERROR: $SRC not found"; exit 2; }

if grep -q 'hp_wmi_auto_is_ff' "$SRC"; then
  echo "the automatic-mode fix is already in $SRC"
  exit 3
fi

need() {
  local n
  n=$(grep -cF -- "$1" "$SRC" || true)
  [ "$n" = "${2:-1}" ] || {
    echo "ERROR: expected ${2:-1} of '$1' in hp-wmi.c, found $n - this kernel's hp-wmi is not one this was written for"
    exit 2
  }
}

AUTO_DEF='#define HP_FAN_SPEED_AUTOMATIC'
SET_QUERY='ret = hp_wmi_perform_query(HPWMI_VICTUS_S_FAN_SPEED_SET_QUERY, HPWMI_GM,'
RESET_DEF='static int hp_wmi_fan_speed_reset(struct hp_wmi_hwmon_priv *priv)'
MAX_RESET_DEF='static int hp_wmi_fan_speed_max_reset(struct hp_wmi_hwmon_priv *priv)'
AUTO_CANCEL=$'\t\tcancel_delayed_work(&priv->keep_alive_dwork);'
CLAMP=$'\t\t\trpm = clamp_val(rpm, priv->min_rpm, priv->max_rpm);'

need "$AUTO_DEF"
need "$SET_QUERY"
need "$RESET_DEF"
need "$MAX_RESET_DEF"
need "$AUTO_CANCEL"
need "$CLAMP"
# A prefix: up to 7.4 the condition ends here, from 7.5 it goes on to the next
# line (no_power_limit_reset, which 8D24's entry there does not set).
PL_ACTUALISE=$'\tif (actual_profile == PLATFORM_PROFILE_PERFORMANCE'
need "$PL_ACTUALISE"
TP_PERF=$'\tif (tp == victus_s_thermal_params.performance ||'
need "$TP_PERF"
ATTRS_DEF='static struct attribute *hp_wmi_attrs[] = {'
need "$ATTRS_DEF"
ATTR_POSTCODE=$'\t&dev_attr_postcode.attr,'
need "$ATTR_POSTCODE"
FN_P=$'\t\tplatform_profile_cycle();'
need "$FN_P"
# Used by what is added above; each must be defined before the attributes.
for name in 'static int omen_thermal_profile_get(void)' 'static int omen_thermal_profile_set(int mode)' \
            'static DEFINE_MUTEX(active_platform_profile_lock);'; do
  need "$name"
  [ "$(grep -nF -- "$name" "$SRC" | cut -d: -f1)" -lt "$(grep -nF -- "$ATTRS_DEF" "$SRC" | cut -d: -f1)" ] || {
    echo "ERROR: '$name' comes too late in hp-wmi.c - this kernel's hp-wmi is not one this was written for"
    exit 2
  }
done

TMP=$(mktemp)
awk -v auto_def="$AUTO_DEF" -v set_query="$SET_QUERY" \
    -v reset_def="$RESET_DEF" -v max_reset_def="$MAX_RESET_DEF" \
    -v auto_cancel="$AUTO_CANCEL" -v clamp="$CLAMP" -v pl_actualise="$PL_ACTUALISE" \
    -v tp_perf="$TP_PERF" -v attrs_def="$ATTRS_DEF" -v attr_postcode="$ATTR_POSTCODE" \
    -v fn_p="$FN_P" '
index($0, auto_def) == 1 {
  print
  print ""
  print "/*"
  print " * omen-linux-driver: on 8D24 the \"automatic\" setpoint of the firmware is"
  print " * 0xff. Written through 0x2E, the curve of the EC takes over within two"
  print " * seconds; 0 instead means stopped until the user-defined state times out."
  print " * Measured: docs/research/ec-handover.md in that project."
  print " */"
  print "#define HP_FAN_SPEED_FIRMWARE_AUTO\t0xff"
  print ""
  print "static bool firmware_auto = true;"
  print "module_param(firmware_auto, bool, 0444);"
  print "MODULE_PARM_DESC(firmware_auto,"
  print "\t\t \"8D24 fan semantics: automatic hands the fans to the EC, pwm 0 stops them (0 = upstream behaviour)\");"
  print ""
  print "/* Which set of these changes this is, so install.sh can tell an old build. */"
  print "static int omen_fixes = 3;"
  print "module_param(omen_fixes, int, 0444);"
  print "MODULE_PARM_DESC(omen_fixes, \"Revision of the omen-linux-driver 8D24 changes\");"
  print ""
  print "/* Set while the fans are being returned to automatic. */"
  print "static bool hp_wmi_fan_resetting;"
  print ""
  print "static bool hp_wmi_auto_is_ff(void)"
  print "{"
  print "\treturn firmware_auto && dmi_match(DMI_BOARD_NAME, \"8D24\");"
  print "}"
  print ""
  next
}
index($0, set_query) {
  print "\tif (hp_wmi_fan_resetting && hp_wmi_auto_is_ff()) {"
  print "\t\tfan_speed[CPU_FAN] = HP_FAN_SPEED_FIRMWARE_AUTO;"
  print "\t\tfan_speed[GPU_FAN] = HP_FAN_SPEED_FIRMWARE_AUTO;"
  print "\t}"
  print
  next
}
$0 == reset_def {
  print "static int hp_wmi_fan_speed_reset_stock(struct hp_wmi_hwmon_priv *priv)"
  next
}
$0 == max_reset_def {
  print "static int hp_wmi_fan_speed_reset(struct hp_wmi_hwmon_priv *priv)"
  print "{"
  print "\tint ret;"
  print ""
  print "\thp_wmi_fan_resetting = true;"
  print "\tret = hp_wmi_fan_speed_reset_stock(priv);"
  print "\thp_wmi_fan_resetting = false;"
  print "\treturn ret;"
  print "}"
  print ""
  print
  next
}
$0 == tp_perf {
  print "\tif ((tp == 0x04 && hp_wmi_auto_is_ff()) ||\t/* 8D24: Unleashed */"
  print "\t    tp == victus_s_thermal_params.performance ||"
  next
}
index($0, pl_actualise) == 1 {
  print "\t/* 8D24: 0 would land in the EC as a 0 W PL1; omend restores the profile'"'"'s. */"
  print "\tif (actual_profile == PLATFORM_PROFILE_PERFORMANCE && hp_wmi_auto_is_ff())"
  print "\t\treturn NOTIFY_DONE;"
  print
  next
}
$0 == attrs_def {
  print "/* Whether Fn+P goes on to Unleashed. Set by omend while it runs. */"
  print "static bool omen_fn_p_unleashed;"
  print ""
  print "static ssize_t fn_p_unleashed_show(struct device *dev,"
  print "\t\t\t\t   struct device_attribute *attr, char *buf)"
  print "{"
  print "\treturn sysfs_emit(buf, \"%d\\n\", READ_ONCE(omen_fn_p_unleashed));"
  print "}"
  print ""
  print "static ssize_t fn_p_unleashed_store(struct device *dev,"
  print "\t\t\t\t    struct device_attribute *attr,"
  print "\t\t\t\t    const char *buf, size_t count)"
  print "{"
  print "\tbool on;"
  print "\tint ret;"
  print ""
  print "\tret = kstrtobool(buf, &on);"
  print "\tif (ret)"
  print "\t\treturn ret;"
  print "\tif (on && !hp_wmi_auto_is_ff())"
  print "\t\treturn -EOPNOTSUPP;"
  print "\tWRITE_ONCE(omen_fn_p_unleashed, on);"
  print "\treturn count;"
  print "}"
  print "static DEVICE_ATTR_RW(fn_p_unleashed);"
  print ""
  print "/*"
  print " * 8D24, Fn+P: performance is followed by Unleashed (HPCM 0x04). True when"
  print " * that is what this press did; otherwise the profiles go round as usual,"
  print " * which from Unleashed is the step after performance."
  print " */"
  print "static bool hp_wmi_fn_p_to_unleashed(void)"
  print "{"
  print "\tif (!READ_ONCE(omen_fn_p_unleashed) || !hp_wmi_auto_is_ff())"
  print "\t\treturn false;"
  print ""
  print "\tguard(mutex)(&active_platform_profile_lock);"
  print "\tif (active_platform_profile != PLATFORM_PROFILE_PERFORMANCE ||"
  print "\t    omen_thermal_profile_get() == 0x04)"
  print "\t\treturn false;"
  print "\treturn omen_thermal_profile_set(0x04) >= 0;"
  print "}"
  print ""
  print
  next
}
$0 == attr_postcode {
  print
  print "\t&dev_attr_fn_p_unleashed.attr,"
  next
}
$0 == fn_p {
  print "\t\tif (hp_wmi_auto_is_ff()) {"
  print "\t\t\t/* Tells omend a person is changing the profile. */"
  print "\t\t\tinput_event(hp_wmi_input_dev, EV_MSC, MSC_SCAN, 0x1b0007);"
  print "\t\t\tinput_sync(hp_wmi_input_dev);"
  print "\t\t}"
  print "\t\tif (!hp_wmi_fn_p_to_unleashed())"
  print "\t\t\tplatform_profile_cycle();"
  next
}
$0 == clamp {
  print
  print "\t\t\t/* 8D24: 0 is a setpoint of its own - stopped, as the vendor idles. */"
  print "\t\t\tif (!val && hp_wmi_auto_is_ff())"
  print "\t\t\t\trpm = 0;"
  next
}
$0 == auto_cancel {
  print "\t\t/* 8D24: keep the state - and the profile - alive in automatic too. */"
  print "\t\tif (hp_wmi_auto_is_ff())"
  print "\t\t\tmod_delayed_work(system_dfl_wq, &priv->keep_alive_dwork,"
  print "\t\t\t\t\t secs_to_jiffies(KEEP_ALIVE_DELAY_SECS));"
  print "\t\telse"
  print "\t\t\tcancel_delayed_work(&priv->keep_alive_dwork);"
  next
}
{ print }
' "$SRC" > "$TMP"

# Each anchor must have produced its change exactly once.
for marker in 'HP_FAN_SPEED_FIRMWARE_AUTO;' 'hp_wmi_fan_speed_reset_stock(struct' \
              'ret = hp_wmi_fan_speed_reset_stock(priv);' 'if (hp_wmi_auto_is_ff())' \
              'if (!val && hp_wmi_auto_is_ff())' \
              'if (actual_profile == PLATFORM_PROFILE_PERFORMANCE && hp_wmi_auto_is_ff())' \
              'if ((tp == 0x04 && hp_wmi_auto_is_ff()) ||' \
              'static DEVICE_ATTR_RW(fn_p_unleashed);' '&dev_attr_fn_p_unleashed.attr,' \
              'if (!hp_wmi_fn_p_to_unleashed())'; do
  grep -qF -- "$marker" "$TMP" || { echo "ERROR: '$marker' did not land"; rm -f "$TMP"; exit 2; }
done
mv "$TMP" "$SRC"
echo "8D24 semantics: automatic is 0xff and kept alive, pwm 0 stops the fans, no 0 W PL1 on a power change, Unleashed reads as performance, Fn+P reaches it (hp_wmi.firmware_auto)"
