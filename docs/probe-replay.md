# Replay a hypothesis check

Run this example with Git, Python 3, and `agent-toolkit` on your path. It creates a disposable repository, records two commits, and checks the exact same assertion against both. The example uses Bash and needs no model, MCP registration, or project database.

```bash
set -euo pipefail
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
cd "$root"

git init -q
git config user.name "Probe fixture"
git config user.email "fixture@example.invalid"
git config commit.gpgsign false
printf '2\n' > limit.txt
git add limit.txt
git commit -qm base
base=$(git rev-parse HEAD)
printf '3\n' > limit.txt
git commit -qam candidate
candidate=$(git rev-parse HEAD)

cat > check.py <<'PY'
import json
from pathlib import Path

value = int(Path("limit.txt").read_text())
print(json.dumps({"observed": str(value), "control": value >= 0}))
PY

agent-toolkit --project "$root" research probe --base "$base" --candidate "$candidate" \
  --check check.py --runner "$(command -v python3)" \
  --expect-base 2 --expect-candidate 3 --receipt proof.json

python3 - "$base" "$candidate" <<'PY'
import json
import sys
from pathlib import Path

proof = json.loads(Path("proof.json").read_text())
assert proof["base_commit"] == sys.argv[1]
assert proof["candidate_commit"] == sys.argv[2]
assert proof["verdict"] == "supported"
print("Verified the same check on both commits.")
PY
```

The receipt pins the two commits and the check's digest. To replay it in another checkout, recover those commits and the original check file. The runner uses the exported commit as its working directory. [Probe options](research-relay.md#test-a-hypothesis-against-two-revisions)
