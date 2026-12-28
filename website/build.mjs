import { seo, seoNotFound, origin, repo } from "./seo.mjs";
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { transformSync } from "esbuild";
import { benchmark } from "./designs/benchmark.mjs";
import {
  readFileSync as read,
  writeFileSync as write,
  copyFileSync as copy,
  statSync,
  mkdirSync,
  rmSync,
} from "node:fs";
import { marked } from "marked";
import hljs from "highlight.js";
import octicons from "@primer/octicons";

const text = (f) => read(f, "utf8");
const icon = (name) =>
  name === "github"
    ? octicons["mark-github"].toSVG()
    : text("node_modules/lucide-static/icons/" + name + ".svg").replace(
        "<svg",
        '<svg aria-hidden="true"',
      );

function fileLastMod(relPath) {
  try {
    const out = execFileSync(
      "git",
      ["log", "-1", "--format=%cs", "--", relPath],
      { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] },
    ).trim();
    if (/^\d{4}-\d{2}-\d{2}$/.test(out)) return out;
  } catch {}
  try {
    return statSync(relPath).mtime.toISOString().slice(0, 10);
  } catch {
    return new Date().toISOString().slice(0, 10);
  }
}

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
  [
    "/*",
    "  X-Content-Type-Options: nosniff",
    "  Referrer-Policy: strict-origin-when-cross-origin",
    "  X-Frame-Options: SAMEORIGIN",
    "  Permissions-Policy: camera=(), microphone=(), geolocation=()",
    "",
    "/static/*",
    "  Cache-Control: public, max-age=31536000, immutable",
    "",
    "/assets/*",
    "  Cache-Control: public, max-age=86400",
    "",
    "/assets/jakarta-license.txt",
    "  X-Robots-Tag: noindex",
    "",
    "/assets/mono-license.txt",
    "  X-Robots-Tag: noindex",
    "",
    "/assets/serif-license.txt",
    "  X-Robots-Tag: noindex",
    "",
    "/assets/lucide-static-license.txt",
    "  X-Robots-Tag: noindex",
    "",
    "/assets/octicons-license.txt",
    "  X-Robots-Tag: noindex",
    "",
    "/search.json",
    "  X-Robots-Tag: noindex",
    "",
    "/llms.txt",
    "  Content-Type: text/plain; charset=utf-8",
    "",
  ].join("\n"),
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

const rawPages = [
  [
    "quick-start",
    "Quick start",
    "Get started",
    extract("Quick start", "Choose how to run").replaceAll("### ", "## "),
    "../README.md",
    "Install PocketTSQL, launch an in-memory T-SQL server, and run your first query.",
  ],
  [
    "server",
    "Server configuration",
    "Get started",
    null,
    "content/server.md",
    "Configure in-memory or SQLite file storage, ports, durability, TLS, and health probes.",
  ],
  [
    "clients",
    "Connect a client",
    "Get started",
    null,
    "content/clients.md",
    "Connection strings and examples for sqlcmd, .NET SqlClient, Dapper, EF Core, and Node.js.",
  ],
  [
    "embedded",
    "Embed in Rust",
    "Guides",
    null,
    "content/embedded.md",
    "Run T-SQL batches in-process from Rust without opening a TCP socket.",
  ],
  [
    "docker",
    "Run with Docker",
    "Guides",
    null,
    "content/docker.md",
    "Start the official PocketTSQL container image on loopback and verify readiness.",
  ],
  [
    "rust",
    "Rust dependency",
    "Guides",
    null,
    "content/rust.md",
    "Add the pockettsql crate from crates.io and choose embedded vs server mode.",
  ],
  [
    "github-actions",
    "GitHub Actions",
    "Guides",
    null,
    "content/github-actions.md",
    "Run fast T-SQL integration tests in GitHub Actions without a 2 GB SQL Server image.",
  ],
  [
    "dotnet",
    ".NET and EF Core",
    "Clients",
    null,
    "content/dotnet.md",
    "Keep the EF Core SQL Server provider and connect Microsoft.Data.SqlClient locally.",
  ],
  [
    "nodejs",
    "Node.js",
    "Clients",
    null,
    "content/nodejs.md",
    "Connect Node.js mssql / tedious pools with typed parameters against PocketTSQL.",
  ],
  [
    "python",
    "Python",
    "Clients",
    null,
    "content/python.md",
    "Run parameterized T-SQL queries from Python with python-tds.",
  ],
  [
    "migration",
    "Migrate a database",
    "Guides",
    extract("Migration", "Development"),
    "../README.md",
    "Assess SQL Server schemas, dry-run BACPAC imports, and verify row counts.",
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
    "../README.md",
    "Review T-SQL coverage, TDS 7.4/8.0 support, version profiles, and architectural limits.",
  ],
  [
    "benchmarks",
    "Benchmarks",
    "Reference",
    null,
    "content/benchmarks.md",
    "1M-row throughput, latency, cold start, and memory vs SQL Server 2022 & 2025.",
  ],
  [
    "architecture",
    "Architecture",
    "Reference",
    text("../ARCHITECTURE.md")
      .split("## Compatibility Roadmap")[0]
      .replace("# Architecture", ""),
    "../ARCHITECTURE.md",
    "Follow a T-SQL query from TDS wire protocol or Rust API down to SQLite storage.",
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
    "../docs/testing.md",
    "Run Rust, .NET, Node.js, Go, SQL Server differential, and Babelfish test suites.",
  ],
  [
    "sql-server",
    "SQL Server",
    "Compare",
    null,
    "content/sql-server.md",
    "Decide which tests run faster on PocketTSQL and which require Microsoft SQL Server.",
  ],
  [
    "sqlite",
    "SQLite",
    "Compare",
    null,
    "content/sqlite.md",
    "Compare direct SQLite access against a T-SQL engine backed by SQLite.",
  ],
  [
    "testcontainers",
    "Testcontainers",
    "Compare",
    null,
    "content/testcontainers.md",
    "Compare a 56 ms native process with spinning up SQL Server containers in CI.",
  ],
  [
    "localdb",
    "LocalDB",
    "Compare",
    null,
    "content/localdb.md",
    "Compare Windows-only SQL Server Express LocalDB with a cross-platform TDS server.",
  ],
  [
    "azure-sql-edge",
    "Azure SQL Edge",
    "Compare",
    null,
    "content/azure-sql-edge.md",
    "Move local Apple Silicon and Linux T-SQL tests off retired Azure SQL Edge.",
  ],
];

const pages = rawPages.map(([slug, title, group, md, sourceFile, summary]) => ({
  slug,
  title,
  group,
  md: md || text("content/" + slug + ".md"),
  summary,
  lastmod: fileLastMod(sourceFile),
  url: (group === "Compare" ? "/compare/" : "/docs/") + slug + "/",
}));

const latestMod = pages
  .map((p) => p.lastmod)
  .concat(fileLastMod("build.mjs"), fileLastMod("seo.mjs"))
  .sort()
  .at(-1);

const docsHub = {
  slug: "docs",
  title: "Documentation",
  group: "Docs",
  kind: "collection",
  lastmod: latestMod,
  url: "/docs/",
};
const compareHub = {
  slug: "compare",
  title: "Compare",
  group: "Compare",
  kind: "collection",
  lastmod: pages
    .filter((p) => p.group === "Compare")
    .map((p) => p.lastmod)
    .sort()
    .at(-1),
  url: "/compare/",
};

const escHtml = (s) =>
  String(s)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");

const code = (value, lang = "text") =>
  `<div class="code"><div class="codebar"><span>${lang === "console" ? "Terminal" : lang}</span><button type="button" class="copy" aria-label="Copy code">${icon("copy")}<span>Copy</span></button></div><pre><code>${hljs.highlight(value, { language: lang === "console" ? "bash" : lang }).value}</code></pre></div>`;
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
    tablecell(token) {
      const content = this.parser.parseInline(token.tokens);
      const tag = token.header ? "th" : "td";
      const cls = token.align ? ` class="align-${token.align}"` : "";
      return `<${tag}${cls}>${content}</${tag}>\n`;
    },
  },
});

const quickStart = pages[0].url;
const bench = pages.find((p) => p.slug === "benchmarks").url;
const logo = `<a class="brand" href="/"><img width="40" height="40" src="${assets["icon.svg"]}" alt="">Pocket<span>TSQL</span></a>`;
const nav = `<a href="/docs/">Docs</a><a href="${bench}">Benchmarks</a><a href="/docs/compatibility/">Compatibility</a><a href="/compare/">Compare</a>`;
const gh = `<a class="github" href="${repo}">${icon("github")} GitHub ${icon("arrow-up-right")}</a>`;
const search = `<dialog aria-label="Search documentation"><div class="searchbox">${icon("search")}<input aria-label="Search documentation" placeholder="Search the docs…" type="search"><button type="button" aria-label="Close search" id="close">${icon("x")}</button></div><div id="search-results"></div><div class="search-hints"><span class="typing">Esc · Browse &nbsp; ↓ ↑ or Ctrl+N / Ctrl+P</span><span class="browsing">j k · Move &nbsp; gg G · First / last &nbsp; i · Edit</span><span>↵ Open<span class="browsing"> &nbsp; Esc Close</span></span></div></dialog>`;
const preview = process.argv.includes("--preview");

function layout(body, page, design, { notFound = false } = {}) {
  const current = !design || design === "home";
  const alternate = !current && design !== "v1";
  const themeControl = current
    ? `<button type="button" class="theme" aria-label="Toggle color scheme">${icon("sun")}${icon("moon")}</button>`
    : "";
  const headSeo = notFound
    ? seoNotFound()
    : seo(page ?? { lastmod: latestMod, slug: "home", url: "/" }, {
        noindex: !current,
      });
  const html = `<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
${headSeo}
${["jakarta", "mono", ...(!page && !notFound ? ["serif"] : [])].map((n) => `<link rel="preload" as="font" type="font/woff2" href="${assets[n + ".woff2"]}" crossorigin>`).join("")}
<link rel="icon" type="image/svg+xml" href="${assets["icon.svg"]}"><link rel="stylesheet" href="${assets["style.css"]}">
${current || alternate ? `<link rel="stylesheet" href="${assets["designs.css"]}"><script defer src="${assets["designs.js"]}"></script>` : ""}
${current ? '<script>try{document.documentElement.dataset.theme=localStorage.getItem("pt-theme")||"dark"}catch{}</script>' : ""}<script defer src="${assets["site.js"]}"></script></head>
<body class="${current ? "v2 refined" : design}"><a class="skip" href="#main">Skip to content</a><header><div class="wrap bar">${logo}<nav id="nav">${nav}</nav><div class="actions">${themeControl}<button type="button" id="search"><span class="sr-only">Search documentation</span>${icon("search")}<kbd><span class="sr-only">Command </span>${icon("command")}K</kbd></button>${gh}<button type="button" id="menu" aria-label="Toggle navigation" aria-expanded="false">${icon("menu")}</button></div></div></header>
${body.replace("<main", '<!--email_off--><main id="main" tabindex="-1"') + "<!--/email_off-->"}
<footer><div class="wrap bar">${logo}<span>MIT / Apache-2.0</span><a href="/docs/">Docs</a><a href="/compare/">Compare</a><a href="/llms.txt">llms.txt</a>${gh}</div></footer>${search}</body></html>`;

  if (notFound) {
    write("dist/404.html", html);
    return;
  }
  const dir = "dist" + (!current ? "/" + design + "/" : page?.url || "/");
  mkdirSync(dir, { recursive: true });
  write(dir + "index.html", html);
}

function buildSidebar(activeUrl) {
  return pages
    .map(
      (item, j) =>
        (pages[j - 1]?.group !== item.group
          ? "<b>" + item.group + "</b>"
          : "") +
        `<a ${item.url === activeUrl ? 'aria-current="page"' : ""} href="${item.url}">${item.title}</a>`,
    )
    .join("");
}

const searchIndex = [];
for (const [i, page] of pages.entries()) {
  const toc = [];
  const html = marked.parse(page.md).replace(/<h2>(.*?)<\/h2>/g, (_, title) => {
    const id = title
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "");
    toc.push(`<a href="#${id}">${title}</a>`);
    return `<h2 id="${id}">${title}</h2>`;
  });
  searchIndex.push({
    title: page.title,
    url: page.url,
    body: page.md.replace(/[\n#*`]/g, " "),
  });
  const side = buildSidebar(page.url);
  const adjacent = [pages[i - 1], pages[i + 1]]
    .map((p, j) =>
      p
        ? `<a href="${p.url}">${j ? "Next →" : "← Previous"}<strong>${escHtml(p.title)}</strong></a>`
        : "<span></span>",
    )
    .join("");
  layout(
    `<main class="wrap docs"><details class="mobile"><summary>All guides</summary>${side}</details><aside aria-label="Documentation navigation">${side}</aside><article><div class="eyebrow">${escHtml(page.group)}</div><h1>${escHtml(page.title)}</h1>${page.slug === "benchmarks" ? html.replace('<div class="table">', benchmark(page.md) + '<div class="table">') : html}<div class="next">${adjacent}</div></article><aside class="toc" aria-label="On this page">${toc.length ? "<b>On this page</b>" : ""}${toc.join("")}<a class="source" href="${repo}">${icon("github")} Source code</a></aside></main>`,
    page,
  );
}

// Real 200 OK /docs/ hub (no meta-refresh redirect!)
{
  const groups = [...new Set(pages.map((p) => p.group))];
  const side = buildSidebar("/docs/");
  const toc = groups.map((g) => {
    const id = g.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
    return `<a href="#${id}">${escHtml(g)}</a>`;
  });
  const sections = groups
    .map((g) => {
      const id = g.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
      const items = pages
        .filter((p) => p.group === g)
        .map(
          (p) =>
            `<li><a href="${p.url}"><strong>${escHtml(p.title)}</strong></a> — ${escHtml(p.summary)}</li>`,
        )
        .join("");
      return `<h2 id="${id}">${escHtml(g)}</h2><ul>${items}</ul>`;
    })
    .join("");
  layout(
    `<main class="wrap docs"><details class="mobile"><summary>All guides</summary>${side}</details><aside aria-label="Documentation navigation">${side}</aside><article><div class="eyebrow">Documentation</div><h1>PocketTSQL Documentation</h1><p>Start an in-memory or SQLite-backed T-SQL server locally, connect your existing SQL Server drivers, or embed the engine directly in Rust.</p>${sections}<div class="next"><span></span><a href="${quickStart}">Next →<strong>Quick start</strong></a></div></article><aside class="toc" aria-label="On this page"><b>On this page</b>${toc.join("")}<a class="source" href="${repo}">${icon("github")} Source code</a></aside></main>`,
    docsHub,
  );
}

// Real 200 OK /compare/ hub (eliminates Soft 404 on /compare/)
{
  const comparePages = pages.filter((p) => p.group === "Compare");
  const side = buildSidebar("/compare/");
  const items = comparePages
    .map(
      (p) =>
        `<h2><a href="${p.url}">PocketTSQL vs ${escHtml(p.title)}</a></h2><p>${escHtml(p.summary)} <a href="${p.url}">Read comparison →</a></p>`,
    )
    .join("");
  layout(
    `<main class="wrap docs"><details class="mobile"><summary>All guides</summary>${side}</details><aside aria-label="Documentation navigation">${side}</aside><article><div class="eyebrow">Compare</div><h1>Compare PocketTSQL</h1><p>See how PocketTSQL compares against SQL Server, SQLite, Testcontainers, LocalDB, and Azure SQL Edge for local development, CI test suites, and embedded Rust workloads.</p>${items}<div class="next"><a href="/docs/testing/">← Previous<strong>Testing</strong></a><a href="${comparePages[0].url}">Next →<strong>${escHtml(comparePages[0].title)}</strong></a></div></article><aside class="toc" aria-label="Comparisons"><b>Comparisons</b>${comparePages.map((p) => `<a href="${p.url}">${escHtml(p.title)}</a>`).join("")}<a class="source" href="${repo}">${icon("github")} Source code</a></aside></main>`,
    compareHub,
  );
}

// Real HTTP 404 page (disables Cloudflare Pages SPA fallback Soft 404!)
layout(
  `<main class="wrap docs"><article class="not-found">
<div class="eyebrow">404</div>
<h1>Page not found</h1>
<p>The page you requested does not exist or may have moved. Try one of the links below or press <kbd>⌘K</kbd> to search the documentation.</p>
<ul>
<li><a href="/">Home</a> — PocketTSQL overview and benchmarks</li>
<li><a href="/docs/">Documentation</a> — Browse all guides and references</li>
<li><a href="${quickStart}">Quick start</a> — Run your first T-SQL query in 60 seconds</li>
<li><a href="/compare/">Compare</a> — PocketTSQL vs SQL Server, SQLite, Testcontainers, LocalDB, and Azure SQL Edge</li>
</ul>
</article></main>`,
  null,
  "home",
  { notFound: true },
);

// Single-hop 301 shortcuts for human-typed URLs without /docs/ or /compare/ prefix
write(
  "dist/_redirects",
  pages.map((p) => `/${p.slug} ${p.url} 301\n/${p.slug}/ ${p.url} 301`).join("\n") +
    "\n",
);

write("dist/search.json", JSON.stringify(searchIndex));

// Valid XML sitemap with <lastmod> for all 23 canonical URLs
const sitemapEntries = [
  { url: "/", lastmod: latestMod },
  { url: docsHub.url, lastmod: docsHub.lastmod },
  { url: compareHub.url, lastmod: compareHub.lastmod },
  ...pages.map((p) => ({ url: p.url, lastmod: p.lastmod })),
];
write(
  "dist/sitemap.xml",
  '<?xml version="1.0" encoding="UTF-8"?>\n' +
    '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n' +
    sitemapEntries
      .map(
        ({ url, lastmod }) =>
          `  <url><loc>${origin}${url}</loc><lastmod>${lastmod}</lastmod></url>`,
      )
      .join("\n") +
    "\n</urlset>\n",
);

// llms.txt (llmstxt.org specification) for AI crawlers & answer engines
const llmsSections = [...new Set(pages.map((p) => p.group))]
  .map((g) => {
    const lines = pages
      .filter((p) => p.group === g)
      .map((p) => `- [${p.title}](${origin}${p.url}): ${p.summary}`)
      .join("\n");
    return `## ${g}\n\n${lines}`;
  })
  .join("\n\n");
write(
  "dist/llms.txt",
  [
    "# PocketTSQL",
    "",
    "> Lightweight T-SQL database engine built in Rust and backed by SQLite. Speaks MS-TDS 7.4 and 8.0 so existing SQL Server drivers (.NET Microsoft.Data.SqlClient, EF Core, Dapper, Node.js mssql, Go go-mssqldb, Python python-tds, sqlcmd) connect directly without installing SQL Server or Docker.",
    "",
    `- Home: ${origin}/`,
    `- Documentation index: ${origin}/docs/`,
    `- Comparisons index: ${origin}/compare/`,
    `- Source repository: ${repo}`,
    "- Key metrics (1M rows, 64 clients, Linux x86_64, WAL full): 23.8 MiB binary, 56 ms cold start, 140,303 point read QPS, 20.0 MiB idle VmRSS.",
    "",
    llmsSections,
    "",
  ].join("\n"),
);

const stats = [
  ["package", "23.8", "MiB", "Server binary"],
  ["timer", "56", "ms", "Cold start"],
  ["zap", "140k", "QPS", "Point reads"],
  ["memory-stick", "20.0", "MiB", "Idle RSS"],
];
const released =
  (preview && process.env.PREVIEW_PACKAGES === "1") ||
  readme.includes("<!-- packages: live -->");
const commands = (heading) => {
  const command = readme.split("\n" + heading + "\n")[1]?.split("```")[1];
  if (!command) throw Error("Missing setup example: " + heading);
  return command.slice(command.indexOf("\n") + 1).trim();
};
const setups = released
  ? ["Docker", "Cargo", "NuGet", "Homebrew"].map((name) => [
      name,
      commands("#### " + name),
    ])
  : [
      [
        "Cargo",
        commands("### 1. Start a temporary database")
          .split("\n")
          .slice(2)
          .join("\n"),
      ],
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
<div class="cta"><a class="primary" href="${quickStart}">Get started ${icon("arrow-right")}</a><a class="secondary" href="${repo}">${icon("github")} View on GitHub</a></div>
</div>
<div class="art"><svg class="orbit" viewBox="0 0 500 480" aria-hidden="true"><circle cx="251" cy="246" r="192" fill="#ffe5bf"/><ellipse cx="254" cy="426" rx="146" ry="12" fill="#e6ac6c" opacity=".45"/><path d="M33 330Q-14 273 84 227C188 173 60 130 48 178S215 257 409 135Q494 83 454 60" fill="none" stroke="#df9754" stroke-width="2" stroke-dasharray="6 7"/><g fill="#ff832e"><path id="spark" d="M0 -19Q1 0 15 0Q0 2 0 19Q-2 1 -15 0Q-1 -2 0 -19" transform="translate(404 190)"/><path d="M87 91l5 14 13 5-13 4-5 14-4-14-13-4 13-5Z"/></g></svg><img src="/assets/premium.svg" alt="Joey the kangaroo carrying a database in his pouch"><span class="chip one">${icon("terminal")}</span><span class="chip two">${icon("database")}</span></div>
</div></section>
<div class="wrap"><section class="stats">${stats.map(([ic, v, u, t]) => `<div>${icon(ic)}<div><strong>${v} <small>${u}</small></strong><span>${t}</span></div></div>`).join("")}</section>
<div class="context">Linux x86_64 · WAL full · 1M rows · 64 clients for point reads <a href="${bench}">View benchmarks ${icon("arrow-up-right")}</a></div>
<section class="demo"><div><div class="eyebrow">${icon("terminal")} Quick start</div><h2>Your first query.</h2><p>From the repository root, start the server in memory. Connect from a second terminal with Go sqlcmd, then run the query.</p><a class="link" href="${quickStart}">Read the setup guide ${icon("arrow-right")}</a></div><div class="terminal"><div class="tabs">${examples.map(([name], i) => `<button type="button" aria-pressed="${!i}">${i + 1}. ${name}</button>`).join("")}</div>${examples.map(([, lang, val], i) => `<div class="sample" ${i ? "hidden" : ""}>${code(val, lang)}</div>`).join("")}</div></section>
<section class="use"><h2>Where PocketTSQL fits</h2><div class="cards">${cards.map(([ic, title, body, slug]) => `<a href="/docs/${slug}/">${icon(ic)}<h3>${title} ${icon("arrow-up-right")}</h3><p>${body}</p></a>`).join("")}</div></section>
<section class="speed"><img src="/assets/developer.svg" alt=""><div><h2>Turns out, it speaks pretty fast.</h2><p>140,303 point reads per second on a 1,000,000-row dataset with 64 connections, compared sequentially against SQL Server 2022 and SQL Server 2025 in Docker on the same Linux VM.</p><a class="link" href="${bench}">Explore the results ${icon("arrow-right")}</a></div></section>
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
    docs: quickStart,
    bench,
  });
}
