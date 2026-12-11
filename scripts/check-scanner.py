#!/usr/bin/env python3
"""Compare a release scanner with an independent walk of disposable files."""

import os
import random
import stat
import subprocess
import sys
import tempfile
from pathlib import Path


FIELDS = ("apparent_bytes", "files", "directories", "links_skipped", "mounts_skipped", "errors")


def walk_counts(root):
    counts = dict.fromkeys(FIELDS, 0)
    remaining = [root]
    while remaining:
        path = remaining.pop()
        info = path.lstat()
        attributes = getattr(info, "st_file_attributes", 0)
        if stat.S_ISLNK(info.st_mode) or attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            counts["links_skipped"] += 1
        elif stat.S_ISDIR(info.st_mode):
            counts["directories"] += 1
            remaining.extend(path.iterdir())
        elif stat.S_ISREG(info.st_mode):
            counts["files"] += 1
            counts["apparent_bytes"] += info.st_size
    return counts


def run(binary, arguments, expected_status=0):
    result = subprocess.run([binary, *arguments], capture_output=True, timeout=30)
    if result.returncode != expected_status:
        raise AssertionError(f"{arguments!r} exited {result.returncode}: {result.stderr!r}")
    return result.stdout


def scan_counts(binary, root, *flags, expected_status=0):
    output = run(binary, [*flags, "--", root], expected_status)
    counts = {}
    for line in output.decode("utf-8").splitlines():
        name, _, value = line.partition("=")
        if name in FIELDS:
            if name in counts:
                raise AssertionError(f"duplicate {name} field in {output!r}")
            counts[name] = int(value)
    return counts


def build_fixture(root):
    rng = random.Random(333)
    folders = [root]
    for index in range(72):
        folder = rng.choice(folders) / f"d-{index}"
        folder.mkdir()
        folders.append(folder)
    for index in range(560):
        file = rng.choice(folders) / f"{index} naïve — 树 #.txt"
        file.write_bytes(rng.randbytes(index % 64))

    empty_folder = root / "empty folder"
    empty_folder.mkdir()
    empty_file = root / ".empty"
    empty_file.touch()
    payload = root / "hardlink source"
    payload.write_bytes(b"SpaceWiz")
    second_name = root / "hardlink alias"
    os.link(payload, second_name)

    # Junctions work on Windows without symlink privileges or Developer Mode.
    loop = root / "loop"
    if os.name == "nt":
        subprocess.run(["cmd.exe", "/d", "/c", "mklink", "/J", loop, root],
                       check=True, capture_output=True)
    else:
        loop.symlink_to(root, target_is_directory=True)
        (root / "broken link").symlink_to(root / "absent")
    if sys.platform.startswith("linux"):
        with open(os.fsencode(root) + b"/nonutf-\xff", "xb"):
            pass
    return [root, *rng.sample(folders[1:], 9), empty_folder, empty_file, payload, second_name, loop]


def main(binary):
    with tempfile.TemporaryDirectory(prefix="spacewiz-scanner-") as directory:
        root = Path(directory)
        checked = 0
        for path in build_fixture(root):
            expected = walk_counts(path)
            for flags in [("--threads", "1"), ("--threads", "4"),
                          ("--threads", "8", "--cross-filesystems")]:
                actual = scan_counts(binary, path, *flags)
                if actual != expected:
                    raise AssertionError(f"{path!r} {flags}: expected {expected}, got {actual}")
                checked += 1
        missing = dict.fromkeys(FIELDS, 0)
        missing["errors"] = 1
        if scan_counts(binary, root / "absent", expected_status=2) != missing:
            raise AssertionError("incorrect counts for a missing root")
        for arguments in [[], ["--unknown-option", root], ["--threads", "0", root],
                          ["--threads", "65", root], [root, root]]:
            run(binary, arguments, expected_status=1)
        print(f"{checked} differential scans, missing-root counts, and invalid arguments passed.")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True))
