// The words of the homepage.
import { agents, memory } from "../benchmarks/agents";
import { links, REPO } from "../site";

const [smelt, second] = memory.results;

/** Ways to install smelt. One without a command is a link. A `script` is what the command runs. */
export const methods = [
  { id: "shell", name: "Shell", command: "curl -fsSL https://smeltagent.dev/install.sh | sh", script: links.installer },
  { id: "cargo", name: "Cargo", command: `cargo install --locked --git ${REPO}.git smelt-agent` },
  { id: "binary", name: "Binary", text: "Builds for Linux, macOS and Windows" },
];

export const what = {
  title: "A lightweight coding agent for your terminal",
  text: "Starts instantly and stays light in long sessions. Make it yours with Lua.",
};
export const demo = "Here it finds a bug, fixes it and runs the tests.";
export const light = {
  title: "Half the memory of the next lightest agent",
  text: `After 64 turns, smelt holds ${smelt.value} MiB and ${agents[second.id].name} holds ${second.value} MiB.`,
  more: "See every benchmark",
};
export const move = {
  title: "Move around like in an editor",
  text: "The conversation has a real cursor. Jump, search and open files without leaving the keyboard.",
  more: "See every key",
};
/** What people do in "Move around like in an editor". A take's `id` names its recording. */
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
export const open = {
  title: "Open anything next to the chat",
  text: "Files, tools and a terminal open in windows inside smelt. Move and resize them with the mouse.",
  more: "See every command",
};
/** What people do in "Open anything next to the chat". */
export const windows = [
  {
    id: "edit",
    name: "Edit a file beside it",
    says: "/edit opens a file, and Alt+P puts it next to the chat. Drag the divider to resize it.",
  },
  {
    id: "window",
    name: "Move a window",
    says: "F12 opens the inspector, with the model, tokens and cost. Drag it where you want it.",
  },
  {
    id: "shell",
    name: "Use a terminal",
    says: "/shell opens your shell over the chat, and exit brings you back.",
  },
];
export const lua = {
  title: "Make it yours",
  text: "Pick a theme, or ask smelt for more. It writes the Lua and updates your open session.",
  more: "See more plugins",
};
/** What people change in "Make it yours". */
export const looks = [
  {
    id: "looks",
    name: "Change how the chat looks",
    says: "Bubbles, a timeline or panels. Each one is a small Lua file.",
  },
  {
    id: "themes",
    name: "Pick a theme",
    says: "/theme shows each one as you move through the list.",
  },
  {
    id: "sidebar",
    name: "Add a sidebar",
    says: "This one lists what changed as smelt works. Enter opens a file as a diff.",
  },
];
export const sdk = {
  title: "You can build on it",
  text: "The loop smelt runs on is also a Rust library. Give it a model and your own tools.",
  more: "Get the SDK",
};
