#!/usr/bin/env bash
# Set up `ci-shell`, which runs a command in the flake's `ci` dev shell.
#
# usage: ci-shell.sh create|restore DIR
#
# `create` evaluates the flake and fills DIR with
#   store/        the shell's packages, as a Nix binary cache
#   env.sh        the shell's environment, from `nix print-dev-env`
#   shell         the store path of the shell
#   bin/ci-shell  runs its arguments in that environment
# `restore` puts the packages of such a DIR into the Nix store.
set -euo pipefail

action=$1
dir=$2

case $action in
  create)
    mkdir -p "$dir/bin"
    profile=$(mktemp -d)/ci-shell
    nix print-dev-env .#ci --profile "$profile" >"$dir/env.sh"
    readlink -f "$profile" >"$dir/shell"
    cat >"$dir/bin/ci-shell" <<'EOF'
#!/usr/bin/env bash
command=("$@")
source "$(dirname "$(dirname "$(readlink -f "$0")")")/env.sh"
exec "${command[@]}"
EOF
    chmod +x "$dir/bin/ci-shell"
    # Quick to write and to unpack; the download is fast either way.
    nix copy --to "file://$dir/store?compression=zstd&compression-level=3&parallel-compression=true" "$(<"$dir/shell")"
    ;;
  restore)
    # What this repository built itself has no signature to check. Only main
    # and the pull request's own runs can have saved DIR, as with the
    # compiled dependencies.
    nix copy --no-check-sigs --from "file://$dir/store" "$(<"$dir/shell")"
    ;;
  *)
    echo "usage: ci-shell.sh create|restore DIR" >&2
    exit 2
    ;;
esac
