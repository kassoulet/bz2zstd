#!/usr/bin/env bash
# End-to-end report for bz2zstd: system info, I/O speed, scaling sweep, baselines.
#
# Usage: scripts/e2e_report.sh [-q] [-i input.bz2] [-s SIZE_MB] [-w WORKDIR] [-b path/to/bz2zstd] [-z LEVEL]
#   -i  existing .bz2 to use (best: your real data). Default: generated, see -s.
#   -s  size in MB of generated test data (default 400)
#   -w  work dir for temp/output files (default: a tmp dir). Point it at the disk you care about.
#   -b  binary (default: build with cargo --release, else look in target/ dirs)
#   -z  zstd level for bz2zstd and the zstd baselines (default 1)
#   -q  quick: for huge inputs. Skips single-threaded runs (bzip2 baselines, scan -j1,
#       sweep -j1/-j2/...): runs lbzip2|zstd, bz2zstd with its default -j, and the round trip.
# Report: ./bz2zstd_report_<host>_<date>.txt (also printed to stdout).
set -u

INPUT=""; SIZE_MB=400; WORK=""; BIN=""; ZL=1; QUICK=0
while getopts "qi:s:w:b:z:" o; do
  case $o in i) INPUT=$OPTARG;; s) SIZE_MB=$OPTARG;; w) WORK=$OPTARG;; b) BIN=$OPTARG;; z) ZL=$OPTARG;; q) QUICK=1;; *) exit 2;; esac
done

ROOT=$(cd "$(dirname "$0")/.." && pwd)
REPORT="$PWD/bz2zstd_report_$(hostname -s)_$(date +%Y%m%d-%H%M%S).txt"
exec > >(tee "$REPORT") 2>&1

if [ -z "$BIN" ]; then
  (cd "$ROOT" && cargo build --release -p bz2zstd >&2) || echo "cargo build failed, trying existing binaries"
  TD=$(cd "$ROOT" && cargo metadata --format-version 1 --no-deps 2>/dev/null | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
  for c in "$TD/release/bz2zstd" "$ROOT/target/release/bz2zstd"; do [ -x "$c" ] && BIN=$c && break; done
fi
[ -x "$BIN" ] || { echo "bz2zstd binary not found, use -b"; exit 1; }

WORK=${WORK:-$(mktemp -d)}; mkdir -p "$WORK"
CORES=$(nproc)
section() { printf '\n===== %s =====\n' "$1"; }

section "SYSTEM"
date; uname -a
lscpu | grep -E "Model name|^CPU\(s\)|Thread|Core|Socket|MHz|L2|L3"
grep -E "MemTotal|SwapTotal" /proc/meminfo
GOV=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null)
echo "governor: ${GOV:-unknown}"
[ -n "$GOV" ] && [ "$GOV" != performance ] && echo "WARNING: governor=$GOV, results will be noisy (sudo cpupower frequency-set -g performance)"
cat /sys/class/power_supply/AC*/online /sys/class/power_supply/ADP*/online 2>/dev/null | sed 's/^/on AC power: /'
echo "load: $(cat /proc/loadavg)"
awk '$1 > 1 {print "WARNING: 1-min load " $1 " > 1, other work is running: results will be noisy"}' /proc/loadavg
echo "workdir: $WORK"; df -hT "$WORK" | tail -1
"$BIN" --version

section "INPUT"
if [ -z "$INPUT" ]; then
  INPUT="$WORK/gen.bz2"
  echo "generating ~${SIZE_MB} MB of base64 text -> bzip2 -9"
  head -c "${SIZE_MB}M" /dev/urandom | base64 | bzip2 -9 > "$INPUT"
fi
ls -l "$INPUT"; df -hT "$INPUT" | tail -1
echo "magic: $(head -c4 "$INPUT")"
echo "zstd level: $ZL"
INMB=$(( $(stat -c %s "$INPUT") / 1048576 ))
section "I/O (read input cold-ish, write 1 GiB)"
sync; echo 3 | sudo -n tee /proc/sys/vm/drop_caches >/dev/null 2>&1 && echo "(page cache dropped)" || echo "(cannot drop cache: first read may be cached)"
dd if="$INPUT" of=/dev/null bs=4M 2>&1 | tail -1
dd if=/dev/zero of="$WORK/ddtest" bs=4M count=256 conv=fdatasync 2>&1 | tail -1; rm -f "$WORK/ddtest"

section "SCAN ONLY"
SCANJ="1 $CORES"; [ "$QUICK" = 1 ] && SCANJ=$CORES
for j in $SCANJ; do echo "-j $j:"; "$BIN" -j "$j" --benchmark-scan "$INPUT"; done

# Reference decoder for the round trip: the fastest one installed.
REF=bzip2; command -v lbzip2 >/dev/null && REF=lbzip2
# pbzip2 only decodes in parallel files it compressed itself: skip it when lbzip2 is there.
DECODERS="bzip2 lbzip2"; command -v lbzip2 >/dev/null || DECODERS="bzip2 pbzip2"
if [ "$QUICK" = 1 ]; then
  DECODERS="lbzip2"
  echo; echo "(quick mode: decoder-only and single-threaded baselines skipped)"
  command -v lbzip2 >/dev/null || echo "lbzip2: not installed, no transcode baseline"
else
section "BASELINES (single-run, output discarded)"
for t in bzip2 lbzip2 pbzip2; do
  command -v $t >/dev/null || { echo "$t: not installed"; continue; }
  case " $DECODERS " in *" $t "*) ;; *) echo "$t: skipped (lbzip2 present)"; continue;; esac
  /usr/bin/time -f "$t -dc: %e s wall, %U s user, %M KB maxrss" $t -dc "$INPUT" > /dev/null
done
fi

section "TRANSCODE BASELINES (decoder | zstd -$ZL -T$CORES, output to workdir)"
if command -v zstd >/dev/null; then
  zstd --version
  for t in $DECODERS; do
    command -v $t >/dev/null || continue
    # time reports the children of sh, so %U covers both sides of the pipe
    /usr/bin/time -f "$t -dc | zstd -$ZL: %e s wall, %U s user" \
      sh -c '"$1" -dc "$2" | zstd -q -"$3" -T"$4" > "$5"' _ "$t" "$INPUT" "$ZL" "$CORES" "$WORK/pipe.zst"
    rm -f "$WORK/pipe.zst"
  done
else echo "zstd: not installed"; fi

section "SCALING SWEEP (bz2zstd -v, output to workdir)"
JOBS="$(printf '%s\n' 1 2 4 $((CORES/2)) "$CORES" | awk '$1>=1' | sort -un) def"
[ "$QUICK" = 1 ] && JOBS=def
# The output of the last run (def) is kept for the round-trip check below.
printf '%-6s %8s %8s %8s %10s %8s\n' jobs wall_s user_s sys_s in_MB/s speedup | tee "$WORK/tab"
BASE=""
for j in $JOBS; do
  OUT="$WORK/o_$j.zst"
  # %e wall, %U user, %S sys, %P cpu%
  JARG="-j $j"; [ "$j" = def ] && JARG=""   # def: the binary's default thread count
  # shellcheck disable=SC2086
  /usr/bin/time -o "$WORK/t" -f "%e %U %S %P %M" "$BIN" -v $JARG -z "$ZL" -o "$OUT" "$INPUT" 2> "$WORK/v"
  read -r W U S P RSS < "$WORK/t"
  RATE=$(awk -v m="$INMB" -v w="$W" 'BEGIN{printf "%.1f", m/w}')
  [ "$j" = 1 ] && BASE=$W   # speedup is relative to -j 1, "-" when it wasn't run
  SP=-; [ -n "$BASE" ] && SP=$(awk -v b="$BASE" -v w="$W" 'BEGIN{printf "%.2fx", b/w}')
  printf '%-6s %8s %8s %8s %10s %8s  cpu=%s rss=%sKB\n' "$j" "$W" "$U" "$S" "$RATE" "$SP" "$P" "$RSS" | tee -a "$WORK/tab"
  echo "--- verbose ${JARG:-(default -j)}"; grep -v '^$' "$WORK/v" | tr '\r' '\n' | grep -E "^(Input|bzip2|Mode|Queues|Output|Streams|Blocks|Data|Time|Memory)"
  [ "$j" = def ] || rm -f "$OUT"
done

section "CORRECTNESS (round trip of the default -j output, reference: $REF -dc)"
RT="$WORK/o_def.zst"
if command -v zstd >/dev/null && command -v "$REF" >/dev/null && [ -s "$RT" ]; then
  # Both hashes in parallel: on huge inputs each side takes a long time.
  zstd -dc "$RT" | sha256sum | cut -d' ' -f1 > "$WORK/hA" &
  "$REF" -dc "$INPUT" | sha256sum | cut -d' ' -f1 > "$WORK/hB"
  wait
  A=$(cat "$WORK/hA"); B=$(cat "$WORK/hB")
  [ -n "$A" ] && [ "$A" = "$B" ] && echo "OK sha256 match" || echo "MISMATCH '$A' '$B'"
else echo "skipped (need zstd, $REF and the default run's output)"; fi
rm -f "$RT" "$WORK/hA" "$WORK/hB"

section "DONE"
echo "report: $REPORT"
echo "load at end: $(cat /proc/loadavg)"
