#!/usr/bin/env bash
# Power per compute unit for bge embeddings: GPU vs Neural Engine vs CPU.
# Run in Terminal (asks for your password once): scripts/sudo_powermetrics.sh [seconds per unit]
# Writes raw samples to ~/powermetrics-<unit>.txt and prints energy per chunk.
set -euo pipefail
cd "$(dirname "$0")/.."
SECS="${1:-30}"
UNITS=(idle gpu ne cpu)
LOG=$(mktemp)

# bar LABEL ELAPSED TOTAL: one-line bar, redrawn in place.
bar() {
  local pct=$(( $2 * 100 / $3 )); (( pct > 100 )) && pct=100
  local fill=$(( pct * 30 / 100 ))
  printf '\r\033[K%-24s [%s%s] %3d%%' "$1" "$(printf '%*s' $fill '' | tr ' ' '#')" "$(printf '%*s' $((30 - fill)) '')" $pct
}
# spin LABEL PID [PATTERN]: spinner until PID exits or PATTERN shows up in LOG.
spin() {
  local i=0 s='|/-\'
  while kill -0 "$2" 2>/dev/null && ! { [ -n "${3:-}" ] && grep -q "$3" "$LOG"; }; do
    printf '\r\033[K%-24s %s' "$1" "${s:i++%4:1}"; sleep 0.2
  done
}
# timed LABEL PID [PATTERN]: bar over SECS until PID exits or PATTERN shows up in LOG.
timed() {
  local t0=$SECONDS
  while kill -0 "$2" 2>/dev/null && ! { [ -n "${3:-}" ] && grep -q "$3" "$LOG"; }; do
    bar "$1" $(( SECONDS - t0 )) "$SECS"; sleep 0.5
  done
  bar "$1" 1 1; echo
}

cargo test --release --no-run -q >"$LOG" 2>&1 &   # build first, so compiling is not measured
spin "building tests" $!; wait $! || { echo; cat "$LOG"; exit 1; }; printf '\r\033[Kbuilt tests\n'
sudo -v                                            # ask for the password now
while sudo -n true; do sleep 50; done 2>/dev/null &   # keep sudo alive during the runs
KEEP=$!
trap 'kill $KEEP 2>/dev/null; sudo pkill -x powermetrics 2>/dev/null || true; rm -f "$LOG"' EXIT

ROWS=()
for u in "${UNITS[@]}"; do
  out="$HOME/powermetrics-$u.txt"
  : >"$LOG"
  if [ "$u" = idle ]; then
    sleep $(( SECS + 2 )) & pid=$!
  else
    BGE_UNITS=$u BGE_SECS=$SECS cargo test --release -q bge_throughput -- --ignored --nocapture >"$LOG" 2>&1 & pid=$!
    spin "$u: loading model" $pid measuring   # model load and warm-up are not measured
  fi
  sudo powermetrics --samplers cpu_power,gpu_power,ane_power -i 1000 -o "$out" >/dev/null 2>&1 &
  timed "$u: measuring" $pid "chunks/s"
  sudo pkill -x powermetrics || true
  wait $pid || { cat "$LOG"; exit 1; }
  rate=$(sed -n 's/.*: \([0-9]*\) chunks\/s.*/\1/p' "$LOG")
  # Average each power line over its own count (GPU Power prints twice per sample), skip the first (startup).
  ROWS+=("$(awk -v u="$u" -v r="${rate:-0}" '
    /^CPU Power:/      {c++; if (c>1) cs+=$3}
    /^GPU Power:/      {g++; if (g>1) gs+=$3}
    /^ANE Power:/      {a++; if (a>1) as+=$3}
    /^Combined Power/  {t++; if (t>1) ts+=$(NF-1)}
    function max(k) { return k>1 ? k-1 : 1 }
    END {
      W = ts/max(t)/1000
      printf "%-5s %9.2f %9.2f %9.2f %10s %11s", u, cs/max(c)/1000, gs/max(g)/1000, as/max(a)/1000,
        (r>0 ? r : "-"), (r>0 ? sprintf("%.1f", W/r*1000) : "-")
    }' "$out")")
done

echo
printf '%-5s %9s %9s %9s %10s %11s\n' unit cpu_W gpu_W ane_W chunks/s mJ/chunk
printf '%s\n' "${ROWS[@]}"
echo "Combined power includes idle; subtract the idle row for the embedding cost alone."
