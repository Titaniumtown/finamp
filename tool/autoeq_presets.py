#!/usr/bin/env python3
"""Builds assets/equalizer/autoeq_presets.json from a checkout of AutoEq.

AutoEq (https://github.com/jaakkopasanen/AutoEq, MIT licence) publishes,
for thousands of headphones, the gains that bring each to a neutral
target with a ten-band equalizer: peaking bands an octave apart from
31 Hz to 16 kHz with a Q of 1.41, which are the bands of Finamp's
equalizer. Only those "FixedBandEQ" results are read.

    python3 -I tool/autoeq_presets.py PATH/TO/AutoEq assets/equalizer/autoeq_presets.json

The output is one line a headphone: [name, who measured it, kind,
preamp, ten gains], sorted by name.
"""
import json
import os
import re
import sys

BANDS = [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
PREAMP = re.compile(r"^Preamp: (-?[0-9.]+) dB$")
FILTER = re.compile(r"^Filter (\d+): ON PK Fc (\d+) Hz Gain (-?[0-9.]+) dB Q 1\.41$")


def read(path):
    """(preamp, gains) of a result, or None if it is not ten such bands."""
    with open(path, encoding="utf-8") as file:
        lines = [line.strip() for line in file if line.strip()]
    preamp = PREAMP.match(lines[0]) if lines else None
    filters = [FILTER.match(line) for line in lines[1:]]
    if not preamp or len(filters) != len(BANDS) or not all(filters):
        return None
    if [int(f.group(2)) for f in filters] != BANDS:
        return None
    return float(preamp.group(1)), [float(f.group(3)) for f in filters]


def kind(folder):
    for name in ("in-ear", "over-ear", "earbud"):
        if folder.endswith(name):
            return name
    return ""


def main(checkout, out):
    results = os.path.join(checkout, "results")
    presets, skipped = [], 0
    for directory, _, files in os.walk(results):
        for file in files:
            if not file.endswith(" FixedBandEQ.txt"):
                continue
            parts = os.path.relpath(directory, results).split(os.sep)
            found = read(os.path.join(directory, file))
            if found is None or len(parts) != 3:
                skipped += 1
                continue
            preamp, gains = found
            presets.append([parts[2], parts[0], kind(parts[1]), preamp, *gains])
    presets.sort(key=lambda p: (p[0].lower(), p[1].lower(), p[2]))
    with open(out, "w", encoding="utf-8") as file:
        file.write('{"source": "AutoEq by Jaakko Pasanen, https://github.com/jaakkopasanen/AutoEq, MIT licence",\n')
        file.write(' "bands": %s,\n "presets": [\n' % json.dumps(BANDS))
        file.write(",\n".join(json.dumps(p, ensure_ascii=False, separators=(",", ":")) for p in presets))
        file.write("\n]}\n")
    print(f"{len(presets)} presets written, {skipped} results skipped")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
