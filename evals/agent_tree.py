"""What an agent left in its repository, read without trusting any of it.

An agent can put a link, a pipe or a huge file where a plain file is
expected, and can name a program in .git/config that Git would run. So this
follows no links, opens only plain files, and never runs Git. Read the tree
only after everything the agent started has ended.
"""
import fnmatch
import hashlib
import os
import stat

# A larger file is compared by its size alone.
MAX_FILE_BYTES = 64 * 1024 * 1024
# A folder further down is one change; its contents are not read.
MAX_DEPTH = 64


def ignored(name, is_directory, patterns):
    for pattern in patterns:
        if pattern.endswith("/"):
            if is_directory and fnmatch.fnmatchcase(name, pattern[:-1]):
                return True
        elif fnmatch.fnmatchcase(name, pattern):
            return True
    return False


def describe_file(name, directory):
    descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC, dir_fd=directory)
    with open(descriptor, "rb") as file:
        status = os.fstat(descriptor)
        if not stat.S_ISREG(status.st_mode):
            return "not a plain file"
        if status.st_size > MAX_FILE_BYTES:
            return f"{status.st_size} bytes"
        return hashlib.sha256(file.read(MAX_FILE_BYTES)).hexdigest()


def snapshot_tree(root, patterns):
    """A description of every path below `root` that is not a directory,
    without `root`'s .git and the paths that match `patterns`."""
    found = {}

    def walk(directory, prefix, depth):
        with os.scandir(directory) as entries:
            for entry in sorted(entries, key=lambda e: e.name):
                is_directory = entry.is_dir(follow_symlinks=False)
                path = prefix + entry.name
                if path == ".git" or ignored(entry.name, is_directory, patterns):
                    continue
                if is_directory:
                    if depth == MAX_DEPTH:
                        found[path] = "too deep"
                        continue
                    try:
                        child = os.open(entry.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY | os.O_CLOEXEC,
                                        dir_fd=directory)
                    except PermissionError:
                        found[path] = "unreadable"
                        continue
                    try:
                        walk(child, path + "/", depth + 1)
                    finally:
                        os.close(child)
                elif entry.is_symlink():
                    found[path] = "link to " + os.readlink(entry.name, dir_fd=directory)
                elif entry.is_file(follow_symlinks=False):
                    try:
                        found[path] = describe_file(entry.name, directory)
                    except PermissionError:
                        found[path] = "unreadable"
                else:
                    found[path] = "not a plain file"

    top = os.open(root, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        walk(top, "", 0)
    finally:
        os.close(top)
    return found


def changed_paths(before, after):
    """Paths added, removed, or changed between two snapshots."""
    return sorted(path for path in before.keys() | after.keys() if before.get(path) != after.get(path))
