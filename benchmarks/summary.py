#!/usr/bin/env python3
"""Prints the rows of `run.sh` as a table: the median of the repeats, with the lowest and highest beside it."""

import csv
import statistics
import sys

COLUMNS = ["per_s", "p50_us", "p99_us", "server_cpu_us_per_op", "server_peak_kib"]

runs = {}
with open(sys.argv[1], newline="") as rows:
    for row in csv.DictReader(rows, delimiter="\t"):
        if row["errors"] != "0":
            sys.exit(f"a row has errors: {row}")
        key = (row["shape"], int(row["connections"]), row["server"])
        runs.setdefault(key, []).append(row)

if len({len(rows) for rows in runs.values()}) != 1:
    sys.exit("the cases were not all repeated the same number of times")

print("| Shape | Connections | Server | " + " | ".join(COLUMNS) + " |")
print("| --- | ---: | --- |" + " ---: |" * len(COLUMNS))
for (shape, connections, server), rows in sorted(runs.items()):
    cells = []
    for column in COLUMNS:
        values = [float(row[column]) for row in rows]
        median, low, high = statistics.median(values), min(values), max(values)
        cells.append(f"{median:,.4g} ({low:,.4g} to {high:,.4g})" if median < 1000 else f"{median:,.0f} ({low:,.0f} to {high:,.0f})")
    print(f"| {shape} | {connections} | {server} | " + " | ".join(cells) + " |")
