#!/usr/bin/env python3
"""Compare hlatex exports with pinned XeLaTeX reference builds."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unicodedata


FIXTURES = Path(__file__).resolve().parent / "fixtures" / "compatibility"
REFERENCES = {
    "ccr": ("Table 1: The caption of your table", "Figure 1: Caption of your figure",
            "Van Atteveldt et al. (2019)"),
    "patras": ("Fig. 1)", "Stet clita kasd [1].", "[1] B. McBoatface"),
}


def describe(pdf, name):
    env = {**os.environ, "LC_ALL": "C"}
    info = subprocess.check_output(["pdfinfo", pdf], env=env, text=True)
    pages = int(re.search(r"^Pages:\s+(\d+)$", info, re.MULTILINE)[1])
    layout = subprocess.check_output(
        ["pdftotext", "-layout", "-enc", "UTF-8", pdf, "-"], env=env, encoding="utf-8"
    )
    text = unicodedata.normalize("NFC", " ".join(layout.split()))
    assert "??" not in text, f"{name}: unresolved reference or citation in {pdf}"
    for token in REFERENCES[name]:
        assert token in text, f"{name}: {token!r} missing in {pdf}"
    return {"pages": pages, "text_sha256": hashlib.sha256(text.encode()).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hlatex", type=Path, nargs="?")
    parser.add_argument("--reference-dir", type=Path,
                        help="read reference PDFs from NAME/main.pdf instead of expected.json")
    args = parser.parse_args()
    if not (args.hlatex or args.reference_dir):
        parser.error("provide the engine, reference directory, or both")
    expected = (
        {name: describe(args.reference_dir / name / "main.pdf", name) for name in REFERENCES}
        if args.reference_dir
        else json.loads((FIXTURES / "expected.json").read_text())
    )
    if args.hlatex is None:
        print(json.dumps(expected, indent=2))
        return
    with tempfile.TemporaryDirectory(prefix="hlatex-compatibility-") as directory:
        for name in REFERENCES:
            output = Path(directory) / f"{name}.pdf"
            command = [
                args.hlatex.resolve(), "build", "--profile", "tl-xe-academic-1",
                FIXTURES / name / "main.tex", "--output", output,
            ]
            subprocess.run(command, check=True, stdout=subprocess.DEVNULL)
            actual = describe(output, name)
            assert actual == expected[name], f"{name}: expected {expected[name]}, got {actual}"
            print(f"{name}: {actual['pages']} pages, extracted text and resolved references match")


if __name__ == "__main__":
    main()
