import { spawn } from "node:child_process";
import { mkdirSync, writeFileSync, readFileSync, existsSync, readdirSync, statSync } from "node:fs";
import { join, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createInterface } from "node:readline";
import net from "node:net";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(scriptDir, "../../../../..");
const cacheBase = process.env.HELMR_POC_SCRATCH || join(process.env.USERPROFILE || process.env.HOME || ".", ".cache", "dori-scratch", "helmr-dori-bot-permissions");
const base = join(cacheBase, "e2e-" + Date.now());
const repo = join(base, "repo");
const state = join(base, "state");
const doriHome = join(base, "dori-home");
for (const d of [repo, state, doriHome]) mkdirSync(d, { recursive: true });
function git(args, cwd = repo) {
  const res = spawn("git", args, { cwd, windowsHide: true, stdio: "pipe" });
  return new Promise((resolve, reject) => {
    let out = "", err = "";
    res.stdout.on("data", (d) => (out += d));
    res.stderr.on("data", (d) => (err += d));
    res.on("close", (code) => code === 0 ? resolve(out.trim()) : reject(new Error("git " + args.join(" ") + " failed: " + err)));
  });
}
await git(["init", "-b", "main"]);
await git(["config", "user.email", "poc@example.invalid"]);
await git(["config", "user.name", "POC"]);
writeFileSync(join(repo, "README.md"), "hello\n");
await git(["add", "-A"]);
await git(["commit", "-m", "initial", "--no-verify"]);
const head0 = await git(["rev-parse", "HEAD"]);
writeFileSync(join(repo, "README.md"), "second\n");

const humanToken = "human-" + Math.random().toString(36).slice(2) + Date.now();
const botToken = "bot-" + Math.random().toString(36).slice(2) + Date.now();
const shimToken = "shim-" + Math.random().toString(36).slice(2) + Date.now();
const hostBin = process.env.HELMR_HOST_BIN || join(repoRoot, "apps", "desktop-rune", "target", "debug", "helmr-host.exe");
const shimBin = process.env.HELMR_SHIM_BIN || join(repoRoot, "apps", "desktop-rune", "target", "debug", "helmr-t3shim.exe");
const hostEnv = { ...process.env, HELMR_HOST_HUMAN_TOKEN: humanToken, HELMR_HOST_BOT_TOKENS: "dori-bot=" + botToken };
const host = spawn(hostBin, ["--fixture", "--no-seed-thread", "--cwd", repo, "--state-dir", state, "--dori-home", doriHome, "--addr", "127.0.0.1:0"], { windowsHide: true, stdio: ["ignore", "pipe", "pipe"], env: hostEnv });
const logs = [], hostLogs = [];
const address = await new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error("host start timeout")), 15000);
  createInterface({ input: host.stdout }).on("line", (line) => {
    logs.push("host> " + line); hostLogs.push(line);
    const m = line.match(/listening on ([0-9.]+:[0-9]+)/);
    if (m) { clearTimeout(timer); resolve(m[1]); }
  });
  createInterface({ input: host.stderr }).on("line", (line) => {
    hostLogs.push(line);
    if (!line.includes("created local device identity")) logs.push("host-err> " + line);
  });
  host.on("exit", (code) => reject(new Error("host exited " + code)));
});
const [hostname, portText] = address.split(":");
const port = Number(portText);
async function connect() {
  let buf = "", nextId = 1;
  const waiters = new Map(), decoder = new TextDecoder();
  const sock = await Bun.connect({ hostname, port, socket: { data(_s, data) {
    buf += decoder.decode(data, { stream: true });
    let idx;
    while ((idx = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, idx).trim(); buf = buf.slice(idx + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      const w = waiters.get(msg.id);
      if (w) { waiters.delete(msg.id); w(msg); }
    }
  } } });
  return { sock, rpc(payload) {
    const id = nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("rpc timeout " + payload.type)), 15000);
      waiters.set(id, (msg) => { clearTimeout(timer); resolve(msg); });
      sock.write(JSON.stringify({ id, ...payload }) + "\n");
    });
  } };
}
const results = [];
function record(name, pass, detail) { results.push({ name, pass, detail }); logs.push((pass ? "PASS " : "FAIL ") + name + " :: " + JSON.stringify(detail)); }
const cwd = repo;
const anon = await connect();
const bot = await connect();
const human = await connect();
await anon.rpc({ type: "authenticate", token: botToken });
const botAuth = await bot.rpc({ type: "authenticate", token: botToken });
const humanAuth = await human.rpc({ type: "authenticate", token: humanToken });
record("bot/human principals authenticate", botAuth.actor === "dori-bot" && humanAuth.role === "human", { bot: botAuth.actor, human: humanAuth.role });

const botWriteDenied = await bot.rpc({ type: "workspace_write_file", cwd, relativePath: "README.md", contents: "bot wrote\n" });
const humanWriteOk = await human.rpc({ type: "workspace_write_file", cwd, relativePath: "README.md", contents: "human wrote\n" });
record("workspace_write_file denied for bot, allowed for human", botWriteDenied.ok === false && botWriteDenied.reason === "approval_required" && humanWriteOk.ok === true && readFileSync(join(repo, "README.md"), "utf8") === "human wrote\n", { botReason: botWriteDenied.reason, humanOk: humanWriteOk.ok });

const subGrant = await human.rpc({ type: "git_approval_grant", grantee: "dori-bot", cwd, action: "stage" });
const botStageDenied = await bot.rpc({ type: "git_stage", cwd, paths: ["../outside.txt"], approvalId: subGrant.approvalId });
record("failed stage audits as error", botStageDenied.type === "workspace_error", { reply: botStageDenied });
const botReadFailed = await bot.rpc({ type: "git_file_contents", cwd, newPath: "missing.txt", sourceKind: "unstaged" });
record("failed read audits as error", botReadFailed.type === "workspace_error", { reply: botReadFailed });

const humanWt = await human.rpc({ type: "create_thread", title: "Audit WT", workspaceStrategy: { type: "worktree", branch: "e2e-audit-wt" } });
const wtId = humanWt.thread?.id, wtPath = humanWt.thread?.worktreePath;
const botDel = await bot.rpc({ type: "delete_thread", threadId: wtId });
const humanDel = await human.rpc({ type: "delete_thread", threadId: wtId });
const auditRaw = existsSync(join(state, "git-audit.jsonl")) ? readFileSync(join(state, "git-audit.jsonl"), "utf8") : "";
const audit = auditRaw.split("\n").filter(Boolean).map((l) => JSON.parse(l));
const cleanupDenied = audit.some((e) => e.action === "repo.worktree.remove" && e.actor === "dori-bot" && e.result === "denied" && e.reason === "approval_required");
const cleanupOk = audit.some((e) => e.action === "repo.worktree.remove" && e.actor === "local-owner" && e.result === "ok" && e.reason === "clean");
record("worktree cleanup denial and human cleanup audited", botDel.ok === false && botDel.reason === "approval_required" && humanDel.type === "thread_deleted" && !existsSync(wtPath) && cleanupDenied && cleanupOk, { cleanupDenied, cleanupOk });
const stageError = audit.some((e) => e.action === "repo.stage" && e.result === "error");
const readError = audit.some((e) => e.action === "repo.read" && e.result === "error");
const fileDenied = audit.some((e) => e.action === "file.write" && e.actor === "dori-bot" && e.result === "denied");
const fileOk = audit.some((e) => e.action === "file.write" && e.actor === "local-owner" && e.result === "ok");
record("audit records workspace_error failures and file writes", stageError && readError && fileDenied && fileOk, { stageError, readError, fileDenied, fileOk });

const shim = spawn(shimBin, ["--host-addr", address, "--addr", "127.0.0.1:0"], { windowsHide: true, stdio: ["ignore", "pipe", "pipe"], env: { ...hostEnv, HELMR_T3_TOKEN: shimToken, HELMR_HOST_TOKEN: humanToken } });
const shimLogs = [];
const shimAddr = await new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error("shim start timeout")), 15000);
  createInterface({ input: shim.stdout }).on("line", (line) => {
    logs.push("shim> " + line); shimLogs.push(line);
    const m = line.match(/listening on http:\/\/([0-9.]+:[0-9]+)/);
    if (m) { clearTimeout(timer); resolve(m[1]); }
  });
  createInterface({ input: shim.stderr }).on("line", (line) => { shimLogs.push(line); if (!line.includes("connection closed") && !line.includes("websocket")) logs.push("shim-err> " + line); });
  shim.on("exit", (code) => reject(new Error("shim exited " + code)));
});
const shimPort = Number(shimAddr.split(":")[1]);
async function shimRequest(tag, payload, reqId) {
  const ticketReply = await fetch("http://" + shimAddr + "/api/auth/websocket-ticket", { method: "POST", headers: { authorization: "Bearer " + shimToken } });
  const ticketData = await ticketReply.json();
  const ws = new WebSocket("ws://" + shimAddr + "/ws?wsTicket=" + encodeURIComponent(ticketData.ticket) + "&orchestrationProtocol=2");
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("ws open timeout")), 5000);
    ws.addEventListener("open", () => { clearTimeout(timer); resolve(); });
    ws.addEventListener("error", () => { clearTimeout(timer); reject(new Error("ws error")); });
  });
  const frame = JSON.stringify({ _tag: "Request", id: reqId, tag, payload });
  const result = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("rpc timeout " + tag)), 15000);
    ws.addEventListener("message", (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg._tag === "Exit" && msg.requestId === reqId) { clearTimeout(timer); resolve(msg); }
    });
    ws.send(frame);
  });
  ws.close();
  return result;
}
const shimGrant = await shimRequest("git.approvalGrant", { grantee: "dori-bot", cwd, action: "commit" }, "r-grant");
const shimApproval = shimGrant?.exit?.value?.approvalId;
writeFileSync(join(repo, "README.md"), "fifth shim approval\n");
const shimApprovedCommit = await bot.rpc({ type: "git_run_action", cwd, action: "commit", commitMessage: "commit via shim-granted approval", approvalId: shimApproval });
record("real shim grant route issues approval usable by bot over direct host", shimGrant?.exit?._tag === "Success" && typeof shimApproval === "string" && shimApprovedCommit.ok === true && (await git(["rev-parse", "HEAD"])) !== head0, { grantTag: shimGrant?.exit?._tag, approvalId: shimApproval, commitOk: shimApprovedCommit.ok });
const shimBadGrant = await shimRequest("git.approvalGrant", { grantee: "local-owner", cwd, action: "commit" }, "r-grant-bad");
record("real shim grant route rejects invalid grantee", shimBadGrant?.exit?._tag === "Failure", { exit: shimBadGrant?.exit?._tag, failure: shimBadGrant?.exit?.cause?.[0]?.error?.failure });

const wsNo = await new Promise((resolve) => {
  const socket = net.connect(shimPort, "127.0.0.1"); let data = "";
  socket.setTimeout(5000); const done = () => { socket.destroy(); resolve(data); };
  socket.on("connect", () => socket.write("GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"));
  socket.on("data", (c) => { data += c; if (data.includes("\r\n\r\n")) done(); });
  socket.on("timeout", done); socket.on("end", done);
});
record("shim /ws without ticket rejected", wsNo.startsWith("HTTP/1.1 401"), { status: wsNo.split("\r\n")[0] });

function allText(dir) {
  let out = "";
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) out += allText(full);
    else try { out += readFileSync(full, "utf8"); } catch {}
  }
  return out;
}
const stateText = allText(state);
const outputText = [...hostLogs, ...shimLogs].join("\n");
const leaked = [humanToken, botToken, shimToken].filter((t) => stateText.includes(t) || outputText.includes(t));
record("connection tokens never persist or appear in logs", leaked.length === 0, { leakedCount: leaked.length });
const hostHelp = await new Promise((resolve) => {
  const child = spawn(hostBin, ["--help"], { windowsHide: true, stdio: ["ignore", "pipe", "pipe"], env: { ...hostEnv, HELMR_HOST_BOT_TOKENS: "malformed", HELMR_T3_TOKEN: "x" } });
  let out = "";
  createInterface({ input: child.stdout }).on("line", (l) => (out += l + "\n"));
  child.on("exit", (code) => resolve({ code, out }));
});
record("host --help works with malformed token env", hostHelp.code === 0 && hostHelp.out.includes("Usage:"), { code: hostHelp.code });
const shimHelpEnv = { ...process.env, ...hostEnv };
delete shimHelpEnv.HELMR_T3_TOKEN;
delete shimHelpEnv.HELMR_HOST_TOKEN;
const shimHelp = await new Promise((resolve) => {
  const child = spawn(shimBin, ["--help"], { windowsHide: true, stdio: ["ignore", "pipe", "pipe"], env: shimHelpEnv });
  let out = "";
  createInterface({ input: child.stdout }).on("line", (l) => (out += l + "\n"));
  child.on("exit", (code) => resolve({ code, out }));
});
record("shim --help works without token env", shimHelp.code === 0 && shimHelp.out.includes("USAGE:"), { code: shimHelp.code, out: shimHelp.out.split("\n")[0] });
console.log(logs.join("\n"));
console.log("SUMMARY " + JSON.stringify({ integrity: { isolatedRepo: repo, isolatedState: state, isolatedDoriHome: doriHome }, results }, null, 2));
for (const c of [anon, bot, human]) c.sock.end();
shim.kill(); host.kill();
process.exit(results.every((r) => r.pass) ? 0 : 1);
