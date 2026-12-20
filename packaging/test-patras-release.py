#!/usr/bin/env python3
"""Run the Patras desktop release gates and check its export against a clean build."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


FIXTURE = Path(__file__).resolve().parents[1] / "tests/fixtures/compatibility/patras"
EDIT_COUNT = 6
EDIT_LINE = 8
PAINT_LIMIT_MS = 1000
VERIFIED_LIMIT_MS = 3000


def milliseconds(value):
    if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
        raise ValueError(f"invalid benchmark duration {value!r}")
    return value


def benchmark(path):
    report = json.loads(path.read_text(encoding="utf-8"))
    runs = report["runs"]
    if report["fixture"] != "patras" or len(runs) != 1:
        raise ValueError("expected one Patras desktop run")
    run = runs[0]
    if run["edit_line"] != EDIT_LINE or len(run["edits"]) != EDIT_COUNT:
        raise ValueError("the benchmark edit sequence changed")
    for field in ("error_ms", "recovered_ms", "export_ms"):
        milliseconds(run[field])
    paint = [milliseconds(edit["painted_ms"]) for edit in run["edits"]]
    verified = [milliseconds(edit["verified_frame_ms"]) for edit in run["edits"]]
    digest = run["export_sha256"]
    if not isinstance(digest, str) or len(bytes.fromhex(digest)) != 32:
        raise ValueError("the benchmark omitted a valid export digest")
    return paint, verified, digest


def reference(hlatex, artifacts):
    source = artifacts / "stock-source"
    shutil.copytree(FIXTURE, source)
    chapter = source / "content/introduction.tex"
    lines = chapter.read_bytes().splitlines(keepends=True)
    edits = "".join(f" Measured edit {number}." for number in range(1, EDIT_COUNT + 1))
    lines[EDIT_LINE - 1] = edits.encode("ascii") + lines[EDIT_LINE - 1]
    chapter.write_bytes(b"".join(lines))
    pdf = artifacts / "stock.pdf"
    with (artifacts / "stock.log").open("w", encoding="utf-8") as log:
        subprocess.run(
            [hlatex, "build", "--profile", "tl-xe-academic-1", "--rebuild",
             source / "main.tex", "--output", pdf, "--state-dir", artifacts / "stock-state"],
            check=True, stdout=log, stderr=subprocess.STDOUT,
        )
    with pdf.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scrip", type=Path, required=True, help="candidate desktop launcher")
    parser.add_argument("--desktop-benchmark", type=Path, required=True,
                        help="Scrip's tests/desktop_benchmark.py")
    parser.add_argument("--stock-hlatex", type=Path, required=True,
                        help="hlatex binary for clean XeLaTeX verification")
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    if not all(os.environ.get(key) for key in ("HLATEX_RUNTIME_ARCHIVE", "HLATEX_RUNSC")):
        parser.error("set HLATEX_RUNTIME_ARCHIVE and HLATEX_RUNSC for the clean build")
    args.output_dir.mkdir(parents=True, exist_ok=True)
    artifacts = Path(tempfile.mkdtemp(prefix="patras-", dir=args.output_dir.resolve()))
    print(f"Patras release artifacts in {artifacts}", flush=True)
    report = artifacts / "desktop.jsonl"
    with (artifacts / "desktop.log").open("w", encoding="utf-8") as log:
        desktop = subprocess.run(
            ["xvfb-run", "-a", "/usr/bin/python3", args.desktop_benchmark.resolve(),
             "--scrip", args.scrip.resolve(), "--patras", FIXTURE,
             "--opens", "1", "--edits", str(EDIT_COUNT),
             "--verified-frame-limit-ms", str(VERIFIED_LIMIT_MS), "--output", report],
            stdout=log, stderr=subprocess.STDOUT,
        )

    try:
        paint, verified, export = benchmark(report)
        stock = reference(args.stock_hlatex.resolve(), artifacts)
    except (OSError, ValueError, TypeError, KeyError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Patras qualification could not complete: {error}\n")

    failures = []
    if desktop.returncode:
        failures.append(f"desktop benchmark exited {desktop.returncode}")
    if max(paint) >= PAINT_LIMIT_MS:
        failures.append(f"changed pixels reached {max(paint):.0f} ms (limit below {PAINT_LIMIT_MS} ms)")
    if max(verified) >= VERIFIED_LIMIT_MS:
        failures.append(f"verified frame reached {max(verified):.0f} ms (limit below {VERIFIED_LIMIT_MS} ms)")
    if export != stock:
        failures.append("exported PDF differs from the clean XeLaTeX build")
    else:
        print("The exported PDF matches the clean XeLaTeX build byte for byte.")
    print(f"Changed pixels in ms {paint}\nVerified frames in ms {verified}")
    if failures:
        parser.exit(1, "\n".join(failures) + "\n")
    print("Patras release gates passed for every measured edit.")


if __name__ == "__main__":
    main()
