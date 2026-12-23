"""compare.py <prove -v log> <known list> [--write]: pjdfstest's failures against the known list.

A failure is a `not ok` that is not marked TODO (prove counts those as
passes: they are Linux's own known deviations). The list is one
`<test file> <subtest>` per line. Exit 1 if anything fails that the list
does not have; what it has that now passes is named, to be taken off.
With --write, the list is rewritten from the log instead.

One failure is accepted wherever it falls: a new file's inode number giving
way, once, to the one the Mac gave it (docs/architecture.md, "The guest is not
made to wait for APFS"). When that happens depends on what else is going on,
so no list of subtests can hold it. Any other change of number is a failure.
"""

import re
import sys


# The temporary numbers: `TEMPORARY_INO` in crates/lighter-fs/src/inode.rs.
TEMPORARY = range(1 << 52, 1 << 53)


def number_settled(line, settled):
    """Whether all that is wrong is a temporary number replaced by the Mac's,
    and by the same one each time (`settled`: what each has become)."""
    compared = re.search(r"expected (\S+), got (\S+)$", line)
    if not compared:
        return False
    was, now = (side.split(",") for side in compared.groups())
    changed = [pair for pair in zip(was, now) if pair[0] != pair[1]]
    if len(was) != len(now) or len(changed) != 1:
        return False
    before, after = changed[0]
    if not (before.isdigit() and after.isdigit() and int(before) in TEMPORARY):
        return False
    return int(after) < TEMPORARY.start and settled.setdefault(before, after) == after


def failures(log):
    found, current, settled, accepted = set(), None, {}, 0
    for line in open(log, errors="replace"):
        file = re.match(r"/opt/pjdfstest/tests/(\S+) \.\.", line)
        if file:
            current, settled = file.group(1), {}
            continue
        failed = re.match(r"not ok (\d+)", line)
        if failed and current and "# TODO" not in line:
            if number_settled(line.strip(), settled):
                accepted += 1
            else:
                found.add((current, int(failed.group(1)), line.strip()[:160]))
    return found, accepted


def main():
    log, known_path = sys.argv[1], sys.argv[2]
    found, accepted = failures(log)
    if "--write" in sys.argv:
        with open(known_path, "w") as out:
            out.write("# pjdfstest subtests a shared folder fails by design; see m21-posix.sh.\n")
            for file, n, _ in sorted(found):
                out.write(f"{file} {n}\n")
        print(f"wrote {len(found)} known failures")
        return 0
    known = set()
    for line in open(known_path):
        if line.strip() and not line.startswith("#"):
            file, n = line.split()
            known.add((file, int(n)))
    if not any(re.match(r"/opt/pjdfstest/tests/", l) for l in open(log, errors="replace")):
        print("pjdfstest did not run")
        return 1
    new = sorted((f, n, line) for f, n, line in found if (f, n) not in known)
    fixed = sorted(known - {(f, n) for f, n, _ in found})
    if new:
        print(f"{len(new)} pjdfstest subtests fail that did not ({len(found)} failing, {len(known)} known)")
        for f, n, line in new:
            print(f"new {f} {n}: {line}")
    else:
        print(f"pjdfstest fails only what it failed before: {len(found)} subtests, all on the known list")
    if accepted:
        print(f"settled: {accepted} subtests saw a new file's temporary inode number become the Mac's")
    for f, n in fixed:
        print(f"fixed {f} {n} now passes; take it off the known list")
    return 1 if new else 0


sys.exit(main())
