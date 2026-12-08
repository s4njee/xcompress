#!/usr/bin/env python3
"""Render the CSV from codec_sweep.py as one self-contained HTML report.

Every chart plots compression ratio (up is better) against one cost on a log
axis (left is cheaper), so the six panels read the same way: archive and
extract wall time, CPU seconds and peak memory. A table holds every number.
"""

import argparse
import csv
import html
import json
from pathlib import Path

CODECS = ["zstd", "xz", "bzip3", "xc-bzip3"]

PAGE = """<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>__TITLE__</title>
<style>
.viz-root {
  color-scheme: light;
  --page: #f9f9f9; --surface-1: #ffffff;
  --text-primary: #191919; --text-secondary: #666666;
  --grid: #e7e7e7; --axis: #c2c2c2; --ring: rgba(11,11,11,0.10);
  --s-zstd: #257de0; --s-xz: #f47230; --s-bzip3: #00b894;
}
@media (prefers-color-scheme: dark) {
  :root:where(:not([data-theme="light"])) .viz-root {
    color-scheme: dark;
    --page: #0b0b0b; --surface-1: #191919;
    --text-primary: #efefef; --text-secondary: #9c9c9c;
    --grid: #303030; --axis: #474747; --ring: rgba(255,255,255,0.10);
    --s-zstd: #338ced; --s-xz: #e76624; --s-bzip3: #00a888;
  }
}
:root[data-theme="dark"] .viz-root {
  color-scheme: dark;
  --page: #0b0b0b; --surface-1: #191919;
  --text-primary: #efefef; --text-secondary: #9c9c9c;
  --grid: #303030; --axis: #474747; --ring: rgba(255,255,255,0.10);
  --s-zstd: #338ced; --s-xz: #e76624; --s-bzip3: #00a888;
}
* { box-sizing: border-box; }
body { margin: 0; }
.viz-root { background: var(--page); color: var(--text-primary); min-height: 100vh;
  font: 14px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif; padding: 32px 24px 48px; }
main { max-width: 1180px; margin: 0 auto; }
h1 { font-size: 22px; font-weight: 600; margin: 0 0 4px; }
h2 { font-size: 16px; font-weight: 600; margin: 32px 0 12px; }
.sub { color: var(--text-secondary); margin: 0 0 20px; max-width: 80ch; }
.tiles { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 12px; }
.tile { background: var(--surface-1); border-radius: 12px; box-shadow: 0 0 0 1px var(--ring);
  padding: 14px 16px; }
.tile .k { color: var(--text-secondary); font-size: 12px; }
.tile .v { font-size: 24px; font-weight: 600; margin: 2px 0; }
.tile .d { color: var(--text-secondary); font-size: 12px; }
.legend { display: flex; gap: 18px; margin: 4px 0 12px; color: var(--text-secondary); }
.legend span { display: inline-flex; align-items: center; gap: 6px; }
.legend i { width: 10px; height: 10px; border-radius: 50%; display: inline-block; }
.grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(340px, 1fr)); gap: 12px; }
.panel { background: var(--surface-1); border-radius: 12px; box-shadow: 0 0 0 1px var(--ring);
  padding: 12px 12px 4px; position: relative; }
.panel h3 { font-size: 13px; font-weight: 600; margin: 0 0 2px 4px; }
.panel svg { display: block; width: 100%; height: auto; overflow: visible; }
.tick { fill: var(--text-secondary); font-size: 10px; font-variant-numeric: tabular-nums; }
.axis-title { fill: var(--text-secondary); font-size: 11px; }
.gl { stroke: var(--grid); stroke-width: 1; }
.base { stroke: var(--axis); stroke-width: 1; }
.lbl { fill: var(--text-primary); font-size: 10px; }
.tip { position: fixed; pointer-events: none; background: var(--surface-1); color: var(--text-primary);
  box-shadow: 0 0 0 1px var(--ring), 0 4px 16px rgba(0,0,0,.12); border-radius: 8px;
  padding: 8px 10px; font-size: 12px; display: none; z-index: 10; min-width: 220px; }
.tip b { font-weight: 600; }
.tip table { border-collapse: collapse; margin-top: 4px; font-variant-numeric: tabular-nums; }
.tip td { padding: 1px 0; } .tip td + td { text-align: right; padding-left: 12px; }
.tip .hl td { font-weight: 600; }
table.data { width: 100%; border-collapse: collapse; background: var(--surface-1);
  border-radius: 12px; box-shadow: 0 0 0 1px var(--ring); overflow: hidden; font-size: 12.5px; }
table.data th, table.data td { padding: 6px 10px; text-align: right; white-space: nowrap;
  font-variant-numeric: tabular-nums; border-bottom: 1px solid var(--grid); }
table.data th { color: var(--text-secondary); font-weight: 500; position: sticky; top: 0;
  background: var(--surface-1); }
table.data th:first-child, table.data td:first-child,
table.data th:nth-child(2), table.data td:nth-child(2) { text-align: left; }
table.data tr.best td { font-weight: 600; }
.scroll { overflow-x: auto; }
.dot { display: inline-block; width: 8px; height: 8px; border-radius: 50%; margin-right: 6px; }
.notes { color: var(--text-secondary); max-width: 90ch; }
.notes li { margin: 4px 0; }
</style>
</head>
<body>
<div class="viz-root"><main>
<h1>__TITLE__</h1>
<p class="sub">__SUBTITLE__</p>
<div class="tiles" id="tiles"></div>
<h2>Ratio against cost</h2>
<p class="sub">Each point is one setting; lines join a codec's settings in order. Up is a smaller archive,
left is cheaper. Cost axes are logarithmic. Hover a point for every number.</p>
<div class="legend" id="legend"></div>
<div class="grid" id="charts"></div>
<h2>All results</h2>
<div class="scroll"><table class="data" id="table"></table></div>
<h2>Method</h2>
<ul class="notes">__NOTES__</ul>
</main><div class="tip" id="tip"></div></div>
<script>
const ROWS = __DATA__;
const CODECS = ["zstd", "xz", "bzip3", "xc-bzip3"].filter(c => ROWS.some(r => r.codec === c));
// xc-bzip3 shares bzip3's hue (same codec) and is told apart by hollow markers,
// so the charts stay within three all-pairs-safe hues.
const color = c => `var(--s-${c === "xc-bzip3" ? "bzip3" : c})`;
const hollow = c => c === "xc-bzip3";
const swatch = c => hollow(c)
  ? `<span class="dot" style="background:transparent;box-shadow:inset 0 0 0 2px ${color(c)}"></span>`
  : `<span class="dot" style="background:${color(c)}"></span>`;
const GB = 1e9, MIB = 1048576;
const fmtS = s => s >= 100 ? s.toFixed(0) + " s" : s >= 10 ? s.toFixed(1) + " s" : s.toFixed(2) + " s";
const fmtMiB = m => m >= 1024 ? (m / 1024).toFixed(m >= 10240 ? 0 : 1) + " GiB" : m.toFixed(m >= 100 ? 0 : 1) + " MiB";
const fmtB = b => b >= GB ? (b / GB).toFixed(3) + " GB" : (b / 1e6).toFixed(1) + " MB";
const PANELS = [
  ["archive_elapsed_s", "Archive · wall time", fmtS],
  ["archive_cpu_s", "Archive · CPU seconds", fmtS],
  ["archive_rss_mib", "Archive · peak memory", fmtMiB],
  ["extract_elapsed_s", "Decompress · wall time", fmtS],
  ["extract_cpu_s", "Decompress · CPU seconds", fmtS],
  ["extract_rss_mib", "Decompress · peak memory", fmtMiB],
];
const original = ROWS[0].original_bytes;

// Headline tiles: the best ratio each codec reached.
const tiles = document.getElementById("tiles");
for (const c of CODECS) {
  const best = ROWS.filter(r => r.codec === c).reduce((a, b) => b.ratio > a.ratio ? b : a);
  tiles.insertAdjacentHTML("beforeend", `<div class="tile"><div class="k">${swatch(c)}Best ${c} (${best.setting})</div>
    <div class="v">${best.ratio.toFixed(2)}×</div>
    <div class="d">${fmtB(best.compressed_bytes)} · archive ${fmtS(best.archive_elapsed_s)} · decompress ${fmtS(best.extract_elapsed_s)}</div></div>`);
}
document.getElementById("legend").innerHTML = CODECS.map(c =>
  `<span>${swatch(c)}${c}</span>`).join("");

// Log-axis ticks that never crowd: decades (with 3s when the range is short)
// for seconds, powers of four for memory so the labels land on whole MiB/GiB.
function logTicks(lo, hi, memory) {
  const out = [];
  if (memory) {
    for (let v = 1; v <= hi; v *= 4) if (v >= lo) out.push(v);
    return out;
  }
  const mults = Math.log10(hi / lo) > 3 ? [1] : [1, 3];
  for (let e = Math.floor(Math.log10(lo)); e <= Math.ceil(Math.log10(hi)); e++)
    for (const m of mults) { const v = m * 10 ** e; if (v >= lo && v <= hi) out.push(v); }
  return out;
}
function niceTicks(lo, hi, n) {
  const step0 = (hi - lo) / n, mag = 10 ** Math.floor(Math.log10(step0));
  const step = [1, 2, 2.5, 5, 10].map(m => m * mag).find(s => s >= step0);
  const out = []; for (let v = Math.ceil(lo / step) * step; v <= hi + 1e-9; v += step) out.push(+v.toFixed(6));
  return out;
}

const tip = document.getElementById("tip");
function showTip(ev, r, key) {
  const rows = [["Compressed", fmtB(r.compressed_bytes)], ["Ratio", r.ratio.toFixed(3) + "×"],
    ["Archive wall", fmtS(r.archive_elapsed_s), "archive_elapsed_s"], ["Archive CPU", fmtS(r.archive_cpu_s), "archive_cpu_s"],
    ["Archive memory", fmtMiB(r.archive_rss_mib), "archive_rss_mib"],
    ["Decompress wall", fmtS(r.extract_elapsed_s), "extract_elapsed_s"], ["Decompress CPU", fmtS(r.extract_cpu_s), "extract_cpu_s"],
    ["Decompress memory", fmtMiB(r.extract_rss_mib), "extract_rss_mib"]];
  tip.innerHTML = `<b>${swatch(r.codec)}${r.codec} ${r.setting}</b>
    <table>${rows.map(([k, v, f]) => `<tr class="${f === key ? "hl" : ""}"><td>${k}</td><td>${v}</td></tr>`).join("")}</table>`;
  tip.style.display = "block";
  const w = tip.offsetWidth, h = tip.offsetHeight;
  let x = ev.clientX + 14, y = ev.clientY + 14;
  if (x + w > innerWidth - 8) x = ev.clientX - w - 14;
  if (y + h > innerHeight - 8) y = ev.clientY - h - 14;
  tip.style.left = x + "px"; tip.style.top = y + "px";
}

const yLo = Math.floor(Math.min(...ROWS.map(r => r.ratio)) * 10 - 1) / 10;
const yHi = Math.ceil(Math.max(...ROWS.map(r => r.ratio)) * 10 + 1) / 10;
const charts = document.getElementById("charts");
const NS = "http://www.w3.org/2000/svg";
for (const [key, title, fmt] of PANELS) {
  const W = 380, H = 260, m = { l: 40, r: 12, t: 10, b: 34 };
  const vals = ROWS.map(r => r[key]).filter(v => v > 0);
  const xLo = Math.min(...vals) / 1.3, xHi = Math.max(...vals) * 1.3;
  const X = v => m.l + (Math.log10(v) - Math.log10(xLo)) / (Math.log10(xHi) - Math.log10(xLo)) * (W - m.l - m.r);
  const Y = v => H - m.b - (v - yLo) / (yHi - yLo) * (H - m.t - m.b);
  let s = "";
  for (const t of niceTicks(yLo, yHi, 7))
    s += `<line class="gl" x1="${m.l}" x2="${W - m.r}" y1="${Y(t)}" y2="${Y(t)}"/><text class="tick" x="${m.l - 6}" y="${Y(t) + 3}" text-anchor="end">${t}×</text>`;
  for (const t of logTicks(xLo, xHi, key.endsWith("rss_mib")))
    s += `<text class="tick" x="${X(t)}" y="${H - m.b + 14}" text-anchor="middle">${fmt(t).replace(".00", "").replace(".0 ", " ")}</text>`;
  const labels = [];
  s += `<line class="base" x1="${m.l}" x2="${W - m.r}" y1="${H - m.b}" y2="${H - m.b}"/>`;
  s += `<text class="axis-title" x="${(m.l + W - m.r) / 2}" y="${H - 4}" text-anchor="middle">${title.split(" · ")[1]} (log) →</text>`;
  for (const c of CODECS) {
    const pts = ROWS.filter(r => r.codec === c && r[key] > 0);
    s += `<polyline fill="none" stroke="${color(c)}" stroke-width="2" stroke-linejoin="round" points="${pts.map(r => X(r[key]) + "," + Y(r.ratio)).join(" ")}"/>`;
    for (const r of pts)
      s += hollow(c)
        ? `<circle cx="${X(r[key])}" cy="${Y(r.ratio)}" r="3.5" fill="var(--surface-1)" stroke="${color(c)}" stroke-width="2"/>`
        : `<circle cx="${X(r[key])}" cy="${Y(r.ratio)}" r="4" fill="${color(c)}" stroke="var(--surface-1)" stroke-width="2"/>`;
    // Direct label: the codec name beside its strongest setting.
    const last = pts[pts.length - 1];
    if (last) labels.push({ c, x: X(last[key]), y: Y(last.ratio) + 3 });
  }
  // Keep labels 12px apart vertically, and flip left of the point near the edge.
  labels.sort((a, b) => a.y - b.y);
  for (let i = 1; i < labels.length; i++) labels[i].y = Math.max(labels[i].y, labels[i - 1].y + 12);
  for (const l of labels) {
    const flip = l.x + 9 + l.c.length * 5.6 > W - 2;
    s += `<text class="lbl" x="${flip ? l.x - 9 : l.x + 9}" y="${l.y}" text-anchor="${flip ? "end" : "start"}">${l.c}</text>`;
  }
  const panel = document.createElement("div"); panel.className = "panel";
  panel.innerHTML = `<h3>${title}</h3><svg viewBox="0 0 ${W} ${H}" role="img" aria-label="Compression ratio against ${title}">${s}</svg>`;
  // Hover: nearest point within 18px, so targets are bigger than the marks.
  const svg = panel.querySelector("svg");
  svg.addEventListener("mousemove", ev => {
    const p = svg.createSVGPoint(); p.x = ev.clientX; p.y = ev.clientY;
    const q = p.matrixTransform(svg.getScreenCTM().inverse());
    let best = null, d = 18;
    for (const r of ROWS) { if (!(r[key] > 0)) continue;
      const dd = Math.hypot(X(r[key]) - q.x, Y(r.ratio) - q.y); if (dd < d) { d = dd; best = r; } }
    if (best) showTip(ev, best, key); else tip.style.display = "none";
  });
  svg.addEventListener("mouseleave", () => tip.style.display = "none");
  charts.appendChild(panel);
}

const cols = [["Codec", r => `${swatch(r.codec)}${r.codec}`], ["Setting", r => r.setting],
  ["Threads", r => r.threads || "auto"], ["Compressed", r => fmtB(r.compressed_bytes)], ["Ratio", r => r.ratio.toFixed(3) + "×"],
  ["Arch wall", r => fmtS(r.archive_elapsed_s)], ["Arch CPU", r => fmtS(r.archive_cpu_s)], ["Arch mem", r => fmtMiB(r.archive_rss_mib)],
  ["Decomp wall", r => fmtS(r.extract_elapsed_s)], ["Decomp CPU", r => fmtS(r.extract_cpu_s)], ["Decomp mem", r => fmtMiB(r.extract_rss_mib)]];
const bestRatio = Math.max(...ROWS.map(r => r.ratio));
document.getElementById("table").innerHTML = `<thead><tr>${cols.map(c => `<th>${c[0]}</th>`).join("")}</tr></thead><tbody>` +
  ROWS.map(r => `<tr class="${r.ratio === bestRatio ? "best" : ""}">${cols.map(c => `<td>${c[1](r)}</td>`).join("")}</tr>`).join("") + "</tbody>";
</script>
</body>
</html>
"""


def level(setting):
    """Order settings by strength: -9 < -9e, --level 4 < --level 32."""
    digits = "".join(ch for ch in setting if ch.isdigit())
    return int(digits) + (0.5 if setting.endswith("e") else 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", type=Path, help="CSV written by codec_sweep.py")
    parser.add_argument("output", type=Path, help="HTML file to write")
    parser.add_argument("--title", default="zstd vs xz vs bzip3")
    parser.add_argument("--subtitle", default="")
    parser.add_argument("--note", action="append", default=[], help="a method note (repeatable)")
    args = parser.parse_args()

    with args.results.open(newline="") as source:
        rows = list(csv.DictReader(source))
    for row in rows:
        for key, value in row.items():
            if key not in ("codec", "setting"):
                row[key] = float(value)
    rows.sort(key=lambda r: (CODECS.index(r["codec"]), level(r["setting"])))

    page = (PAGE.replace("__TITLE__", html.escape(args.title))
            .replace("__SUBTITLE__", html.escape(args.subtitle))
            .replace("__NOTES__", "".join(f"<li>{html.escape(n)}</li>" for n in args.note))
            .replace("__DATA__", json.dumps(rows).replace("</", "<\\/")))
    args.output.write_text(page, encoding="utf-8")


if __name__ == "__main__":
    main()
