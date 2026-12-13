# Converting a Dolby Vision Profile 7 MKV to Profile 8.1

`tools/dv81-convert.sh` turns a Dolby Vision **Profile 7** (dual-layer,
UHD-Blu-ray) MKV into a **Profile 8.1** MKV without re-encoding anything:
the HDR10 base-layer picture is copied bit-for-bit, the RPU is rewritten
to Profile 8.1 form, the enhancement layer is discarded, and every audio
and subtitle stream — DTS:X included — is stream-copied untouched.

```sh
tools/dv81-convert.sh "Movie (2024).mkv" --dry-run   # preview the commands
tools/dv81-convert.sh "Movie (2024).mkv"              # -> "Movie (2024).dv81.mkv"
```

This is an offline file conversion for the owner's library. It is
independent of any client-side on-the-fly conversion (the feed-path
Profile 7 → 8.1 converter is documented in
[`dolby-vision.md`](dolby-vision.md)); the result is a plain MKV that any
Profile 8.1-capable player can read.

## Why convert at all

- The Native Jelly URI engine's gate admits Profile 8 on webOS ≥ 10.3,
  and the TV's playback pipeline engages Dolby Vision from a single-layer
  8.1 stream; a dual-layer Profile 7 file does not take that path.
- Jellyfin 12.4 does not produce an 8.1 file from a Profile 7 source: its
  transcoder either refuses the video or re-encodes it (losing DTS:X
  bitstream passthrough along the way).
- Moonfin on webOS does not convert Profile 7 either.

So the practical route to "Dolby Vision on the TV, DTS:X bit-exact to the
receiver" is to convert the file once, offline, with stream copy only —
which is what this script does. Nothing is re-encoded, so there is no
generation loss and the audio stays bit-exact; verification below proves
the audio signature (codec, channels, bitrate) survived.

## What is lost: the enhancement layer

Profile 7 carries a second video layer on top of the HDR10 base layer:

- **MEL** (minimal enhancement layer): metadata only, no extra picture
  detail. Discarding it loses nothing visible.
- **FEL** (full enhancement layer): real residual picture detail for
  players with a dual-layer pipeline. Converting to 8.1 with
  `dovi_tool -m 2` **discards the FEL** and removes its luma/chroma
  mapping from the RPU.

The base picture and the converted dynamic metadata (per-shot brightness
and trims) remain. On a single-layer pipeline the loss is normally
imperceptible, but it is a real, irreversible loss of source data: **keep
the Profile 7 original** if archival fidelity matters to you. This script
never touches, moves or deletes the input.

## Prerequisites

- `ffmpeg` and `ffprobe` (the same FFmpeg install),
- `dovi_tool` (quietvoid/dovi_tool release binary),
- `mkvmerge` (MKVToolNix) — preferred for the remux because it carries
  chapters, tags and attachments from the source untouched. Without it
  the script falls back to an ffmpeg remux (`-c:v copy -c:a copy
  -c:s copy`), which keeps chapters but does not carry attachments.

## Step by step

### 1. Look at the input first

```sh
ffprobe -hide_banner -show_streams "Movie (2024).mkv" \
  | grep -E 'codec_name|dv_profile|dv_bl_signal_compatibility_id|el_present_flag|rpu_present_flag|bl_present_flag'
```

A convertible file reports `codec_name=hevc`, `dv_profile=7`,
`dv_bl_signal_compatibility_id=6` and all three present flags `1` (the
DOVI configuration record in `side_data_list`). The script requires
exactly that and refuses everything else with a reason:

- **Profile 8.x** — already fine, nothing to convert.
- **Profile 5** — no HDR10-compatible base layer; a mode-2 conversion does
  not apply. Refused.
- **No DOVI configuration record** — SDR/HDR10 without Dolby Vision
  metadata. Refused.

### 2. Dry run

```sh
tools/dv81-convert.sh "Movie (2024).mkv" --dry-run
```

Prints the three commands that would run and exits 0 without writing
anything.

### 3. Convert

```sh
tools/dv81-convert.sh "Movie (2024).mkv"                 # -> Movie (2024).dv81.mkv
tools/dv81-convert.sh "Movie (2024).mkv" -o "Movie (2024) 2160p DV8.1.mkv"
```

An existing output file is refused (pick another `-o` name or remove the
old file yourself); the input is never overwritten. Internally:

```sh
# 1. copy the HEVC video track out as Annex B
ffmpeg -hide_banner -loglevel error -y -i "Movie (2024).mkv" -map 0:v:0 \
  -c:v copy -bsf:v hevc_mp4toannexb -f hevc raw.hevc
# 2. rewrite the RPU as Profile 8.1 and discard the enhancement layer
dovi_tool -m 2 convert --discard raw.hevc -o video81.hevc
# 3. remux: converted video + every original audio/subtitle stream, copied
mkvmerge -o "Movie (2024).dv81.mkv" \
  --default-duration 0:24000/1001p --compression 0:none video81.hevc \
  --no-video "Movie (2024).mkv"
```

(Upstream documents stages 1–2 as one pipe,
`ffmpeg ... -f hevc - | dovi_tool -m 2 convert --discard -`; the script
runs them as two file-to-file steps because a POSIX shell pipeline only
reports the last command's exit status, which would mask an ffmpeg
failure. The frame rate in `--default-duration` is probed from the
source, not assumed.)

### 4. Verify

The script verifies the finished file itself and exits non-zero if any
check fails. To check by hand:

```sh
ffprobe -hide_banner -show_streams "Movie (2024).dv81.mkv" \
  | grep -E 'codec_name|dv_profile|dv_bl_signal_compatibility_id|el_present_flag'
# expect: hevc, dv_profile=8, dv_bl_signal_compatibility_id=1 (that pair
# is "8.1"), el_present_flag=0
ffprobe -hide_banner -select_streams a -show_entries stream=codec_name,channels,bit_rate \
  -of default=noprint_wrappers=1 "Movie (2024).dv81.mkv"
# expect the same dts tracks, channels and bitrates as the input
ffprobe -hide_banner -show_entries format=duration \
  -of default=noprint_wrappers=1:nokey=1 "Movie (2024).dv81.mkv"
# expect the same duration as the input, within a second
```

In an MP4 container the Profile 8.1 configuration would live in a `dvvC`
box (profiles ≤ 7 use `dvcC`); in MKV the equivalent is the DOVI
configuration record ffprobe prints above, and that is what the script
checks. For a stronger audio proof than codec/channels/bitrate, hash one
audio track of each file — identical hashes mean bit-exact:

```sh
ffmpeg -v error -i "Movie (2024).mkv" -map 0:a:0 -c copy -f streamhash -hash md5 -
ffmpeg -v error -i "Movie (2024).dv81.mkv" -map 0:a:0 -c copy -f streamhash -hash md5 -
```

Note what verification cannot prove: that the television actually engages
Dolby Vision on the converted file. That still needs eyes on the set (the
TV's Dolby Vision picture mode / `dynamicRange` reading described in
[`dolby-vision.md`](dolby-vision.md) §6a).

## Putting the converted file in Jellyfin

**Option A — replace in place (same item).** Move the Profile 7 original
out of the library folder to your backup location, rename the converted
file to the *exact* original filename in the *exact* original folder,
then run a library scan. Jellyfin sees the same path again, so the item
keeps its identity, history and metadata; only the streams behind it
changed. Playback resumes keep working.

**Option B — alternate version.** Leave the original where it is, add the
converted file next to it as an alternate version of the same movie
(Jellyfin groups same-folder files that differ only by the version
suffix), and pick the 8.1 version at playback time. The two versions —
FEL original and 8.1 conversion — coexist, at the cost of the extra disk
space.

## Risks and costs

- **Space.** During conversion you need the input, the output (slightly
  smaller: no EL), plus a temporary raw HEVC file about the size of the
  video track. Budget roughly twice the file size free, and double again
  if you keep the original next to the conversion (Option B).
- **Time.** Everything is stream copy and RPU rewriting, so this is I/O
  bound — minutes for a feature film on a local disk, not seconds.
- **Backup.** The conversion is one-way (FEL discarded). Keep the Profile
  7 original somewhere outside the library until you have watched the
  converted file on the TV and confirmed Dolby Vision engages and DTS:X
  reaches the receiver.
- **Fail-closed, on purpose.** If ffprobe cannot read a DOVI
  configuration record from the input, or the output does not verify as
  8.1 with unchanged audio and duration, the script refuses/fails and
  exits non-zero. A failed verification leaves the output file on disk
  for inspection (labelled by the error message as *not verified*) and
  leaves the input untouched.
