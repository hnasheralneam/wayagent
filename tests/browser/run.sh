#!/bin/bash
# usage: run.sh [BROWSER...]   (default: all three)
# IMAGE, JOBS, OUT and SCENARIOS can be set in the environment.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
image=${IMAGE:-localhost/wayagent-browsers}
out=${OUT:-$(mktemp -d)}
[ $# -gt 0 ] || set -- chromium firefox epiphany
podman image exists "$image" || podman build -t "$image" "$here"
mkdir -p "$out"; chmod 777 "$out"

# Groups run side by side, each in its own container without a network.
if [ -n "${SCENARIOS:-}" ]; then groups=("$SCENARIOS"); else
  mapfile -t groups < <(python3 -B -c "
import sys; sys.path.insert(0, '$here')
from suite import SCENARIOS
names = list(SCENARIOS)
for i in range(4): print(*names[i::4])")
fi
export here image out
run() {
  read -r browser scenarios <<<"$1"
  # shellcheck disable=SC2086
  timeout 170 podman run --rm --network=none --shm-size=1g --cpus=2 -v "$here:/suite:ro,z" -v "$out:/out:z" \
    --entrypoint python3 "$image" -B /suite/suite.py $browser $scenarios >"$out/$browser-${scenarios%% *}.log" 2>&1 || true
}
export -f run
for browser in "$@"; do for g in "${groups[@]}"; do echo "$browser $g"; done; done |
  xargs -P "${JOBS:-4}" -d '\n' -I{} bash -c 'run "{}"'
grep -h '^RES' "$out"/*.log | sort | tee "$out/summary.txt" | grep -v ' PASS ' || true
awk '{n[$2" "$4]++} END {for (k in n) print k, n[k]}' "$out/summary.txt" | sort
echo "logs and pictures of failures: $out"
! grep -q ' FAIL ' "$out/summary.txt"
