#!/bin/sh
# uri-play-probe.sh -- sample the playback in progress on an LG webOS TV
# (root, read-only) and print one compact block ending in explicit verdicts.
# Built for the DTS:X test: run it DURING playback, or watch it with -w
# while you press play / switch track.
#
# Usage (on the TV, as root):
#   ssh root@<tv> 'sh -s' < tools/uri-play-probe.sh
#   ssh root@<tv> 'sh -s -- -w 60' < tools/uri-play-probe.sh   # watch 60 s
#   sh tools/uri-play-probe.sh [-w SECONDS]                    # on the TV itself
#
# READ-ONLY: no command below writes to the TV. The only file touched is the
# bounded() scratch file in /tmp (removed right after each read), exactly as
# in tools/dts-verify.sh. No secrets are printed: luna-send replies are
# reduced to the foreground app id, never echoed raw. POSIX sh / busybox;
# no jq (parsing is sed/grep/awk only). Output is one delimited block:
#   === play-probe begin === ... === play-probe end ===
#
# What it reads, per sample:
#   date, /proc/uptime, foreground app (luna-send getForegroundAppInfo),
#   `ps w | grep -E '[p]ipeline_process|[n]ativejelly'`,
#   /proc/lgtv-driver/audio/sndout [ARC]/[EARC]/[Misc] key fields,
#   last dmesg audio events (audio_render_set_caps / lgao_push_first_event /
#   earc_route, last 8 shown), /run/dts25/sound-output, tail of
#   /run/dts25/lgroute.log, rx-plays-dtshd / decode-dts marker presence, and
#   /sys/module/earc_route/parameters/{lease,hits} when present.
# Every driver/service read is time-bounded (bounded(), 5 s): LG's audio
# driver or a Luna service can hang a whole report.
#
# -w N (default 0 = one full sample): after the first full block, re-sample
# every 3 s for N seconds and print one compact line per round,
#   t=<stamp/uptime> sink=<v> es=<v> hd_carrier=<v> patch=<v>
# so a play/track-switch during the window shows up as a change in the line.
#
# Host-test overrides (unset on the TV -- the real paths are used): point
# URI_PLAY_PROBE_ROOT at a fake tree holding proc/, sys/, run/, var/, and put
# stub luna-send/dmesg/ps first in PATH. Separate overrides exist for the
# individual roots: URI_PLAY_PROBE_PROC, _SNDOUT, _RUN, _MARKERS, _SYS.
#
# ---------------------------------------------------------------------------
# VERDICT RULES (each rule: what it proves / what it does not prove)
#
# verdict: sink=bypass|mixer|unknown
#   Rule: [ARC] is the section the project's reference reader (lgroute.c) uses,
#   so it decides; [EARC] is only consulted when [ARC] carries no OutputCodec.
#   When both carry one and they disagree, the verdict is unknown
#   (basis=section=conflict) rather than the nicer of the two.
#   bypass ONLY for OutputCodec=Pass-Through with Mix_option=0 in that section;
#   mixer ONLY for a mixer/encoder codec word (PCM, DD, DDP, AAC, MAT, AC3) with
#   Mix_option=1. Every other combination (field absent, codec without a 0/1 mix
#   word, or a conflicting pair) is unknown. The basis= suffix names the section
#   and pair actually used.
#   Proves: at the sample instant the kernel's own sndout account reports
#   the bypass port unmixed (bypass) or its mixer/encoder feeding the
#   output (mixer); this is the same word lgroute trusts.
#   Does NOT prove: which codec family is inside a Pass-Through (the word
#   is identical for DTS core, DTS-HD MA, DTS:X, TrueHD and AC3), that the
#   receiver got the stream, locked onto it or decoded it, or that the
#   route was (un)changed one second before/after the snapshot -- use -w
#   for the transition, and the soundbar display / your ears for the sink.
#
# verdict: es=true|false|unknown
#   Rule: the es= field of the LAST lgao_push_first_event line in the
#   captured dmesg window (1/0 are normalised to true/false; no such line
#   or field -> unknown). The kernel timestamp of that line is in basis=.
#   Proves: that event handed elementary-stream caps (true) or ordinary
#   caps (false) to LG's renderer -- an app/renderer-side fact.
#   Does NOT prove: the caps still describe the stream playing at sample
#   time (a later seek/track switch after that timestamp supersedes them),
#   that the sink bypassed them, or that the receiver decoded anything.
#
# verdict: hd_carrier=armed|not-armed|unknown
#   Rule: armed if the phrase "carrier passes" appears in the captured
#   dmesg window or in the lgroute.log tail, or if earc_route's lease
#   parameter reads > 0; not-armed only if lease reads 0 AND no such
#   phrase appears in either window; unknown if there is no lease
#   parameter and no phrase (or a non-numeric lease).
#   Proves: an HD carrier was passed (a timed event in the windows) or a
#   lease is held at sample time -- the carrier transport was armed.
#   Does NOT prove: the carrier's payload family (it is a PCM-framed
#   transport for whichever bitstream rides it), that the receiver locked
#   or decoded it, or that it is still armed after the sample. Conversely
#   not-armed proves only "no lease and no recent pass phrase in these
#   windows", never that a carrier was never armed earlier today.
#
# verdict: patch=bitstream|decode|default|unknown
#   Rule: from the marker files -- rx-plays-dtshd present -> bitstream
#   (it wins over decode-dts, as in dts-verify.sh; both present is stale
#   state and is flagged in basis=); else decode-dts or rx-no-dts present
#   -> decode; else, marker directory readable but neither present ->
#   default; marker directory absent -> unknown (absence of the directory
#   cannot be distinguished from a missing mount, so it proves nothing).
#   Proves: the app/watcher's on-disk decision at sample time.
#   Does NOT prove: the kernel took that route (cross-check sink=), that
#   the patched graph is the one playing, or anything at the receiver.
#   A stale watcher state (e.g. written while eARC was down) is possible.
#
# What NO verdict here can prove, stated once: the codec family inside a
# bypass, receiver lock/decode/display, audibility or sync, playback
# intent inside the app jail, and anything outside the sample instant and
# the dmesg/lgroute windows searched. Cross-check with the soundbar
# display (DTS:X / Atmos labels only) and listening.
# ---------------------------------------------------------------------------
set -u

LIMIT=5
if sleep 0.1 2>/dev/null; then TICK=0.1 TICKS=$((LIMIT * 10)); else TICK=1 TICKS=$LIMIT; fi
alive() {
  kill -0 "$1" 2>/dev/null || return 1
  st=; { read -r st < "/proc/$1/stat"; } 2>/dev/null
  case "$st" in *") Z "*) return 1 ;; esac
}
bounded() {
  o=$(mktemp /tmp/uri-play-probe.XXXXXX) || { echo "(no scratch in /tmp)"; return 1; }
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

usage() {
  echo "usage: sh uri-play-probe.sh [-w SECONDS]"
  echo "  no -w      : one full sample (default)"
  echo "  -w N       : full sample, then a t=... sink=... es=... line every 3 s for N s"
}

WATCH=0
while [ $# -gt 0 ]; do
  case "$1" in
    -w) shift; [ $# -ge 1 ] || { usage >&2; exit 2; }; WATCH=$1 ;;
    -w*) WATCH=${1#-w} ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done
case "$WATCH" in
  ''|*[!0-9]*) echo "uri-play-probe: -w needs a non-negative integer, got '$WATCH'" >&2; usage >&2; exit 2 ;;
esac

# Path roots. On the TV none of the overrides is set and these are exactly the
# real paths; URI_PLAY_PROBE_ROOT exists only for host tests against a fake
# tree (see header).
PP_ROOT=${URI_PLAY_PROBE_ROOT:-}
PP_PROC=${URI_PLAY_PROBE_PROC:-$PP_ROOT/proc}
PP_SNDOUT=${URI_PLAY_PROBE_SNDOUT:-$PP_PROC/lgtv-driver/audio/sndout}
PP_RUN=${URI_PLAY_PROBE_RUN:-$PP_ROOT/run/dts25}
PP_MARKERS=${URI_PLAY_PROBE_MARKERS:-$PP_ROOT/var/lib/webosbrew/dts25}
PP_SYS=${URI_PLAY_PROBE_SYS:-$PP_ROOT/sys/module/earc_route/parameters}

# --- bounded readers (each is run under bounded()) --------------------------
r_stamp()   { date '+%Y-%m-%d %H:%M:%S'; }
r_uptime()  { cat "$PP_PROC/uptime" 2>/dev/null; }
r_fg()      { luna-send -n 1 luna://com.webos.applicationManager/getForegroundAppInfo '{}' </dev/null 2>/dev/null; }
r_ps()      { ps w 2>/dev/null | grep -E '[p]ipeline_process|[n]ativejelly'; }
r_sndout()  { cat "$PP_SNDOUT" 2>/dev/null; }
r_dmesg()   { dmesg 2>/dev/null; }
r_sound_output() { cat "$PP_RUN/sound-output" 2>/dev/null; }
r_route_tail()   { tail -n 5 "$PP_RUN/lgroute.log" 2>/dev/null; }
r_earc_params() {
  for par in lease hits; do
    pf="$PP_SYS/$par"
    if [ -r "$pf" ]; then printf '%s=' "$par"; cat "$pf" 2>/dev/null; fi
  done
}

# Section text of the captured sndout ($PP_SND): $1 = ARC|EARC|Misc|...
section_of() {
  printf '%s\n' "$PP_SND" | awk -v s="[$1]" 'tolower($1)==tolower(s) {f=1; next} f && $1 ~ /^\[/ {f=0} f'
}

# First present key among $2.. in section $1; prints the value or "absent".
# Alternate spellings cover the older C5-style layout (OutputChannel) next to
# the webOS 25 one (Channel_num / Sample_rate / Mix_option).
field_from() {
  _sec=$1; shift
  _text=$(section_of "$_sec")
  for _key in "$@"; do
    _val=$(printf '%s\n' "$_text" | sed -n "s/^[[:space:]]*$_key[[:space:]]*=[[:space:]]*//p" | head -n 1 | awk '{print $1}')
    if [ -n "$_val" ]; then printf '%s' "$_val"; return 0; fi
  done
  printf 'absent'
}

# collect(): run every read once and derive the verdicts into PP_* globals.
collect() {
  PP_STAMP=$(bounded r_stamp | head -n 1)
  [ -n "$PP_STAMP" ] || PP_STAMP=unknown
  PP_UPTIME=$(bounded r_uptime | head -n 1 | awk '{print $1}')
  [ -n "$PP_UPTIME" ] || PP_UPTIME=absent

  PP_FGRAw=$(bounded r_fg)
  case "$PP_FGRAw" in
    *"(timed out after"*) PP_FG=timeout ;;
    *)
      PP_FG=$(printf '%s\n' "$PP_FGRAw" | grep -o -E '"(appId|id)"[[:space:]]*:[[:space:]]*"[^"]*"' | head -n 1 | sed 's/.*"\([^"]*\)"$/\1/')
      [ -n "$PP_FG" ] || PP_FG=unknown ;;
  esac

  PP_PS=$(bounded r_ps)

  PP_SND=$(bounded r_sndout | tr -d '\r')
  PP_ARC_CODEC=$(field_from ARC OutputCodec)
  PP_ARC_MIX=$(field_from ARC Mix_option MixOption Mix)
  PP_EARC_CODEC=$(field_from EARC OutputCodec)
  PP_EARC_MIX=$(field_from EARC Mix_option MixOption Mix)

  # sink= : [ARC] is the section the project's reference reader (lgroute.c) reads,
  # so it decides; when [EARC] carries a different codec the pair is undecidable
  # and the verdict is unknown -- never silently pick the nicer section.
  PP_SINK=unknown; PP_SINK_SEC=none; PP_SINK_CODEC=absent; PP_SINK_MIX=absent
  for _sec in ARC EARC; do
    if [ "$_sec" = ARC ]; then _c=$PP_ARC_CODEC; _m=$PP_ARC_MIX; else _c=$PP_EARC_CODEC; _m=$PP_EARC_MIX; fi
    if [ "$_c" != absent ]; then PP_SINK_SEC=$_sec; PP_SINK_CODEC=$_c; PP_SINK_MIX=$_m; break; fi
  done
  if [ "$PP_ARC_CODEC" != absent ] && [ "$PP_EARC_CODEC" != absent ] && [ "$PP_ARC_CODEC" != "$PP_EARC_CODEC" ]; then
    PP_SINK_SEC=conflict
  fi
  case "$PP_SINK_CODEC:$PP_SINK_MIX" in
    Pass-Through:0) PP_SINK=bypass ;;
    PCM:1|DD:1|DDP:1|AAC:1|MAT:1|AC3:1) PP_SINK=mixer ;;
  esac
  [ "$PP_SINK_SEC" = conflict ] && PP_SINK=unknown

  # dmesg audio events: keep the last 200 matching lines for the verdicts,
  # show the last 8. The capture itself is bounded; parsing works on the copy.
  PP_DMF=$(bounded r_dmesg | grep -E 'audio_render_set_caps|lgao_push_first_event|earc_route' | tail -n 200)

  PP_LAST_LGAO=$(printf '%s\n' "$PP_DMF" | grep 'lgao_push_first_event' | tail -n 1)
  PP_LGAO_TS=$(printf '%s\n' "$PP_LAST_LGAO" | sed -n 's/^\[[[:space:]]*\([0-9][0-9.]*\)\].*/\1/p' | head -n 1)
  [ -n "$PP_LGAO_TS" ] || PP_LGAO_TS=unknown
  PP_ES_RAW=$(printf '%s\n' "$PP_LAST_LGAO" | sed -n 's/.*[ ,]es[[:space:]]*=[[:space:]]*\([^ ,;\)]*\).*/\1/p' | head -n 1)
  [ -n "$PP_ES_RAW" ] || PP_ES_RAW=$(printf '%s\n' "$PP_LAST_LGAO" | sed -n 's/.*[ ,]es[[:space:]]*:[[:space:]]*\([^ ,;\)]*\).*/\1/p' | head -n 1)
  PP_ES_NORM=$(printf '%s' "$PP_ES_RAW" | tr 'ABCDEFGHIJKLMNOPQRSTUVWXYZ' 'abcdefghijklmnopqrstuvwxyz')
  case "$PP_ES_NORM" in
    true|1) PP_ES=true ;;
    false|0) PP_ES=false ;;
    *) PP_ES=unknown; [ -n "$PP_ES_RAW" ] || PP_ES_RAW=absent ;;
  esac

  PP_CAPS_LINE=$(printf '%s\n' "$PP_DMF" | grep 'audio_render_set_caps' | tail -n 1)
  [ -n "$PP_CAPS_LINE" ] || PP_CAPS_LINE=$PP_LAST_LGAO
  PP_CAPS_FMT=$(printf '%s\n' "$PP_CAPS_LINE" | sed -n 's/.*format=\([^,; ]*\).*/\1/p' | tail -n 1)
  PP_CAPS_BASE=$(printf '%s\n' "$PP_CAPS_LINE" | grep -o -E 'audio/x-[a-z-]*' | head -n 1)
  if [ -n "$PP_CAPS_BASE" ] && [ -n "$PP_CAPS_FMT" ]; then PP_CAPS="$PP_CAPS_BASE/$PP_CAPS_FMT"
  elif [ -n "$PP_CAPS_FMT" ]; then PP_CAPS=$PP_CAPS_FMT
  elif [ -n "$PP_CAPS_BASE" ]; then PP_CAPS=$PP_CAPS_BASE
  else PP_CAPS=absent; fi

  PP_ACMOD_LINE=$(printf '%s\n' "$PP_DMF" | grep -E 'acmod[[:space:]]*[:=]' | tail -n 1)
  # caps spell acmod three ways: acmod=(uint)7, acmod=7, "acmod: 7" -- try in
  # that order (a token grab would stop at the ")" of "(uint)").
  PP_ACMOD=$(printf '%s\n' "$PP_ACMOD_LINE" | sed -n 's/.*acmod[[:space:]]*=[[:space:]]*(uint)\([0-9][0-9]*\).*/\1/p' | head -n 1)
  [ -n "$PP_ACMOD" ] || PP_ACMOD=$(printf '%s\n' "$PP_ACMOD_LINE" | sed -n 's/.*acmod[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' | head -n 1)
  [ -n "$PP_ACMOD" ] || PP_ACMOD=$(printf '%s\n' "$PP_ACMOD_LINE" | sed -n 's/.*acmod[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' | head -n 1)
  [ -n "$PP_ACMOD" ] || PP_ACMOD=absent

  PP_APPSRC_LINE=$(printf '%s\n' "$PP_DMF" | grep 'from-appsrc' | tail -n 1)
  PP_APPSRC=$(printf '%s\n' "$PP_APPSRC_LINE" | sed -n 's/.*from-appsrc[[:space:]]*=[[:space:]]*\([^ ,;\)]*\).*/\1/p' | head -n 1)
  [ -n "$PP_APPSRC" ] || PP_APPSRC=$(printf '%s\n' "$PP_APPSRC_LINE" | sed -n 's/.*from-appsrc[[:space:]]*:[[:space:]]*\([^ ,;\)]*\).*/\1/p' | head -n 1)
  [ -n "$PP_APPSRC" ] || PP_APPSRC=absent

  PP_SOUND_OUTPUT=$(bounded r_sound_output | head -n 1)
  [ -n "$PP_SOUND_OUTPUT" ] || PP_SOUND_OUTPUT=absent
  PP_ROUTE_TAIL=$(bounded r_route_tail)

  if [ -e "$PP_MARKERS/rx-plays-dtshd" ]; then PP_MARK_RX=present; else PP_MARK_RX=absent; fi
  if [ -e "$PP_MARKERS/decode-dts" ]; then PP_MARK_DEC=present; else PP_MARK_DEC=absent; fi
  if [ -e "$PP_MARKERS/rx-no-dts" ]; then PP_MARK_RXNO=present; else PP_MARK_RXNO=absent; fi
  if   [ ! -d "$PP_MARKERS" ]; then PP_PATCH=unknown; PP_PATCH_BASIS="markers_root=absent"
  elif [ "$PP_MARK_RX" = present ]; then
    PP_PATCH=bitstream; PP_PATCH_BASIS="rx-plays-dtshd=present"
    if [ "$PP_MARK_DEC" = present ] || [ "$PP_MARK_RXNO" = present ]; then
      PP_PATCH_BASIS="rx-plays-dtshd=present(both-present:stale,rx-wins)"
    fi
  elif [ "$PP_MARK_DEC" = present ] || [ "$PP_MARK_RXNO" = present ]; then
    PP_PATCH=decode; PP_PATCH_BASIS="decode-dts=$PP_MARK_DEC rx-no-dts=$PP_MARK_RXNO"
  else PP_PATCH=default; PP_PATCH_BASIS="markers_root=readable,rx/decode=absent"; fi

  PP_PARAMS=$(bounded r_earc_params)
  PP_LEASE=$(printf '%s\n' "$PP_PARAMS" | sed -n 's/^lease=//p' | head -n 1 | awk '{print $1}')
  PP_HITS=$(printf '%s\n' "$PP_PARAMS" | sed -n 's/^hits=//p' | head -n 1 | awk '{print $1}')
  [ -n "$PP_LEASE" ] || PP_LEASE=absent
  [ -n "$PP_HITS" ] || PP_HITS=absent

  PP_CARRIER_DMESG=no; PP_CARRIER_LOG=no
  printf '%s\n' "$PP_DMF" | grep -q 'carrier passes' && PP_CARRIER_DMESG=yes
  printf '%s\n' "$PP_ROUTE_TAIL" | grep -q 'carrier passes' && PP_CARRIER_LOG=yes
  case "$PP_LEASE" in ''|*[!0-9]*) PP_LEASE_NUM=invalid ;; *) PP_LEASE_NUM=$PP_LEASE ;; esac
  if [ "$PP_CARRIER_DMESG" = yes ] || [ "$PP_CARRIER_LOG" = yes ]; then
    PP_HD=armed; PP_HD_BASIS="carrier_passes(dmesg=$PP_CARRIER_DMESG,lgroute=$PP_CARRIER_LOG) lease=$PP_LEASE"
  elif [ "$PP_LEASE_NUM" != invalid ] && [ "$PP_LEASE_NUM" -gt 0 ] 2>/dev/null; then
    PP_HD=armed; PP_HD_BASIS="lease=$PP_LEASE carrier_passes=no"
  elif [ "$PP_LEASE_NUM" != invalid ]; then
    PP_HD=not-armed; PP_HD_BASIS="lease=$PP_LEASE carrier_passes=no"
  else
    PP_HD=unknown; PP_HD_BASIS="lease=$PP_LEASE carrier_passes=no"
  fi
}

print_full() {
  echo "stamp=$PP_STAMP"
  echo "uptime_s=$PP_UPTIME"
  echo "foreground_app=$PP_FG"
  echo "-- processes --"
  if [ -n "$PP_PS" ]; then printf '%s\n' "$PP_PS" | cut -c1-160; else echo "processes=none"; fi
  echo "-- sndout --"
  if [ -n "$PP_SND" ]; then
    echo "sndout_ARC: ArcMode=$(field_from ARC ArcMode) OutputCodec=$PP_ARC_CODEC Channel_num=$(field_from ARC Channel_num OutputChannel Channel) Sample_rate=$(field_from ARC Sample_rate SampleRate) Mix_option=$PP_ARC_MIX Underflow=$(field_from ARC Underflow)"
    echo "sndout_EARC: ArcMode=$(field_from EARC ArcMode) OutputCodec=$PP_EARC_CODEC Channel_num=$(field_from EARC Channel_num OutputChannel Channel) Sample_rate=$(field_from EARC Sample_rate SampleRate) Mix_option=$PP_EARC_MIX Underflow=$(field_from EARC Underflow)"
    echo "sndout_Misc: MainAudioOutput=$(field_from Misc MainAudioOutput) ConnectedAdec=$(field_from Misc ConnectedAdec ConnectedADec) ConnectedAmixer=$(field_from Misc ConnectedAmixer ConnectedAMixer)"
  else
    echo "sndout=unreadable (file absent, empty, or read timed out)"
  fi
  echo "-- dmesg audio events (last 8) --"
  if [ -n "$PP_DMF" ]; then printf '%s\n' "$PP_DMF" | tail -n 8 | cut -c1-200; else echo "dmesg_events=none"; fi
  echo "dmesg_summary: caps=$PP_CAPS acmod=$PP_ACMOD es=$PP_ES_RAW from-appsrc=$PP_APPSRC carrier_passes_dmesg=$PP_CARRIER_DMESG"
  echo "-- patch --"
  echo "sound_output=$PP_SOUND_OUTPUT"
  echo "lgroute_log_tail5:"
  if [ -n "$PP_ROUTE_TAIL" ]; then printf '%s\n' "$PP_ROUTE_TAIL" | cut -c1-200; else echo "(absent or empty)"; fi
  echo "marker_rx_plays_dtshd=$PP_MARK_RX marker_decode_dts=$PP_MARK_DEC marker_rx_no_dts=$PP_MARK_RXNO"
  echo "earc_route_lease=$PP_LEASE earc_route_hits=$PP_HITS"
  echo "-- verdict --"
  echo "verdict: sink=$PP_SINK basis=section=$PP_SINK_SEC OutputCodec=$PP_SINK_CODEC Mix_option=$PP_SINK_MIX"
  echo "verdict: es=$PP_ES basis=last_lgao_push_first_event ts=$PP_LGAO_TS raw=$PP_ES_RAW"
  echo "verdict: hd_carrier=$PP_HD basis=$PP_HD_BASIS"
  echo "verdict: patch=$PP_PATCH basis=$PP_PATCH_BASIS"
  echo "limits: TV-side snapshots only; none proves receiver lock/decode or the codec family inside Pass-Through (see header rules)"
}

print_watch_line() {
  echo "t=$PP_STAMP uptime_s=$PP_UPTIME sink=$PP_SINK es=$PP_ES hd_carrier=$PP_HD patch=$PP_PATCH"
}

echo "=== play-probe begin ==="
# Watch ticks are aligned to PP_START (taken before the first sample), so a
# round is due every 3 s from the first stamp, not 3 s after the previous
# round's reads finish. A round that itself takes >3 s (bounded reads) simply
# makes the next round start immediately.
PP_START=$(date '+%s' 2>/dev/null)
case "$PP_START" in ''|*[!0-9]*) PP_START=0; PP_START_OK=no ;; *) PP_START_OK=yes ;; esac
collect
print_full

if [ "$WATCH" -gt 0 ]; then
  print_watch_line
  PP_TICK=1; PP_ELAPSED=0
  while :; do
    if [ "$PP_START_OK" = yes ]; then
      PP_NOW=$(date '+%s' 2>/dev/null)
      case "$PP_NOW" in ''|*[!0-9]*) PP_NOW=$PP_START ;; esac
      PP_ELAPSED=$((PP_NOW - PP_START))
      [ "$PP_ELAPSED" -lt "$WATCH" ] || break
      PP_REMAIN=$((PP_START + 3 * PP_TICK - PP_NOW))
      [ "$PP_REMAIN" -gt 0 ] && sleep "$PP_REMAIN"
    else
      PP_ELAPSED=$((PP_ELAPSED + 3))
      [ "$PP_ELAPSED" -lt "$WATCH" ] || break
      sleep 3
    fi
    PP_TICK=$((PP_TICK + 1))
    collect
    print_watch_line
  done
fi

echo "=== play-probe end ==="
