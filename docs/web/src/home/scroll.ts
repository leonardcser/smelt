// Moves the page from the keyboard. Each press goes one step on from where the
// last one was heading, and a held key moves at a steady speed.
const STEP = 100; // px
const SPEED = 1100; // px a second while a key is held
const EASE = 70; // ms, how fast the page catches up

const still = () => matchMedia("(prefers-reduced-motion: reduce)").matches;
const end = () => document.documentElement.scrollHeight - innerHeight;

let target = 0;
let at = 0;
let held = 0;
let frame = 0;
let last = 0;

function move(now: number) {
  const passed = Math.min(now - last, 50);
  last = now;
  target = Math.max(0, Math.min(end(), target + (held * SPEED * passed) / 1000));
  at = still() ? target : at + (target - at) * (1 - Math.exp(-passed / EASE));
  if (!held && Math.abs(target - at) < 0.5) at = target;
  scrollTo(0, at);
  frame = held || at !== target ? requestAnimationFrame(move) : 0;
}

function start() {
  if (frame) return;
  at = scrollY;
  last = performance.now();
  frame = requestAnimationFrame(move);
}

/** Moves one step down for 1, up for -1. */
export function step(direction: 1 | -1) {
  target = (frame ? target : scrollY) + direction * STEP;
  start();
}
/** Keeps moving until `release`. */
export function hold(direction: 1 | -1) {
  if (!frame) target = scrollY;
  held = direction;
  start();
}
export function release() {
  held = 0;
}
export function toStart() {
  target = 0;
  start();
}
export function toEnd() {
  target = end();
  start();
}
/** Leaves the page to the wheel or the finger that took it over. */
export function stop() {
  held = 0;
  cancelAnimationFrame(frame);
  frame = 0;
}
