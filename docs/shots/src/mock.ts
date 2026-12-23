// Scripted OpenAI-compatible chat server so the static screenshots never depend on a real provider.
import { PROJECT } from "./paths";

export const MODEL = "gpt-6-luna";

/** A piece of an answer as the provider streams it, or `{ wait }`: nothing for that many ms. */
type Chunk = Record<string, unknown>;

const chunk = (delta: Chunk, finish: string | null = null, extra: Chunk = {}): Chunk => ({
  id: "chatcmpl-shots",
  object: "chat.completion.chunk",
  created: 0,
  model: MODEL,
  choices: [{ index: 0, delta, finish_reason: finish }],
  ...extra,
});

const usage = (completion: number) => ({
  prompt_tokens: 18400,
  completion_tokens: completion,
  total_tokens: 18400 + completion,
});

const text = (t: string): Chunk[] => {
  const words = t.match(/\S+\s*/g) ?? [t];
  return [
    chunk({ role: "assistant", content: "" }),
    ...words.map((w) => chunk({ content: w })),
    chunk({}, "stop", { usage: usage(words.length) }),
  ];
};

/** Tool calls answered so far, so every call gets its own id across a multi-step turn. */
let callIds = 0;

const calls = (content: string, list: { name: string; args: Record<string, unknown> }[]): Chunk[] => [
  chunk({
    role: "assistant",
    content,
    tool_calls: list.map((c, index) => ({
      index,
      id: `call_shots_${callIds++}`,
      type: "function",
      function: { name: c.name, arguments: JSON.stringify(c.args) },
    })),
  }),
  chunk({}, "tool_calls", { usage: usage(40) }),
];

const bash = (content: string, command: string, description: string) =>
  calls(content, [{ name: "bash", args: { command, description } }]);

/** A file too long for the confirm dialog to show at its default height. */
const stopwatchModule = `//! Counts up from zero, with laps.
use crate::format::format_time;

#[derive(Debug, Default)]
pub struct Stopwatch {
    secs: u32,
    laps: Vec<u32>,
}

impl Stopwatch {
    /// Counts up one second.
    pub fn tick(&mut self) {
        self.secs += 1;
    }

    /// Notes the time and keeps counting.
    pub fn lap(&mut self) {
        self.laps.push(self.secs);
    }

    /// The line on the screen, like "1:05".
    pub fn show(&self) -> String {
        format_time(self.secs)
    }
}
`;

/** A turn with many tool calls to compare transcript presets: reads the code, fixes the
 * format, adds a test, then builds, tests and checks the diff, thinking between the
 * commands. `results` counts the tool results so far, so a step with several calls answers them all
 * before the next one starts. */
function busyTurn(results: number): Chunk[] {
  const file = (name: string) => `${PROJECT}/${name}`;
  const edit = (name: string, old_string: string, new_string: string) => ({
    name: "edit_file",
    args: { file_path: file(name), old_string, new_string },
  });
  const run = (command: string, description: string) => ({ name: "bash", args: { command, description } });
  type Step = { thought?: string; say?: string; calls: { name: string; args: Record<string, unknown> }[] };
  const steps: Step[] = [
    {
      thought: "The time is put together in format.rs; the countdown and its tests call it.",
      calls: [
        { name: "read_file", args: { file_path: file("src/format.rs") } },
        { name: "read_file", args: { file_path: file("src/countdown.rs") } },
        { name: "read_file", args: { file_path: file("tests/countdown.rs") } },
        { name: "grep", args: { pattern: "format_time", path: file("src") } },
      ],
    },
    {
      say: "The seconds have no leading zero.",
      calls: [
        edit("src/format.rs", '"{}:{}"', '"{}:{:02}"'),
      ],
    },
    {
      thought: "A test for the last few seconds keeps the zero in place.",
      calls: [
        edit(
          "tests/countdown.rs",
          'fn seconds_have_two_digits() {\n    assert_eq!(tea(65).show(), "tea 1:05");\n}\n',
          'fn seconds_have_two_digits() {\n    assert_eq!(tea(65).show(), "tea 1:05");\n}\n\n#[test]\nfn last_seconds_have_two_digits() {\n    assert_eq!(tea(9).show(), "tea 0:09");\n}\n',
        ),
      ],
    },
    { calls: [run("cargo build -q", "Build the crate")] },
    { thought: "It builds. Now the tests.", calls: [run("cargo test -q", "Run the tests")] },
    { thought: "All pass. Check that only the two files changed.", calls: [run("git diff --stat", "Show the changed files")] },
  ];
  let answered = 0;
  for (const step of steps) {
    if (answered === results) {
      const thinking = step.thought ? [chunk({ role: "assistant", reasoning_content: step.thought })] : [];
      return [...thinking, ...calls(step.say ?? "", step.calls)];
    }
    answered += step.calls.length;
  }
  return text("Fixed. It now shows 1:05, and a new test keeps it that way. All 5 tests pass.");
}

/** How long a model takes before it answers, where that is to be seen. */
const THINK_MS = 600;

/** A tool call that arrives as a model writes it: some words, then the arguments a line at a time. */
function written(say: string, name: string, args: Record<string, unknown>): Chunk[] {
  const lines = JSON.stringify(args).split(/(?<=\\n)/);
  const part = (fields: Chunk) => chunk({ tool_calls: [{ index: 0, ...fields }] });
  return [
    { wait: THINK_MS },
    chunk({ role: "assistant", content: "" }),
    ...(say.match(/\S+\s*/g) ?? []).map((word) => chunk({ content: word })),
    part({ id: `call_shots_${callIds++}`, type: "function", function: { name, arguments: "" } }),
    ...lines.map((line) => part({ function: { arguments: line } })),
    chunk({}, "tool_calls", { usage: usage(40) }),
  ];
}

/** What a step of the scripted turns below edits. */
const FORMAT = `${PROJECT}/src/format.rs`;
const PAD = { file_path: FORMAT, old_string: '"{}:{}"', new_string: '"{}:{:02}"' };

/** The turns that use tools, a step for each tool result since the user's message. */
function turn(user: string, step: number): Chunk[] | null {
  if (/still learning/i.test(user)) {
    if (step === 0) return calls("", [{ name: "show_image", args: { file_path: `${PROJECT}/plots/loss.png` } }]);
    return text("Not since epoch 12. Validation loss climbs from there, so it is learning the training data by heart. Stop there.");
  }
  if (/when time is up/i.test(user)) {
    if (step === 0) return calls("", [{ name: "read_file", args: { file_path: FORMAT } }]);
    if (step > 1) return text('Done. At zero it now says "done".');
    return written("", "edit_file", { file_path: FORMAT, old_string: "    format!(", new_string: '    if secs == 0 {\n        return "done".into();\n    }\n    format!(' });
  }
  if (/tests fail after your change/i.test(user)) {
    if (step > 0) return text("Fixed. It now shows 1:05.");
    return written("65 seconds shows as 1:5. That bug was there before.", "edit_file", PAD);
  }
  if (/add a test/i.test(user)) return busyTurn(step);
  if (!/1:5 instead of 1:05/i.test(user)) return null;
  if (step === 0) return calls("", [{ name: "read_file", args: { file_path: FORMAT } }]);
  if (step === 1) return calls("The seconds have no leading zero.", [{ name: "edit_file", args: PAD }]);
  if (step === 2) return bash("", "cargo test -q --test countdown", "Run the tests");
  return text("Fixed. It now shows 1:05. All 4 tests pass.");
}

type Message = { role: string; content?: unknown };

const asText = (content: unknown) => (typeof content === "string" ? content : JSON.stringify(content ?? ""));

/** The scripted answer to the last message. */
function reply(messages: Message[]): Chunk[] {
  const lastUser = messages.findLastIndex((m) => m.role === "user");
  const user = asText(messages[lastUser]?.content);
  const system = asText(messages.find((m) => m.role === "system")?.content);

  if (/title/i.test(system) && messages.length <= 3) return text("Fix the timer display");
  const step = messages.slice(lastUser + 1).filter((m) => m.role === "tool").length;
  const scripted = turn(user, step);
  if (scripted) return scripted;
  if (/^\W*thanks!\W*$/i.test(user)) return text("Anytime.");
  if (/weight decay/i.test(user)) {
    return text(
      "It adds the size of the weights to the loss:\n\n$$L' = L + \\lambda \\sum_i \\theta_i^2$$\n\n" +
        "Large weights now cost something, so the model finds it harder to learn the data by heart. A bigger $\\lambda$ holds it back more.",
    );
  }
  if (/what does format_time do\?/i.test(user)) return text("Takes a number of seconds and returns minutes and seconds, like `1:05`.");
  if (/where is it used\?/i.test(user)) return text("In one place: `Countdown::show` in `src/countdown.rs` puts it after the timer's name.");
  if (/stopwatch\.rs/i.test(user)) {
    return calls("I'll give the stopwatch its own file.", [
      { name: "write_file", args: { file_path: `${PROJECT}/src/stopwatch.rs`, content: stopwatchModule } },
    ]);
  }
  if (/missing zero/i.test(user)) {
    return text(
      "## The fix\n\n`format_time` prints the seconds as they are, so 65 seconds shows as `1:5`:\n\n```rust\npub fn format_time(secs: u32) -> String {\n    // Always two digits for the seconds.\n    format!(\"{}:{:02}\", secs / 60, secs % 60)\n}\n```\n\n- **Pad the seconds** with `{:02}`, so 5 becomes `05`\n- **Leave the minutes** as they are, which keeps `1:05` short\n- Run `cargo test` to confirm\n",
    );
  }
  if (/quick tour/i.test(user)) {
    return text(
      "## Project tour\n\n`timer` is a small Rust crate that counts down.\n\n### Source\n\n- `src/lib.rs` declares the two public modules, `countdown` and `format`.\n- `src/format.rs` holds `format_time`, which turns seconds into minutes and seconds.\n- `src/countdown.rs` defines `Countdown`. `tick` takes a second off, and `show` returns the line on the screen.\n\n### Tests\n\n- `tests/countdown.rs` covers the time left, the leading zero, a tick and stopping at zero.\n\n### How the pieces fit\n\nA `Countdown` holds a name and the seconds left. Something outside calls `tick` once a second, then draws what `show` returns. `show` leaves the time itself to `format_time`, the only place that knows how it looks.\n\n### Things to watch\n\n- 65 seconds shows as `1:5`, not `1:05`.\n- Nothing shows hours, so 90 minutes reads as `90:0`.\n- Nothing happens when the seconds run out.\n",
    );
  }
  return text(
    "`format_time` in `src/format.rs` turns seconds into minutes and seconds. `Countdown::show` in `src/countdown.rs` calls it and puts the timer's name in front.",
  );
}

type Delta = { choices: { delta: { content?: string } }[] };

/** The words of `chunks` as one answer, for a request that does not stream. */
const whole = (chunks: Chunk[]) => {
  const content = chunks.map((c) => (c as Delta).choices?.[0].delta.content ?? "").join("");
  return { id: "chatcmpl-shots", object: "chat.completion", created: 0, model: MODEL, choices: [{ index: 0, message: { role: "assistant", content }, finish_reason: "stop" }], usage: usage(40) };
};

/** Starts the server on an ephemeral port. `wordDelayMs` paces streaming for animated captures. */
export function startMock(wordDelayMs: number) {
  return Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(req) {
      if (req.method === "GET") return Response.json({ data: [{ id: MODEL }] });
      const body = (await req.json().catch(() => ({}))) as { messages?: Message[]; stream?: boolean };
      const chunks = reply(body.messages ?? []);
      if (!body.stream) return Response.json(whole(chunks));
      const enc = new TextEncoder();
      const stream = new ReadableStream({
        async start(controller) {
          for (const c of chunks) {
            if (typeof c.wait === "number") {
              await Bun.sleep(c.wait);
              continue;
            }
            controller.enqueue(enc.encode(`data: ${JSON.stringify(c)}\n\n`));
            if (wordDelayMs) await Bun.sleep(wordDelayMs);
          }
          controller.enqueue(enc.encode("data: [DONE]\n\n"));
          controller.close();
        },
      });
      return new Response(stream, { headers: { "content-type": "text/event-stream" } });
    },
  });
}
