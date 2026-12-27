import { rmSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { tmpdir } from "node:os";

const scriptDir = dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1"));
const binDir = process.env.HELMR_BIN_DIR ?? join(scriptDir, "../../../target/debug");
const hostBin = join(binDir, "helmr-host.exe");
const shimBin = join(binDir, "helmr-t3shim.exe");
const fakeOmo = join(scriptDir, "fake-omo.cmd");

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

function pump(stream: ReadableStream<Uint8Array> | undefined, sink: string[]) {
  if (!stream) return;
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  (async () => {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let at = buffer.indexOf("\n");
      while (at >= 0) {
        sink.push(buffer.slice(0, at).replace(/\r$/, ""));
        buffer = buffer.slice(at + 1);
        at = buffer.indexOf("\n");
      }
    }
    if (buffer.trim()) sink.push(buffer.trim());
  })().catch(() => {});
}

async function waitLine(sink: string[], match: (line: string) => boolean, label: string, timeoutMs = 20000) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    const found = sink.find(match);
    if (found) return found;
    await Bun.sleep(50);
  }
  throw new Error(`timed out waiting for ${label}; lines: ${sink.slice(-12).join(" | ")}`);
}

const tmp = join(tmpdir(), `helmr-review-integration-${process.pid}-${Date.now()}`);
const stateDir = join(tmp, "state");
const workspace = join(tmp, "workspace");
const doriHome = join(tmp, "dori-home");
mkdirSync(stateDir, { recursive: true });
mkdirSync(workspace, { recursive: true });
mkdirSync(doriHome, { recursive: true });

const children: any[] = [];
const allLogs: string[] = [];

async function startHost() {
  const logs: string[] = [];
  const proc = Bun.spawn(
    [
      hostBin,
      "--addr", "127.0.0.1:0",
      "--state-dir", stateDir,
      "--cwd", workspace,
      "--omo-bin", fakeOmo,
      "--dori-home", doriHome,
    ],
    { stdin: "pipe", stdout: "pipe", stderr: "pipe" },
  );
  children.push(proc);
  pump(proc.stdout, logs);
  pump(proc.stderr, logs);
  const line = await waitLine(logs, (l) => l.includes("helmr-host listening on "), "host listening");
  const addr = line.split("helmr-host listening on ")[1].split(" ")[0];
  allLogs.push(`HOST: ${line}`);
  return { proc, addr, logs };
}

async function startShim(hostAddr: string) {
  const logs: string[] = [];
  const proc = Bun.spawn(
    [shimBin, "--host-addr", hostAddr, "--addr", "127.0.0.1:0", "--token", "helmr-token"],
    { stdin: "pipe", stdout: "pipe", stderr: "pipe" },
  );
  children.push(proc);
  pump(proc.stdout, logs);
  pump(proc.stderr, logs);
  const line = await waitLine(logs, (l) => l.includes("helmr-t3shim listening on "), "shim listening");
  const addr = line.split("helmr-t3shim listening on http://")[1].trim();
  allLogs.push(`SHIM: ${line}`);
  return { proc, addr, logs };
}

async function connect(addr: string) {
  const ws = new WebSocket(`ws://${addr}/ws`);
  const frames: any[] = [];
  const waiters: Array<() => void> = [];
  ws.addEventListener("message", (event: any) => {
    const text = typeof event.data === "string" ? event.data : new TextDecoder().decode(event.data);
    for (const piece of text.split("\n")) {
      if (!piece.trim()) continue;
      try {
        frames.push(JSON.parse(piece));
      } catch {}
    }
    for (const wake of waiters.splice(0)) wake();
  });
  await new Promise<void>((resolve, reject) => {
    ws.addEventListener("open", () => resolve());
    ws.addEventListener("error", () => reject(new Error("websocket failed to open")));
  });
  let seq = 0;
  const send = (tag: string, payload: any, id?: string) => {
    const requestId = id ?? `req-${++seq}`;
    ws.send(JSON.stringify({ _tag: "Request", id: requestId, tag, payload }));
    return requestId;
  };
  const waitFor = async (predicate: (frames: any[]) => any, label: string, timeoutMs = 15000) => {
    const started = Date.now();
    for (;;) {
      const value = predicate(frames);
      if (value !== undefined && value !== null && value !== false) return value;
      if (Date.now() - started > timeoutMs) {
        throw new Error(`timed out waiting for ${label}; frames: ${JSON.stringify(frames.slice(-4)).slice(0, 2500)}`);
      }
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, 100);
        waiters.push(() => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  };
  const waitExit = (id: string) =>
    waitFor((all) => all.find((m) => m?._tag === "Exit" && m.requestId === id), `Exit ${id}`);
  const subscribe = async (threadId: string, id: string) => {
    send("orchestration.subscribeThread", { threadId }, id);
    return waitFor(
      (all) => {
        const chunk = all.find((m) => m?._tag === "Chunk" && m.requestId === id);
        if (!chunk) return null;
        const snapshot = (chunk.values ?? []).find((v: any) => v?.kind === "snapshot");
        return snapshot?.projection ? snapshot : null;
      },
      `snapshot ${id}`,
    );
  };
  return { ws, frames, send, waitFor, waitExit, subscribe };
}

function reviewItems(snapshot: any) {
  return (snapshot.projection.turnItems ?? []).filter(
    (item: any) => item.type === "user_input_request" && item.requestId === "review-int-1",
  );
}

function assertNormalizedQuestion(question: any, version: string) {
  assert(question.version === version, `question version ${question.version} != ${version}`);
  assert(question.multiSelect === true, "multi_select was not normalized to multiSelect");
  assert(question.allowCustomAnswer === true, "allow_custom_answer was not normalized");
  assert(question.options[0].label === "A. Auto account", "object option label missing");
  assert(question.options[1].label === " B. One picker ", "string option label missing");
  assert(question.options[1].value === "B. One picker", "label-only value was not trimmed");
  assert(question.options[0].shots[0].attachmentId === "att-raw-a", "attachment_id was not normalized");
  assert(question.options[0].shots[0].attachment_id === undefined, "raw attachment_id leaked");
}

async function main() {
  let host = await startHost();
  let shim = await startShim(host.addr);
  let client = await connect(shim.addr);

  await client.subscribe("thr-1", "sub-start");
  const dispatch = (payload: any, id: string) =>
    client.send("orchestration.dispatchCommand", payload, id);

  dispatch(
    {
      type: "message.dispatch",
      commandId: "cmd-int-1",
      threadId: "thr-1",
      createdBy: "user",
      creationSource: "web",
      messageId: "m-int-1",
      text: "Show the account picker review",
      attachments: [],
      deliveryIntent: "auto",
      dispatchMode: { type: "start_immediately" },
    },
    "send-1",
  );
  const sendExit = await client.waitExit("send-1");
  assert(sendExit.exit?._tag === "Success", `message.dispatch failed: ${JSON.stringify(sendExit)}`);

  await client.waitFor(
    (all) => JSON.stringify(all).includes('"requestId":"review-int-1"'),
    "v2 dialog in shim",
  );
  await client.waitFor(
    () => allLogs.some((l) => l.includes("review-int-1")) || JSON.stringify(client.frames).includes('"version":"v2"'),
    "v2 version",
  );
  assert(
    JSON.stringify(client.frames).includes('"version":"v2"'),
    "the v2 review dialog did not reach the shim",
  );
  await client.waitFor(
    () => JSON.stringify(client.frames).includes('"version":"v3"'),
    "v3 reissue in shim",
  );
  console.log("STEP 1 ok: OmO-style v2 dialog emitted, same id reissued at v3 through real host+shim");

  const afterV3 = await client.subscribe("thr-1", "sub-v3");
  let items = reviewItems(afterV3);
  assert(items.length === 1, `expected 1 review item after reissue, got ${items.length}`);
  assertNormalizedQuestion(items[0].questions[0], "v3");

  const v2 = await (async () => {
    dispatch(
      {
        type: "runtime-request.respond",
        threadId: "thr-1",
        requestId: "review-int-1",
        decision: "accept",
        answers: { design: { version: "v2", picked: ["A"], none: false } },
      },
      "resp-v2",
    );
    return client.waitExit("resp-v2");
  })();
  const v2Message = v2.exit?.cause?.[0]?.error?.message ?? "";
  assert(v2.exit?._tag === "Failure", `v2 answer must be rejected, got ${JSON.stringify(v2)}`);
  assert(v2Message.includes("stale review card") && v2Message.includes("v3"), `v2 error: ${v2Message}`);
  console.log(`STEP 2 ok: v2 answer rejected after reissue: ${v2Message}`);

  const answers = {
    design: {
      version: "v3",
      picked: ["B. One picker"],
      none: false,
      comment: "B, but keep A's spacing.",
      notes: { "B. One picker": "Use one shared button, not a split control." },
    },
  };
  dispatch(
    {
      type: "runtime-request.respond",
      threadId: "thr-1",
      requestId: "review-int-1",
      decision: "accept",
      answers,
    },
    "resp-v3",
  );
  const v3 = await client.waitExit("resp-v3");
  assert(v3.exit?._tag === "Success", `v3 answer failed: ${JSON.stringify(v3)}`);
  console.log("STEP 3 ok: v3 answer accepted once through real host+shim");

  dispatch(
    {
      type: "runtime-request.respond",
      threadId: "thr-1",
      requestId: "review-int-1",
      decision: "accept",
      answers,
    },
    "resp-dup",
  );
  const dup = await client.waitExit("resp-dup");
  assert(dup.exit?._tag === "Failure", `duplicate submit must be refused, got ${JSON.stringify(dup)}`);
  console.log(`STEP 4 ok: duplicate submit refused: ${dup.exit?.cause?.[0]?.error?.message}`);

  const afterSubmit = await client.subscribe("thr-1", "sub-submitted");
  items = reviewItems(afterSubmit);
  assert(items.length === 1, `expected 1 submitted review item, got ${items.length}`);
  assert(items[0].status === "completed", `item status ${items[0].status}`);
  assert(items[0].reviewVersion === "v3", `item version ${items[0].reviewVersion}`);
  assert(JSON.stringify(items[0].questionAnswer?.answers) === JSON.stringify(answers), "stored answers differ");

  const historyPath = join(stateDir, "review-history.json");
  const historyDisk = JSON.parse(readFileSync(historyPath, "utf8"));
  const persisted = Object.values(historyDisk).find(
    (entry: any) => entry?.dialogId === "review-int-1" && entry?.threadId === "thr-1",
  ) as any;
  assert(persisted?.version === "v3", "review history was not persisted at v3 under its thread");
  assertNormalizedQuestion(persisted.questions[0], "v3");
  console.log("STEP 5 ok: review history persisted normalized under (thread, dialog) key");

  client.ws.close();
  shim.proc.kill();
  await shim.proc.exited;
  host.proc.kill();
  await host.proc.exited;
  await Bun.sleep(250);

  host = await startHost();
  shim = await startShim(host.addr);
  client = await connect(shim.addr);
  const restarted = await client.subscribe("thr-1", "sub-restart");
  items = reviewItems(restarted);
  assert(items.length === 1, `expected 1 restored review item, got ${items.length}`);
  assert(items[0].status === "completed", `restored status ${items[0].status}`);
  assert(items[0].reviewVersion === "v3", `restored version ${items[0].reviewVersion}`);
  assert(JSON.stringify(items[0].questionAnswer?.answers) === JSON.stringify(answers), "restored answers differ");
  assertNormalizedQuestion(items[0].questions[0], "v3");
  console.log("STEP 6 ok: full host+shim restart restores read-only review history with normalized questions");

  dispatch(
    {
      type: "runtime-request.respond",
      threadId: "thr-1",
      requestId: "review-int-1",
      decision: "accept",
      answers,
    },
    "resp-after-restart",
  );
  const afterRestart = await client.waitExit("resp-after-restart");
  assert(
    afterRestart.exit?._tag === "Failure",
    `submit after restart must be refused, got ${JSON.stringify(afterRestart)}`,
  );
  console.log(
    `STEP 7 ok: submit after restart refused: ${afterRestart.exit?.cause?.[0]?.error?.message}`,
  );

  client.ws.close();
  console.log("INTEGRATION PASS");
  console.log(allLogs.join("\n"));
}

let exitCode = 0;
try {
  await main();
} catch (error) {
  exitCode = 1;
  console.error(`INTEGRATION FAIL: ${error instanceof Error ? error.message : String(error)}`);
  console.error(allLogs.join("\n"));
} finally {
  for (const proc of children) {
    try {
      proc.kill();
    } catch {}
  }
  await Bun.sleep(300);
  try {
    rmSync(tmp, { recursive: true, force: true });
  } catch {}
}
process.exit(exitCode);
