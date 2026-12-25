"""Read-only binary mismatch diagnostics for strict reproducibility gates."""

import argparse
import hashlib
import struct
from pathlib import Path


def pe_timestamp_range(data: bytes) -> tuple[int, int] | None:
    # PE/COFF: DOS header e_lfanew at 0x3c points to PE signature, followed
    # by the COFF header. TimeDateStamp occupies COFF bytes 4..7.
    if len(data) < 64 or data[:2] != b"MZ":
        return None
    (header,) = struct.unpack_from("<I", data, 0x3C)
    if header < 64 or header + 24 > len(data):
        return None
    if data[header : header + 4] != b"PE\0\0":
        return None
    return header + 8, header + 12


def describe_difference(first: bytes, second: bytes) -> str:
    lines = [
        f"first size={len(first)} sha256={hashlib.sha256(first).hexdigest()}",
        f"second size={len(second)} sha256={hashlib.sha256(second).hexdigest()}",
    ]
    first_offset = next(
        (offset for offset, (a, b) in enumerate(zip(first, second)) if a != b),
        None,
    )
    if first_offset is None:
        if len(first) == len(second):
            lines.append("identical bytes")
        else:
            lines.append(f"first length difference at zero-based offset {min(len(first), len(second))}")
        return "\n".join(lines)
    lines.append(
        f"first byte difference at zero-based offset {first_offset} "
        f"(0x{first_offset:x}, cmp byte {first_offset + 1}): "
        f"0x{first[first_offset]:02x} vs 0x{second[first_offset]:02x}"
    )
    a_range = pe_timestamp_range(first)
    b_range = pe_timestamp_range(second)
    if a_range is not None and b_range is not None:
        a_start, a_end = a_range
        b_start, b_end = b_range
        lines.append(
            f"PE COFF TimeDateStamp first=0x{int.from_bytes(first[a_start:a_end], 'little'):08x} "
            f"second=0x{int.from_bytes(second[b_start:b_end], 'little'):08x}"
        )
        if a_range == b_range and a_start <= first_offset < a_end:
            lines.append("first difference lies within PE COFF TimeDateStamp")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("first", type=Path)
    parser.add_argument("second", type=Path)
    args = parser.parse_args()
    print(describe_difference(args.first.read_bytes(), args.second.read_bytes()))


if __name__ == "__main__":
    main()
