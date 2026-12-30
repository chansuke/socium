import { strict as assert } from "node:assert";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import type { WorkspaceState } from "@socium/client/protocol";
import { createBridge } from "./bridge.ts";

/** Stands in for `socium --client-bridge`: one session, then a scripted turn. */
const worker = `#!/usr/bin/env node
const { createInterface } = require("node:readline");
const emit = (event) => process.stdout.write(JSON.stringify(event) + "\\n");
const session = (changes) => emit({
  type: "session", session: "s1", title: null, model: "local", sessions: [], messages: [], warnings: [],
  models: [{ alias: "local", provider: "local", description: null, unavailable: null }], plan: null, ...changes,
});
const plan = { goal: "Fix", revision: 1, done: 500, tasks: [{ id: "a", depth: 0, title: "A", status: "active", group: false, note: "" }] };
session({});
createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, action } = JSON.parse(line);
  if (action === "prompt") {
    emit({ type: "running", turn: id, text: "Go." });
    emit({ type: "response", id, error: null });
    emit({ type: "activity", phase: "tool", detail: "run_command" });
    emit({ type: "plan", plan });
    emit({ type: "approval", request: 3, tool: "run_command", summary: "cargo test", input: "", requestedBy: null, sessionOption: "\`cargo test\` commands", image: { file: "question1.png", width: 4, height: 3 } });
  } else if (action === "image") {
    const { file, small } = JSON.parse(line);
    if (file === "slow.png") return;
    const found = file === "question1.png";
    emit({ type: "image", id, mediaType: found ? "image/png" : null, data: found ? Buffer.from("small " + small).toString("base64") : null });
  } else if (action === "approve") {
    emit({ type: "approval_resolved", request: 3 });
    emit({ type: "response", id, error: null });
    emit({ type: "outcome", notices: ["Done."] });
    session({ plan });
  }
});
`;

test("only the gateway's own options start the worker with the desktop or the web", { timeout: 10_000 }, async (context) => {
  const directory = mkdtempSync(join(tmpdir(), "socium-bridge-"));
  context.after(() => rmSync(directory, { recursive: true, force: true }));
  const binary = join(directory, "socium");
  // Names its arguments as the session's title.
  writeFileSync(binary, worker.replace("title: null", "title: process.argv.slice(2).join(' ')"));
  chmodSync(binary, 0o755);
  for (const [options, title] of [
    [{}, "--client-bridge"],
    [{ computer: true }, "--client-bridge --computer"],
    [{ browser: true }, "--client-bridge --browser"],
  ] as const) {
    const bridge = createBridge(binary, directory, { generation: 1, ...options });
    context.after(() => bridge.close());
    const state = await new Promise<WorkspaceState | null>((resolve) => {
      bridge.subscribe(resolve);
    });
    assert(JSON.stringify(state).includes(JSON.stringify(title)), JSON.stringify(state));
  }
});

test("the bridge tells subscribers about each change and when the worker stops", { timeout: 10_000 }, async (context) => {
  const directory = mkdtempSync(join(tmpdir(), "socium-bridge-"));
  context.after(() => rmSync(directory, { recursive: true, force: true }));
  const binary = join(directory, "socium");
  writeFileSync(binary, worker);
  chmodSync(binary, 0o755);
  const bridge = createBridge(binary, directory, { generation: 7 });
  context.after(() => bridge.close());

  const seen: (WorkspaceState | null)[] = [];
  const unsubscribe = bridge.subscribe((state) => seen.push(state));
  const next = () => new Promise<WorkspaceState | null>((resolve) => {
    const stop = bridge.subscribe((state) => {
      stop();
      resolve(state);
    });
  });
  /** The first state, current or coming, that `ready` accepts; fails after 5 s. */
  const until = (ready: (state: WorkspaceState | null) => boolean) => new Promise<WorkspaceState | null>((resolve, reject) => {
    const current = bridge.snapshot();
    if (ready(current)) {
      resolve(current);
      return;
    }
    const timer = setTimeout(() => {
      stop();
      reject(new Error("The bridge state never became ready."));
    }, 5000);
    const stop = bridge.subscribe((state) => {
      if (!ready(state)) return;
      clearTimeout(timer);
      stop();
      resolve(state);
    });
  });
  const initial = await next();
  assert.equal(initial?.models[0]?.alias, "local");
  assert.equal(initial?.generation, 7);
  assert.equal(initial?.plan, null);

  const running = await bridge.send({ action: "prompt", text: "Go." });
  assert.deepEqual(running.turn?.messages, [{ role: "user", text: "Go." }]);
  // The worker sends the rest of the turn after the response; wait for its approval request.
  const waiting = await until((state) => state?.turn?.approval !== null && state?.turn?.approval !== undefined);
  assert(waiting);
  assert.deepEqual(waiting.turn?.activity, { phase: "tool", detail: "run_command" });
  assert.equal(waiting.plan?.tasks[0]?.status, "active");
  assert.equal(waiting.turn?.approval?.sessionOption, "`cargo test` commands");
  // Pictures are read while the turn waits, and change no state.
  const asked = waiting.turn?.approval?.image;
  assert.deepEqual(asked, { file: "question1.png", width: 4, height: 3 });
  const [whole, small, missing] = await Promise.allSettled([
    bridge.image("question1.png", false), bridge.image("question1.png", true), bridge.image("other.png", false),
  ]);
  assert(whole.status === "fulfilled" && small.status === "fulfilled" && missing.status === "rejected");
  assert.equal(whole.value.mediaType, "image/png");
  assert.equal(whole.value.bytes.toString(), "small false");
  assert.equal(small.value.bytes.toString(), "small true");
  assert.equal(missing.reason.status, 404);
  assert.equal(bridge.snapshot(), waiting);
  const unanswered = assert.rejects(bridge.image("slow.png", false), { status: 503 });

  await bridge.send({ action: "approve", request: 3, allow: true, scope: "session" });
  const finished = await until((state) => state?.turn === null);
  assert(finished);
  assert.equal(finished.turn, null);
  assert.equal(finished.plan?.goal, "Fix");
  assert.deepEqual(finished.notices, ["Done."]);
  // One call per change, each with a new revision.
  const revisions = seen.map((state) => state?.revision);
  assert.equal(new Set(revisions).size, revisions.length);
  assert(seen.every((state) => state?.generation === 7));
  assert(seen.length >= 6, `${seen.length} changes`);
  assert.equal(seen.at(-1), finished);

  unsubscribe();
  const stopped = next();
  const count = seen.length;
  bridge.close();
  assert.equal(await stopped, null);
  assert.equal(seen.length, count);
  await unanswered;
});
