import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { basename } from "node:path";
import { createInterface } from "node:readline";
import type { Activity, Approval, ApprovalScope, Message, Plan, WorkspaceState } from "@socium/client/protocol";

type Session = Pick<WorkspaceState, "session" | "title" | "model" | "models" | "plan" | "sessions" | "messages" | "warnings">;

type Event =
  | ({ type: "session" } & Session)
  | ({ type: "approval" } & Approval)
  | { type: "running"; turn: string; text: string }
  | { type: "delta"; text: string }
  | { type: "tool"; message: Message }
  | { type: "approval_resolved"; request: number }
  | { type: "plan"; plan: Plan }
  | ({ type: "activity" } & Activity)
  | { type: "outcome"; notices: string[] }
  | { type: "image"; id: string; mediaType: string | null; data: string | null }
  | { type: "response"; id: string; error: string | null };

export type WorkerCommand =
  | { action: "new" }
  | { action: "resume"; session: string }
  | { action: "prompt"; text: string }
  | { action: "cancel" }
  | { action: "approve"; request: number; allow: boolean; scope: ApprovalScope }
  | { action: "set_model"; model: string };

export interface ImageData {
  mediaType: string;
  bytes: Buffer;
}

export type StateListener = (state: WorkspaceState | null) => void;

export class GatewayError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export interface BridgeOptions {
  /** This gateway's generation, larger than any earlier gateway's; see `nextGeneration`. */
  generation: number;
  /** Lets the model use the host's desktop. No client can turn this on. */
  computer?: boolean;
  /** Lets the model use websites, asking for each. No client can turn this on. */
  browser?: boolean;
}

/** Each may take megabytes, so a client cannot ask for any number at once. */
const maxWaitingImages = 32;

export function createBridge(binary: string, workspace: string, { generation, computer = false, browser = false }: BridgeOptions) {
  const env = { ...process.env };
  delete env.SOCIUM_CLIENT_TOKEN;
  const worker = spawn(binary, ["--client-bridge", ...(computer ? ["--computer"] : []), ...(browser ? ["--browser"] : [])], {
    cwd: workspace,
    env,
    stdio: ["pipe", "pipe", "inherit"],
  });
  const lines = createInterface({ input: worker.stdout });
  const instance = randomUUID();
  let revision = 0;
  let state: WorkspaceState | null = null;
  let notices: string[] = [];
  let stopped = false;
  let pending: { id: string; finish(error?: GatewayError): void } | undefined;
  /** Pictures asked of the worker, by request; unlike commands, several may wait at once. */
  const images = new Map<string, (image: ImageData | GatewayError) => void>();
  const listeners = new Set<StateListener>();

  function notify() {
    for (const listener of listeners) listener(state);
  }

  function update(changes: Partial<WorkspaceState>) {
    if (state) state = { ...state, ...changes, revision: `${instance}:${++revision}` };
  }

  function updateTurn(changes: Partial<NonNullable<WorkspaceState["turn"]>>) {
    if (state?.turn) update({ turn: { ...state.turn, ...changes } });
  }

  lines.on("line", (line) => {
    const previous = state;
    try {
      apply(line);
    } finally {
      // `stop` has told listeners already.
      if (state !== previous && !stopped) notify();
    }
  });

  function apply(line: string) {
    let event: Event;
    try {
      event = JSON.parse(line);
    } catch {
      console.error("Socium bridge sent invalid JSON.");
      close();
      return;
    }
    switch (event.type) {
      case "session": {
        const { session, title, model, models, plan, sessions, messages, warnings } = event;
        state = {
          generation,
          revision: `${instance}:${++revision}`,
          workspace: basename(workspace),
          session, title, model, models, plan, sessions, messages, warnings, notices, turn: null,
        };
        notices = [];
        break;
      }
      case "running":
        update({
          turn: {
            id: event.turn, messages: [{ role: "user", text: event.text }], draft: "", approval: null, activity: null,
          },
          notices: [],
        });
        break;
      case "delta":
        if (state?.turn) updateTurn({ draft: state.turn.draft + event.text });
        break;
      case "tool":
        if (state?.turn) {
          const { draft, messages } = state.turn;
          const assistant: Message[] = draft ? [{ role: "assistant", text: draft }] : [];
          updateTurn({ messages: [...messages, ...assistant, event.message], draft: "" });
        }
        break;
      case "approval": {
        const { request, tool, summary, input, requestedBy, sessionOption, image } = event;
        updateTurn({ approval: { request, tool, summary, input, requestedBy, sessionOption, image } });
        break;
      }
      case "plan":
        update({ plan: event.plan });
        break;
      case "activity":
        updateTurn({ activity: { phase: event.phase, detail: event.detail } });
        break;
      case "approval_resolved":
        if (state?.turn?.approval?.request === event.request) updateTurn({ approval: null });
        break;
      case "outcome":
        notices = event.notices;
        break;
      case "image":
        images.get(event.id)?.(event.mediaType && event.data
          ? { mediaType: event.mediaType, bytes: Buffer.from(event.data, "base64") }
          : new GatewayError(404, "This picture is no longer available."));
        break;
      case "response":
        if (pending?.id === event.id) {
          pending.finish(event.error ? new GatewayError(409, event.error) : undefined);
        }
        break;
    }
  }

  function stop(error: GatewayError) {
    if (stopped) return;
    stopped = true;
    state = null;
    pending?.finish(error);
    for (const finish of [...images.values()]) finish(error);
    notify();
  }

  worker.on("error", (error) => {
    console.error("Socium worker:", error.message);
    stop(new GatewayError(503, "The Socium worker could not start. Check the host console."));
  });
  worker.on("close", () => stop(new GatewayError(503, "The Socium worker stopped. Check the host console.")));
  worker.stdin.on("error", () => close());

  function close() {
    if (stopped) return;
    stop(new GatewayError(503, "The Socium worker stopped. Check the host console."));
    worker.stdin.end();
    const timer = setTimeout(() => worker.kill(), 5000);
    timer.unref();
    worker.once("close", () => clearTimeout(timer));
  }

  function snapshot() {
    if (!state) {
      const message = stopped ? "The Socium worker stopped. Check the host console." : "Socium is starting.";
      throw new GatewayError(503, message);
    }
    return state;
  }

  return {
    snapshot,
    close,
    /** Calls `listener` after every state change, and with null once the worker stops. */
    subscribe(listener: StateListener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    /** A picture of the current conversation, also while a turn runs or a command waits. */
    async image(file: string, small: boolean) {
      snapshot();
      if (images.size >= maxWaitingImages) throw new GatewayError(503, "Too many pictures were asked for at once. Try again.");
      return new Promise<ImageData>((resolve, reject) => {
        const id = randomUUID();
        const finish = (image: ImageData | GatewayError) => {
          clearTimeout(timeout);
          images.delete(id);
          if (image instanceof GatewayError) reject(image);
          else resolve(image);
        };
        const timeout = setTimeout(() => finish(new GatewayError(504, "The picture took too long.")), 20_000);
        images.set(id, finish);
        worker.stdin.write(JSON.stringify({ id, action: "image", file, small }) + "\n");
      });
    },
    async send(command: WorkerCommand) {
      if (pending) throw new GatewayError(409, "Another client is updating this workspace.");
      snapshot();
      await new Promise<void>((resolve, reject) => {
        const id = randomUUID();
        const timeout = setTimeout(close, 10_000);
        pending = {
          id,
          finish(error) {
            clearTimeout(timeout);
            pending = undefined;
            if (error) reject(error);
            else resolve();
          },
        };
        worker.stdin.write(JSON.stringify({ id, ...command }) + "\n");
      });
      return snapshot();
    },
  };
}

export type Bridge = ReturnType<typeof createBridge>;
