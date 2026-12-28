import { readFileSync } from "node:fs";

export const origin = "https://pockettsql.com";
export const repo = "https://github.com/Pouchware/pockettsql";

const version =
  readFileSync(new URL("../Cargo.toml", import.meta.url), "utf8").match(
    /^version\s*=\s*"([^"]+)"/m,
  )?.[1] ?? "0.1.1";

const metadata = {
  home: [
    "PocketTSQL — Lightweight T-SQL Database on SQLite",
    "Run T-SQL locally without SQL Server or Docker. Connect with SQL Server drivers, run in-memory tests, or embed PocketTSQL directly in Rust.",
  ],
  docs: [
    "Documentation — PocketTSQL",
    "Browse PocketTSQL setup guides, client driver examples (.NET, Node.js, Python, Rust), migration tools, architecture, compatibility, and benchmarks.",
  ],
  compare: [
    "Compare PocketTSQL With Other Databases",
    "Compare PocketTSQL against SQL Server, SQLite, Testcontainers, SQL Server LocalDB, and Azure SQL Edge for local development and CI test suites.",
  ],
  "quick-start": [
    "Run T-SQL Locally Without SQL Server",
    "Install PocketTSQL via Docker, Cargo, NuGet, or Homebrew, launch an in-memory T-SQL server, and run your first query with sqlcmd or .NET.",
  ],
  server: [
    "Configure the PocketTSQL Server",
    "Run a local T-SQL server with in-memory or SQLite file storage. Configure ports, durability, TLS encryption, health checks, and CI flags.",
  ],
  clients: [
    "Connect with sqlcmd, .NET, Node.js, and Go",
    "Use Microsoft.Data.SqlClient, EF Core, Dapper, Node.js mssql, or go-mssqldb with PocketTSQL. Copy working connection strings and troubleshoot logins.",
  ],
  embedded: [
    "Embed a T-SQL Database in Rust",
    "Create an in-memory PocketTSQL instance and execute T-SQL batches directly in your Rust application without opening a TCP port or external process.",
  ],
  docker: [
    "Run a Local T-SQL Database with Docker",
    "Start the PocketTSQL Docker image on loopback, verify readiness over HTTP, and execute T-SQL queries against an isolated in-memory database.",
  ],
  rust: [
    "Use PocketTSQL as a Rust Dependency",
    "Add the pockettsql crate from crates.io, execute embedded T-SQL without a server process, and choose between embedded mode and a TDS listener.",
  ],
  "github-actions": [
    "T-SQL Integration Tests in GitHub Actions",
    "Start PocketTSQL in GitHub Actions on Linux, wait for readiness, and run SQL Server driver integration tests without pulling a 2 GB container.",
  ],
  dotnet: [
    "Test EF Core with a Local T-SQL Database",
    "Keep the EF Core SQL Server provider, connect Microsoft.Data.SqlClient to PocketTSQL on loopback, and run parameterized queries in .NET 10.",
  ],
  nodejs: [
    "Query PocketTSQL with Node.js and mssql",
    "Create a connection pool with the Node.js mssql driver, bind typed parameters, verify query results, and tear down cleanly in local test suites.",
  ],
  python: [
    "Connect to PocketTSQL from Python",
    "Use python-tds in a Python virtual environment to run parameterized T-SQL queries against a local in-memory PocketTSQL server without ODBC setup.",
  ],
  migration: [
    "Migrate SQL Server Databases to PocketTSQL",
    "Assess T-SQL schema compatibility, dry-run a DacFx BACPAC import, and verify row counts when migrating a SQL Server database to PocketTSQL.",
  ],
  compatibility: [
    "SQL Server & T-SQL Compatibility",
    "Review supported T-SQL features, TDS 7.4 and 8.0 wire parity, SQL Server 2016–2025 version profiles, and storage and authentication boundaries.",
  ],
  benchmarks: [
    "PocketTSQL vs SQL Server 2022 & 2025 Benchmarks",
    "Compare native PocketTSQL against SQL Server 2022 and 2025 in Docker on one Linux VM across 1M rows for QPS, latency, cold start, and memory.",
  ],
  architecture: [
    "How the SQLite-Backed T-SQL Engine Works",
    "Trace a T-SQL query from a SQL Server driver or embedded Rust API through parsing, planning, binding, and SQLite storage to typed results.",
  ],
  testing: [
    "Test PocketTSQL Against SQL Server",
    "Run Rust, .NET, Node.js, and Go test suites, verify differential parity against live SQL Server, and check regressions with Babelfish tests.",
  ],
  "sql-server": [
    "PocketTSQL vs SQL Server for CI Tests",
    "Decide which integration tests run faster on PocketTSQL and which require SQL Server. Compare TDS connectivity, storage semantics, and parity.",
  ],
  sqlite: [
    "PocketTSQL vs SQLite for Embedded Apps",
    "Choose between raw SQLite and a T-SQL engine backed by SQLite. Compare SQL Server driver compatibility, T-SQL syntax, and deployment footprint.",
  ],
  testcontainers: [
    "PocketTSQL vs Testcontainers for .NET",
    "Compare starting PocketTSQL in 56 ms versus spinning up SQL Server containers in Testcontainers, and decide where each fits in your CI pipeline.",
  ],
  localdb: [
    "PocketTSQL vs SQL Server LocalDB",
    "Compare Windows-only SQL Server Express LocalDB with a cross-platform TDS server for macOS, Linux, and Windows development and test workflows.",
  ],
  "azure-sql-edge": [
    "Local Testing After Azure SQL Edge",
    "Replace retired Azure SQL Edge containers on Apple Silicon and Linux with PocketTSQL for fast local T-SQL tests, and plan SQL Server validation.",
  ],
};

function esc(value) {
  return String(value)
    .replaceAll("&", "&amp;")
    .replaceAll('"', "&quot;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

export function seoNotFound() {
  return `<title>Page not found — PocketTSQL</title>
<meta name="description" content="The page you requested could not be found on PocketTSQL.">
<meta name="robots" content="noindex, follow">
<meta name="theme-color" content="#0c1117">`;
}

export function seo(page, { noindex = false } = {}) {
  const key = page?.slug ?? "home";
  const isHome = !page || key === "home";
  const entry = metadata[key];
  if (!entry) throw Error("Missing SEO metadata for page: " + key);
  const [headline, description] = entry;
  const title =
    isHome || headline.includes("PocketTSQL")
      ? headline
      : `${headline} — PocketTSQL`;
  const url = origin + (page?.url ?? "/");
  const image = origin + "/assets/social.png";
  const imageAlt = "PocketTSQL — Lightweight T-SQL database powered by SQLite";
  const dateModified = page?.lastmod ?? new Date().toISOString().slice(0, 10);
  const org = origin + "/#organization";
  const site = origin + "/#site";
  const app = origin + "/#engine";

  const pageType = isHome
    ? "WebPage"
    : page.kind === "collection"
      ? "CollectionPage"
      : "TechArticle";

  const graph = [
    {
      "@type": "Organization",
      "@id": org,
      name: "Pouchware",
      url: origin + "/",
      logo: {
        "@type": "ImageObject",
        url: origin + "/assets/icon.svg",
      },
      sameAs: [
        "https://github.com/Pouchware",
        "https://github.com/Pouchware/pockettsql",
      ],
    },
    {
      "@type": "WebSite",
      "@id": site,
      name: "PocketTSQL",
      url: origin + "/",
      description: metadata.home[1],
      publisher: { "@id": org },
      inLanguage: "en",
    },
    {
      "@type": "SoftwareApplication",
      "@id": app,
      name: "PocketTSQL",
      applicationCategory: "DeveloperApplication",
      operatingSystem: ["Linux", "macOS", "Windows"],
      softwareVersion: version,
      url: origin + "/",
      downloadUrl: repo + "/releases",
      license: "https://opensource.org/licenses/MIT",
      description: metadata.home[1],
      image,
      offers: {
        "@type": "Offer",
        price: "0",
        priceCurrency: "USD",
      },
      author: { "@id": org },
    },
    {
      "@type": pageType,
      "@id": url + "#content",
      url,
      mainEntityOfPage: { "@id": url + "#content" },
      name: title,
      headline,
      description,
      image,
      dateModified,
      inLanguage: "en",
      isPartOf: { "@id": site },
      about: { "@id": app },
      author: { "@id": org },
      publisher: { "@id": org },
    },
  ];

  if (!isHome) {
    const crumbs = [["PocketTSQL", origin + "/"]];
    if (page.kind === "collection") {
      crumbs.push([page.title, url]);
    } else if (page.group === "Compare") {
      crumbs.push(["Compare", origin + "/compare/"], [page.title, url]);
    } else {
      crumbs.push(["Documentation", origin + "/docs/"], [page.title, url]);
    }
    graph.push({
      "@type": "BreadcrumbList",
      itemListElement: crumbs.map(([name, item], i) => ({
        "@type": "ListItem",
        position: i + 1,
        name,
        item,
      })),
    });
  }

  const robotsContent = noindex
    ? "noindex, nofollow"
    : "index, follow, max-image-preview:large, max-snippet:-1, max-video-preview:-1";

  return `<title>${esc(title)}</title>
<meta name="description" content="${esc(description)}">
<meta name="robots" content="${robotsContent}">
<meta name="theme-color" content="#0c1117">
<link rel="canonical" href="${esc(url)}">
<meta property="og:type" content="${!isHome && page.kind !== "collection" ? "article" : "website"}">
<meta property="og:locale" content="en_US">
<meta property="og:site_name" content="PocketTSQL">
<meta property="og:url" content="${esc(url)}">
<meta property="og:title" content="${esc(title)}">
<meta property="og:description" content="${esc(description)}">
<meta property="og:image" content="${esc(image)}">
<meta property="og:image:type" content="image/png">
<meta property="og:image:width" content="1280">
<meta property="og:image:height" content="640">
<meta property="og:image:alt" content="${esc(imageAlt)}">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="${esc(title)}">
<meta name="twitter:description" content="${esc(description)}">
<meta name="twitter:image" content="${esc(image)}">
<meta name="twitter:image:alt" content="${esc(imageAlt)}">
<script type="application/ld+json">${JSON.stringify({ "@context": "https://schema.org", "@graph": graph })}</script>`;
}
