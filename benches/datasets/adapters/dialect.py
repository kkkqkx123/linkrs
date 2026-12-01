"""Ladybug Cypher to Linkrs dialect adapter.

Mechanical replacements only. Query semantics must not be hand edited here;
anything that cannot be translated goes to the dataset skip list instead.
"""
import re


def translate_query(text):
    """Translate one Ladybug query string to Linkrs syntax."""
    out = text
    # Reserved word collision: Linkrs lexes COMMENT as a keyword.
    out = re.sub(r"\bComment\b", "Comment_", out)
    # Ladybug spelling for weighted shortest path.
    out = re.sub(
        r"\*\s*ALL\s+WSHORTEST\s*\(\s*(\w+)\s*\)",
        r"*WEIGHTED(\1)",
        out,
        flags=re.IGNORECASE,
    )
    # Function name normalizations.
    out = re.sub(r"\bSIZE\s*\(", "size(", out, flags=re.IGNORECASE)
    out = re.sub(r"\bREGEXP_REPLACE\s*\(", "regexp_replace(", out, flags=re.IGNORECASE)
    # timestamp()/datetime() spellings converge on timestamp().
    out = re.sub(r"\bdatetime\s*\(", "timestamp(", out, flags=re.IGNORECASE)
    # concat() is accepted as-is; string concatenation with + is preserved.
    return out


def translate_schema(text):
    """Translate Ladybug DDL lines to Linkrs DDL lines."""
    out = []
    for line in text.splitlines():
        stripped = line.strip()
        upper = stripped.upper()
        if upper.startswith("CREATE NODE TABLE"):
            name = stripped.split()[3]
            cols = stripped[stripped.index("("):]
            out.append("CREATE TAG IF NOT EXISTS %s%s;" % (name, cols))
        elif upper.startswith("CREATE REL TABLE"):
            out.append("-- MANUAL: add explicit FROM tag TO tag for Linkrs: " + stripped)
        else:
            out.append(line)
    return "\n".join(out)


def parse_benchmark_file(path):
    """Parse both ---- blocks and upstream -NAME/-QUERY markers."""
    with open(path, encoding="utf-8") as handle:
        text = handle.read()
    blocks = {}
    key = None
    for line in text.splitlines():
        if line.startswith("----"):
            key = line[4:].strip()
            blocks[key] = []
        elif line.startswith("-NAME"):
            key = "name"
            blocks[key] = [line[len("-NAME"):].strip()]
            key = None
        elif line.startswith("-QUERY"):
            key = "query"
            blocks[key] = [line[len("-QUERY"):].strip()]
        elif line.startswith("-PRERUN"):
            blocks["prerun"] = [line[len("-PRERUN"):].strip()]
            key = None
        elif line.startswith("---- ") and line[5:].strip().isdigit():
            blocks["expected_count"] = [line[5:].strip()]
            key = "expected"
            blocks[key] = []
        elif key is not None:
            blocks[key].append(line)
    return {
        "name": "\n".join(blocks.get("name", [])).strip(),
        "query": translate_query("\n".join(blocks.get("query", [])).strip()),
        "prerun": "\n".join(blocks.get("prerun", [])).strip(),
        "expected": "\n".join(blocks.get("expected", [])).strip(),
    }
