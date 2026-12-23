// The icons of the docs' tabs, by what the tab is about.
import openai from "@fortawesome/fontawesome-free/svgs/brands/openai.svg?raw";
import { Cable, CircleUserRound, Download, HardDrive, KeyRound, Package, SquareTerminal } from "@lucide/svelte";
import anthropic from "simple-icons/icons/anthropic.svg?raw";
import copilot from "simple-icons/icons/githubcopilot.svg?raw";
import ollama from "simple-icons/icons/ollama.svg?raw";
import { render } from "svelte/server";
import claude from "../icons/agent/claude-code.svg?raw";
import kimi from "../icons/brand/kimi.svg?raw";
import llamacpp from "../icons/brand/llamacpp.svg?raw";

const drawn = (Icon: typeof Cable) => render(Icon, { props: { size: 16 } }).body;
const brand = (svg: string) => `<span class="icon">${svg}</span>`;

const ICONS: [RegExp, string][] = [
  [/^install script/i, drawn(SquareTerminal)],
  [/^prebuilt binaries/i, drawn(Download)],
  [/^from source/i, drawn(Package)],
  [/^subscription/i, drawn(CircleUserRound)],
  [/^api key/i, drawn(KeyRound)],
  [/^local model/i, drawn(HardDrive)],
  [/^acp agent/i, drawn(Cable)],
  [/^claude code/i, brand(claude)],
  [/^anthropic/i, brand(anthropic)],
  [/^(openai|chatgpt)/i, brand(openai)],
  [/^github copilot/i, brand(copilot)],
  [/^kimi/i, brand(kimi)],
  [/^ollama/i, brand(ollama)],
  [/^llama\.cpp/i, brand(llamacpp)],
];

/** The icon for a tab with this title, if it has one. */
export function tabIcon(title: string): string {
  const [, icon] = ICONS.find(([about]) => about.test(title)) ?? [];
  return icon ? `<span class="tab-icon" aria-hidden="true">${icon}</span>` : "";
}
