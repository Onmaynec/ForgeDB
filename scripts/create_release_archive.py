"""Create normalized release archives with deterministic metadata.

The resulting tar.gz and ZIP contain exactly one executable. Ownership,
permissions, timestamps and archive ordering are fixed by SOURCE_DATE_EPOCH.
"""
from __future__ import annotations

import argparse
import datetime as dt
import gzip
import io
import tarfile
import zipfile
from pathlib import Path


def create_release_archive(
    binary: Path,
    output: Path,
    archive_format: str,
    source_date_epoch: int,
) -> None:
    if source_date_epoch < 0:
        raise ValueError("SOURCE_DATE_EPOCH must be non-negative")
    if binary.is_symlink() or not binary.is_file():
        raise ValueError(f"release binary must be a regular file: {binary}")
    payload = binary.read_bytes()
    if not payload:
        raise ValueError(f"release binary is empty: {binary}")
    output.parent.mkdir(parents=True, exist_ok=True)

    if archive_format == "tar.gz":
        with output.open("wb") as raw:
            with gzip.GzipFile(
                filename="",
                mode="wb",
                fileobj=raw,
                compresslevel=9,
                mtime=source_date_epoch,
            ) as compressed:
                with tarfile.open(
                    fileobj=compressed,
                    mode="w",
                    format=tarfile.USTAR_FORMAT,
                ) as archive:
                    info = tarfile.TarInfo("forgedb")
                    info.size = len(payload)
                    info.mtime = source_date_epoch
                    info.mode = 0o755
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    info.type = tarfile.REGTYPE
                    archive.addfile(info, io.BytesIO(payload))
        return

    if archive_format == "zip":
        timestamp = dt.datetime.fromtimestamp(source_date_epoch, dt.timezone.utc)
        timestamp = max(timestamp, dt.datetime(1980, 1, 1, tzinfo=dt.timezone.utc))
        timestamp = min(timestamp, dt.datetime(2107, 12, 31, 23, 59, 58, tzinfo=dt.timezone.utc))
        zip_info = zipfile.ZipInfo(
            "forgedb.exe",
            date_time=(
                timestamp.year,
                timestamp.month,
                timestamp.day,
                timestamp.hour,
                timestamp.minute,
                timestamp.second - timestamp.second % 2,
            ),
        )
        zip_info.compress_type = zipfile.ZIP_DEFLATED
        zip_info.create_system = 3
        zip_info.external_attr = (0o100755 & 0xFFFF) << 16
        zip_info.flag_bits = 0
        with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
            archive.writestr(zip_info, payload, compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)
        return

    raise ValueError(f"unsupported release archive format: {archive_format}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--format", choices=("tar.gz", "zip"), required=True)
    parser.add_argument("--source-date-epoch", type=int, required=True)
    args = parser.parse_args()
    create_release_archive(args.binary, args.output, args.format, args.source_date_epoch)
    print(f"created deterministic {args.format} archive: {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
