#!/usr/bin/env python3
"""Prints the rows of `run.sh` as a table: the median of the repeats, with the lowest and highest beside it."""

import csv
import os
import statistics
import sys

COLUMNS = ["p50_us", "p99_us", "probe_p50_us", "probe_p99_us", "server_cpu_percent", "server_cpu_us_per_op", "server_peak_kib"]

out = sys.argv[1]
stem = out.removesuffix(".tsv")
if os.path.exists(f"{stem}.refused.tsv"):
    sys.exit(f"runs were refused: see {stem}.refused.tsv")
with open(f"{stem}.env") as lines:
    facts = [line.rstrip("\n").split("=", 1) for line in lines]
session = dict(facts)
if "finished" not in session:
    sys.exit("the session did not finish")

expected = set()
words = session["cases"].split()
for name, value in facts:
    if name == "server":
        label, shapes, _ = value.split(" ")
        shapes = shapes.removeprefix("shapes=")
        for shape, rate in zip(words[::2], words[1::2]):
            if shapes == "all" or shape in shapes.split(","):
                expected.add((shape, int(rate), label))

runs = {}
with open(out, newline="") as rows:
    for row in csv.DictReader(rows, delimiter="\t"):
        key = (row["shape"], int(row["rate"]), row["server"])
        runs.setdefault(key, []).append(row)
if set(runs) != expected or any(len(rows) != int(session["repeats"]) for rows in runs.values()):
    sys.exit("some runs are missing")

print("| Shape | Rate | Server | " + " | ".join(COLUMNS) + " |")
print("| --- | ---: | --- |" + " ---: |" * len(COLUMNS))
for (shape, rate, server), rows in sorted(runs.items()):
    cells = []
    for column in COLUMNS:
        values = [float(row[column]) for row in rows]
        median, low, high = statistics.median(values), min(values), max(values)
        cells.append(f"{median:,.4g} ({low:,.4g} to {high:,.4g})" if median < 1000 else f"{median:,.0f} ({low:,.0f} to {high:,.0f})")
    print(f"| {shape} | {rate} | {server} | " + " | ".join(cells) + " |")
