"""Thin orchestrator around the linkrs-bench binary and compare.py.

The Rust binary owns header rewriting, COPY timing, query timing, and JSON
output. This script only sequences copy, run, and compare so one command
reproduces a full parity round for a single dataset.
"""
import argparse
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def run(cmd):
    print("+ " + " ".join(cmd), flush=True)
    result = subprocess.run(cmd)
    if result.returncode != 0:
        sys.exit(result.returncode)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--csv-dir", required=True)
    parser.add_argument("--script", required=True)
    parser.add_argument("--db", required=True)
    parser.add_argument("--space", required=True)
    parser.add_argument("--benchmark-dir", required=True)
    parser.add_argument("--skip-file", default="")
    parser.add_argument("--other", default="")
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--run", type=int, default=3)
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--out", required=True)
    parser.add_argument("--report", default="")
    args = parser.parse_args()

    os.makedirs(args.out, exist_ok=True)
    run([
        "cargo", "run", "--release", "--features", "embedded",
        "--bin", "linkrs-bench", "--", "copy",
        "--dataset", args.dataset,
        "--csv-dir", args.csv_dir,
        "--script", args.script,
        "--db", args.db,
    ])
    cmd = [
        "cargo", "run", "--release", "--features", "embedded",
        "--bin", "linkrs-bench", "--", "run",
        "--db", args.db,
        "--space", args.space,
        "--benchmark-dir", args.benchmark_dir,
        "--warmup", str(args.warmup),
        "--run", str(args.run),
        "--threads", str(args.threads),
        "--out", args.out,
    ]
    if args.skip_file:
        cmd += ["--skip-file", args.skip_file]
    run(cmd)
    if args.other and args.report:
        run([
            sys.executable,
            os.path.join(ROOT, "datasets", "compare.py"),
            "--linkrs-dir", args.out,
            "--other", args.other,
            "--skip-file", args.skip_file,
            "--dataset", args.dataset,
            "--out", args.report,
        ])


if __name__ == "__main__":
    main()
