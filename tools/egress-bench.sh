#!/usr/bin/env bash
# Release-build benchmark of the media egress layer: the same load (direct play and one fMP4
# segment, 1 and 8 streams) against the base commit and this tree, alternating rounds.
# Usage: tools/egress-bench.sh [base-ref] [rounds]   env: BENCH_CPUS=0-1 (taskset), BENCH_SECS=5
# Needs ffmpeg/ffprobe on PATH or FFMPEG_PATH/FFPROBE_PATH; CARGO_TARGET_DIR for the two builds.
set -euo pipefail
base=${1:-origin/plan/playback-nodes}
rounds=${2:-5}
root=$(git rev-parse --show-toplevel)
tmp=$(mktemp -d)
trap 'git -C "$root" worktree remove --force "$tmp/base" 2>/dev/null || true; rm -rf "$tmp"' EXIT
git -C "$root" worktree add --detach "$tmp/base" "$base" >/dev/null
cp "$root/crates/engine/tests/egress_bench.rs" "$tmp/base/crates/engine/tests/"

build() { # dir target-subdir -> test binary path
  (cd "$1" && CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$tmp/target}/$2" cargo test --release \
    -p fliks-engine --test egress_bench --no-run --message-format json 2>/dev/null |
    python3 -c 'import sys,json
for l in sys.stdin:
    m=json.loads(l)
    if m.get("target",{}).get("name")=="egress_bench" and m.get("executable"): print(m["executable"])')
}
without=$(build "$tmp/base" without)
with=$(build "$root" with)

run() { # variant binary
  BENCH_VARIANT=$1 ${BENCH_CPUS:+taskset -c "$BENCH_CPUS"} "$2" --ignored --nocapture 2>&1 | grep '^BENCH'
}
: >"$tmp/out"
for i in $(seq "$rounds"); do
  run without "$without" >>"$tmp/out"
  run with "$with" >>"$tmp/out"
done
python3 - "$tmp/out" <<'PY'
import sys, json, statistics as st
rows = [json.loads(l.split(" ", 1)[1]) for l in open(sys.argv[1]) if l.startswith("BENCH {")]
keys = sorted({(r["workload"], r["streams"]) for r in rows})
print("workload streams | MB/s without -> with | req/s without -> with | cpu s/GB without -> with (median, min-max)")
for w, n in keys:
    def col(v, f):
        xs = [r[f] for r in rows if (r["workload"], r["streams"], r["variant"]) == (w, n, v)]
        return st.median(xs), min(xs), max(xs)
    cells = []
    for f in ("mbPerS", "reqPerS", "cpuSPerGb"):
        a, b = col("without", f), col("with", f)
        cells.append(f"{a[0]:g} ({a[1]:g}-{a[2]:g}) -> {b[0]:g} ({b[1]:g}-{b[2]:g}) [{(b[0]/a[0]-1)*100:+.1f}%]")
    print(f"{w} {n} | " + " | ".join(cells))
PY
