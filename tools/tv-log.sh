#!/bin/sh
# tv-log.sh -- print the on-device event log from the computer, read-only.
#
# The script runs ON THE TELEVISION (as root) and is fed to it over ssh, so
# there is nothing to install and nothing is written to the set:
#
#   ssh root@<tv> 'sh -s' < tools/tv-log.sh
#   ssh root@<tv> 'sh -s -- -n 50' < tools/tv-log.sh
#   ssh root@<tv> 'sh -s -- -p com.sostk.nativejelly' < tools/tv-log.sh
#   ssh root@<tv> 'sh -s -- -f' < tools/tv-log.sh          # follow, Ctrl-C stops
#
# It can also be run directly on the set:  sh tools/tv-log.sh [-n N] [-a] [-f]
#
# WHICH LOG. The runtime root is per install (rust-modules/base/src/paths.rs,
# resolve_runtime_dir): a flavoured install keeps its log under /tmp/<app id>/,
# and the shipped install keeps /tmp itself. Hence:
#
#   com.sostk.nativejelly          /tmp/nativejelly-events.log
#   com.sostk.nativejelly.debug    /tmp/com.sostk.nativejelly.debug/nativejelly-events.log
#   com.sostk.nativejelly.nightly  /tmp/com.sostk.nativejelly.nightly/nativejelly-events.log
#
# The default is the debug install (the tracked Makefile default, FLAVOR=debug),
# so on the development set the default path is the debug one above. Ask for
# another install with -p <app id>; note the stable id is the exception in the
# table, not a third /tmp/<app id> directory.
#
# OPTIONS
#   -n N     last N lines (default 200). With the filter (the default) this is
#            the last N *useful* lines: the whole log is filtered first and
#            only then tailed, so a screenful of heartbeats cannot push the
#            uri: attempt out of the window. With -a and an explicit -n it is
#            the last N lines of the whole log.
#   -a       everything, without the filter: the whole log, or with an
#            explicit -n the last N lines of it. In follow mode -a still
#            starts from the last N lines (default 200), then follows.
#   -f       follow (tail -F): print the initial window, then new lines as
#            they are appended. -f with the default filter follows the
#            filtered stream.
#   -p ID    app id to read (default com.sostk.nativejelly.debug).
#   -h       this help.
#
# FILTER. The default keeps the lines that diagnose a play attempt:
#   uri#...        every numbered uri: template (T2-T15, plus debug D16/D17)
#   uri: declined  T1, the gate line -- it carries no attempt number, so a
#                  bare `uri#` pattern would silently drop exactly the lines
#                  that say "no attempt ever started"
#   player: TV-player ...
#   audio: ...
#   devcaps: ...
#   markers: ...
# Everything else (heartbeats, loop=, vplane:, ...) is dropped by default;
# -a turns the filter off.
#
# SECRETS. Every line in this file was scrubbed by the app before it was
# written (base/src/eventlog/scrub.rs: credentials, hosts, bare addresses and
# viewing identity are rewritten at logging time), and the uri: vocabulary has
# no field that can carry a URL -- its fields are integers, booleans and
# closed-table tokens. This script adds no pattern of its own that selects
# URLs or credential-shaped text; it only ever selects the prefixes above
# (or, with -a, prints the already-scrubbed file whole).
#
# READ-ONLY. No command below writes to the television: no scratch file, no
# trigger, no truncate. A missing log is reported with the exact path sought,
# which app id it belonged to, and the /tmp/com.sostk.* runtime roots that DO
# exist -- so "wrong app id" and "that install has not run since the last
# reboot (/tmp is swept, and the log is truncated at every launch)" are
# distinguishable from the output alone.
#
# See docs/debugging-on-device.md for the uri: vocabulary and how to turn one
# attempt into a pasteable "pill" for an issue.
set -u

N=200
N_SET=0
ALL=0
FOLLOW=0
APPID=com.sostk.nativejelly.debug
STABLE_APPID=com.sostk.nativejelly

usage() {
    cat >&2 <<'EOF'
usage: sh tv-log.sh [-n N] [-a] [-f] [-p APPID]
  (on the computer)  ssh root@<tv> 'sh -s -- [-n N] [-a] [-f] [-p APPID]' < tools/tv-log.sh

  -n N     last N lines (default 200; with the default filter, the last N useful lines)
  -a       everything, without the filter (whole log, unless -n is given explicitly)
  -f       follow with tail -F (initial window first, then new lines)
  -p ID    app id (default com.sostk.nativejelly.debug; com.sostk.nativejelly reads /tmp/nativejelly-events.log)
  -h       this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        -n)
            [ $# -ge 2 ] || { echo "tv-log: -n needs a number" >&2; usage; exit 2; }
            N=$2; N_SET=1; shift
            ;;
        -n*)
            N=${1#-n}; N_SET=1
            ;;
        -a) ALL=1 ;;
        -f) FOLLOW=1 ;;
        -p)
            [ $# -ge 2 ] || { echo "tv-log: -p needs an app id" >&2; usage; exit 2; }
            APPID=$2; shift
            ;;
        -p*)
            APPID=${1#-p}
            ;;
        -h|--help)
            usage; exit 0
            ;;
        --)
            shift
            [ $# -eq 0 ] || { echo "tv-log: unexpected argument: $1" >&2; usage; exit 2; }
            break
            ;;
        *)
            echo "tv-log: unknown argument: $1" >&2; usage; exit 2
            ;;
    esac
    shift
done

case "$N" in
    ''|*[!0-9]*)
        echo "tv-log: -n needs a non-negative integer, got '$N'" >&2; usage; exit 2
        ;;
esac

# An app id becomes one path component below; refuse anything that could
# escape /tmp (a slash, whitespace, a leading dot or dash) rather than
# silently reading some other file on the set.
case "$APPID" in
    ''|.*|-*|*[!A-Za-z0-9._-]*)
        echo "tv-log: -p needs a plain app id (letters, digits, '.', '_', '-'), got '$APPID'" >&2
        usage; exit 2
        ;;
esac

# The one path rule (paths::resolve_runtime_dir): stable keeps /tmp itself,
# every flavoured id gets /tmp/<app id>. Applying the flavoured rule to the
# stable id would invent /tmp/com.sostk.nativejelly/, which no install fills.
if [ "$APPID" = "$STABLE_APPID" ]; then
    RUNDIR=/tmp
else
    RUNDIR=/tmp/$APPID
fi
LOG=$RUNDIR/nativejelly-events.log

if [ ! -f "$LOG" ]; then
    echo "tv-log: no event log at $LOG (app id '$APPID')" >&2
    if [ -d "$RUNDIR" ]; then
        echo "tv-log:   the runtime root $RUNDIR exists, but it holds no nativejelly-events.log:" >&2
        echo "tv-log:   that install created its root without reaching the first log open" >&2
        echo "tv-log:   (killed very early, or never got through main.c's boot shim)." >&2
    else
        echo "tv-log:   the runtime root $RUNDIR does not exist: this install has not run" >&2
        echo "tv-log:   since /tmp was last swept (reboot clears it, and this log is" >&2
        echo "tv-log:   truncated at every launch) -- or the app id is the wrong flavour." >&2
    fi
    echo "tv-log: runtime roots matching /tmp/com.sostk.* on this set:" >&2
    found=0
    for d in /tmp/com.sostk.*; do
        [ -e "$d" ] || continue
        found=1
        if [ -f "$d/nativejelly-events.log" ]; then
            printf 'tv-log:   %s\n' "$d/nativejelly-events.log" >&2
        else
            printf 'tv-log:   %s (directory, no nativejelly-events.log inside)\n' "$d" >&2
        fi
    done
    if [ "$found" -eq 0 ]; then
        echo "tv-log:   (none: no flavoured install has created a runtime root since boot;" >&2
        echo "tv-log:    launch debug or nightly once, then re-run. The stable install has" >&2
        echo "tv-log:    no /tmp/com.sostk.* directory at all -- its log is the" >&2
        echo "tv-log:    /tmp/nativejelly-events.log already sought above.)" >&2
    fi
    case "$APPID" in
        "$STABLE_APPID")
            echo "tv-log: for the debug install instead, re-run with the default (no -p) or" >&2
            echo "tv-log: -p com.sostk.nativejelly.debug; for nightly, -p com.sostk.nativejelly.nightly." >&2
            ;;
        *)
            echo "tv-log: if you meant the shipped app, re-run with -p com.sostk.nativejelly" >&2
            echo "tv-log: (its log is /tmp/nativejelly-events.log, the stable exception above)." >&2
            ;;
    esac
    exit 1
fi

FILTER='uri#|uri:|player: TV-player|audio:|devcaps:|markers:'

# Provenance goes to stderr so stdout stays a clean, pasteable log (a pill).
echo "tv-log: $LOG (app id $APPID)" >&2

if [ "$FOLLOW" -eq 1 ]; then
    if [ "$ALL" -eq 1 ]; then
        tail -F -n "$N" "$LOG"
    else
        # Filter in the shell, not through grep: a grep in a pipe buffers a
        # whole block before writing, which on a follow is the difference
        # between "watch it happen" and "nothing until you Ctrl-C". The
        # read loop sees one line at a time (a heartbeat, or the tens of
        # lines a playback join writes for a few seconds -- both trivial).
        tail -F -n "$N" "$LOG" | while IFS= read -r line; do
            case "$line" in
                *uri#*|*uri:*|*"player: TV-player"*|*audio:*|*devcaps:*|*markers:*)
                    printf '%s\n' "$line"
                    ;;
            esac
        done
    fi
elif [ "$ALL" -eq 1 ]; then
    if [ "$N_SET" -eq 1 ]; then
        tail -n "$N" "$LOG"
    else
        cat "$LOG"
    fi
else
    grep -E "$FILTER" "$LOG" | tail -n "$N"
fi
