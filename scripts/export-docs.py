#!/usr/bin/env python3
"""Export committed documentation without reading or following worktree files."""

import html
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import shutil
import subprocess
import sys
from urllib.parse import unquote, urlsplit


def git(*args):
    return subprocess.check_output(["git", *args])


def export(destination):
    ignored = set(git("ls-files", "--cached", "--ignored", "--exclude-standard", "-z").decode().split("\0"))
    files = {}
    for entry in git("ls-tree", "-rz", "HEAD").split(b"\0"):
        if not entry:
            continue
        metadata, raw_path = entry.split(b"\t", 1)
        mode, kind, oid = metadata.decode().split()
        path = raw_path.decode()
        if (mode in {"100644", "100755"} and kind == "blob"
                and path not in ignored and ".git" not in PurePosixPath(path).parts):
            files[path] = oid

    pending = {p for p in files if p.startswith("docs/") or ("/" not in p and p.lower().endswith(".md"))}
    exported = set()
    # Inline/reference Markdown links, HTML href/src, and CSS url() assets.
    links = re.compile(
        r'\]\(\s*(<[^>]+>|(?:[^\s()\\]|\\.|\([^()]*\))+)'
        r'|^\s{0,3}\[[^\]]+\]:\s*(<[^>]+>|\S+)'
        r'|(?:href|src|xlink:href)\s*=\s*[\"\']([^\"\']+)[\"\']'
        r'|url\(\s*[\"\']?([^\s\)\"\']+)', re.MULTILINE | re.IGNORECASE)
    while pending:
        path = pending.pop()
        if path in exported:
            continue
        exported.add(path)
        data = git("cat-file", "blob", files[path])
        target = destination / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
        if PurePosixPath(path).suffix.lower() not in {".md", ".html", ".htm", ".css", ".svg"}:
            continue
        for match in links.finditer(data.decode("utf-8", errors="replace")):
            raw = next(group for group in match.groups() if group is not None).strip("<>")
            url = urlsplit(html.unescape(raw))
            if url.scheme or url.netloc or not url.path:
                continue
            relative = unquote(re.sub(r"\\(.)", r"\1", url.path))
            linked = posixpath.normpath(posixpath.join(posixpath.dirname(path), relative) if not relative.startswith("/") else relative.lstrip("/"))
            if linked not in files:
                # A directory link may expose its README, never the whole subtree.
                linked = posixpath.join(linked, "README.md")
            if linked in files and linked not in exported:
                pending.add(linked)


def clean(destination):
    # Never traverse a mount someone placed inside the private export directory.
    root = str(destination.resolve())
    mountinfo = Path("/proc/self/mountinfo")
    if mountinfo.exists():
        for line in mountinfo.read_text().splitlines():
            mount = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), line.split()[4])
            if mount == root or mount.startswith(root + "/"):
                raise RuntimeError("Refusing to clean an export containing a mountpoint")
    shutil.rmtree(destination)


if __name__ == "__main__":
    action, path = sys.argv[1:]
    destination = Path(os.path.abspath(path))
    if action == "export":
        export(destination)
    elif action == "clean":
        clean(destination)
    else:
        raise ValueError("Unknown export action")
