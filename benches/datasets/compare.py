"""Offline parity comparison for the public dataset benchmarks.

Reads Linkrs run JSON files plus Ladybug runner JSON and emits a markdown
comparison table. Offline only; never uploads to any remote service.
"""
import argparse
import glob
import json
import os


def load_linkrs(run_dir):
    out = {}
    for path in sorted(glob.glob(os.path.join(run_dir, "*.json"))):
        with open(path, encoding="utf-8") as handle:
            doc = json.load(handle)
        name = doc.get("name", os.path.basename(path))
        out[name] = {
            "status": doc.get("status", "unknown"),
            "exec_ms": doc.get("execute_ms", doc.get("execution_ms", 0.0)),
            "exec_median_ms": doc.get("execute_median_ms", doc.get("median_ms", 0.0)),
            "compile_ms": doc.get("compile_ms", 0.0),
            "rows": doc.get("rows", 0),
        }
    return out


def load_competitor(path):
    with open(path, encoding="utf-8") as handle:
        doc = json.load(handle)
    queries = doc.get("queries", {})
    out = {}
    for key, entry in queries.items():
        name = entry.get("name", key)
        runs = entry.get("runs_ms", [])
        avg = entry.get("avg_ms", 0.0)
        out[name] = {
            "status": entry.get("status", "unknown"),
            "exec_ms": avg,
            "runs_ms": runs,
            "match": entry.get("match"),
        }
    meta = {
        "engine": doc.get("engine", "unknown"),
        "engine_version": doc.get("engine_version", "unknown"),
        "threads": doc.get("threads", "unknown"),
    }
    return out, meta


def load_skip_file(path):
    names = set()
    if not path or not os.path.exists(path):
        return names
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            names.add(line.split()[0])
    return names


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--linkrs-dir", required=True)
    parser.add_argument("--other", required=True)
    parser.add_argument("--skip-file", default="")
    parser.add_argument("--dataset", default="dataset")
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    linkrs = load_linkrs(args.linkrs_dir)
    other, meta = load_competitor(args.other)
    skipped = load_skip_file(args.skip_file)
    other_suffix = {}
    for key in other:
        other_suffix.setdefault(key.split("/")[-1], []).append(key)

    names = sorted(set(linkrs) | set(other))
    lines = []
    lines.append("# Parity %s" % args.dataset)
    lines.append("")
    lines.append("| item | value |")
    lines.append("|---|---|")
    lines.append("| competitor | %s %s |" % (meta["engine"], meta["engine_version"]))
    lines.append("| threads | %s |" % meta["threads"])
    lines.append("")
    lines.append("| query | competitor exec ms | linkrs exec ms | ratio | rows match |")
    lines.append("|---|---|---|---|---|")
    for name in names:
        if name in skipped:
            lines.append("| %s | N/A | N/A | N/A | skip |" % name)
            continue
        left = other.get(name, {})
        if not left:
            candidates = other_suffix.get(name.split("/")[-1], [])
            if len(candidates) == 1:
                left = other[candidates[0]]
        right = linkrs.get(name, {})
        lms = float(left.get("exec_ms", 0.0) or 0.0)
        rmd = float(right.get("exec_ms", 0.0) or 0.0)
        ratio = (rmd / lms) if lms > 0 else 0.0
        mark = " **>20%**" if ratio > 0 and abs(ratio - 1.0) >= 0.2 else ""
        match = right.get("status", "?")
        if "match" in left:
            match = str(left.get("match"))
        lines.append(
            "| %s | %.3f | %.3f | %.3f%s | %s |" % (name, lms, rmd, ratio, mark, match)
        )
    with open(args.out, "w", encoding="utf-8") as handle:
        handle.write("\n".join(lines) + "\n")
    print("wrote %s (%d queries)" % (args.out, len(names)))


if __name__ == "__main__":
    main()
