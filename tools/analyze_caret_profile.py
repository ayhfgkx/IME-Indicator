#!/usr/bin/env python3
"""Summarize opt-in caret samples from an existing log without modifying it."""
import argparse
import collections
import math


def samples(lines):
    for line in lines:
        if "[caret-profile] " not in line:
            continue
        try:
            fields = dict(item.split("=", 1) for item in line.split("[caret-profile] ", 1)[1].split())
            phase = fields["phase"]
            exe = bytes.fromhex(fields["exe_hex"]).decode("utf-8") or "<unknown>"
            us = int(fields["us"])
            hit, valid = fields["hit"], fields["valid"]
            if phase not in ("A", "B") or us < 0 or hit not in ("true", "false") or valid not in ("true", "false"):
                raise ValueError("invalid field")
            yield phase, exe, us, hit == "true", valid == "true"
        except (KeyError, ValueError, UnicodeDecodeError) as exc:
            raise ValueError(f"malformed caret-profile record: {line.rstrip()}") from exc


def summarize(lines):
    groups = collections.defaultdict(list)
    for phase, exe, us, hit, valid in samples(lines):
        groups[phase, exe].append((us, hit, valid))
    for (phase, exe), rows in sorted(groups.items()):
        values = sorted(row[0] for row in rows)
        percentile = lambda p: values[math.ceil(p * len(values)) - 1]
        invalid = sum(not row[2] for row in rows)
        misses = sum(not row[1] for row in rows)
        print(f"phase={phase} exe={exe!r} n={len(rows)} p50_us={percentile(.50)} "
              f"p95_us={percentile(.95)} p99_us={percentile(.99)} "
              f"invalid={invalid}/{len(rows)} ({invalid / len(rows):.1%}) "
              f"miss={misses}/{len(rows)} ({misses / len(rows):.1%})")
    if not groups:
        print("No caret-profile samples found.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", help="path to an existing log file")
    args = parser.parse_args()
    with open(args.log, encoding="utf-8") as source:
        summarize(source)


if __name__ == "__main__":
    main()
