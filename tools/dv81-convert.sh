#!/bin/sh
# dv81-convert.sh -- convert a Dolby Vision Profile 7 MKV to Profile 8.1
# without re-encoding, keeping every audio/subtitle stream bit-exact.
#
# Stage 1 copies the HEVC video track (Annex B) out of the input, stage 2
# rewrites its RPU with `dovi_tool -m 2 convert --discard` (Profile 7 ->
# 8.1, enhancement layer discarded), stage 3 remuxes the result with all
# original audio/subtitle streams copied untouched. The upstream pipe form
#   ffmpeg -i in.mkv -c:v copy -bsf:v hevc_mp4toannexb -f hevc - |
#     dovi_tool -m 2 convert --discard -
# is run as two file-to-file steps instead, because a POSIX sh pipeline
# reports only the last command's exit status and an ffmpeg failure would
# be silently masked.
#
# The input is refused unless ffprobe's DOVI configuration record says it
# really is Profile 7 dual-layer (profile 7, EL/RPU/BL present, HDR10
# compatibility id 6 -- the same predicate the app's own feed-path
# converter uses). Profile 8 is already fine, Profile 5 has no compatible
# base layer, and SDR/HDR10 without DV metadata is not this tool's job:
# all three are refused with a message, nothing is written. The output is
# verified with ffprobe (HEVC, Profile 8.1, audio signature and duration
# unchanged) and any failed check makes the script exit non-zero. The
# input file is never modified or deleted; the default output name never
# collides with it.
#
# Usage: dv81-convert.sh INPUT.mkv [-o OUT.mkv] [--dry-run]
# Exit codes: 0 ok (or --dry-run / --help), 2 usage, prerequisites or
# refused input, 1 conversion or verification failure.
set -u

usage() {
  cat <<'EOF'
Usage: dv81-convert.sh INPUT.mkv [-o OUT.mkv] [--dry-run]

Convert a Dolby Vision Profile 7 MKV to Profile 8.1 without re-encoding.
The enhancement layer (FEL detail, if any) is discarded; audio and
subtitles are stream-copied.

  INPUT.mkv    source file; must really be DV Profile 7 dual-layer
  -o OUT.mkv   output file (default: <input>.dv81.mkv next to the input;
               an existing output is refused, never overwritten)
  --dry-run    print the commands that would run, then exit 0
  -h, --help   this text

Prerequisites: ffmpeg + ffprobe, dovi_tool, and mkvmerge (MKVToolNix)
if available; without mkvmerge the remux falls back to ffmpeg.
Exit codes: 0 ok, 2 usage/prerequisite/refused input, 1 conversion or
verification failure.
EOF
}

die()  { printf 'dv81-convert: %s\n' "$1" >&2; exit "${2:-1}"; }
warn() { printf 'dv81-convert: warning: %s\n' "$1" >&2; }
sq()   { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

INPUT=
OUT=
DRY_RUN=0
while [ $# -gt 0 ]; do
  case "$1" in
    -o|--output)
      [ $# -ge 2 ] || { usage >&2; die "option $1 needs an argument" 2; }
      OUT=$2; shift 2 ;;
    --output=*) OUT=${1#--output=}; shift ;;
    -o?*) OUT=${1#-o}; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    --)
      shift
      [ $# -eq 1 ] && [ -z "$INPUT" ] || { usage >&2; die "expected exactly one input file" 2; }
      INPUT=$1; shift ;;
    -*) usage >&2; die "unknown option: $1" 2 ;;
    *)
      [ -z "$INPUT" ] || { usage >&2; die "multiple input files given" 2; }
      INPUT=$1; shift ;;
  esac
done
[ -n "$INPUT" ] || { usage >&2; die "no input file given" 2; }
[ -f "$INPUT" ] || die "input not found: $INPUT" 2

# --- prerequisites -------------------------------------------------------
# ffmpeg/ffprobe/dovi_tool are always required. mkvmerge is preferred for
# the remux (it carries chapters, tags and attachments from the source
# untouched); without it the script falls back to ffmpeg, which stream-
# copies via -c:v copy -c:a copy -c:s copy but does not carry attachments.
MISSING=
for tool in ffmpeg ffprobe dovi_tool; do
  command -v "$tool" >/dev/null 2>&1 || MISSING="$MISSING $tool"
done
if command -v mkvmerge >/dev/null 2>&1; then
  REMUXER=mkvmerge
else
  REMUXER=ffmpeg
fi
if [ -n "$MISSING" ]; then
  if [ "$DRY_RUN" = 1 ]; then
    warn "missing prerequisite(s):$MISSING (dry-run continues, commands are only printed)"
    warn "install FFmpeg (ffmpeg/ffprobe), dovi_tool (quietvoid/dovi_tool releases), optionally MKVToolNix (mkvmerge)"
  else
    printf 'dv81-convert: missing prerequisite(s):%s\n' "$MISSING" >&2
    printf 'dv81-convert: install FFmpeg (ffmpeg/ffprobe), dovi_tool (quietvoid/dovi_tool releases), optionally MKVToolNix (mkvmerge)\n' >&2
    exit 2
  fi
fi
if [ "$REMUXER" = ffmpeg ] && command -v ffmpeg >/dev/null 2>&1; then
  warn "mkvmerge not found: remuxing with the ffmpeg fallback (attachments are not carried; prefer mkvmerge)"
fi

# --- ffprobe helpers -----------------------------------------------------
# First value of key=value in probe text, empty if absent.
field() {
  printf '%s\n' "$1" | sed -n "s/^$2=//p" | head -n 1
}

probe_video() {  # single video stream incl. DOVI configuration record
  ffprobe -hide_banner -v error -select_streams v:0 -show_streams \
    -of default=noprint_wrappers=1 "$1" 2>/dev/null
}

# Ordered "codec_name:channels:bit_rate" per audio stream, one per line.
probe_audio_sig() {
  ffprobe -hide_banner -v error -select_streams a \
    -show_entries stream=codec_name,channels,bit_rate \
    -of default=noprint_wrappers=1 "$1" 2>/dev/null | awk '
    /^codec_name=/ { if (rec != "") print rec; rec = $0; next }
    /^channels=/   { rec = rec ":" substr($0, 10); next }
    /^bit_rate=/   { rec = rec ":" substr($0, 10); next }
    END { if (rec != "") print rec }'
}

probe_duration() {
  ffprobe -hide_banner -v error -show_entries format=duration \
    -of default=noprint_wrappers=1:nokey=1 "$1" 2>/dev/null | head -n 1
}

probe_stream_count() {  # $1 file, $2 selector (a|s)
  ffprobe -hide_banner -v error -select_streams "$2" \
    -show_entries stream=codec_name \
    -of default=noprint_wrappers=1:nokey=1 "$1" 2>/dev/null |
    grep -c . || true
}

# --- input gate: really Profile 7 dual-layer? ----------------------------
IN_VIDEO=
IN_FPS=
IN_AUDIO_SIG=
IN_DURATION=
if command -v ffprobe >/dev/null 2>&1; then
  IN_VIDEO=$(probe_video "$INPUT")
  [ -n "$IN_VIDEO" ] || die "ffprobe found no video stream in $INPUT (unreadable media?)" 2
  IN_CODEC=$(field "$IN_VIDEO" codec_name)
  IN_PROFILE=$(field "$IN_VIDEO" dv_profile)
  IN_CC=$(field "$IN_VIDEO" dv_bl_signal_compatibility_id)
  IN_RPU=$(field "$IN_VIDEO" rpu_present_flag)
  IN_EL=$(field "$IN_VIDEO" el_present_flag)
  IN_BL=$(field "$IN_VIDEO" bl_present_flag)

  [ "$IN_CODEC" = hevc ] || die "refusing: video is not HEVC (codec_name=$IN_CODEC); Profile 7 conversion does not apply" 2
  case "$IN_PROFILE" in
    7) ;;
    8) die "refusing: already Dolby Vision Profile 8.x (compatibility id ${IN_CC:-?}); nothing to convert" 2 ;;
    5) die "refusing: Dolby Vision Profile 5 has no HDR10-compatible base layer; mode-2 conversion is not applicable to it" 2 ;;
    "") die "refusing: no DOVI configuration record (dv_profile absent) -- SDR/HDR10 without Dolby Vision metadata, or a container ffprobe cannot read DV from; nothing to convert" 2 ;;
    *) die "refusing: unsupported Dolby Vision profile $IN_PROFILE; only Profile 7 dual-layer is converted" 2 ;;
  esac
  if [ "$IN_EL" != 1 ] || [ "$IN_RPU" != 1 ] || [ "$IN_BL" != 1 ] || [ "$IN_CC" != 6 ]; then
    die "refusing: profile 7 announcement is incomplete or unexpected (el_present_flag=${IN_EL:-?} rpu_present_flag=${IN_RPU:-?} bl_present_flag=${IN_BL:-?} dv_bl_signal_compatibility_id=${IN_CC:-?}); expected 1/1/1/6" 2
  fi

  IN_FPS=$(field "$IN_VIDEO" r_frame_rate)
  case "$IN_FPS" in
    ""|0/0|*/0) IN_FPS=$(field "$IN_VIDEO" avg_frame_rate) ;;
  esac
  case "$IN_FPS" in
    ""|0/0|*/0) IN_FPS= ;;
  esac
  IN_AUDIO_SIG=$(probe_audio_sig "$INPUT")
  IN_DURATION=$(probe_duration "$INPUT")
  printf 'dv81-convert: input OK: HEVC, Dolby Vision profile 7 dual-layer (EL/RPU/BL present, compatibility 6)\n'
else
  warn "ffprobe missing: input Profile 7 gate skipped (dry-run only)"
fi

# --- output path: never the input, never an existing file ----------------
if [ -z "$OUT" ]; then
  OUT="${INPUT%.*}.dv81.mkv"
fi
[ "$OUT" != "$INPUT" ] || die "refusing: output would overwrite the input ($INPUT); choose a different -o path" 2
if [ -e "$OUT" ]; then
  die "refusing: output already exists: $OUT (remove it yourself or pick another -o path; this script never deletes files)" 2
fi
OUT_DIR=$(dirname "$OUT")
[ -d "$OUT_DIR" ] || die "output directory does not exist: $OUT_DIR" 2
[ -w "$OUT_DIR" ] || die "output directory is not writable: $OUT_DIR" 2

# --- work directory (intermediates only; the input is never touched) -----
WORK=
cleanup() {
  case "${WORK:-}" in
    */dv81-convert.*) rm -rf -- "$WORK" ;;
  esac
}
trap cleanup EXIT INT TERM
WORK=$(mktemp -d "${TMPDIR:-/tmp}/dv81-convert.XXXXXX") || die "cannot create a temporary work directory"
RAW_HEVC="$WORK/raw.hevc"
P81_HEVC="$WORK/video81.hevc"

# --- command lines (shared by --dry-run printing and execution) ----------
FFPROBE_AVAIL=0
command -v ffprobe >/dev/null 2>&1 && FFPROBE_AVAIL=1
N_AUDIO=0
N_SUBS=0
if [ "$FFPROBE_AVAIL" = 1 ]; then
  N_AUDIO=$(probe_stream_count "$INPUT" a)
  N_SUBS=$(probe_stream_count "$INPUT" s)
  case "$N_AUDIO" in *[!0-9]*|"") N_AUDIO=0 ;; esac
  case "$N_SUBS" in *[!0-9]*|"") N_SUBS=0 ;; esac
fi

# ffmpeg remux maps depend on what the source actually carries (mapping a
# stream type with zero streams is an ffmpeg error); codec options are
# unconditional stream copies and are harmless when a type is absent.
FF_MAPS="-map 0:v:0"
[ "$N_AUDIO" -gt 0 ] && FF_MAPS="$FF_MAPS -map 1:a"
[ "$N_SUBS" -gt 0 ] && FF_MAPS="$FF_MAPS -map 1:s"
FF_FPS_OPT=
[ -n "$IN_FPS" ] && FF_FPS_OPT="-framerate $IN_FPS"

if [ "$DRY_RUN" = 1 ]; then
  printf 'dv81-convert: dry-run: no conversion will be executed\n'
  printf '  1. ffmpeg -hide_banner -loglevel error -y -i %s -map 0:v:0 -c:v copy -bsf:v hevc_mp4toannexb -f hevc %s\n' "$(sq "$INPUT")" "$(sq "$RAW_HEVC")"
  printf '  2. dovi_tool -m 2 convert --discard %s -o %s\n' "$(sq "$RAW_HEVC")" "$(sq "$P81_HEVC")"
  if [ "$REMUXER" = mkvmerge ]; then
    if [ -n "$IN_FPS" ]; then
      printf '  3. mkvmerge -o %s --default-duration 0:%sp --compression 0:none %s --no-video %s\n' "$(sq "$OUT")" "$IN_FPS" "$(sq "$P81_HEVC")" "$(sq "$INPUT")"
    else
      printf '  3. mkvmerge -o %s %s --no-video %s\n' "$(sq "$OUT")" "$(sq "$P81_HEVC")" "$(sq "$INPUT")"
    fi
  else
    # shellcheck disable=SC2086 (word splitting of the option strings is intended)
    printf '  3. ffmpeg -hide_banner -loglevel error -y %s -i %s -i %s %s -map_chapters 1 -c:v copy -c:a copy -c:s copy %s\n' "$FF_FPS_OPT" "$(sq "$P81_HEVC")" "$(sq "$INPUT")" "$FF_MAPS" "$(sq "$OUT")"
  fi
  printf '  4. verify with ffprobe: HEVC, dv_profile=8, dv_bl_signal_compatibility_id=1, el_present_flag=0, rpu_present_flag=1, bl_present_flag=1; audio codec/channels/bit_rate unchanged; duration within 1 s\n'
  exit 0
fi

# --- stage 1+2: extract video, convert RPU to 8.1, discard EL ------------
printf 'dv81-convert: stage 1/3: copying HEVC video track...\n'
ffmpeg -hide_banner -loglevel error -y -i "$INPUT" -map 0:v:0 -c:v copy \
  -bsf:v hevc_mp4toannexb -f hevc "$RAW_HEVC" ||
  die "ffmpeg video copy failed (stage 1); input untouched, no output written"
printf 'dv81-convert: stage 2/3: converting RPU to Profile 8.1 (dovi_tool mode 2, EL discarded)...\n'
dovi_tool -m 2 convert --discard "$RAW_HEVC" -o "$P81_HEVC" ||
  die "dovi_tool conversion failed (stage 2); input untouched, no output written"
[ -s "$P81_HEVC" ] || die "dovi_tool produced no video stream (stage 2); input untouched, no output written"

# --- stage 3: remux with audio/subtitles stream-copied -------------------
printf 'dv81-convert: stage 3/3: remuxing (audio/subtitles copied, no re-encode)...\n'
if [ "$REMUXER" = mkvmerge ]; then
  if [ -n "$IN_FPS" ]; then
    mkvmerge -o "$OUT" --default-duration "0:${IN_FPS}p" --compression 0:none "$P81_HEVC" --no-video "$INPUT" ||
      die "mkvmerge remux failed (stage 3); input untouched"
  else
    warn "no frame rate probed: letting mkvmerge guess the raw HEVC timing"
    mkvmerge -o "$OUT" "$P81_HEVC" --no-video "$INPUT" ||
      die "mkvmerge remux failed (stage 3); input untouched"
  fi
else
  # word splitting of $FF_FPS_OPT/$FF_MAPS is intended (option strings above)
  # shellcheck disable=SC2086
  ffmpeg -hide_banner -loglevel error -y $FF_FPS_OPT -i "$P81_HEVC" -i "$INPUT" $FF_MAPS \
    -map_chapters 1 -c:v copy -c:a copy -c:s copy "$OUT" ||
    die "ffmpeg remux failed (stage 3); input untouched"
fi
[ -s "$OUT" ] || die "remux produced no output file (stage 3)"

# --- verification: ffprobe on the finished file --------------------------
printf 'dv81-convert: verifying output...\n'
FAIL=0
OUT_VIDEO=$(probe_video "$OUT")
if [ -z "$OUT_VIDEO" ]; then
  printf 'dv81-convert: FAIL: ffprobe found no video stream in the output\n' >&2
  FAIL=1
else
  OUT_CODEC=$(field "$OUT_VIDEO" codec_name)
  OUT_PROFILE=$(field "$OUT_VIDEO" dv_profile)
  OUT_CC=$(field "$OUT_VIDEO" dv_bl_signal_compatibility_id)
  OUT_RPU=$(field "$OUT_VIDEO" rpu_present_flag)
  OUT_EL=$(field "$OUT_VIDEO" el_present_flag)
  OUT_BL=$(field "$OUT_VIDEO" bl_present_flag)
  if [ "$OUT_CODEC" = hevc ] && [ "$OUT_PROFILE" = 8 ] && [ "$OUT_CC" = 1 ] && \
     [ "$OUT_EL" = 0 ] && [ "$OUT_RPU" = 1 ] && [ "$OUT_BL" = 1 ]; then
    printf 'dv81-convert: verify OK: HEVC, Dolby Vision profile 8.1 (compatibility 1, no EL, RPU/BL present)\n'
  else
    printf 'dv81-convert: FAIL: output is not verifiable Profile 8.1 (codec_name=%s dv_profile=%s compatibility=%s el=%s rpu=%s bl=%s); expected hevc/8/1/0/1/1\n' \
      "${OUT_CODEC:-?}" "${OUT_PROFILE:-absent}" "${OUT_CC:-?}" "${OUT_EL:-?}" "${OUT_RPU:-?}" "${OUT_BL:-?}" >&2
    FAIL=1
  fi
fi

OUT_AUDIO_SIG=$(probe_audio_sig "$OUT")
if [ "$IN_AUDIO_SIG" = "$OUT_AUDIO_SIG" ]; then
  if [ -z "$IN_AUDIO_SIG" ]; then
    printf 'dv81-convert: verify OK: no audio streams in input or output\n'
  else
    printf 'dv81-convert: verify OK: audio streams unchanged (codec:channels:bit_rate): %s\n' "$(printf '%s' "$IN_AUDIO_SIG" | tr '\n' ' ')"
  fi
else
  printf 'dv81-convert: FAIL: audio signature changed\n  in : %s\n  out: %s\n' \
    "$(printf '%s' "$IN_AUDIO_SIG" | tr '\n' ' ')" "$(printf '%s' "$OUT_AUDIO_SIG" | tr '\n' ' ')" >&2
  FAIL=1
fi
case "$IN_AUDIO_SIG" in
  *dts*)
    case "$OUT_AUDIO_SIG" in
      *dts*) ;;
      *) printf 'dv81-convert: FAIL: input carried DTS audio, output does not\n' >&2; FAIL=1 ;;
    esac ;;
esac

OUT_DURATION=$(probe_duration "$OUT")
if [ -z "$IN_DURATION" ] || [ -z "$OUT_DURATION" ] || [ "$IN_DURATION" = N/A ] || [ "$OUT_DURATION" = N/A ]; then
  printf 'dv81-convert: FAIL: duration unavailable (in=%s out=%s)\n' "${IN_DURATION:-absent}" "${OUT_DURATION:-absent}" >&2
  FAIL=1
elif awk -v a="$IN_DURATION" -v b="$OUT_DURATION" 'BEGIN { d = a - b; if (d < 0) d = -d; exit !(d <= 1.0) }'; then
  printf 'dv81-convert: verify OK: duration unchanged (%ss -> %ss, within 1 s)\n' "$IN_DURATION" "$OUT_DURATION"
else
  printf 'dv81-convert: FAIL: duration changed by more than 1 s (%ss -> %ss)\n' "$IN_DURATION" "$OUT_DURATION" >&2
  FAIL=1
fi

if [ "$FAIL" != 0 ]; then
  die "verification failed: $OUT was written but is NOT verified -- do not use it as the converted file (inspect it, then delete it yourself if unwanted); the input is untouched"
fi
printf 'dv81-convert: done: %s\n' "$OUT"
printf 'dv81-convert: note: the enhancement layer was discarded (FEL detail, if any, is lost); keep the Profile 7 original if that matters to you\n'
exit 0
