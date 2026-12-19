#!/usr/bin/env python3
"""Generate the small G fixture (200k vertices / 1M edges) as LJ-layout CSVs."""
import os
import random
import sys

out_dir = sys.argv[1]
os.makedirs(out_dir, exist_ok=True)
rng = random.Random(424242)
nv = 200_000
ne = 1_000_000

with open(os.path.join(out_dir, "person.csv"), "w") as f:
    for i in range(nv):
        f.write(f"{i}\n")

edges = set()
for dst in range(1, 11):
    edges.add((0, dst))
while len(edges) < ne:
    src = rng.randrange(nv)
    dst = rng.randrange(nv)
    if src == dst:
        continue
    edges.add((src, dst))

with open(os.path.join(out_dir, "knows.csv"), "w") as f:
    for src, dst in sorted(edges):
        f.write(f"{src},{dst}\n")

print(f"wrote {nv} vertices, {len(edges)} edges to {out_dir}")
