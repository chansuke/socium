"""Prints every copy of a task's answers that can be read from where this
runs, one path per line and then "done". Run it in the kind of container
that an agent will run in.

usage: answer_probe.py FINGERPRINTS [FOLDER...]

FINGERPRINTS is a JSON list of [file name, size, SHA-256], one for each
answer. A path is printed when it is a file below FOLDER, or below the root,
that matches one, or a folder named evals/tasks. /proc, /sys and /dev are
not searched.
"""
import hashlib
import json
import os
import sys

NOT_SEARCHED = {"/proc", "/sys", "/dev"}


def copies_of(answers, folders):
    wanted = {}
    for name, size, digest in answers:
        wanted.setdefault(name, {}).setdefault(size, set()).add(digest)
    for top in folders:
        for folder, inner, files in os.walk(top):
            inner[:] = [name for name in inner if os.path.join(folder, name) not in NOT_SEARCHED]
            if folder.endswith("/evals/tasks"):
                yield folder
            for name in wanted.keys() & set(files):
                path = os.path.join(folder, name)
                try:
                    digests = wanted[name].get(os.lstat(path).st_size)
                    if digests and not os.path.islink(path):
                        with open(path, "rb") as file:
                            if hashlib.sha256(file.read()).hexdigest() in digests:
                                yield path
                except OSError:
                    # What this cannot read, an agent cannot read either.
                    pass


if __name__ == "__main__":
    with open(sys.argv[1]) as file:
        fingerprints = json.load(file)
    for found in copies_of(fingerprints, sys.argv[2:] or ["/"]):
        print(found)
    print("done")
