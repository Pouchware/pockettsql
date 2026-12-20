import { seo, origin } from "./seo.mjs";
import { createHash } from "node:crypto";
import { transformSync } from "esbuild";
import { benchmark } from "./designs/benchmark.mjs";
import {
  readFileSync as read,
  writeFileSync as write,
  copyFileSync as copy,
  mkdirSync,
  rmSync,
} from "node:fs";
import { marked } from "marked";
import hljs from "highlight.js";
import octicons from "@primer/octicons";
const text = (f) => read(f, "utf8");
const repo = "https://github.com/Pouchware/pockettsql";
const icon = (name) =>
  name === "github"
    ? octicons["mark-github"].toSVG()
    : text("node_modules/lucide-static/icons/" + name + ".svg").replace(
        "<svg",
        '<svg aria-hidden="true"',
      );
rmSync("dist", { recursive: true, force: true });
mkdirSync("dist/assets", { recursive: true });
const assets = {};
function asset(name, bytes) {
  const hash = createHash("sha256").update(bytes).digest("hex").slice(0, 14);
  assets[name] = "/static/" + hash + "-" + name;
  write("dist" + assets[name], bytes);
}
mkdirSync("dist/static");
write(
  "dist/robots.txt",
  `User-agent: *\nAllow: /\n\nSitemap: ${origin}/sitemap.xml\n`,
);
write(
  "dist/_headers",
  "/static/*\n  Cache-Control: public, max-age=31536000, immutable\n",
);
asset("icon.svg", read("../brand/v2/icon.svg"));
for (const f of ["icon.svg", "premium.svg", "developer.svg", "social.png"])
  copy("../brand/v2/" + f, "dist/assets/" + f);
for (const [pkg, file, alias] of [
  [
    "@fontsource-variable/plus-jakarta-sans",
    "plus-jakarta-sans-latin-wght-normal",
    "jakarta",
  ],
  ["@fontsource/ibm-plex-mono", "ibm-plex-mono-latin-400-normal", "mono"],
  [
    "@fontsource/dm-serif-display",
    "dm-serif-display-latin-400-italic",
    "serif",
  ],
]) {
  asset(
    alias + ".woff2",
    read("node_modules/" + pkg + "/files/" + file + ".woff2"),
  );
  copy(
    "node_modules/" + pkg + "/LICENSE",
    "dist/assets/" + alias + "-license.txt",
  );
}
for (const pkg of ["lucide-static", "@primer/octicons"])
  copy(
    "node_modules/" + pkg + "/LICENSE",
    "dist/assets/" + pkg.split("/").pop() + "-license.txt",
  );
for (const file of [
  "style.css",
  "site.js",
  "designs/designs.css",
  "designs/designs.js",
]) {
  const source = text(file).replace(
    /\/assets\/([a-z]+\.woff2)/g,
    (_, key) => assets[key],
  );
  asset(
    file.split("/").pop(),
    transformSync(source, { loader: file.split(".").pop(), minify: true }).code,
  );
}
const readme = text("../README.md");
function extract(start, end) {
  const s = readme
    .split("\n## " + start + "\n")[1]
    ?.split("\n## " + end + "\n")[0];
  if (!s) throw Error(start);
  return s.trim();
}
const pages = [
  [
    "quick-start",
    "Quick start",
    "Get started",
    extract("Quick start", "Choose how to run").replaceAll("### ", "## "),
  ],
  ["server", "Server configuration", "Get started"],
  ["clients", "Connect a client", "Get started"],
  ["embedded", "Embed in Rust", "Guides"],
  ["docker", "Run with Docker", "Guides"],
  ["rust", "Rust dependency", "Guides"],
  ["github-actions", "GitHub Actions", "Guides"],
  ["dotnet", ".NET and EF Core", "Clients"],
  ["nodejs", "Node.js", "Clients"],
  ["python", "Python", "Clients"],

  [
    "migration",
    "Migrate a database",
    "Guides",
    extract("Migration", "Development"),
  ],
  [
    "compatibility",
    "SQL Server compatibility",
    "Reference",
    extract("Compatibility", "Migration")
      .replace("docs/testing.md", "/docs/testing/")
      .replaceAll("](tests/", "](" + repo + "/tree/main/tests/")
      .replace("- **T-SQL**", "## Language and storage\n\n- **T-SQL**")
      .replace("PocketTSQL cannot", "## Limits\n\nPocketTSQL cannot"),
  ],
  ["benchmarks", "Benchmarks", "Reference"],
  [
    "architecture",
    "Architecture",
    "Reference",
    text("../ARCHITECTURE.md")
      .split("## Compatibility Roadmap")[0]
      .replace(
        "# Architecture",
        "Follow a statement from a client connection to SQLite storage.",
      ),
  ],
  [
    "testing",
    "Testing",
    "Reference",
    text("../docs/testing.md")
      .replace("# Testing PocketTSQL", "")
      .replace(
        "../.github/workflows/ci.yml",
        repo + "/blob/main/.github/workflows/ci.yml",
      ),
  ],
  ["sql-server", "SQL Server", "Compare"],
  ["sqlite", "SQLite", "Compare"],
  ["testcontainers", "Testcontainers", "Compare"],
  ["localdb", "LocalDB", "Compare"],
  ["azure-sql-edge", "Azure SQL Edge", "Compare"],
].map(([slug, title, group, md]) => ({
  slug,
  title,
  group,
  md: md || text("content/" + slug + ".md"),
  url: (group === "Compare" ? "/compare/" : "/docs/") + slug + "/",
}));
const code = (value, lang = "text") =>
  `<div class="code"><div class="codebar"><span>${lang === "console" ? "Terminal" : lang}</span><button class="copy" aria-label="Copy code">${icon("copy")}<span>Copy</span></button></div><pre><code>${hljs.highlight(value, { language: lang === "console" ? "bash" : lang }).value}</code></pre></div>`;
marked.use({
  renderer: {
    code({ text, lang }) {
      return code(text, lang || "text");
    },
    table(t) {
      return (
        '<div class="table">' +
        Object.getPrototypeOf(this).table.call(this, t) +
        "</div>"
      );
    },
  },
});
const docs = pages[0].url,
  bench = pages.find((p) => p.slug === "benchmarks").url;
const logo = `<a class="brand" href="/"><img width="40" height="40" src="${assets["icon.svg"]}" alt="">Pocket<span>TSQL</span></a>`;
const nav = `<a href="${docs}">Documentation</a><a href="${bench}">Benchmarks</a><a href="/docs/compatibility/">Compatibility</a>`;
const gh = `<a class="github" href="${repo}">${icon("github")} GitHub ${icon("arrow-up-right")}</a>`;
const search = `<dialog aria-label="Search documentation"><div class="searchbox">${icon("search")}<input aria-label="Search documentation" placeholder="Search the docs…" type="search"><button aria-label="Close search" id="close">${icon("x")}</button></div><div id="results"></div><div class="search-hints"><span class="typing">Esc · Browse &nbsp; ↓ ↑ or Ctrl+N / Ctrl+P</span><span class="browsing">j k · Move &nbsp; gg G · First / last &nbsp; i · Edit</span><span>↵ Open<span class="browsing"> &nbsp; Esc Close</span></span></div></dialog>`;
const preview = process.argv.includes("--preview");
function layout(body, page, design) {
  const current = !design || design === "home";
  const alternate = !current && design !== "v1";
  const themeControl = current
    ? `<button class="theme" aria-label="Toggle color scheme">${icon("sun")}${icon("moon")}</button>`
    : "";
  const dir = "dist" + (!current ? "/" + design + "/" : page?.url || "/");
  mkdirSync(dir, { recursive: true });
  write(
    dir + "index.html",
    `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
${seo(page)}
${["jakarta", "mono", ...(!page ? ["serif"] : [])].map((n) => `<link rel="preload" as="font" type="font/woff2" href="${assets[n + ".woff2"]}" crossorigin>`).join("")}
<link rel="icon" href="${assets["icon.svg"]}"><link rel="stylesheet" href="${assets["style.css"]}">${!current ? '<meta name="robots" content="noindex">' : ""}
${current || alternate ? `<link rel="stylesheet" href="${assets["designs.css"]}"><script defer src="${assets["designs.js"]}"></script>` : ""}
${current ? '<script>try{document.documentElement.dataset.theme=localStorage.getItem("pt-theme")||"dark"}catch{}</script>' : ""}<script defer src="${assets["site.js"]}"></script></head>
<body class="${current ? "v2 refined" : design}"><a class="skip" href="#main">Skip to content</a><header><div class="wrap bar">${logo}<nav id="nav">${nav}</nav><div class="actions">${themeControl}<button id="search"><span class="sr-only">Search documentation</span>${icon("search")}<kbd><span class="sr-only">Command </span>${icon("command")}K</kbd></button>${gh}<button id="menu" aria-label="Toggle navigation" aria-expanded="false">${icon("menu")}</button></div></div></header>
${body.replace("<main", '<main id="main" tabindex="-1"')}
<footer><div class="wrap bar">${logo}<span>MIT / Apache-2.0</span><a href="${docs}">Docs</a>${gh}</div></footer>${search}</body></html>`,
  );
}
const searchIndex = [];
for (const [i, page] of pages.entries()) {
  const toc = [];
  const html = marked.parse(page.md).replace(/<h2>(.*?)<\/h2>/g, (_, title) => {
    const id = title
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/-$/, "");
    toc.push(`<a href="#${id}">${title}</a>`);
    return `<h2 id="${id}">${title}</h2>`;
  });
  searchIndex.push({
    title: page.title,
    url: page.url,
    body: page.md.replace(/[\n#*`]/g, " "),
  });
  const side = pages
    .map(
      (item, j) =>
        (pages[j - 1]?.group !== item.group
          ? "<b>" + item.group + "</b>"
          : "") +
        `<a ${item === page ? 'aria-current="page"' : ""} href="${item.url}">${item.title}</a>`,
    )
    .join("");
  const adjacent = [pages[i - 1], pages[i + 1]]
    .map((p, j) =>
      p
        ? `<a href="${p.url}">${j ? "Next →" : "← Previous"}<strong>${p.title}</strong></a>`
        : "<span></span>",
    )
    .join("");
  layout(
    `<main class="wrap docs"><details class="mobile"><summary>All guides</summary>${side}</details><aside>${side}</aside><article><div class="eyebrow">${page.group}</div><h1>${page.title}</h1>${page.slug === "benchmarks" ? html.replace('<div class="table">', benchmark(page.md) + '<div class="table">') : html}<div class="next">${adjacent}</div></article><aside class="toc">${toc.length ? "<b>On this page</b>" : ""}${toc.join("")}<a class="source" href="${repo}">${icon("github")} Source code</a></aside></main>`,
    page,
  );
}
write("dist/search.json", JSON.stringify(searchIndex));
write(
  "dist/sitemap.xml",
  '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">' +
    ["/", ...pages.map((p) => p.url)]
      .map((u) => "<url><loc>https://pockettsql.com" + u + "</loc></url>")
      .join("") +
    "</urlset>",
);
mkdirSync("dist/docs", { recursive: true });
write(
  "dist/docs/index.html",
  '<!doctype html><html lang="en"><title>PocketTSQL Docs</title><link rel="canonical" href="https://pockettsql.com/docs/quick-start/"><meta charset="utf-8"><meta http-equiv="refresh" content="0;url=' +
    docs +
    '"><a href="' +
    docs +
    '">Quick start</a>',
);
const stats = [
  ["package", "24", "MiB", "Server binary"],
  ["timer", "104", "ms", "Cold start"],
  ["zap", "148k", "QPS", "Point reads"],
  ["memory-stick", "27.2", "MiB", "Idle RSS"],
];
const released = (preview && process.env.PREVIEW_PACKAGES === "1") || readme.includes("<!-- packages: live -->");
const commands = (heading) => {
  const command = readme.split("\n" + heading + "\n")[1]?.split("```")[1];
  if (!command) throw Error("Missing setup example: " + heading);
  return command.slice(command.indexOf("\n") + 1).trim();
};
const setups = released
  ? ["Docker", "Cargo", "NuGet", "Homebrew"].map((name) => [
      name, commands("#### " + name),
    ])
  : [
      ["Cargo", commands("### 1. Start a temporary database").split("\n").slice(2).join("\n")],
      ["Docker", commands("### Build with Docker")],
    ];
const examples = [
  ["Start server", "bash", readme.match(/MSSQL_SA_PASSWORD=.*\\\n.*/)[0]],
  ["Connect", "bash", readme.match(/SQLCMDPASSWORD=.*/)[0]],
  ["Query", "sql", readme.split("```sql\n")[1].split("```")[0].trim()],
];
const cards = [
  [
    "terminal",
    "Local development",
    "Use your usual SQL Server client. Keep the database on disk between sessions.",
    "clients",
  ],
  [
    "flask-conical",
    "Integration tests",
    "Start a clean database in memory for each test run. Stop the process to discard it.",
    "server",
  ],
  [
    "braces",
    "Embedded Rust",
    "Run T-SQL in your application process without opening a TCP port.",
    "embedded",
  ],
];
if (preview)
  layout(
    `<main>
<section class="hero"><div class="wrap lead"><div class="pitch">
<div class="eyebrow"><i></i> SQLite-backed · Built in Rust</div>
<h1>We taught SQLite<br>to speak <em>T-SQL.<svg viewBox="0 0 240 16" aria-hidden="true"><path d="M3 13 Q86 -4 234 9 Q244 12 232 13 Q104 6 3 16Z"/></svg></em></h1>
<p>Run T‑SQL locally with your existing SQL Server drivers. Embed the engine in Rust or start a server without Docker.</p>
<div class="cta"><a class="primary" href="${docs}">Get started ${icon("arrow-right")}</a><a class="secondary" href="${repo}">${icon("github")} View on GitHub</a></div>
</div>
<div class="art"><svg class="orbit" viewBox="0 0 500 480" aria-hidden="true"><circle cx="251" cy="246" r="192" fill="#ffe5bf"/><ellipse cx="254" cy="426" rx="146" ry="12" fill="#e6ac6c" opacity=".45"/><path d="M33 330Q-14 273 84 227C188 173 60 130 48 178S215 257 409 135Q494 83 454 60" fill="none" stroke="#df9754" stroke-width="2" stroke-dasharray="6 7"/><g fill="#ff832e"><path id="spark" d="M0 -19Q1 0 15 0Q0 2 0 19Q-2 1 -15 0Q-1 -2 0 -19" transform="translate(404 190)"/><path d="M87 91l5 14 13 5-13 4-5 14-4-14-13-4 13-5Z"/></g></svg><img src="/assets/premium.svg" alt="Joey the kangaroo carrying a database in his pouch"><span class="chip one">${icon("terminal")}</span><span class="chip two">${icon("database")}</span></div>
</div></section>
<div class="wrap"><section class="stats">${stats.map(([ic, v, u, t]) => `<div>${icon(ic)}<div><strong>${v} <small>${u}</small></strong><span>${t}</span></div></div>`).join("")}</section>
<div class="context">Linux x86_64 · WAL full · 1M rows · 64 clients for point reads <a href="${bench}">View benchmarks ${icon("arrow-up-right")}</a></div>
<section class="demo"><div><div class="eyebrow">${icon("terminal")} Quick start</div><h2>Your first query.</h2><p>From the repository root, start the server in memory. Connect from a second terminal with Go sqlcmd, then run the query.</p><a class="link" href="${docs}">Read the setup guide ${icon("arrow-right")}</a></div><div class="terminal"><div class="tabs">${examples.map(([name], i) => `<button aria-pressed="${!i}">${i + 1}. ${name}</button>`).join("")}</div>${examples.map(([, lang, val], i) => `<div class="sample" ${i ? "hidden" : ""}>${code(val, lang)}</div>`).join("")}</div></section>
<section class="use"><h2>Where PocketTSQL fits</h2><div class="cards">${cards.map(([ic, title, body, slug]) => `<a href="/docs/${slug}/">${icon(ic)}<h3>${title} ${icon("arrow-up-right")}</h3><p>${body}</p></a>`).join("")}</div></section>
<section class="speed"><img src="/assets/developer.svg" alt=""><div><h2>Turns out, it speaks pretty fast.</h2><p>148,104 point reads per second on a 1,000,000-row dataset with 64 connections. The comparison covers SQL Server 2022 in Docker only. SQL Server 2025 and managed services were outside this test.</p><a class="link" href="${bench}">Explore the results ${icon("arrow-right")}</a></div></section>
</div></main>`,
    null,
    "v1",
  );

{
  const { buildDesigns } = await import("./designs/build.mjs");
  buildDesigns({
    setups,
    released,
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
  });
}
