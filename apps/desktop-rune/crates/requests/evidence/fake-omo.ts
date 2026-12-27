// Test-only OmO RPC stand-in for the real host+shim integration check.
// It speaks the same JSONL protocol helmr-host expects from `omo --mode rpc` and emits an
// OmO-shaped review question, reissuing the same dialog id at v3 shortly after v2.
import { createInterface } from "node:readline";

if (process.argv.includes("--list-models")) {
  console.log("opencode-go test-model");
  process.exit(0);
}

const emit = (value: unknown) => {
  process.stdout.write(JSON.stringify(value) + "\n");
};

const rawQuestion = (version: string) => ({
  id: "design",
  header: "Design review",
  question: "Compare account picker designs",
  version,
  multi_select: true,
  allow_custom_answer: true,
  options: [
    {
      label: "A. Auto account",
      description: "One suggested account, filled in by default",
      value: "A",
      recommended: true,
      shots: [
        {
          id: "a-desktop",
          group: "Desktop",
          label: "A desktop",
          caption: "1440x900",
          attachment_id: "att-raw-a",
        },
      ],
    },
    " B. One picker ",
    { label: "D. Moving mid-thread", description: "Reference only", value: "D", reference: true },
  ],
});

let reissued = false;
let completed = false;

const rl = createInterface({ input: process.stdin });
rl.on("line", (line) => {
  let command: any;
  try {
    command = JSON.parse(line);
  } catch {
    return;
  }
  if (command.type === "prompt") {
    emit({ type: "agent_start" });
    emit({
      type: "extension_ui_request",
      id: "review-int-1",
      method: "question",
      title: "Design review",
      questions: [rawQuestion("v2")],
    });
    setTimeout(() => {
      if (reissued || completed) return;
      reissued = true;
      emit({
        type: "extension_ui_request",
        id: "review-int-1",
        method: "question",
        title: "Design review",
        questions: [rawQuestion("v3")],
      });
    }, 700);
    return;
  }
  if (command.type === "extension_ui_response" && command.id === "review-int-1") {
    process.stderr.write(`fake-omo: accepted review answer ${JSON.stringify(command)}\n`);
    if (!completed) {
      completed = true;
      emit({
        type: "message_start",
        message: { role: "assistant", content: [] },
      });
      emit({
        type: "message_end",
        message: {
          role: "assistant",
          content: [{ type: "text", text: "Review answered." }],
        },
      });
      emit({ type: "agent_settled" });
    }
    return;
  }
  if (command.type === "abort") {
    emit({ type: "response", id: command.id, command: "abort", success: true });
    process.exit(0);
  }
});
rl.on("close", () => process.exit(0));
process.on("SIGTERM", () => process.exit(0));
