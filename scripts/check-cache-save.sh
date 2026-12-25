#!/usr/bin/env bash
# Fails when a workflow or composite action can save an Actions cache from a ref other than main
# or a tag, the way a Cacheract-style poisoned entry gets in (#1076), or when a job of the release
# workflow can read one (#1003).
#
#   check-cache-save.sh [dir]     (default: the repository's .github)
#
# Checks every step in <dir>/workflows/*.y*ml and <dir>/actions/*/action.y*ml:
#   Swatinem/rust-cache   needs a `save-if` limited to main or tags (or `false`).
#                         With `cache-on-failure: true` that save-if must also require
#                         env.CARGO_COLD_RETRY != 'true', and the job must run its cargo steps
#                         through cargo-cold-retry.sh: a failed run may save only while a corrupt
#                         restored cache can't be what failed it (#1075).
#   actions/cache/save    needs a step or job `if:` limited to main or tags.
#   actions/cache         (restore and save in one step) is refused: split it into
#                         actions/cache/restore plus a gated actions/cache/save.
# "Limited" means every `||` branch of the expression requires github.ref == 'refs/heads/main',
# startsWith(github.ref, 'refs/tags/') or github.ref_type == 'tag'; extra `&&` terms are fine.
# In workflows/release.yml every job must also be `cache-mode: none`, set on the job or for the
# workflow, and have no cache step: what ships is built cold (owner decision on #1003).
# Needs python3 with PyYAML (the ubuntu runner image has it).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="${1:-$REPO_ROOT/.github}"

python3 - "$DIR" <<'PY'
import glob
import os
import re
import sys

import yaml

root = sys.argv[1]
files = sorted(
    glob.glob(os.path.join(root, "workflows", "*.yml"))
    + glob.glob(os.path.join(root, "workflows", "*.yaml"))
    + glob.glob(os.path.join(root, "actions", "*", "action.yml"))
    + glob.glob(os.path.join(root, "actions", "*", "action.yaml"))
)

ATOMS = [
    re.compile(r"github\.ref\s*==\s*'refs/heads/main'"),
    re.compile(r"startsWith\(\s*github\.ref\s*,\s*'refs/tags/"),
    re.compile(r"github\.ref_type\s*==\s*'tag'"),
]


def limited(value):
    if value is False:
        return True
    if not isinstance(value, str):
        return False
    expr = value.strip()
    m = re.fullmatch(r"\$\{\{(.*)\}\}", expr, re.S)
    if m:
        expr = m.group(1).strip()
    if expr == "false":
        return True
    # A negated term could invert the ref test, so any `!(` or `!github` reads as unlimited.
    if re.search(r"!\s*(\(|github)", expr):
        return False
    return all(any(a.search(branch) for a in ATOMS) for branch in expr.split("||"))


def steps_of(doc):
    jobs = doc.get("jobs")
    if isinstance(jobs, dict):
        for name, job in jobs.items():
            if isinstance(job, dict):
                for step in job.get("steps") or []:
                    yield name, job, step
    runs = doc.get("runs")
    if isinstance(runs, dict):
        for step in runs.get("steps") or []:
            yield "(composite)", {}, step


COLD_RETRY = re.compile(r"env\.CARGO_COLD_RETRY\s*!=\s*'true'")


def saves_cold_retry(value):
    """Whether every `||` branch of a save-if refuses a run that needed the cold retry."""
    return isinstance(value, str) and all(COLD_RETRY.search(b) for b in value.split("||"))


def runs_cold_retry(job):
    steps = [s for s in job.get("steps") or [] if isinstance(s, dict)]
    return any("cargo-cold-retry.sh" in str(s.get("run", "")) for s in steps)


failures = []
checked = 0
for path in files:
    with open(path) as fh:
        doc = yaml.safe_load(fh) or {}
    rel = os.path.relpath(path, os.path.dirname(root))
    release = os.path.basename(path) in ("release.yml", "release.yaml")
    if release:
        for job_name, job in (doc.get("jobs") or {}).items():
            mode = job.get("cache-mode", doc.get("cache-mode"))
            if mode != "none":
                failures.append(f"{rel}: job {job_name}: cache-mode is {mode or 'unset'}, release jobs need none")
    for job_name, job, step in steps_of(doc):
        if not isinstance(step, dict):
            continue
        uses = str(step.get("uses", ""))
        # GitHub resolves owner/repo case-insensitively.
        action = uses.split("@", 1)[0].lower()
        with_ = step.get("with") or {}
        where = f"{rel}: job {job_name}, step {step.get('name') or uses}"
        if release and (action == "swatinem/rust-cache" or re.match(r"actions/cache(/|$)", action)):
            failures.append(f"{where}: cache step in the release workflow, which builds cold")
        if action == "swatinem/rust-cache":
            checked += 1
            if "save-if" not in with_:
                failures.append(f"{where}: rust-cache without save-if")
            elif not limited(with_["save-if"]):
                failures.append(f"{where}: save-if {with_['save-if']!r} is not limited to main or tags")
            elif str(with_.get("cache-on-failure", "")).lower() == "true" and str(with_["save-if"]).lower() != "false":
                if not saves_cold_retry(with_["save-if"]):
                    failures.append(f"{where}: cache-on-failure needs a save-if with env.CARGO_COLD_RETRY != 'true'")
                if not runs_cold_retry(job):
                    failures.append(f"{where}: cache-on-failure in a job that never runs cargo-cold-retry.sh")
        elif action == "actions/cache/save":
            checked += 1
            if not (limited(step.get("if")) or limited(job.get("if"))):
                failures.append(f"{where}: actions/cache/save without an if: limited to main or tags")
        elif action == "actions/cache":
            checked += 1
            failures.append(f"{where}: actions/cache saves from any ref; use actions/cache/restore plus a gated actions/cache/save")

for f in failures:
    print(f"FAIL: {f}")
if failures:
    sys.exit(1)
print(f"OK: {checked} cache step(s) in {len(files)} file(s) save only from main or tags")
PY
