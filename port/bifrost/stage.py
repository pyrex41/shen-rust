"""Prepare verified upstream inputs in the temporary Bifrost checkout."""
import os
from pathlib import Path

v = os.environ["SHEN_KERNEL"]
src = Path(os.environ["BIFROST_KERNEL"])
sha = os.environ["BIFROST_SHA256"]
if (src / "VERSION").read_text().strip() != v:
    raise SystemExit("kernel version mismatch")

import re
commit = os.environ["SHEN_RELEASE_COMMIT"]
if not re.fullmatch("[a-f0-9]{40}", commit):
    raise SystemExit("expected full upstream release commit")

import shutil
pins = Path("kernel/VERSIONS")
rows = pins.read_text().splitlines()
if any(line.startswith(v + " ") for line in rows):
    raise SystemExit("already registered")
# The final entry remains the default.
rows.insert(-1, f"{v} {commit} {sha}")
pins.write_text("\n".join(rows) + "\n")
dest = Path("kernel/klambda") / v
shutil.copytree(src / "klambda", dest)
shutil.copy2("kernel/klambda/43.7/compiler.kl", dest)
shutil.copytree(src / "tests", Path("kernel/tests") / v)
