"""Bounded subprocess monitor for benchmark protocols."""
import queue
import subprocess
import threading
import time


def run_monitored(command, cwd, timeout, peak_rss_bytes, on_line=None):
    """Capture output without pipe deadlock; sample RSS while the child is alive."""
    with subprocess.Popen(command, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, encoding="utf-8",
                          errors="replace", bufsize=1) as child:
        messages = queue.Queue()

        def read():
            try:
                for line in child.stdout:
                    messages.put(line)
            finally:
                messages.put(None)

        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        deadline = time.monotonic() + timeout
        output = []
        peak = 0
        try:
            while True:
                peak = max(peak, peak_rss_bytes(child.pid) or 0)
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(f"benchmark exceeded {timeout}s")
                try:
                    line = messages.get(timeout=min(0.05, remaining))
                except queue.Empty:
                    continue
                if line is None:
                    break
                output.append(line)
                if on_line:
                    on_line(line.rstrip("\r\n"), child)
            child.wait(timeout=max(0.01, deadline - time.monotonic()))
            if child.returncode:
                raise subprocess.CalledProcessError(child.returncode, command, "".join(output))
            return "".join(output), peak or None
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            reader.join()
