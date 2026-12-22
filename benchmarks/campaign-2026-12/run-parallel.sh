#!/bin/bash
# usage: run-parallel.sh MODEL EXPECTED WORKERS. Resumable: rerun to continue.
cd "$(dirname "$0")/../.." || exit 1
L=benchmarks/campaign-2026-12/$1.jsonl
for pass in 1 2 3 4 5; do
  python3 -u benchmarks/campaign.py --mode podman --image localhost/wayagent-bench:review --workers "${3:-1}" --models "litellm/$1" --log "$L" || { echo "CAMPAIGN ERROR"; exit 1; }
  n=$(grep -vc '"status": "infrastructure"' "$L"); echo "PASS $pass scored $n/$2"
  [ "$n" -ge "$2" ] && { echo FINISHED; exit 0; }
  sleep 120
done
echo INCOMPLETE; exit 2
