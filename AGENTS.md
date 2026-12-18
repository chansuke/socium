# Working on Socium

Use the [feature map](docs/feature-map.md) names in commits and pull requests.
For core dependency or API changes, consult the [architecture guide](docs/architecture.md).
Resolve architecture and lint failures in the implementation. Capture bug fixes
and review findings in a type, lint, test, or [verification checklist](docs/verification.md)
item. Reserve this file for decisions those checks cannot express.

## Verification

Run `scripts/verify` before reporting a change complete. Read
`target/verify/summary.md` and check each item it lists.

- For TUI changes, run `scripts/verify tui` and inspect the frames. Add a
  scenario in `crates/tui/scenarios/` for new behavior.
- For tool or approval state changes, run `scripts/verify diagrams`.
- For changes to `flake.nix`, `Cargo.lock`, `*.example`, or tests that read
  files or start processes, run `scripts/verify full`.

Commit inside `nix develop` so pre-commit uses the pinned toolchain.
