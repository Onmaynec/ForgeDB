"""Reject mutable references to external GitHub Actions."""
import re
from pathlib import Path

root = Path(__file__).resolve().parents[1]
for workflow in (root / ".github" / "workflows").glob("*.yml"):
    for ref in re.findall(r"^\s*(?:-\s*)?uses:\s*([^\s#]+)", workflow.read_text(encoding="utf-8"), re.M):
        if ref.startswith("./"):
            continue
        if not re.fullmatch(r"[^@]+@[0-9a-f]{40}", ref):
            raise SystemExit(f"{workflow.name}: mutable reference {ref}")
print("External Actions use immutable SHA pins")
