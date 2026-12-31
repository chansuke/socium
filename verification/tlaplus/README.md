# Browser: attached tab ownership

ADR 27 limits Socium to pages it opened and pages opened by those pages.
A browser-wide CDP auto-attach notification can precede the response to
`Target.createTarget`. Its URL and lack of an opener do not identify its creator.

`AttachedOwnership.tla` models one explicit createTarget operation, one
Socium root target and two user root targets, one fresh session per target.
`Attach` and `Reply` may happen in either order; a reply identifies the Socium
target alone. `Detach`, `Abort`, `Finish` and late attachments model session
closure, a failed/no response or cancellation/deadline, success, and events
after completion. `configured` records historical setup effects, including a
transient false positive. `Legacy.cfg` must violate `NoUserSetup`; `Fixed.cfg`
checks all seven invariants (types, ownership, no setup before confirmation,
deferred-only-while-waiting, no pending candidates after completion, disjoint
candidate/effect sets, and correlation of a live confirmed root).

`Legacy` is the old expects_tab/URL heuristic, not an executable application.
The model abstracts the transitions protected by the Rust world mutex. It
does not model the CDP wire transport, arbitrary opener graphs, session
duplication, other connection generations, or prove eventual replies. The
Rust regression tests in `browser/attached.rs` exercise the actual listener
and command-response routing (including failure, timeout and duplicate
events) using a deterministic WebSocket peer, without a Chrome installation.

Run both the fixed model and the required legacy counterexample:

```sh
nix shell --inputs-from . nixpkgs#jdk21 nixpkgs#curl --command \
  bash verification/tlaplus/check.sh
```

Alternatively use Java 17+ and curl directly. To reuse a local copy of the
official v1.8.0 jar, set `TLA2TOOLS_JAR`; the same SHA-256 check still applies.
The model checker never runs a jar with an unverified checksum.

CI runs this in its required aggregation even when the other build jobs can
reuse a previous result.
