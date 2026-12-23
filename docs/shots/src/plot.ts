// Draws `fixtures/loss.png`, the plot the agent shows in the `graphics` scene: made-up losses of a
// training run that starts to overfit. It has no background and is as wide as the scene's
// terminal, so it sits in the transcript like an answer.
//
//   bun src/plot.ts
import path from "node:path";
import { chromium } from "playwright-core";

const WIDTH = 624;
const HEIGHT = 224;
const plot = { left: 40, right: WIDTH - 92, top: 34, bottom: HEIGHT - 30 };
const EPOCHS = 30;
const BEST = 12;
const MAX = 2;

const epochs = Array.from({ length: EPOCHS }, (_, i) => i + 1);
const wobble = (epoch: number, size: number) => size * Math.sin(epoch * 2.3) * Math.cos(epoch * 1.1);
const training = epochs.map((e) => 0.16 + 1.65 * Math.exp(-(e - 1) / 7) + wobble(e, 0.02));
const validation = epochs.map((e) => 0.55 + 1.3 * Math.exp(-(e - 1) / 4) + 0.0016 * Math.max(0, e - BEST) ** 2 + 0.012 * Math.max(0, e - BEST) + (e === BEST ? -0.03 : wobble(e, 0.02)));

const x = (epoch: number) => plot.left + ((epoch - 1) / (EPOCHS - 1)) * (plot.right - plot.left);
const y = (loss: number) => plot.bottom - (loss / MAX) * (plot.bottom - plot.top);
const line = (losses: number[]) => losses.map((loss, i) => `${i ? "L" : "M"}${x(i + 1).toFixed(1)} ${y(loss).toFixed(1)}`).join("");

const series = [
  { name: "validation", color: "#e76624", losses: validation },
  { name: "training", color: "#338ced", losses: training },
];

const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="${WIDTH}" height="${HEIGHT}">
${[0, 1, 2].map((loss) => `<path class="grid" d="M${plot.left} ${y(loss)}H${plot.right}"/><text x="${plot.left - 12}" y="${y(loss) + 5}" text-anchor="end">${loss}</text>`).join("")}
${[1, 10, 20, 30].map((epoch) => `<text x="${x(epoch)}" y="${plot.bottom + 22}" text-anchor="middle">${epoch}</text>`).join("")}
<text x="${plot.left - 12}" y="14" text-anchor="end">loss</text><text x="${plot.right + 14}" y="${plot.bottom + 22}">epoch</text>
<path class="best" d="M${x(BEST)} ${plot.top}V${plot.bottom}"/><text class="strong" x="${x(BEST) + 10}" y="${plot.top + 12}">best at epoch ${BEST}</text>
${series.map(({ name, color, losses }) => `<path class="line" stroke="${color}" d="${line(losses)}"/><circle cx="${x(EPOCHS)}" cy="${y(losses.at(-1)!)}" r="4" fill="${color}"/><text class="strong" x="${x(EPOCHS) + 14}" y="${y(losses.at(-1)!) + 5}">${name}</text>`).join("")}
<circle cx="${x(BEST)}" cy="${y(validation[BEST - 1])}" r="5" fill="${series[0].color}"/>
</svg>`;

const font = Buffer.from(await Bun.file(path.join(import.meta.dir, "../node_modules/@fontsource-variable/funnel-sans/files/funnel-sans-latin-wght-normal.woff2")).arrayBuffer()).toString("base64");
const browser = await chromium.launch({ executablePath: process.env.CHROME_PATH });
try {
  const page = await browser.newPage({ viewport: { width: WIDTH, height: HEIGHT }, deviceScaleFactor: 2 });
  await page.setContent(`<!doctype html><style>
@font-face{font-family:Text;src:url(data:font/woff2;base64,${font});font-weight:300 800}
body{margin:0}svg{display:block}
text{font:400 15px Text;fill:#a5a5a5}.strong{fill:#efefef}
.grid{stroke:#3a3a3a}.best{stroke:#a5a5a5;stroke-width:1.5;stroke-dasharray:6 4}
.line{fill:none;stroke-width:2.5;stroke-linejoin:round;stroke-linecap:round}
</style>${svg}`);
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({ path: path.join(import.meta.dir, "../fixtures/loss.png"), omitBackground: true });
} finally {
  await browser.close();
}
