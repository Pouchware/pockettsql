export const origin = "https://pockettsql.com";
const metadata = {
  "docker": ["Build a local T-SQL database with Docker", "Build the PocketTSQL image, bind it to loopback, check readiness and run a T-SQL query against an isolated in-memory database."],
  "rust": ["Use PocketTSQL from a Rust workspace", "Add the engine and catalog as local Cargo dependencies. Run embedded T-SQL without a server and learn when to use a separate TDS process."],
  "github-actions": ["Run T-SQL integration tests in GitHub Actions", "Use a Linux runner to build PocketTSQL, wait for a local server and test a SQL Server client without pulling a SQL Server container."],
  "dotnet": ["Test EF Core with a local T-SQL database", "Keep the EF Core SQL Server provider, connect to PocketTSQL on loopback and run a parameterized query in a .NET 10 console project."],
  "nodejs": ["Query PocketTSQL with Node.js and mssql", "Create a connection pool with mssql, bind a typed parameter, verify the result and close the pool during local Node.js tests."],
  "python": ["Connect to PocketTSQL from Python with python-tds", "Use a Python virtual environment and a TDS driver to check a parameterized SQL query on a local PocketTSQL instance."],
  "sql-server": ["PocketTSQL vs SQL Server for integration tests", "Decide which queries to run locally and which need SQL Server. Compare TDS connectivity, storage semantics and migration validation."],
  "sqlite": ["PocketTSQL vs SQLite for embedded applications", "Choose between direct SQLite access and a T-SQL engine backed by SQLite. Compare driver requirements and query syntax."],
  "testcontainers": ["PocketTSQL and Testcontainers for .NET tests", "Separate container orchestration from database behavior. Decide where to run a PocketTSQL process and where to keep a SQL Server container."],
  "localdb": ["PocketTSQL vs SQL Server Express LocalDB", "Compare a Windows LocalDB instance with a portable TDS listener. Adapt a connection string and plan how to test existing schemas."],
  "azure-sql-edge": ["Local testing after Azure SQL Edge", "Inventory SQL Edge dependencies, move portable T-SQL tests to a local server and validate workloads that need Microsoft SQL Server."],

  home: [
    "PocketTSQL — Lightweight T-SQL database powered by SQLite",
    "Run T-SQL locally without installing SQL Server or Docker. Connect with SQL Server drivers, test in memory, or embed PocketTSQL in a Rust application.",
  ],
  "quick-start": [
    "Run T-SQL locally without SQL Server",
    "Build PocketTSQL from source, start an in-memory T-SQL server, and run your first query with Go sqlcmd or a .NET connection string.",
  ],
  server: [
    "Configure the PocketTSQL server",
    "Set up a local T-SQL server with in-memory or SQLite file storage. Configure ports, durability, TLS and Docker for development and CI.",
  ],
  clients: [
    "Connect with sqlcmd, .NET and Node.js",
    "Use Microsoft.Data.SqlClient, EF Core, Dapper or Node.js mssql with PocketTSQL. Find local connection examples and troubleshoot login errors.",
  ],
  embedded: [
    "Embed a T-SQL database in Rust",
    "Create an in-memory PocketTSQL instance and run a T-SQL batch directly from Rust without a server process or TCP listener.",
  ],
  migration: [
    "Migrate SQL Server databases to PocketTSQL",
    "Assess T-SQL compatibility, preview a BACPAC import and verify row counts when migrating a SQL Server database into PocketTSQL.",
  ],
  compatibility: [
    "SQL Server compatibility in PocketTSQL",
    "Check T-SQL features, TDS versions, SQL Server profiles and the storage and authentication differences to consider before testing your application.",
  ],
  benchmarks: [
    "PocketTSQL vs SQL Server 2022 benchmarks",
    "Compare throughput, p99 latency, startup time and memory on Linux. Explore one million rows with a secondary index and reproduce the sustained tests.",
  ],
  architecture: [
    "How the SQLite-backed T-SQL engine works",
    "Follow a query through the TDS listener, Rust parser, planner and execution engine to SQLite storage. Explore schema and SQL type mappings.",
  ],
  testing: [
    "Test PocketTSQL against SQL Server",
    "Run Rust, .NET, Node.js and Go tests. Compare behavior with SQL Server and check regressions using the adapted Babelfish suites.",
  ],
};
export function seo(page) {
  const [headline, description] = metadata[page?.slug ?? "home"];
  const title = page ? headline + " | PocketTSQL Docs" : headline;
  const url = origin + (page?.url ?? "/");
  const image = origin + "/assets/social.png";
  const org = origin + "/#organization",
    site = origin + "/#site",
    app = origin + "/#engine";
  const graph = [
    {
      "@type": "Organization",
      "@id": org,
      name: "PocketTSQL",
      url: origin + "/",
      logo: origin + "/assets/icon.svg",
      sameAs: ["https://github.com/PocketTSQL"],
    },
    {
      "@type": "WebSite",
      "@id": site,
      name: "PocketTSQL",
      url: origin + "/",
      publisher: { "@id": org },
      inLanguage: "en",
    },
    {
      "@type": "SoftwareApplication",
      "@id": app,
      name: "PocketTSQL",
      applicationCategory: "DeveloperApplication",
      operatingSystem: ["Linux", "macOS", "Windows"],
      url: origin + "/",
      description: metadata.home[1],
      image,
      author: { "@id": org },
    },
    {
      "@type": page ? "TechArticle" : "WebPage",
      "@id": url + "#content",
      url,
      name: title,
      headline,
      description,
      image,
      inLanguage: "en",
      isPartOf: { "@id": site },
      about: { "@id": app },
      author: { "@id": org },
    },
  ];
  if (page)
    graph.push({
      "@type": "BreadcrumbList",
      itemListElement: ["PocketTSQL", page.title].map((name, i) => ({
        "@type": "ListItem",
        position: i + 1,
        name,
        item: i ? url : origin + "/",
      })),
    });
  return `<title>${title}</title><meta name="description" content="${description}">
 <link rel="canonical" href="${url}">
 <meta property="og:type" content="${page ? "article" : "website"}"><meta property="og:site_name" content="PocketTSQL">
 <meta property="og:url" content="${url}"><meta property="og:title" content="${title}"><meta property="og:description" content="${description}">
 <meta property="og:image" content="${image}"><meta property="og:image:width" content="1280"><meta property="og:image:height" content="640">
 <meta property="og:image:alt" content="PocketTSQL mascot Joey carrying a database">
 <meta name="twitter:card" content="summary_large_image">
 <script type="application/ld+json">${JSON.stringify({ "@context": "https://schema.org", "@graph": graph })}</script>`;
}
