import { copyFileSync, readFileSync, mkdirSync } from "node:fs";

function wave() {
  const lines = Array.from(
    { length: 55 },
    (_, i) =>
      `<path d="M-40 ${340 + i * 4}C 170 ${470 + i * 2} 270 ${30 + i * 9} 485 ${225 + i * 3} S 800 ${450 - i * 9} 1050 ${85 + i * 7}"/>`,
  ).join("");
  return `<svg class="wave" viewBox="0 0 1000 600" fill="none" aria-hidden="true"><defs><linearGradient id="tide"><stop stop-color="#FF7426" stop-opacity="0"/><stop offset=".29" stop-color="#FF7426"/><stop offset=".84" stop-color="#fb8d42"/><stop offset="1" stop-color="#ff5717" stop-opacity="0"/></linearGradient></defs><g stroke="url(#tide)" stroke-width=".9">${lines}</g></svg>`;
}
function architecture(icon) {
  const rows = [
    [
      "network",
      "TDS protocol",
      "Your SQL Server driver sends a query over TDS 7.4 or 8.0. The embedded API skips this step.",
      "clients",
    ],
    [
      "braces",
      "Rust engine",
      "The engine parses T-SQL, resolves names and types, and plans the query.",
      "architecture",
    ],
    [
      "database",
      "SQLite storage",
      "SQLite stores your tables in memory or on disk. Results travel back through the same connection.",
      "server",
    ],
  ];
  return `<section class="split architecture" id="architecture"><div class="diagram">${stack()}</div>
<div><div class="kicker">How it works</div><h2>From driver to disk.</h2>
${rows.map(([ic, title, desc, path]) => `<a class="layer-link" href="/docs/${path}/">${icon(ic)}<div><h3>${title} ${icon("arrow-up-right")}</h3><p>${desc}</p></div></a>`).join("")}
</div></section>`;
}
function stack() {
  const blocks = ["TDS", "Rust", "SQLite"]
    .map(
      (name, i) => `<g class="layer-${i}" transform="translate(0 ${88 * i})">
<path d="M112 127v43l147 73 147-73v-43" fill="${["#fc7832", "#c7d3db", "#d0dce4"][i]}"/>
<path d="M259 201v42l147-73v-43Z" fill="${i === 0 ? "#e34f0e" : "#95a8b6"}"/>
<path d="M112 127l147 74 147-74-147-74Z" fill="${i === 0 ? "#ff965a" : "#f7fbfc"}"/>
<path d="M259 201v42"/>
<g transform="translate(138 153) skewY(26)" fill="#142532" stroke="none" font-family="Plex" font-size="16"> <text y="8">${name}</text></g>
<path d="M350 174l29-14" stroke-width="5"/>
</g>`,
    )
    .reverse()
    .join("");
  return `<svg class="stack" viewBox="0 0 540 465" role="img" aria-label="SQL Server clients connect over TDS to the Rust engine with SQLite storage"><defs><pattern id="grid" width="56" height="28" patternUnits="userSpaceOnUse"><path d="M0 0L56 28M56 0L0 28" stroke="#cbd4d8" stroke-width=".7"/></pattern></defs>
<rect width="540" height="465" fill="url(#grid)"/>
<g stroke="#172736" fill="none" stroke-linejoin="round" stroke-width="1.65">
<path d="M112 108V353M406 108V353M259 30V441" stroke-dasharray="3 5"/>
${blocks}
<g transform="translate(259 128) matrix(1 .5 -1 .5 0 0)" fill="#152435"><ellipse cy="-24" rx="42" ry="16"/><path d="M-42 -15Q0 12 42 -15V2Q0 29 -42 2ZM-42 12Q0 39 42 12V29Q0 59 -42 29Z"/></g>
<path d="M169 86L105 53H32M383 229L448 198H515M161 365L106 393H32"/>
<g fill="#132638" stroke="none" font-size="14" font-family="Plex"><text x="32" y="43">PROTOCOL</text><text x="457" y="187">ENGINE</text><text x="32" y="418">STORAGE</text><circle cx="169" cy="86" r="4"/><circle cx="383" cy="229" r="4"/><circle cx="161" cy="365" r="4"/></g></g></svg>`;
}

export function buildDesigns({
  preview,
  layout,
  icon,
  code,
  examples,
  stats,
  cards,
  repo,
  docs,
  bench,
}) {
  if (preview) {
    mkdirSync("dist/compare", { recursive: true });
    copyFileSync("designs/compare/index.html", "dist/compare/index.html");
  }
  for (const file of ["designs.css", "designs.js"])
    copyFileSync("designs/" + file, "dist/" + file);
  const workloads = readFileSync("content/benchmarks.md", "utf8")
    .split("\n")
    .filter((line) => /^\| (SELECT|INSERT|UPDATE|GROUP BY)/.test(line))
    .map((line) =>
      line
        .split("|")
        .slice(1, -1)
        .map((cell) => cell.trim()),
    );
  const initial = workloads.find(([name]) => name === "SELECT · 64 clients");
  const scores = initial.slice(2).map((x) => Number(x.replaceAll(",", "")));
  const chart = `<div class="perf"><label>Workload <select aria-label="Benchmark workload">${workloads.map(([label, , full, sql], i) => `<option data-full="${full}" data-sql="${sql}" ${label === initial[0] ? "selected" : ""}>${label}</option>`).join("")}</select></label>
 <div class="numbers" aria-live="polite">${["PocketTSQL · WAL full", "SQL Server 2022 · Docker"].map((label, i) => `<div><span>${label}</span><strong>${initial[i + 2]} QPS</strong><div class="track"><div style="width:${(100 * scores[i]) / Math.max(...scores)}%"></div></div></div>`).join("")}</div></div>`;
  for (const key of preview ? ["home", "v2", "v3"] : ["home"]) {
    const refined = key === "home";
    const tech = key === "v3";
    const start = tech ? 0 : 2;
    const terminal = `<div class="terminal"><div class="tabs">${examples.map(([n], i) => `<button aria-pressed="${i === start}">${tech ? i + 1 + ". " : ""}${n}</button>`).join("")}</div>
 ${examples
   .map(
     (
       [, lang, s],
       i,
     ) => `<div class="sample" ${i === start ? "" : "hidden"}>${code(refined && i === 2 ? s.replace("TABLE (", "TABLE (\n  ").replace("INT);", "INT\n);").replace(" VALUES ", "\nVALUES ").replace(" FROM ", "\nFROM ") : s, lang)}
 <div class="status">${icon(i === 2 ? "table-2" : "terminal")} ${["Run in the repository root", "Open a second terminal", "Example result"][i]}${i === 2 ? (refined ? "<b><span>player</span> Lin &nbsp; <span>points</span> 57</b>" : "<b>Lin &nbsp; 57</b>") : ""}</div></div>`,
   )
   .join("")}</div>`;
    const intro = `<div class="intro"><div class="kicker">${tech ? "01 / DATABASE ENGINE" : "<i></i> Built in Rust &nbsp; / &nbsp; Powered by SQLite"}</div>
 <h1>We taught SQLite<br>to speak <em>T-SQL.</em></h1>
 <p>${refined ? "Run T‑SQL locally with your SQL Server drivers. Start a lightweight server for tests or embed the engine in Rust." : "Run T‑SQL locally with your existing SQL Server drivers. Embed the engine in Rust or start a server without Docker."}</p>
 <div class="cta"><a class="primary" href="${docs}">Get started ${icon("arrow-right")}</a><a class="secondary" href="${repo}">${icon("github")} View on GitHub</a></div>
 ${tech ? '<a class="arch" href="/docs/architecture/">Explore the architecture →</a>' : ""}</div>`;
    const metrics = `<div class="readouts">${stats.map(([ic, v, u, t]) => `<div>${refined ? icon(ic) : ""}<strong>${v}<small> ${u}</small></strong><span>${t}</span></div>`).join("")}</div>
 <div class="caption">Linux x86_64 · WAL full · 64 connections for reads <a href="${bench}">Benchmark details ↗</a></div>`;
    const perf = `<section class="split"><div><div class="kicker">${tech ? "03 / " : ""}Benchmarks</div><h2>Turns out, it speaks pretty fast.</h2><p>Compare short runs on the same Linux machine using the Microsoft Go driver. The point-read test uses 1,000 rows and a prewarmed connection pool.</p><a class="link" href="${bench}">Results and methodology ${icon("arrow-right")}</a></div>${chart}</section>`;
    const use = `<section class="modes"><div class="kicker">${tech ? "04 / " : ""}Use cases</div><h2>Where PocketTSQL fits</h2><div class="cards">${cards.map(([ic, t, b, s]) => `<a href="/docs/${s}/">${icon(ic)}<h3>${t} ${icon("arrow-up-right")}</h3><p>${b}</p></a>`).join("")}</div></section>`;
    layout(
      `<main><section class="headline">${tech ? "" : wave()}<div class="wrap hero-grid">${intro}${tech ? stack() : terminal}</div></section>
 <div class="wrap">${metrics}${tech ? `<section class="split"><div><div class="kicker">02 / Quick start</div><h2>Your first query.</h2><p>Start the in-memory server, connect from another terminal with Go sqlcmd, then paste the T-SQL batch.</p><a class="link" href="${docs}">Setup guide ${icon("arrow-right")}</a></div>${terminal}</section>` : ""}
 ${refined ? architecture(icon) : ""}${perf}${use}</div></main>`,
      null,
      key,
    );
  }
}
