#!/bin/sh
# dts-verify.sh -- TV-side DTS passthrough verification for LG webOS 25.
# READ-ONLY: changes nothing, installs nothing, prints no secrets.
# Run as root on the TV, or:  ssh root@<tv> 'sh -s' < dts-verify.sh
# POSIX sh / busybox compatible. Output is one paste-able block:
#   === dts-verify begin === ... === dts-verify end ===
# Interpretation: see verify-passthrough.md (tables (a)(b)(c)).
set -u

# Bounded read: LG's audio driver or a Luna service can hang a whole report.
# Run the read in background into a /tmp scratch file (the only file touched),
# stop waiting after LIMIT s. Pattern follows dts_restore_plus report-tv.sh.
LIMIT=5
if sleep 0.1 2>/dev/null; then TICK=0.1 TICKS=$((LIMIT * 10)); else TICK=1 TICKS=$LIMIT; fi
alive() {
  kill -0 "$1" 2>/dev/null || return 1
  st=; { read -r st < "/proc/$1/stat"; } 2>/dev/null
  case "$st" in *") Z "*) return 1 ;; esac
}
bounded() {
  o=$(mktemp /tmp/dts-verify.XXXXXX) || { echo "(no scratch in /tmp)"; return 1; }
  "$@" >"$o" 2>/dev/null </dev/null &
  p=$! n=0
  while alive "$p"; do
    if [ "$n" -ge "$TICKS" ]; then
      pkill -KILL -P "$p" 2>/dev/null; kill -KILL "$p" 2>/dev/null
      cat "$o" 2>/dev/null; rm -f "$o"
      echo "(timed out after $LIMIT s)"
      return 1
    fi
    sleep "$TICK"; n=$((n + 1))
  done
  wait "$p"
  cat "$o" 2>/dev/null; rm -f "$o"
}

# Env overrides exist only so host tests can point the read-only probes at a
# fake tree under /tmp; unset on the TV (the normal ssh-as-root run) these are
# exactly the real paths.
R=${DTS_VERIFY_R:-/var/lib/webosbrew/dts25}
U=${DTS_VERIFY_U:-/run/dts25}
JR=${DTS_VERIFY_JAIL:-/var/palm/jail}
G=/usr/lib/gstreamer-1.0

echo "=== dts-verify begin ==="
echo "stamp=$(date '+%Y-%m-%d %H:%M:%S')"

echo "-- identity --"
if command -v nyx-cmd >/dev/null 2>&1; then
  echo "product_id=$(bounded nyx-cmd DeviceInfo query product_id | head -n1)"
  echo "webos_release=$(bounded nyx-cmd OSInfo query webos_release | head -n1)"
  echo "firmware=$(bounded nyx-cmd OSInfo query webos_manufacturing_version | head -n1)"
fi
echo "kernel=$(uname -r 2>/dev/null)"

echo "-- audio stack (NJ devcaps order) --"
if   [ -e "$G/libgstlxaudiosink.so" ]; then STACK=liblxa
elif [ -e "$G/libgstlgaudiosink.so" ]; then STACK=lgaudiosink
elif [ -e /usr/lib/liblxa.so.2 ];       then STACK=liblxa
elif [ -e "$G/libgstaudiosink_new-1.0.so" ]; then STACK=audiosink_new
elif [ -e "$G/libgstaudiosink-1.0.so" ];     then STACK=adecsink
else STACK=other; fi
echo "audio_stack=$STACK"
[ -e "$G/libgstlgaudiosink.so" ] && \
  echo "sink_sha256=$( (sha256sum "$G/libgstlgaudiosink.so" 2>/dev/null || busybox sha256sum "$G/libgstlgaudiosink.so" 2>/dev/null) | cut -d' ' -f1)"

echo "-- opt-in markers (app decisions) --"
for f in passthrough passthrough-hd rx-plays-dtshd decode-dts rx-no-dts multich appdts.enabled; do
  [ -e "$R/$f" ] && echo "flag_$f=on" || echo "flag_$f=off"
done

echo "-- runtime markers (boot script / route element) --"
for f in sink-ok native-es bypass-seen stopping; do
  [ -e "$U/$f" ] && echo "run_$f=yes" || echo "run_$f=no"
done
SO=$(cat "$U/sound-output" 2>/dev/null)
echo "watcher_sound_output=${SO:-absent}"
WP=$(echo "$SO" | awk '{print $1}')
WALIVE=no
[ -n "$WP" ] && [ -d "/proc/$WP" ] && WALIVE=yes
[ "$WALIVE" = yes ] && echo "watcher_pid=$WP alive" || echo "watcher_pid=${WP:-none} dead-or-absent"

# The decisive interpretation line: does the DTS path bitstream or decode?
if   [ -e "$R/rx-plays-dtshd" ]; then ROUTE=bitstream
elif [ -e "$R/decode-dts" ] || [ -e "$R/rx-no-dts" ]; then ROUTE=decode
elif [ "$WALIVE" = yes ]; then
  case "$SO" in
    *" external_arc passThrough") ROUTE=default-core-or-hd ;;
    *) ROUTE=default-not-armed ;;
  esac
else
  ROUTE=default-not-armed
fi
echo "dts-verify: dts_route=$ROUTE basis=markers"
[ "$ROUTE" = decode ] && echo "dts-verify: NOTE DTS is decoded on the TV (display would stay blank even for a working TrueHD path)"
[ "$ROUTE" = default-not-armed ] && echo "dts-verify: NOTE no live watcher line '<pid> external_arc passThrough' -> dtsdec decodes; check Digital Sound Out=Pass Through and eARC"

echo "-- receiver SADs (arccontroller; drives decode-dts) --"
arcstate() { luna-send -n 1 -w 3000 luna://com.webos.service.arccontroller/getARCState '{}' </dev/null 2>/dev/null; }
ARC=$(bounded arcstate)
SADS=$(printf '%s\n' "$ARC" | sed -n 's/.*"advancedEarcCapability" *: *\[\([^]]*\)\].*/\1/p')
echo "arc_raw=$(printf '%s' "$ARC" | grep -o -E '"(arcActivation|audioDeviceType|earcMatProfile|earcATMOS)":[^,}]*' | tr '\n' ' ')"
echo "sad_list=$(printf '%s' "$SADS" | cut -c1-300)"
if [ -z "$SADS" ]; then echo "sad_hd=unknown (empty list: eARC not up; watcher keeps last decision)"
else
  if printf '%s\n' "$SADS" | grep -q -E '"audioCodingType" *: *"DTS(HD|X)|"hexSAD" *: *"[5dD][89a-fA-F]'; then
    echo "sad_hd=yes"
  else
    echo "sad_hd=no  <- HW-Q70T expected state; bitstream only with rx-plays-dtshd=on"
  fi
  if printf '%s\n' "$SADS" | grep -q -E '"audioCodingType" *: *"DTS|"hexSAD" *: *"[35bBdD][89a-fA-F]'; then
    echo "sad_any_dts=yes"
  else
    echo "sad_any_dts=no"
  fi
fi

echo "-- ALSA eARC words (LG's request, not the kernel's act) --"
earc_ctl() { amixer -c0 cget name="$1" 2>/dev/null | sed -n 's/.*: values=//p'; }
echo "Sndout_EARC_OnOff=$(bounded earc_ctl 'Sndout EARC OnOff')"
OT=$(bounded earc_ctl 'Sndout EARC Outputtype')
echo "Sndout_EARC_Outputtype=$OT (st,ct,ch,rate,mix; mix=0 unmixed)"

echo "-- sndout (kernel truth; fields lgroute reads: ArcMode OutputCodec OutputChannel Mute Underflow) --"
sndout() { sed -n '/^\[/,$p' /proc/lgtv-driver/audio/sndout 2>/dev/null; }
SND=$(bounded sndout)
if [ -n "$SND" ]; then
  echo "sndout_at=$(date '+%T.%N' 2>/dev/null || date '+%T')"
  ARCSEC=$(printf '%s\n' "$SND" | awk '/^\[ARC\]/{f=1;next} f&&/^\[/{f=0} f&&NF')
  printf 'sndout_arc=%s\n' "$(printf '%s\n' "$ARCSEC" | tr '\n' ' ')"
  printf 'sndout_earc=%s\n' "$(printf '%s\n' "$SND" | awk '/^\[EARC\]/{f=1;next} f&&/^\[/{f=0} f&&NF' | tr '\n' ' ')"
  OC=$(printf '%s\n' "$ARCSEC" | sed -n 's/^OutputCodec=//p' | head -n1)
  case "$OC" in
    Pass-Through) echo "dts-verify: arc_route=bypass (kernel sends the bitstream untouched; codec family NOT named here)" ;;
    PCM|DD|DDP|AAC|MAT)
      if [ -e "$U/bypass-seen" ]; then
        echo "dts-verify: arc_route=mixed FAIL (LG's mixer/encoder feeds eARC; this kernel has bypassed before, so a carrier now is noise or silence)"
      else
        echo "dts-verify: arc_route=mixed INCONCLUSIVE (codec name and no bypass-seen yet: this kernel may word the bypass differently)"
      fi ;;
    "") echo "dts-verify: arc_route=unknown (no [ARC] OutputCodec field)" ;;
    *) echo "dts-verify: arc_route=other OutputCodec=$OC (unrecognized word; compare against bypass-seen=$( [ -e "$U/bypass-seen" ] && echo yes || echo no))" ;;
  esac
else
  echo "sndout=unreadable (file absent or read hung)"
fi

echo "-- gstcool ranks (patch graph wiring) --"
CB=$(grep -c gstcool.conf /proc/mounts 2>/dev/null); echo "gstcool_bind=${CB:-0}"
if [ -r /etc/gst/gstcool.conf ]; then
  awk '/^\[/{s=$0} /=/{print s" "$0}' /etc/gst/gstcool.conf 2>/dev/null |
    grep -E 'dtsdec|adecswitch|avdec_truehd|avdec_mlp|avdec_dca|dts_audiodec|decproxy' |
    sed 's/^/rank /'
else
  echo "rank=unreadable"
fi

echo "-- device codec table (decode advertisement, NOT passthrough) --"
C=/etc/umediaserver/device_codec_capability_config.json
TB=$(grep -c device_codec_capability /proc/mounts 2>/dev/null); echo "codec_table_bind=${TB:-0}"
[ -r "$C" ] && echo "codec_names=$(grep -o '"name"[[:space:]]*:[[:space:]]*"[^"]*"' "$C" 2>/dev/null | sed 's/.*"\([^"]*\)"$/\1/' | sort -u | tr '\n' ' ')" || echo "codec_names=unreadable"

echo "-- earc_route module --"
if [ -d /sys/module/earc_route ]; then
  for p in lease gate_open hd_probes_registered hits overrides mix_clears; do
    [ -r "/sys/module/earc_route/parameters/$p" ] && printf '%s=%s ' "$p" "$(cat "/sys/module/earc_route/parameters/$p" 2>/dev/null)"
  done; echo
else
  echo "earc_route=not loaded (HD refused)"
fi
[ -e /dev/earc_route ] && echo "dev_earc_route=present" || echo "dev_earc_route=absent"

echo "-- lgroute.log tail (decisions with their sndout snapshots) --"
if [ -f "$U/lgroute.log" ]; then tail -n 12 "$U/lgroute.log" 2>/dev/null | cut -c1-200; else echo "no route log"; fi

echo "-- LG audio log (last relevant lines, if readable) --"
if command -v logread >/dev/null 2>&1; then
  bounded logread 2>/dev/null | grep -a -E "BYPASS|setArcOnOff|setEArcOutputType|sndout_connect|gst_lg_audio_render_set_caps" | tail -n 8 | cut -c1-200
fi
grep -a -E "gst_lg_audio_render_set_caps|BYPASS|setArcOnOff|setEArcOutputType|sndout_connect|is not suppported" /var/log/legacy-log 2>/dev/null | tail -n 8 | cut -c1-200
echo "(empty block above = nothing captured yet: play the test file, then re-run)"

echo "-- com.webos.audioStatus (TO MEASURE, no verdict) --"
fs() { luna-send -n 1 -w 2000 luna://com.webos.service.bus/findService '{"name":"com.webos.audioStatus"}' </dev/null 2>/dev/null; }
echo "audioStatus_service=$(bounded fs | grep -o -E '"found":[^,}]*|"success":[^,}]*' | tr '\n' ' ')"
astat() { luna-send -n 1 -w 4000 luna://com.webos.audioStatus '{"subscribe":true}' </dev/null 2>/dev/null; }
echo "audioStatus_raw=$(bounded astat | head -c 300)"
echo "(record once while playing the DTS:X file and once while playing AC3; diff before use)"

echo "-- M1 jail visibility of the patch markers (names only; no symlink followed) --"
# This script runs as root OUTSIDE any app jail, so M1 is a filesystem proxy:
# it never enters a jail and never reads file contents, only names, one level
# deep inside each candidate directory. It answers whether the bind/mount that
# would expose the markers inside a jail is present at the jail path.
if [ -d "$R" ] && [ ! -L "$R" ]; then
  GSTATE=present
  echo "ls -la $R:"
  bounded ls -la "$R"
  GF=$(bounded ls -1 "$R")
  [ -z "$GF" ] && GSTATE=empty
else
  GSTATE=absent-or-symlink
  GF=
  echo "markers_root=absent ($R)"
fi
if [ -d "$U" ] && [ ! -L "$U" ]; then
  echo "ls -la $U:"
  bounded ls -la "$U"
else
  echo "run_markers_root=absent ($U)"
fi
NCHK=0; NVIS=0; NABS=0; NNOM=0
if [ -d "$JR" ] && [ ! -L "$JR" ]; then
  for jailpath in "$JR"/*; do
    [ -e "$jailpath" ] || [ -L "$jailpath" ] || continue
    [ "$NCHK" -lt 10 ] || break
    [ -d "$jailpath" ] || [ -L "$jailpath" ] || continue
    appid=$(basename "$jailpath" | cut -c1-48)
    NCHK=$((NCHK + 1))
    cand="$jailpath/var/lib/webosbrew/dts25"
    if [ -L "$jailpath" ] || [ -L "$jailpath/var" ] || [ -L "$jailpath/var/lib" ] || [ -L "$jailpath/var/lib/webosbrew" ] || [ -L "$cand" ]; then
      st=no-mount; NNOM=$((NNOM + 1))
    elif [ ! -d "$cand" ]; then
      st=no-mount; NNOM=$((NNOM + 1))
    else
      CF=$(bounded ls -1 "$cand")
      if [ -n "$GF" ] && [ "$CF" = "$GF" ]; then
        st=visible; NVIS=$((NVIS + 1))
      else
        st=absent; NABS=$((NABS + 1))
      fi
    fi
    echo "jail=$appid markers=$st"
  done
fi
if   [ "$NCHK" -eq 0 ]; then M1=no
elif [ "$NVIS" -eq "$NCHK" ]; then M1=yes
elif [ "$NVIS" -eq 0 ]; then M1=no
else M1=partial; fi
echo "m1: markers_from_jail=$M1 basis=checked=$NCHK,visible=$NVIS,absent=$NABS,no-mount=$NNOM,global=$GSTATE"

echo "-- M2 getSoundOutput (luna-send only if present; raw reply never printed) --"
so_primary() { luna-send -n 1 -f luna://com.webos.service.audio/getSoundOutput '{}' </dev/null 2>/dev/null; }
so_fallback() { luna-send -n 1 -f luna://com.webos.audio/getSoundOutput '{}' </dev/null 2>/dev/null; }
so_value() {
  # Same acceptance rule as the app's own parser
  # (platform/src/webos/sound_output.rs): a bare soundOutput field under
  # returnValue:false is a refusal, not a reading.
  printf '%s\n' "$1" | grep -q -E '"returnValue"[[:space:]]*:[[:space:]]*true' || return 0
  printf '%s\n' "$1" | sed -n 's/.*"soundOutput"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1 | tr -cd 'A-Za-z0-9_-'
}
if ! command -v luna-send >/dev/null 2>&1; then
  echo "m2: soundoutput=no-service basis=no-luna-send"
else
  SO1=$(bounded so_primary)
  case "$SO1" in
    *"(timed out after"*)
      echo "m2: soundoutput=timeout via=com.webos.service.audio" ;;
    *)
      V=$(so_value "$SO1")
      if [ -n "$V" ]; then
        echo "m2: soundoutput=$V via=com.webos.service.audio"
      else
        SO2=$(bounded so_fallback)
        case "$SO2" in
          *"(timed out after"*)
            echo "m2: soundoutput=timeout via=com.webos.audio" ;;
          *)
            V=$(so_value "$SO2")
            if [ -n "$V" ]; then
              echo "m2: soundoutput=$V via=com.webos.audio"
            else
              echo "m2: soundoutput=no-service via=none"
            fi ;;
        esac
      fi ;;
  esac
fi

echo "=== dts-verify end ==="
