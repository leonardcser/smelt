// The words of the homepage.
import { growth, memory } from "../benchmarks/agents";
import { REPO } from "../site";

const [, , early, , late] = growth.smelt;

const [smelt, second] = memory.results;

/** Ways to install smelt. One without a command is a link. */
export const methods = [
  { id: "shell", name: "Shell", command: "curl -fsSL https://smeltagent.dev/install.sh | sh" },
  { id: "cargo", name: "Cargo", command: `cargo install --locked --git ${REPO}.git smelt-agent` },
  { id: "binary", name: "Binary", text: "Builds for Linux, macOS and Windows" },
];

export const what = {
  title: "A lightweight coding agent for your terminal",
  text: "Ask for a change in plain words. smelt edits your files and runs your commands, with the model you already use.",
};
export const demo = "Here it finds a bug, fixes it and runs the tests. By default, it asks before it edits.";
export const light = {
  title: "It is light",
  text: `After 64 turns, smelt holds ${smelt.value} MiB. The next lightest agent holds ${second.value}.`,
  more: "See every benchmark",
};
export const scale = {
  title: "It stays light",
  text: `Long sessions barely add to it: ${late - early} MiB in the last 48 turns.`,
  more: "How it was measured",
};
export const move = {
  title: "Move around like in an editor",
  text: "The conversation has a real cursor. Jump, search and open files without leaving the keyboard.",
  more: "See every key",
};
/** What people do in "Move around like in an editor". A take's `id` names the recording in `sessions/`. */
export const moves = [
  {
    id: "jump",
    name: "Jump to my previous message",
    says: "Alt+Shift+Up goes back one message at a time, up to your very first.",
  },
  {
    id: "find",
    name: "Find a word",
    says: "/ searches the conversation, and n goes to the next match.",
  },
  {
    id: "open",
    name: "Open a file it mentions",
    says: "In Vim mode, gf opens the file under the cursor. On a line, a brings it back to ask about.",
  },
];
export const lua = {
  title: "Make it yours",
  text: "Tell smelt what to change. It writes the Lua and updates your open session.",
  more: "See more plugins",
};
/** What people ask for in "Make it yours". */
export const requests = [
  {
    id: "windows-95",
    name: "Look like Windows 95",
    says: "It writes a plugin: a theme, a title bar, a menu and a taskbar.",
  },
  {
    id: "show-less",
    name: "Show me less of each tool call",
    says: "There is a setting for that. It changes one line.",
  },
  {
    id: "file-sidebar",
    name: "Show what changed in a sidebar",
    says: "It writes a plugin, and the changed files open next to the chat.",
  },
];
export const sdk = {
  title: "You can build on it",
  text: "The loop smelt runs on is also a Rust library. Give it a model and your own tools.",
  more: "Get the SDK",
};
