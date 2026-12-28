import { benchmark } from "./benchmark.mjs";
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
      "Client connections",
      "SQL Server drivers send batches and RPCs over TDS. Embedded Rust applications call the engine directly.",
      "clients",
    ],
    [
      "braces",
      "T-SQL execution",
      "The engine uses the catalog to resolve names and types. It can execute a query plan in Rust or translate the query for SQLite.",
      "architecture",
    ],
    [
      "database",
      "SQLite storage",
      "SQLite stores tables and indexes in memory or on disk. The engine returns typed results through the same API that received the query.",
      "server",
    ],
  ];
  return `<section class="split architecture" id="architecture"><div class="diagram">${stack()}</div>
<div><div class="kicker">How it works</div><h2>Two ways in. One engine.</h2>
${rows.map(([ic, title, desc, path]) => `<a class="layer-link" href="/docs/${path}/">${icon(ic)}<div><h3>${title} ${icon("arrow-up-right")}</h3><p>${desc}</p></div></a>`).join("")}
</div></section>`;
}
function stack() {
  const blocks = ["TDS endpoint", "T-SQL engine", "SQLite"]
    .map(
      (name, i) => `<g class="layer-${i}" transform="translate(0 ${88 * i})">
<path d="M112 127v43l147 73 147-73v-43" fill="${["#fc7832", "#c7d3db", "#d0dce4"][i]}"/>
<path d="M259 201v42l147-73v-43Z" fill="${i === 0 ? "#e34f0e" : "#95a8b6"}"/>
<path d="M112 127l147 74 147-74-147-74Z" fill="${i === 0 ? "#ff965a" : "#f7fbfc"}"/>
<path d="M259 201v42"/>
<g transform="translate(127 147) skewY(26.7)" fill="#142532" stroke="none" font-family="Plex" font-size="17"> <text y="8">${name}</text></g>
<path d="M350 174l29-14" stroke-width="5"/>
</g>`,
    )
    .reverse()
    .join("");
  return `<svg class="stack" viewBox="0 0 540 465" role="img" aria-label="SQL drivers reach the T-SQL engine through the TDS endpoint. The Rust API enters the engine directly. SQLite stores tables in memory or on disk."><defs><pattern id="grid" width="56" height="28" patternUnits="userSpaceOnUse"><path d="M0 0L56 28M56 0L0 28" stroke="#cbd4d8" stroke-width=".7"/></pattern></defs>
<rect width="540" height="465" fill="url(#grid)"/>
<g stroke="#172736" fill="none" stroke-linejoin="round" stroke-width="1.65">
<path d="M112 108V353M406 108V353M259 30V441" stroke-dasharray="3 5"/>
${blocks}
<g transform="translate(259 127) matrix(1 .5 -1 .5 0 0)" stroke-width="7" stroke-linecap="round">
<path d="M-36 -13H31m-12-12 12 12-12 12M36 13H-31m12-12-12 12 12 12"/></g>
<path d="M169 98L84 53H22M391 225L448 196H520M161 365L106 393H22"/>
<g fill="#132638" stroke="none" font-size="18" font-family="Plex"><text x="22" y="42">SQL Server driver</text><text x="520" y="184" text-anchor="end">Rust API</text><text x="22" y="421">RAM / disk</text><circle cx="169" cy="98" r="4"/><circle cx="391" cy="225" r="4"/><circle cx="161" cy="365" r="4"/></g></g></svg>`;
}

export function buildDesigns({
  preview,
  layout,
  icon,
  code,
  examples,
  setups,
  released,
  stats,
  cards,
  repo,
  docs,
  bench,
}) {
  if (preview) {
    mkdirSync("dist/design-compare", { recursive: true });
    copyFileSync("designs/compare/index.html", "dist/design-compare/index.html");
  }
  const chart = benchmark(readFileSync("content/benchmarks.md", "utf8"));
  for (const key of preview ? ["home", "v2", "v3"] : ["home"]) {
    const refined = key === "home";
    const tech = key === "v3";
    const start = tech ? 0 : 2;
    const picker = `<div class="install-options" role="group" aria-label="Start server with">${setups.map(([name], i) => `<button type="button" aria-pressed="${!i}">${name}</button>`).join("")}</div>
      ${setups.map(([, command], i) => `<div class="install-command" ${i ? "hidden" : ""}>${code(command, "bash")}</div>`).join("")}`;
    const terminal = `<div class="terminal"><div class="tabs">${examples.map(([n], i) => `<button type="button" aria-pressed="${i === start}">${tech ? i + 1 + ". " : ""}${n}</button>`).join("")}</div>
 ${examples
   .map(
     (
       [, lang, s],
       i,
     ) => `<div class="sample" ${i === start ? "" : "hidden"}>${refined && i === 0 ? picker : code(refined && i === 2 ? s.replace("TABLE (", "TABLE (\n  ").replace("INT);", "INT\n);").replace(" VALUES ", "\nVALUES ").replace(" FROM ", "\nFROM ") : s, lang)}
 <div class="status">${icon(i === 2 ? "table-2" : "terminal")} ${[refined && released ? "Local demo · POSIX shell" : "Run in the repository root", "Open a second terminal", "Example result"][i]}${i === 2 ? (refined ? "<b><span>player</span> Lin &nbsp; <span>points</span> 57</b>" : "<b>Lin &nbsp; 57</b>") : ""}</div></div>`,
   )
   .join("")}</div>`;
    const intro = `<div class="intro"><div class="kicker">${tech ? "01 / DATABASE ENGINE" : "<i></i> Built in Rust &nbsp; / &nbsp; Powered by SQLite"}</div>
 <h1>We taught SQLite<br>to speak <em>T-SQL.</em></h1>
 ${refined ? '<p class="tagline">Turns out, it speaks very fast.</p>' : ""}
 <p>${refined ? "Run T‑SQL locally without installing SQL Server or Docker. Use your existing SQL Server drivers or embed the engine in Rust." : "Run T‑SQL locally with your existing SQL Server drivers. Embed the engine in Rust or start a server without Docker."}</p>
 <div class="cta"><a class="primary" href="${docs}">Get started ${icon("arrow-right")}</a><a class="secondary" href="${repo}">${icon("github")} View on GitHub</a></div>
 ${tech ? '<a class="arch" href="/docs/architecture/">Explore the architecture →</a>' : ""}</div>`;
    const metrics = `<div class="readouts">${stats.map(([ic, v, u, t]) => `<div>${refined ? icon(ic) : ""}<strong>${v}<small> ${u}</small></strong><span>${t}</span></div>`).join("")}</div>
 <div class="caption">Linux x86_64 · WAL full · 1M rows · 64 clients for point reads <a href="${bench}">Benchmark details ↗</a></div>`;
    const perf = `<section class="split"><div><div class="kicker">${tech ? "03 / " : ""}Benchmarks</div><h2>${refined ? "One VM. One million rows." : "Turns out, it speaks pretty fast."}</h2><p>We measured native PocketTSQL against SQL Server 2022 and SQL Server 2025 in Docker on the same Linux VM. This run did not include managed SQL services.</p><a class="link" href="${bench}">Results and methodology ${icon("arrow-right")}</a></div>${chart}</section>`;
    const use = `<section class="modes"><div class="kicker">${tech ? "04 / " : ""}Use cases</div><h2>Where PocketTSQL fits</h2><div class="cards">${cards.map(([ic, t, b, s]) => `<a href="/docs/${s}/">${icon(ic)}<h3>${t} ${icon("arrow-up-right")}</h3><p>${b}</p></a>`).join("")}</div></section>`;
    layout(
      `<main><section class="headline">${tech ? "" : wave()}<div class="wrap hero-grid">${intro}${tech ? stack() : terminal}</div></section>
 <div class="wrap">${metrics}${tech ? `<section class="split"><div><div class="kicker">02 / Quick start</div><h2>Your first query.</h2><p>Start the in-memory server, connect from another terminal with Go sqlcmd, then paste the T-SQL batch.</p><a class="link" href="${docs}">Setup guide ${icon("arrow-right")}</a></div>${terminal}</section>` : ""}
 ${perf}${refined ? architecture(icon) : ""}${use}</div></main>`,
      null,
      key,
    );
  }
}
