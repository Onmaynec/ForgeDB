"""Linux file-cache verification for private ForgeDB benchmark data only."""
import ctypes
import mmap
import os
import re
import sys
from pathlib import Path


def evict_sst_pages(root: Path, private_root: Path):
    """Evict SST pages, then verify every page nonresident via mincore.

    This does not claim cold disk/controller caches or modify global VM settings.
    The child must be paused after open until verification completes.
    """
    if sys.platform != "linux" or not hasattr(os, "posix_fadvise"):
        raise RuntimeError("verified cold storage requires Linux fadvise/mincore")
    root = root.resolve(strict=True)
    private_root = private_root.resolve(strict=True)
    if root == private_root or not root.is_relative_to(private_root):
        raise ValueError("cold-cache target is outside private benchmark directory")
    paths = sorted(p for p in root.iterdir()
                   if re.fullmatch(r"SST-[0-9]{6,}\.sst", p.name))
    if not paths or any(p.is_symlink() or not p.is_file() for p in paths):
        raise RuntimeError("expected private canonical SST files")
    libc = ctypes.CDLL(None, use_errno=True)
    mincore = libc.mincore
    mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_ubyte)]
    mincore.restype = ctypes.c_int
    page_size = os.sysconf("SC_PAGE_SIZE")

    def count(fd):
        length = os.fstat(fd).st_size
        if not length:
            raise RuntimeError("empty SST")
        pages = (length + page_size - 1) // page_size
        with mmap.mmap(fd, length, access=mmap.ACCESS_COPY) as mapping:
            address = ctypes.addressof(ctypes.c_char.from_buffer(mapping))
            vec = (ctypes.c_ubyte * pages)()
            if mincore(address, length, vec):
                error = ctypes.get_errno()
                raise OSError(error, os.strerror(error))
            return pages, sum(v & 1 for v in vec)

    before = 0
    total_pages = 0
    for path in paths:
        with path.open("rb") as file:
            fd = file.fileno()
            os.fsync(fd)
            pages, resident = count(fd)
            total_pages += pages
            before += resident
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)

    for attempt in range(1, 4):
        after = 0
        for path in paths:
            with path.open("rb") as file:
                _, resident = count(file.fileno())
                after += resident
                if resident:
                    os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        if after == 0:
            return {"files": len(paths), "pages": total_pages,
                    "page_size": page_size, "resident_before": before,
                    "resident_after": after, "verification_passes": attempt}
    raise RuntimeError(f"SST cache eviction not verified: {after}/{total_pages} resident pages")
