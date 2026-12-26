"""Writes THIRD-PARTY.md: every crate the engine is built from, and its licence.

    python3 tools/licences.py        (in the engine folder; needs cargo)

Crates used only to build (build scripts) or only by the tests are left
out: they are not part of what is shipped.
"""
import collections
import json
import subprocess
import sys

# Licences that ask for nothing beyond keeping their notice, and the one the
# engine itself is under. Anything else stops this script, to be looked at.
KNOWN = {
    "MIT", "Apache-2.0", "BSD-3-Clause", "BSD-2-Clause", "ISC", "Zlib", "0BSD", "Unlicense",
    "Unicode-3.0", "MPL-2.0", "Apache-2.0 WITH LLVM-exception",
}


# Crates kept in vendor/ whose licence is not a standard one: what to
# call it here. Its conditions are set out at the top of the list.
OWN_TERMS = {
    "rustyamp-fdk-aac": "Fraunhofer FDK AAC licence (`vendor/fdk-aac-decoder/fdk/NOTICE`); only with the `fdk-aac` feature",
}


def shipped(platform):
    # With the optional FDK decoder, so that it is listed.
    cmd = ["cargo", "metadata", "--format-version", "1", "--features", "fdk-aac"]
    if platform:
        cmd += ["--filter-platform", platform]
    meta = json.loads(subprocess.run(cmd, capture_output=True, text=True, check=True).stdout)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    found = set()

    def walk(node):
        for dep in nodes[node]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]) and dep["pkg"] not in found:
                found.add(dep["pkg"])
                walk(dep["pkg"])

    walk(meta["resolve"]["root"])
    return {(packages[i]["name"], packages[i]["version"]): packages[i] for i in found}


def terms(licence):
    return [t for t in licence.replace("/", " OR ").replace("(", " ").replace(")", " ").split() if t not in ("OR", "AND", "WITH")]


def main():
    linux = shipped("x86_64-unknown-linux-gnu")
    everywhere = shipped(None)
    odd = []
    lines = [
        "# Third-party code",
        "",
        "What RustyAmp is built from, besides itself (MPL-2.0). Written by `tools/licences.py`; do not edit.",
        "",
        "With one exception, every licence here is either permissive (keep the notice) or the MPL-2.0, which",
        "RustyAmp is under too.",
        "",
        "The exception is the decoder for HE-AAC and for AAC in 6.1 and 7.1: Fraunhofer's FDK AAC library, built",
        "from the unchanged source in `vendor/fdk-aac-decoder/fdk` only when the `fdk-aac` feature is turned on;",
        "it is off by default, and a build without it contains none of it. Its licence (`vendor/fdk-aac-decoder/fdk/NOTICE`) allows use and redistribution, in source",
        "or built, without fees, on these conditions:",
        "",
        "* the full licence text goes with the source, and with anything built from it, in its documentation;",
        "* whoever is given something built from it can have the library's source, free of charge;",
        "* a changed copy says that it is changed, when, and calls itself a third-party modified version;",
        "* Fraunhofer's name is not used to promote what is built with it.",
        "",
        "It grants **no patent licence**: it says the software may only be used where the patents on AAC are",
        "licensed, which is for whoever ships it to see to. For that reason some distributors (Debian, Fedora)",
        "do not class it as free software. Without it HE-AAC plays without the upper half of its spectrum or is",
        "refused, and AAC in 6.1 or 7.1 does not play.",
        "",
        "The Opus decoder is the reference C library (BSD-3-Clause), built from the source that `opusic-sys` carries.",
        "On Linux the audio device is reached through the system's ALSA library (LGPL-2.1), linked at run time, not built in.",
        "",
    ]
    for title, crates in (
        ("On Linux", linux),
        ("In addition on other systems (Android, Apple, Windows)", {k: v for k, v in everywhere.items() if k not in linux}),
    ):
        by = collections.defaultdict(list)
        for (name, version), p in sorted(crates.items()):
            if name in OWN_TERMS:
                by[OWN_TERMS[name]].append(f"{name} {version}")
                continue
            licence = p.get("license") or "see the crate"
            by[licence].append(f"{name} {version}")
            if not p.get("license") or any(t not in KNOWN for t in terms(licence)):
                odd.append(f"{name} {version}: {licence}")
        lines += [f"## {title}", "", f"{len(crates)} crates.", "", "| Licence | Crates |", "| --- | --- |"]
        for licence, names in sorted(by.items(), key=lambda kv: (-len(kv[1]), kv[0])):
            lines.append(f"| {licence} | {', '.join(names)} |")
        lines.append("")
    open("THIRD-PARTY.md", "w").write("\n".join(lines))
    print(f"{len(linux)} crates on Linux, {len(everywhere) - len(linux)} more elsewhere")
    if odd:
        print("to be looked at:")
        for o in odd:
            print("  " + o)
        sys.exit(1)


main()
