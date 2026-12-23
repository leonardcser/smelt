// The logo's flame is 49 pixels, which make a block of seven by seven.
import svg from "../../../docs/logo-light.svg?raw";

const COLORS = ["#af0000", "#ff5f00", "#ff8700", "#ffd700"];
export const SIDE = 7;

/** The flame's pixels, hottest at the bottom. */
export const pixels = [...svg.matchAll(/fill="([^"]+)"/g)]
  .map(([, fill]) => COLORS.indexOf(fill))
  .filter((heat) => heat >= 0)
  .sort((a, b) => a - b)
  .map((heat, i) => ({ x: i % SIDE, y: Math.floor(i / SIDE), fill: COLORS[heat] }));
