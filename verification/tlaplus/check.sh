#!/usr/bin/env bash
# Use the same authenticated TLC release in CI and locally.
set -euo pipefail

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
jar="$work/tla2tools.jar"
# v1.8.0's tla2tools.jar asset digest from the official GitHub release.
# Keep a pinned digest even if the release asset is replaced.
version=1.8.0
digest=649f217632db06cd5ae2f6e4fc82a0ea0872e6471f7b6b59fe19a3e02db5abdf
if [[ -n "${TLA2TOOLS_JAR:-}" ]]; then
  cp -- "$TLA2TOOLS_JAR" "$jar"
else
  curl --fail --silent --show-error --location --retry 3 \
    --proto '=https' --proto-redir '=https' \
    "https://github.com/tlaplus/tlaplus/releases/download/v${version}/tla2tools.jar" \
    --output "$jar"
fi
printf '%s  %s\n' "$digest" "$jar" | sha256sum --check --strict
cp -- "$source_dir"/{AttachedOwnership.tla,Fixed.cfg,Legacy.cfg} "$work/"
cd "$work"
tlc=(java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers 1)
"${tlc[@]}" -config Fixed.cfg AttachedOwnership.tla

# Check that the invariant really detects the original bug. Do not treat
# an arbitrary TLC failure (such as a parse error) as a counterexample.
status=0
"${tlc[@]}" -config Legacy.cfg AttachedOwnership.tla >legacy.log 2>&1 || status=$?
cat legacy.log
if [[ $status != 12 ]] || ! grep -Fxq 'Error: Invariant NoUserSetup is violated.' legacy.log; then
  echo "Expected the legacy ownership invariant to fail (TLC status 12)." >&2
  exit 1
fi
