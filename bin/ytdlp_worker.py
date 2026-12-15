"""Download Manager's resident yt-dlp: yt-dlp is loaded once and stays in memory, so an
analysis or a download no longer waits for yt-dlp.exe to unpack and start (~2 s each time).

Requests come as JSON lines on stdin, answers go as JSON lines to stdout:
  {"op": "run", "id": 1, "args": [...]}   same arguments as for yt-dlp.exe
  {"op": "cancel", "id": 1}               stop that run (at its next progress report)
  {"op": "update"}                        install the newest yt-dlp from PyPI (used after a restart)
  -> {"ready": true, "version": "..."}
  -> {"id": 1, "s": "out" | "err", "line": "..."}   what yt-dlp.exe would have printed
  -> {"id": 1, "exit": 0}
"""
import gc
import io
import json
import os
import sys
import threading
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
# Our own extractors (yt-dlp-plugins\<name>\yt_dlp_plugins\...), like next to yt-dlp.exe
PLUGINS = os.path.join(HERE, "yt-dlp-plugins")
if os.path.isdir(PLUGINS):
    sys.path[:0] = [os.path.join(PLUGINS, d) for d in os.listdir(PLUGINS)]

_real_stdout = sys.stdout.buffer
_lock = threading.Lock()


def send(msg):
    data = (json.dumps(msg) + "\n").encode("ascii")
    with _lock:
        _real_stdout.write(data)
        _real_stdout.flush()


# yt-dlp and libraries must never write into the protocol stream
sys.stdout = sys.stderr = io.TextIOWrapper(io.BytesIO(), encoding="utf-8")

import yt_dlp  # noqa: E402
from yt_dlp.utils import DownloadCancelled  # noqa: E402
from yt_dlp.globals import IN_CLI  # noqa: E402

IN_CLI.value = True   # messages worded as on the command line ("ERROR: ...")


class Lines(io.TextIOBase):
    """A text stream that sends every finished line of one run."""

    def __init__(self, run_id, stream):
        self.run_id, self.stream, self.buf = run_id, stream, ""

    def writable(self):
        return True

    def isatty(self):
        return False

    def write(self, s):
        self.buf += s
        while "\n" in self.buf:
            line, self.buf = self.buf.split("\n", 1)
            line = line.rstrip("\r")
            if line:
                send({"id": self.run_id, "s": self.stream, "line": line})
        return len(s)

    def flush(self):
        pass

    def finish(self):
        if self.buf.strip():
            send({"id": self.run_id, "s": self.stream, "line": self.buf.strip()})
        self.buf = ""


cancelled = set()


def run(run_id, args):
    out, err = Lines(run_id, "out"), Lines(run_id, "err")
    code = 1
    try:
        _parser, opts, urls, ydl_opts = yt_dlp.parse_options(args)
        if opts.ffmpeg_location:
            yt_dlp.FFmpegPostProcessor._ffmpeg_location.set(opts.ffmpeg_location)

        def hook(_status):
            if run_id in cancelled:
                raise DownloadCancelled("Cancelled")

        ydl_opts = {**ydl_opts, "progress_hooks": [*ydl_opts.get("progress_hooks", []), hook]}
        with yt_dlp.YoutubeDL(ydl_opts) as ydl:
            ydl._out_files = type(ydl._out_files)(out=out, error=err, screen=out, console=None)
            if opts.load_info_filename is not None:   # like yt-dlp's own command line
                code = ydl.download_with_info_file(yt_dlp.utils.expand_path(opts.load_info_filename))
            else:
                code = ydl.download(urls)
    except DownloadCancelled:
        code = 101
    except SystemExit as e:   # option errors end with parser.error()
        code = e.code if isinstance(e.code, int) else 2
        if not isinstance(e.code, int) and e.code:
            err.write(f"{e.code}\n")
    except yt_dlp.utils.DownloadError:
        code = 1   # already printed as "ERROR: ..."
    except BaseException as e:   # noqa: BLE001 - a run must always report its end
        err.write(f"ERROR: {e}\n{traceback.format_exc()}")
        code = 1
    finally:
        out.finish()
        err.finish()
        cancelled.discard(run_id)
        # A cancelled download leaves its .part file open (yt-dlp.exe would just exit);
        # the open handle would keep the next run of the download from renaming it.
        gc.collect()
        send({"id": run_id, "exit": code})


def _install(project, package, version=None):
    """Unpacks a pure-Python wheel from PyPI over the installed package (checksum checked).
    Returns the installed version, or None when it was already there."""
    import hashlib
    import shutil
    import urllib.request
    import zipfile

    url = f"https://pypi.org/pypi/{project}/{version}/json" if version else f"https://pypi.org/pypi/{project}/json"
    info = json.load(urllib.request.urlopen(url, timeout=30))
    target_version = info["info"]["version"]
    site = os.path.dirname(os.path.dirname(yt_dlp.__file__))
    if any(n.startswith(f"{package}-{target_version}.dist-info") for n in os.listdir(site)) or (
            package == "yt_dlp" and target_version == yt_dlp.version.__version__):
        return None
    wheel = next(u for u in info["urls"] if u["filename"].endswith("-py3-none-any.whl"))
    data = urllib.request.urlopen(wheel["url"], timeout=120).read()
    if hashlib.sha256(data).hexdigest() != wheel["digests"]["sha256"]:
        raise RuntimeError(f"downloaded {project} does not match its checksum")
    new = os.path.join(site, package + ".new")
    shutil.rmtree(new, ignore_errors=True)
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        for n in z.namelist():
            if n.startswith(package + "/") and not n.endswith("/"):
                path = os.path.join(new, n[len(package) + 1:])
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "wb") as f:
                    f.write(z.read(n))
        dist = next((n.split("/")[0] for n in z.namelist() if n.split("/")[0].endswith(".dist-info")), None)
        metadata = z.read(f"{dist}/METADATA").decode("utf-8", "replace") if dist else ""
    old = os.path.join(site, package + ".old")
    shutil.rmtree(old, ignore_errors=True)
    if os.path.isdir(os.path.join(site, package)):
        os.replace(os.path.join(site, package), old)
    os.replace(new, os.path.join(site, package))
    shutil.rmtree(old, ignore_errors=True)
    # The version marker, so the next check knows what is installed
    for n in os.listdir(site):
        if n.startswith(package + "-") and n.endswith(".dist-info"):
            shutil.rmtree(os.path.join(site, n), ignore_errors=True)
    os.makedirs(os.path.join(site, f"{package}-{target_version}.dist-info"), exist_ok=True)
    if metadata:
        with open(os.path.join(site, f"{package}-{target_version}.dist-info", "METADATA"), "w", encoding="utf-8") as f:
            f.write(metadata)
    return target_version


def update():
    """Newest yt-dlp from PyPI, with the YouTube solver (yt-dlp-ejs) version it asks for."""
    import re

    version = _install("yt-dlp", "yt_dlp")
    site = os.path.dirname(os.path.dirname(yt_dlp.__file__))
    meta_dir = next((n for n in os.listdir(site) if n.startswith("yt_dlp-") and n.endswith(".dist-info")), None)
    metadata = open(os.path.join(site, meta_dir, "METADATA"), encoding="utf-8").read() if meta_dir else ""
    pinned = re.search(r"^Requires-Dist: yt-dlp-ejs==([\w.]+)", metadata, re.M)
    ejs = _install("yt-dlp-ejs", "yt_dlp_ejs", pinned.group(1) if pinned else None)
    return {"updated": bool(version or ejs), "version": version or yt_dlp.version.__version__}


def main():
    # Load the extractors now, not on the first request.
    with yt_dlp.YoutubeDL({"quiet": True}) as ydl:
        ydl._out_files = type(ydl._out_files)(out=Lines(0, "out"), error=Lines(0, "err"), screen=Lines(0, "out"), console=None)
    send({"ready": True, "version": yt_dlp.version.__version__})
    for raw in io.TextIOWrapper(sys.__stdin__.buffer, encoding="utf-8"):
        try:
            msg = json.loads(raw)
        except ValueError:
            continue
        op = msg.get("op")
        if op == "run":
            threading.Thread(target=run, args=(msg["id"], msg["args"]), daemon=True).start()
        elif op == "cancel":
            cancelled.add(msg["id"])
        elif op == "update":
            try:
                send({"update": update()})
            except Exception as e:  # noqa: BLE001
                send({"update": {"error": str(e)}})
    os._exit(0)   # stdin closed: the app is gone


if __name__ == "__main__":
    main()
