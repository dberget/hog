"""Compare two hog release binaries on a quiet directory, using isolated histories."""

import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time


def measure(binary, state, args):
    # macOS time -l reports peak RSS in bytes. Keep wall timing portable.
    timer = ["/usr/bin/time", "-lp"] if sys.platform == "darwin" else []
    start = time.perf_counter()
    run = subprocess.run(
        [*timer, binary, *args, "--json"],
        capture_output=True, text=True, check=True,
        env=dict(os.environ, HOG_HOME=str(state)),
    )
    elapsed = time.perf_counter() - start
    rss = next((int(line.split()[0]) / 2**20 for line in run.stderr.splitlines()
                if "maximum resident set size" in line), None)
    return json.loads(run.stdout), elapsed, rss


def history_fixture(state):
    # Distinct sibling paths exercise hotspot ranking without timing disk walks.
    folder = state / "snapshots" / "fixture"
    folder.mkdir(parents=True)
    root = state / "absent"
    for i in range(15):
        ts = 1700000000 + i
        with (folder / f"{ts}.tsv").open("w") as out:
            print(f"#hog1\t{ts}\t{root}", file=out)
            for j in range(15000):
                print(f"{(1 << 29) + i + j}\t{root}/pkg-{j}/dist", file=out)


def compare(options, tmp):
    binaries = [options.before, options.after]
    tree = options.tree.resolve(strict=True)
    if tmp == tree or tree in tmp.parents:
        raise SystemExit("Set TMPDIR outside the benchmark tree.")
    history_fixture(tmp / "history")
    for index, binary in enumerate(binaries):
        data, _, _ = measure(binary, tmp / str(index), [tree])
        scan = data["scans"][0]
        print(f"Warmup {binary}: {scan['files']} files, {scan['size']} bytes, "
              f"{scan['unreadable']} unreadable")

    cases = {"full": [tree], "fast": ["--fast", tree],
             "min=1": ["--min", "1", tree], "history": ["hot"]}
    for name, args in cases.items():
        samples = [[], []]
        reference = None
        for i in range(options.runs):
            for index in ([0, 1] if i % 2 == 0 else [1, 0]):
                state = tmp / ("history" if name == "history" else str(index))
                data, elapsed, rss = measure(binaries[index], state, [*args, "--no-save"])
                samples[index].append((elapsed, rss))
                if name == "history":
                    result = data["hotspots"]
                else:
                    scan = data["scans"][0]
                    result = {k: scan.get(k) for k in (
                        "files", "size", "unreadable", "clone_shared_outside_bytes", "changed"
                    )}
                    result["largest"] = [f["size"] for f in scan["largest_files"]]
                if reference is None:
                    reference = result
                elif result != reference:
                    keys = [k for k in result if result[k] != reference[k]] if isinstance(result, dict) else ["hotspots"]
                    print(f"{name} run {i+1}, {binaries[index]} differs from first run: {keys}")
        for label, runs in zip(("before", "after"), samples):
            seconds = statistics.median(t for t, _ in runs)
            peaks = [m for _, m in runs if m is not None]
            memory = f", {statistics.median(peaks):.1f} MiB peak RSS" if peaks else ""
            print(f"{name:8} {label:6} median {seconds:.3f}s{memory}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree", type=Path)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--runs", type=int, default=5)
    options = parser.parse_args()
    if options.runs < 1:
        parser.error("--runs must be positive")
    with tempfile.TemporaryDirectory(prefix="hog-bench-") as tmp:
        compare(options, Path(tmp).resolve())
