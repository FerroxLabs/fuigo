#!/usr/bin/env python3
"""Fail if a Windows exe embeds an 8.3 short-name path component (e.g. RUNNER~1, AWS-LC~2.0).

Short names come from GetShortPathNameW (aws-lc-sys hands cl.exe its source dir that way) and
their ~N follows unpack order, so an exe carrying one is not byte-reproducible across runs.

    check-no-short-names.py <exe>   exit 0 clean, 1 short names found, 2 usage/IO error
"""
import re
import sys

ASCII_RUN = re.compile(rb"[\x20-\x7e]{4,}")  # what `strings` would show
SHORT = re.compile(rb"\\[^\\/]{1,6}~[0-9]{1,2}(?:\.[^\\/]{0,3})?[\\/]")


def short_names(data):
    return [m.group(0) for run in ASCII_RUN.finditer(data) for m in SHORT.finditer(run.group(0))]


def main(argv):
    if len(argv) != 2:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    try:
        data = open(argv[1], "rb").read()
    except OSError as e:
        print("check-no-short-names: %s" % e, file=sys.stderr)
        return 2
    hits = short_names(data)
    print("short-name components: %d" % len(hits))
    for h in sorted(set(hits))[:20]:
        print("  " + h.decode("ascii"))
    if hits:
        print("::error::%s embeds 8.3 short-name paths; build with CARGO_HOME/TEMP on a drive with 8dot3 disabled" % argv[1])
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
