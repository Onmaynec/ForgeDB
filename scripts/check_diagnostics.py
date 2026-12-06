"""Проверка реального JSON doctor по используемому подмножеству JSON Schema."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
EXE = ROOT / "target/release" / ("forgedb.exe" if os.name == "nt" else "forgedb")
SCHEMA = json.loads((ROOT / "docs/schemas/doctor-v1.schema.json").read_text(encoding="utf-8"))

def validate(value, schema):
    if "anyOf" in schema:
        for branch in schema["anyOf"]:
            try:
                validate(value, branch)
                return
            except AssertionError:
                pass
        raise AssertionError("Нет подходящей ветви схемы")
    if "const" in schema:
        assert value == schema["const"]
    if "enum" in schema:
        assert value in schema["enum"]
    types = {"object": dict, "array": list, "string": str, "integer": int, "boolean": bool, "null": type(None)}
    if "type" in schema:
        allowed = schema["type"]
        allowed = [allowed] if isinstance(allowed, str) else allowed
        assert type(value) in [types[k] for k in allowed]
    if value is not None and "minimum" in schema:
        assert value >= schema["minimum"]
    for field in schema.get("required", []):
        assert field in value
    for field, child in schema.get("properties", {}).items():
        if field in value:
            validate(value[field], child)
    if "items" in schema:
        for child in value:
            validate(child, schema["items"])

def run(*args, expected=True):
    proc = subprocess.run([str(EXE), *map(str, args)], capture_output=True)
    assert (proc.returncode == 0) == expected, proc.stderr
    return proc.stdout

with tempfile.TemporaryDirectory() as temporary:
    db = Path(temporary) / "база"
    run("put", db, "key", "value")
    run("cf", "create", db, "named")
    good = json.loads(run("doctor", db, "--deep", "--json"))
    validate(good, SCHEMA)
    assert good["status"] == "OK" and len(good["families"]) == 2
    missing = json.loads(run("doctor", db / "missing", "--json", expected=False))
    validate(missing, SCHEMA)
    assert missing["status"] == "ERROR" and missing["error"]
print("JSON doctor соответствует схеме")
