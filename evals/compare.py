#!/usr/bin/env python3
"""Compares two run.py result files without claiming more than they show.

A side is only called better on a task, or overall, when the 95% Wilson
intervals of the two pass rates do not overlap; anything else is reported as
no clear difference, with the run counts. Tasks run on one side only are
listed as not compared, and tasks whose files differ between the runs are
refused. A controlled comparison must hold the model, budget, and per-run cost cap
fixed; a defaults comparison lets them differ and says so.

usage: compare.py A.jsonl B.jsonl
"""
import json
import math
import statistics
import sys

Z = 1.96
# What a controlled comparison must hold fixed between the two sides.
CONTROLLED = ("model", "budget_usd", "max_cost_usd", "config_sha256", "models_sha256")


def load(path):
    manifest, results, halted, excluded = None, [], [], []
    with open(path) as f:
        for line in f:
            record = json.loads(line)
            kind = record.get("type")
            if kind == "manifest":
                manifest = record
            elif kind == "result":
                results.append(record)
            elif kind == "halted":
                halted.append(record["reason"])
            elif kind == "excluded":
                excluded.append(record["reason"])
    if manifest is None:
        raise SystemExit(f"{path}: no manifest; rerun it with this run.py")
    return manifest, results, halted, excluded


def wilson(passed, runs):
    if runs == 0:
        return (0.0, 1.0)
    p = passed / runs
    centre = p + Z * Z / (2 * runs)
    spread = Z * math.sqrt(p * (1 - p) / runs + Z * Z / (4 * runs * runs))
    scale = 1 + Z * Z / runs
    return (max(0.0, (centre - spread) / scale), min(1.0, (centre + spread) / scale))


def verdict(a, b, names):
    """`names` is (A, B). a and b are (passed, runs)."""
    low_a, high_a = wilson(*a)
    low_b, high_b = wilson(*b)
    if low_a > high_b:
        return f"{names[0]} better"
    if low_b > high_a:
        return f"{names[1]} better"
    return "no clear difference"


def side_name(manifest, fallback):
    return manifest.get("label") or (manifest.get("harness_commit") or fallback)[:10]


INPUT_KINDS = ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")


def summary(results):
    def middle(values):
        values = [v for v in values if v is not None]
        return statistics.median(values) if values else None

    def tokens(record):
        if record.get("total_tokens") is not None:
            return record["total_tokens"]
        usage = record.get("usage") or {}
        return sum(usage.get(k, 0) for k in (*INPUT_KINDS, "output_tokens"))

    return {
        "passed": sum(r["passed"] for r in results),
        "runs": len(results),
        "unintended": sum(bool(r["unintended_changes"]) for r in results),
        "argument_errors": sum(r.get("tool_argument_errors", 0) for r in results),
        "cost": middle([r["cost_usd"] for r in results]),
        # Unknown when any run's cost is.
        "total_cost": None if any(r["cost_usd"] is None for r in results) else sum(r["cost_usd"] for r in results),
        "cache_read": sum(r.get("usage", {}).get("cache_read_input_tokens", 0) for r in results),
        "input": sum(sum(r.get("usage", {}).get(k, 0) for k in INPUT_KINDS) for r in results),
        "mean_tokens": round(sum(tokens(r) for r in results) / len(results)) if results else 0,
        "unverified_stops": sum(1 for r in results if r.get("unverified_stop", False)),
        "seconds": middle([r["seconds"] for r in results]),
    }


def describe(s):
    dollars = lambda value: "?" if value is None else f"${value:.4f}"
    cached = f"{100 * s['cache_read'] / s['input']:.0f}%" if s["input"] else "none"
    return (f"{s['passed']}/{s['runs']} passed, {s['unintended']} with unintended changes, "
            f"{s['argument_errors']} tool argument errors, "
            f"median {dollars(s['cost'])} and {s['seconds']}s, {cached} of input read from cache, "
            f"{dollars(s['total_cost'])} in all, "
            f"{s['mean_tokens']} mean tokens, {s['unverified_stops']} unverified stops")


def compare(path_a, path_b, out=print):
    (ma, ra, ha, xa), (mb, rb, hb, xb) = load(path_a), load(path_b)
    names = (side_name(ma, "A"), side_name(mb, "B"))
    if names[0] == names[1]:
        names = (f"A ({names[0]})", f"B ({names[1]})")
    if ma["comparison"] != mb["comparison"]:
        raise SystemExit(f"one side is a {ma['comparison']} run and the other {mb['comparison']}")
    differs = [key for key in CONTROLLED if ma.get(key) != mb.get(key)]
    if ma["comparison"] == "controlled" and differs:
        raise SystemExit(f"not a controlled comparison: {', '.join(differs)} differ")
    out(f"{ma['comparison']} comparison: {names[0]} ({ma['mode']}) vs {names[1]} ({mb['mode']})")
    if ma.get("tools") != mb.get("tools"):
        out(f"  tool profiles: {ma.get('tools') or 'default'} vs {mb.get('tools') or 'default'}")
    if ma.get("prompt_cache") != mb.get("prompt_cache"):
        out(f"  prompt cache: {ma.get('prompt_cache') or 'default'} vs {mb.get('prompt_cache') or 'default'}")
    if differs:
        out(f"  differs by design: {', '.join(differs)}")
    for name, halted in ((names[0], ha), (names[1], hb)):
        for reason in halted:
            out(f"  {name} stopped early: {reason}")
    # run_harnesses.py leaves a run out for every side or for none.
    for name, excluded in ((names[0], xa), (names[1], xb)):
        if excluded:
            counts = ", ".join(f"{reason} ({excluded.count(reason)})" for reason in sorted(set(excluded)))
            out(f"  {name} left out {len(excluded)} runs for every side: {counts}")

    tasks_a = {r["task"] for r in ra}
    tasks_b = {r["task"] for r in rb}
    changed = sorted(t for t in tasks_a & tasks_b if ma["tasks"].get(t) != mb["tasks"].get(t))
    shared = sorted((tasks_a & tasks_b) - set(changed))
    for task in changed:
        out(f"  {task}: refused, the task's files differ between the runs")
    for task in sorted(tasks_a ^ tasks_b):
        out(f"  {task}: not compared, run on {names[0] if task in tasks_a else names[1]} only")

    pooled = ([], [])
    for task in shared:
        sa = summary([r for r in ra if r["task"] == task])
        sb = summary([r for r in rb if r["task"] == task])
        pooled[0].extend(r for r in ra if r["task"] == task)
        pooled[1].extend(r for r in rb if r["task"] == task)
        out(f"  {task}: {verdict((sa['passed'], sa['runs']), (sb['passed'], sb['runs']), names)}")
        out(f"    {names[0]}: {describe(sa)}")
        out(f"    {names[1]}: {describe(sb)}")
    if not shared:
        out("no task was run on both sides; nothing to compare")
        return
    sa, sb = summary(pooled[0]), summary(pooled[1])
    out(f"overall on {len(shared)} shared tasks: "
        f"{verdict((sa['passed'], sa['runs']), (sb['passed'], sb['runs']), names)}")
    out(f"  {names[0]}: {describe(sa)}")
    out(f"  {names[1]}: {describe(sb)}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit(__doc__.rsplit("usage: ", 1)[1])
    compare(sys.argv[1], sys.argv[2])
