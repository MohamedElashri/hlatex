#!/usr/bin/env python3
"""Collect the exact Debian source packages for the distributed runtime images."""

import argparse
import concurrent.futures
import hashlib
import lzma
from pathlib import Path
import re
import tarfile
import urllib.parse
import urllib.request


def records(text):
    for record in text.strip().split("\n\n"):
        yield dict(
            match.groups()
            for match in re.finditer(r"^([\w-]+): *(.*(?:\n[ \t].*)*)", record, re.M)
        )


def installed_sources(archive):
    with tarfile.open(archive, "r:") as root:
        status = root.extractfile("./var/lib/dpkg/status").read().decode()
    for package in records(status):
        if package.get("Status") != "install ok installed":
            continue
        name, *version = package.get("Source", package["Package"]).split()
        yield name, version[0][1:-1] if version else re.sub(r"\+b\d+$", "", package["Version"])


def download(url):
    with urllib.request.urlopen(url, timeout=90) as response:
        return response.read()


def source_files(index_url):
    base = index_url.split("/dists/")[0]
    for package in records(lzma.decompress(download(index_url)).decode()):
        files = []
        for line in package["Checksums-Sha256"].strip().splitlines():
            sha, size, name = line.split()
            url = f"{base}/{package['Directory']}/{urllib.parse.quote(name, safe='')}"
            files.append((sha, int(size), name, url))
        yield (package["Package"], package["Version"]), files


def copy_file(source, path):
    sha, size, _, url = source
    if path.exists() and path.stat().st_size == size:
        with path.open("rb") as cached:
            if hashlib.file_digest(cached, "sha256").hexdigest() == sha:
                return
    temporary = path.with_suffix(path.suffix + ".part")
    digest = hashlib.sha256()
    with urllib.request.urlopen(url, timeout=90) as response, temporary.open("wb") as target:
        while chunk := response.read(1024 * 1024):
            digest.update(chunk)
            target.write(chunk)
    if temporary.stat().st_size != size or digest.hexdigest() != sha:
        temporary.unlink()
        raise ValueError(f"source digest mismatch: {url}")
    temporary.replace(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--index", action="append", required=True, help="Debian Sources.xz URL")
    parser.add_argument("runtime", type=Path, nargs="+")
    args = parser.parse_args()
    packages = sorted(set.union(*(set(installed_sources(path)) for path in args.runtime)))
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        indexes = map(dict, pool.map(source_files, args.index))
        # An archive or security mirror may still have the exact version from the lock.
        available = {key: value for index in indexes for key, value in index.items()}
        missing = [key for key in packages if key not in available]
        if missing:
            parser.error(f"exact source versions missing from indexes: {missing}")
        tasks = []
        for package in packages:
            folder = args.output / package[0] / package[1]
            folder.mkdir(parents=True, exist_ok=True)
            for source in available[package]:
                tasks.append(pool.submit(copy_file, source, folder / source[2]))
        for task in concurrent.futures.as_completed(tasks):
            task.result()
    print(f"Collected corresponding sources for {len(packages)} package versions.")


if __name__ == "__main__":
    main()
