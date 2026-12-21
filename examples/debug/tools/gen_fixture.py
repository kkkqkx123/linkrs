#!/usr/bin/env python3
"""Generate the beyond-memory fixture CSVs (person/knows) deterministically.

Presets (vertices/edges):
  s  10k / 100k      unit and regression scale
  g  200k / 1M       legacy pre-check G fixture (default, seed 424242)
  m  500k / 5M       next-phase M fixture for budget-open and recovery

Explicit --vertices/--edges override the preset counts. Edge pairs are
deduplicated on an encoded 64-bit key (src * nv + dst); the written row
counts are asserted against the requested counts and recorded in
fixture-meta.json next to the CSVs.

After generation, import with linkrs-bench (CHECKPOINT in the cypher
script produces the baseline), then optionally append an uncheckpointed
WAL tail with the wal_tail tool (examples/debug/src/bin/wal_tail.rs).
"""
import json
import os
import random
import sys

PRESETS = {
    "s": (10_000, 100_000),
    "g": (200_000, 1_000_000),
    "m": (500_000, 5_000_000),
}


def parse_args(argv):
    out_dir = None
    preset = "g"
    nv = None
    ne = None
    seed = 424242
    i = 1
    while i < len(argv):
        arg = argv[i]
        if arg == "--preset":
            preset = argv[i + 1]
            i += 2
        elif arg == "--vertices":
            nv = int(argv[i + 1])
            i += 2
        elif arg == "--edges":
            ne = int(argv[i + 1])
            i += 2
        elif arg == "--seed":
            seed = int(argv[i + 1])
            i += 2
        elif arg.startswith("--"):
            raise SystemExit(f"unknown option {arg}")
        else:
            out_dir = arg
            i += 1
    if out_dir is None:
        raise SystemExit("usage: gen_fixture.py <out_dir> [--preset s|g|m] "
                         "[--vertices N] [--edges M] [--seed S]")
    if preset not in PRESETS:
        raise SystemExit(f"unknown preset {preset!r}, expected one of {sorted(PRESETS)}")
    pnv, pne = PRESETS[preset]
    return out_dir, preset, nv or pnv, ne or pne, seed


def main():
    out_dir, preset, nv, ne, seed = parse_args(sys.argv)
    os.makedirs(out_dir, exist_ok=True)
    rng = random.Random(seed)

    with open(os.path.join(out_dir, "person.csv"), "w") as f:
        for i in range(nv):
            f.write(f"{i}\n")

    edges = set()
    for dst in range(1, 11):
        edges.add(dst)  # src=0 encoded as 0 * nv + dst
    while len(edges) < ne:
        src = rng.randrange(nv)
        dst = rng.randrange(nv)
        if src == dst:
            continue
        edges.add(src * nv + dst)

    assert len(edges) == ne, f"edge generation drift: {len(edges)} != {ne}"
    with open(os.path.join(out_dir, "knows.csv"), "w") as f:
        for key in sorted(edges):
            f.write(f"{key // nv},{key % nv}\n")

    meta = {
        "preset": preset,
        "vertices": nv,
        "edges": len(edges),
        "seed": seed,
    }
    with open(os.path.join(out_dir, "fixture-meta.json"), "w") as f:
        json.dump(meta, f, indent=2)
        f.write("\n")
    print(f"wrote {nv} vertices, {len(edges)} edges (preset={preset}, seed={seed}) to {out_dir}")


if __name__ == "__main__":
    main()
