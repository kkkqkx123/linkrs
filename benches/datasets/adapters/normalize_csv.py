"""Normalize external CSVs into the dialect linkrs-bench COPY accepts.

Two normalizations, both semantics-preserving for the parity datasets:

- datetime: SNB timestamps use ISO-8601 (`2010-02-14T15:32:10.447+0000`)
  while the engine accepts space-separated datetimes
  (`2010-02-14 15:32:10.447`). All SNB times are UTC, so replacing the
  `T` separator and dropping the zero offset loses nothing. Only the
  columns named on the command line are touched; free-text columns such
  as post content are never rewritten.
- headerless: files without a header row gain none here; HEADER false
  imports are handled by linkrs-bench directly. This script never adds
  or removes columns.

Usage:
    python normalize_csv.py --csv-dir DIR --date-cols birthday,creationDate,joinDate
"""
import argparse
import os


def normalize_value(value):
    text = value.strip()
    if "T" in text:
        date_part, _, rest = text.partition("T")
        for suffix in ("+0000", "-0000", "Z", "+00:00", "-00:00"):
            if rest.endswith(suffix):
                rest = rest[: -len(suffix)]
                break
        return date_part + " " + rest
    return value


def normalize_file(path, date_indices):
    if not date_indices:
        return 0
    with open(path, "r", encoding="utf-8", errors="replace") as handle:
        header = handle.readline()
        if not header:
            return 0
        rows = handle.readlines()
    changed = 0
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(header)
        for row in rows:
            line = row.rstrip("\n")
            if not line:
                continue
            cells = line.split("|")
            for index in date_indices:
                if index < len(cells):
                    fixed = normalize_value(cells[index])
                    if fixed != cells[index]:
                        cells[index] = fixed
                        changed += 1
            handle.write("|".join(cells) + "\n")
    return changed


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--csv-dir", required=True)
    parser.add_argument("--date-cols", default="birthday,creationDate,joinDate")
    args = parser.parse_args()
    wanted = set(args.date_cols.split(","))
    total = 0
    for name in sorted(os.listdir(args.csv_dir)):
        if not name.endswith(".csv"):
            continue
        path = os.path.join(args.csv_dir, name)
        with open(path, "r", encoding="utf-8", errors="replace") as handle:
            header = handle.readline().rstrip("\n").split("|")
        indices = [i for i, col in enumerate(header) if col in wanted]
        if indices:
            total += normalize_file(path, indices)
            print("normalized %s columns %s" % (name, indices))
    print("done, %d cells rewritten" % total)


if __name__ == "__main__":
    main()
