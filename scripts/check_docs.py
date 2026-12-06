"""Проверка локальных Markdown-ссылок README и документации."""
import re
from pathlib import Path
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]
errors = []
for document in [ROOT / "README.md", ROOT / "RELEASE_NOTES.md", *ROOT.glob("docs/**/*.md")]:
    content = document.read_text(encoding="utf-8")
    content = re.sub(r"```.*?```", "", content, flags=re.S)
    for match in re.finditer(r"\]\(([^\s)]+)\)", content):
        link = urlsplit(match[1])
        if link.scheme or link.netloc or not link.path:
            continue
        target = document.parent / unquote(link.path)
        if not target.exists():
            errors.append(f"{document.relative_to(ROOT)}: {match[1]}")
if errors:
    raise SystemExit("\n".join(errors))
print("Локальные ссылки документации проверены")
