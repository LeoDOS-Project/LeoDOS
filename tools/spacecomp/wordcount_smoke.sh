#!/usr/bin/env bash
set -euo pipefail

MAX_ORB="${MAX_ORB:-3}"
MAX_SAT="${MAX_SAT:-3}"
STARTUP_WAIT="${STARTUP_WAIT:-15}"
TIMEOUT="${TIMEOUT:-60}"
RTO_MS="${RTO_MS:-1000}"
COORD_ORB="${COORD_ORB:-0}"
COORD_SAT="${COORD_SAT:-0}"
GW_ORB="${GW_ORB:-$COORD_ORB}"
GW_SAT="${GW_SAT:-$COORD_SAT}"
DEMO_MET_S="${DEMO_MET_S:-1000}"

ROOT="${ROOT:-/cFS}"
EXE_DIR="${EXE_DIR:-$ROOT/build/exe/cpu1}"
RUN_DIR="${RUN_DIR:-/tmp/leodos-wordcount}"
ROUTER_CONFIG_DIR="/tmp/leodos"

if [[ ! -x "$EXE_DIR/core-cpu1" ]]; then
    echo "missing cFS executable: $EXE_DIR/core-cpu1" >&2
    echo "run make install first, or use make spacecomp-wordcount-smoke" >&2
    exit 1
fi

rm -rf "$RUN_DIR"
mkdir -p "$RUN_DIR" "$ROUTER_CONFIG_DIR"

python3 - "$MAX_ORB" "$MAX_SAT" "$DEMO_MET_S" "$ROUTER_CONFIG_DIR/router_ground.bin" <<'PY'
import math
import struct
import sys

num_orbits = int(sys.argv[1])
sats_per_orbit = int(sys.argv[2])
time_s = float(sys.argv[3])
reference_time_s = int(sys.argv[3])
output = sys.argv[4]

earth_radius_m = 6_371_000.0
altitude_m = 550_000.0
inclination_rad = math.radians(87.0)
mu = 3.986e14

r = earth_radius_m + altitude_m
period_s = 2.0 * math.pi * math.sqrt((r * r * r) / mu)
elapsed_time_s = time_s - reference_time_s
true_anomaly = 2.0 * math.pi * elapsed_time_s / period_s
earth_angle = 2.0 * math.pi * elapsed_time_s / 86_164.1

x_eci = r * math.cos(true_anomaly)
y_eci = r * math.cos(inclination_rad) * math.sin(true_anomaly)
z_eci = r * math.sin(inclination_rad) * math.sin(true_anomaly)

x = math.cos(earth_angle) * x_eci + math.sin(earth_angle) * y_eci
y = -math.sin(earth_angle) * x_eci + math.cos(earth_angle) * y_eci
z = z_eci

station_lat = math.degrees(math.asin(z / r))
station_lon = math.degrees(math.atan2(y, x))

blob = struct.pack(
    "<BB2xffffIB3x",
    num_orbits,
    sats_per_orbit,
    550_000.0,
    87.0,
    1.0,
    0.0,
    reference_time_s,
    1,
)

# One real demo ground station, station 0, placed under sat(0,0)'s
# expected cFE MET nadir so ground return routing is reachable.
entries = [(0, station_lat, station_lon)]
entries.extend((0, 0.0, 0.0) for _ in range(3))
for station_id, lat, lon in entries:
    blob += struct.pack("<B3xff", station_id, lat, lon)

with open(output, "wb") as f:
    f.write(blob)
PY

pids=()

dump_logs() {
    echo "=== satellite logs ===" >&2
    for log in "$RUN_DIR"/sat_*/console.log; do
        [[ -f "$log" ]] || continue
        echo "--- $log ---" >&2
        tail -n 120 "$log" >&2 || true
    done
}

cleanup() {
    local status=$?
    if ((${#pids[@]})); then
        kill "${pids[@]}" 2>/dev/null || true
        wait "${pids[@]}" 2>/dev/null || true
    fi
    if ((status != 0)); then
        dump_logs
    fi
    exit "$status"
}
trap cleanup EXIT INT TERM

base="$(cd "$EXE_DIR" && pwd)"
for ((orb = 0; orb < MAX_ORB; orb++)); do
    for ((sat = 0; sat < MAX_SAT; sat++)); do
        scid=$((orb * MAX_SAT + sat))
        inst="$RUN_DIR/sat_$scid"
        mkdir -p "$inst"
        cp -a "$base"/. "$inst"/
        cat >"$inst/cf/cfe_es_startup.scr" <<'EOF'
CFE_APP, router,       ROUTER_AppMain, ROUTER_APP,    91, 1048576, 0x0, 0;
CFE_APP, sc_wordcount, SCWC_AppMain,   WORDCOUNT_APP, 93, 1048576, 0x0, 0;
!
EOF
        echo "launching sat($orb,$sat) scid=$scid"
        (
            cd "$inst"
            exec ./core-cpu1 --cpuid "$((scid + 1))" --cpuname "cpu$((scid + 1))" --scid "$scid"
        ) >"$inst/console.log" 2>&1 &
        pids+=("$!")
    done
done

sleep "$STARTUP_WAIT"

for pid in "${pids[@]}"; do
    if ! kill -0 "$pid" 2>/dev/null; then
        echo "a satellite process exited during startup" >&2
        exit 1
    fi
done

cargo run -q -p leodos-ground -- \
    --num-sats "$MAX_SAT" \
    --rto-ms "$RTO_MS" \
    wordcount \
    --orb "$COORD_ORB" \
    --sat "$COORD_SAT" \
    --gw-orb "$GW_ORB" \
    --gw-sat "$GW_SAT" \
    --timeout "$TIMEOUT" | tee "$RUN_DIR/wordcount.log"

grep -Eq '^wordcount: job=[0-9]+ entries=32 rtt_ms=[0-9]+$' "$RUN_DIR/wordcount.log"

tail -n +2 "$RUN_DIR/wordcount.log" | LC_ALL=C sort >"$RUN_DIR/wordcount.actual"
cat >"$RUN_DIR/wordcount.expected" <<'EOF'
a 2
and 4
are 1
brown 5
can 1
chased 1
did 1
dog 8
fast 1
fox 8
friends 1
high 1
hill 1
home 1
in 1
is 3
jump 4
jumps 1
lazy 4
met 1
not 2
over 3
park 1
quick 7
resting 1
runs 1
sleeps 1
the 17
through 1
very 2
well 1
woods 1
EOF
diff -u "$RUN_DIR/wordcount.expected" "$RUN_DIR/wordcount.actual"
