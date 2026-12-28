#!/usr/bin/env node
/**
 * Bulletproof Technical SEO Auditor for PocketTSQL (https://pockettsql.com)
 *
 * Modes:
 *   node seo-audit.mjs                           # Audits local dist/ via serve.mjs (ephemeral port)
 *   node seo-audit.mjs --live https://pockettsql.com  # Audits a live deployment over HTTP(S)
 *
 * Exits 0 only when EVERY technical SEO invariant passes. Prints exact failing URLs and reasons.
 */

import { once } from "node:events";

const args = process.argv.slice(2);
const liveIdx = args.indexOf("--live");
const isLive = liveIdx !== -1;
const liveUrlArg = isLive ? args[liveIdx + 1] : null;
const canonicalOrigin = "https://pockettsql.com";

if (isLive && (!liveUrlArg || !/^https?:\/\//.test(liveUrlArg))) {
  console.error("Usage: node seo-audit.mjs [--live https://pockettsql.com]");
  process.exit(2);
}

let server = null;
let targetOrigin = isLive ? liveUrlArg.replace(/\/+$/, "") : null;

const failures = [];
const warnings = [];
const stats = {
  checksRun: 0,
  pagesAudited: 0,
  linksChecked: 0,
  assetsChecked: 0,
  redirectsChecked: 0,
};

function fail(category, message) {
  failures.push({ category, message });
}

function warn(category, message) {
  warnings.push({ category, message });
}

function check(category, condition, message) {
  stats.checksRun++;
  if (!condition) fail(category, message);
  return Boolean(condition);
}

function decodeHtml(str) {
  return String(str)
    .replaceAll("&amp;", "&")
    .replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">");
}

function toTargetUrl(urlOrPath) {
  if (urlOrPath.startsWith("/")) return targetOrigin + urlOrPath;
  if (urlOrPath.startsWith(canonicalOrigin)) {
    return targetOrigin + urlOrPath.slice(canonicalOrigin.length);
  }
  return urlOrPath;
}

function toCanonicalPath(urlStr) {
  const u = new URL(urlStr, canonicalOrigin);
  return u.pathname;
}

const fetchCache = new Map();

async function rawFetch(urlOrPath, { binary = false } = {}) {
  const url = toTargetUrl(urlOrPath);
  const cacheKey = `${binary ? "bin" : "txt"}:${url}`;
  if (fetchCache.has(cacheKey)) return fetchCache.get(cacheKey);
  const res = await fetch(url, {
    redirect: "manual",
    headers: {
      "User-Agent": "PocketTSQL-SEO-Auditor/1.0 (+https://pockettsql.com)",
      Accept: "*/*",
    },
  });
  const body = binary
    ? Buffer.from(await res.arrayBuffer())
    : await res.text();
  const entry = {
    url,
    status: res.status,
    headers: Object.fromEntries(
      [...res.headers.entries()].map(([k, v]) => [k.toLowerCase(), v]),
    ),
    body,
  };
  fetchCache.set(cacheKey, entry);
  return entry;
}

function extractAttrs(tagHtml) {
  const attrs = {};
  for (const m of tagHtml.matchAll(
    /([a-zA-Z_:][-a-zA-Z0-9_:.]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g,
  )) {
    const name = m[1].toLowerCase();
    const val = m[2] ?? m[3] ?? m[4] ?? "";
    attrs[name] = decodeHtml(val);
  }
  return attrs;
}

function parseTags(html, tagName) {
  const re = new RegExp(`<${tagName}\\b([^>]*)>`, "gi");
  const out = [];
  for (const m of html.matchAll(re)) {
    out.push(extractAttrs(m[1]));
  }
  return out;
}

function stripScriptsAndStyles(html) {
  return html
    .replace(/<script\b[^>]*>[\s\S]*?<\/script>/gi, "")
    .replace(/<style\b[^>]*>[\s\S]*?<\/style>/gi, "")
    .replace(/<template\b[^>]*>[\s\S]*?<\/template>/gi, "");
}

function extractMeta(metas, key, value) {
  return metas
    .filter((m) => (m[key] || "").toLowerCase() === value.toLowerCase())
    .map((m) => m.content ?? "");
}

function parsePngDimensions(buf) {
  if (buf.length < 24) return null;
  const sig = "89504e470d0a1a0a";
  if (buf.subarray(0, 8).toString("hex") !== sig) return null;
  return {
    width: buf.readUInt32BE(16),
    height: buf.readUInt32BE(20),
  };
}

function parseHeadings(html) {
  const clean = stripScriptsAndStyles(html);
  const headings = [];
  for (const m of clean.matchAll(/<h([1-6])\b[^>]*>([\s\S]*?)<\/h\1>/gi)) {
    const level = Number(m[1]);
    const text = decodeHtml(m[2].replace(/<[^>]+>/g, " "))
      .replace(/\s+/g, " ")
      .trim();
    headings.push({ level, text });
  }
  return headings;
}

function extractIds(html) {
  const ids = new Set();
  const clean = stripScriptsAndStyles(html);
  for (const m of clean.matchAll(/\bid\s*=\s*(?:"([^"]+)"|'([^']+)')/gi)) {
    ids.add(decodeHtml(m[1] ?? m[2]));
  }
  return ids;
}

function extractJsonLd(html) {
  const blocks = [];
  for (const m of html.matchAll(
    /<script\b[^>]*type\s*=\s*["']application\/ld\+json["'][^>]*>([\s\S]*?)<\/script>/gi,
  )) {
    blocks.push(m[1].trim());
  }
  return blocks;
}

async function runAudit() {
  if (!isLive) {
    process.env.PORT = "0";
    const mod = await import("./serve.mjs");
    server = mod.server;
    await once(server, "listening");
    targetOrigin = `http://127.0.0.1:${server.address().port}`;
  }

  console.log(
    `\n🔍 Running Technical SEO Audit against ${targetOrigin}${isLive ? " (LIVE)" : " (LOCAL dist/)"}\n`,
  );

  // -------------------------------------------------------------------------
  // 1. robots.txt
  // -------------------------------------------------------------------------
  const robots = await rawFetch("/robots.txt");
  check(
    "robots.txt",
    robots.status === 200,
    `/robots.txt returned HTTP ${robots.status} (expected 200)`,
  );
  check(
    "robots.txt",
    (robots.headers["content-type"] || "").includes("text/plain"),
    `/robots.txt Content-Type is "${robots.headers["content-type"]}" (expected text/plain)`,
  );
  const expectedSitemapLine = `Sitemap: ${canonicalOrigin}/sitemap.xml`;
  check(
    "robots.txt",
    robots.body.includes(expectedSitemapLine),
    `/robots.txt missing "${expectedSitemapLine}"`,
  );
  const disallowLines = robots.body
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => /^disallow:/i.test(l))
    .map((l) => l.replace(/^disallow:\s*/i, "").trim())
    .filter(Boolean);
  check(
    "robots.txt",
    !disallowLines.includes("/"),
    `/robots.txt blocks entire site with "Disallow: /"`,
  );

  // -------------------------------------------------------------------------
  // 2. sitemap.xml
  // -------------------------------------------------------------------------
  const sitemapRes = await rawFetch("/sitemap.xml");
  check(
    "sitemap.xml",
    sitemapRes.status === 200,
    `/sitemap.xml returned HTTP ${sitemapRes.status} (expected 200)`,
  );
  check(
    "sitemap.xml",
    (sitemapRes.headers["content-type"] || "").includes("xml"),
    `/sitemap.xml Content-Type is "${sitemapRes.headers["content-type"]}" (expected XML)`,
  );
  check(
    "sitemap.xml",
    sitemapRes.body.trimStart().startsWith("<?xml"),
    `/sitemap.xml missing XML declaration (<?xml version="1.0" ...?>)`,
  );
  check(
    "sitemap.xml",
    sitemapRes.body.includes(
      'xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"',
    ),
    `/sitemap.xml missing sitemaps.org 0.9 namespace`,
  );

  const sitemapEntries = [];
  for (const m of sitemapRes.body.matchAll(/<url>([\s\S]*?)<\/url>/g)) {
    const block = m[1];
    const loc = block.match(/<loc>(.*?)<\/loc>/)?.[1]?.trim() ?? "";
    const lastmod = block.match(/<lastmod>(.*?)<\/lastmod>/)?.[1]?.trim() ?? "";
    sitemapEntries.push({ loc, lastmod });
  }
  check(
    "sitemap.xml",
    sitemapEntries.length >= 20,
    `/sitemap.xml has only ${sitemapEntries.length} URLs (expected >= 20)`,
  );

  const sitemapSet = new Set();
  for (const { loc, lastmod } of sitemapEntries) {
    check(
      "sitemap.xml",
      loc.startsWith(canonicalOrigin + "/") && loc.endsWith("/"),
      `Sitemap URL must use ${canonicalOrigin}/.../ format: ${loc}`,
    );
    check(
      "sitemap.xml",
      !sitemapSet.has(loc),
      `Duplicate URL in sitemap.xml: ${loc}`,
    );
    sitemapSet.add(loc);
    check(
      "sitemap.xml",
      /^\d{4}-\d{2}-\d{2}$/.test(lastmod),
      `Sitemap entry missing valid YYYY-MM-DD <lastmod> for ${loc}: "${lastmod}"`,
    );
    for (const dis of disallowLines) {
      check(
        "robots.txt",
        !toCanonicalPath(loc).startsWith(dis),
        `Sitemap URL ${loc} is blocked by robots.txt Disallow: ${dis}`,
      );
    }
  }

  // -------------------------------------------------------------------------
  // 3 & 4. BFS Crawl from "/" (strict redirect: "manual") + Sitemap Check
  // -------------------------------------------------------------------------
  const visitedPages = new Map(); // path -> { depth, res }
  const queue = [{ path: "/", depth: 0, from: "seed" }];
  const seenQueued = new Set(["/"]);
  const localAssets = new Set();
  const breadcrumbItems = new Set();

  while (queue.length > 0) {
    const { path, depth, from } = queue.shift();
    const res = await rawFetch(path);
    stats.linksChecked++;

    if (res.status !== 200) {
      const loc = res.headers.location ? ` -> ${res.headers.location}` : "";
      fail(
        "internal-links",
        `Internal link ${path} (linked from ${from}) returned HTTP ${res.status}${loc} — MUST be direct 200 OK (no redirects or 404s!)`,
      );
      continue;
    }

    const ct = res.headers["content-type"] || "";
    if (!ct.includes("text/html")) continue;

    visitedPages.set(path, { depth, res });

    // Discover all internal links & assets
    const anchors = parseTags(res.body, "a");
    for (const a of anchors) {
      const href = a.href;
      if (!href) continue;
      if (href.startsWith("http://pockettsql.com")) {
        fail(
          "mixed-protocol",
          `${path} has insecure http:// link to own domain: ${href}`,
        );
        continue;
      }
      if (
        href.startsWith("http://") ||
        href.startsWith("https://") ||
        href.startsWith("mailto:") ||
        href.startsWith("tel:") ||
        href.startsWith("#")
      ) {
        if (href.startsWith(canonicalOrigin + "/")) {
          const p = new URL(href).pathname;
          if (!seenQueued.has(p)) {
            seenQueued.add(p);
            queue.push({ path: p, depth: depth + 1, from: path });
          }
        }
        continue;
      }
      if (href.startsWith("/")) {
        const cleanPath = href.split("#")[0].split("?")[0];
        if (!seenQueued.has(cleanPath)) {
          seenQueued.add(cleanPath);
          queue.push({ path: cleanPath, depth: depth + 1, from: path });
        }
      }
    }

    // Collect local assets (CSS, JS, images, icons, preloads)
    for (const img of parseTags(res.body, "img")) {
      check(
        "accessibility",
        "alt" in img,
        `${path} has <img> missing alt attribute: ${img.src || "(no src)"}`,
      );
      if (img.src?.startsWith("/")) localAssets.add(img.src);
    }
    for (const link of parseTags(res.body, "link")) {
      if (
        link.href?.startsWith("/") &&
        ["stylesheet", "icon", "preload", "apple-touch-icon"].includes(
          (link.rel || "").toLowerCase(),
        )
      ) {
        localAssets.add(link.href);
      }
    }
    for (const script of parseTags(res.body, "script")) {
      if (script.src?.startsWith("/")) localAssets.add(script.src);
    }
  }

  // Verify every sitemap URL directly (strict 200) and check orphan depth <= 3
  for (const loc of sitemapSet) {
    const path = toCanonicalPath(loc);
    const res = await rawFetch(path);
    check(
      "sitemap-status",
      res.status === 200,
      `Sitemap URL ${loc} returned HTTP ${res.status}${res.headers.location ? ` -> ${res.headers.location}` : ""} (Page with redirect / non-200 in sitemap!)`,
    );
    const crawled = visitedPages.get(path);
    check(
      "orphan-pages",
      Boolean(crawled),
      `Orphan page in sitemap.xml not reachable by crawling links from /: ${loc}`,
    );
    if (crawled) {
      check(
        "crawl-depth",
        crawled.depth <= 3,
        `Page ${loc} is ${crawled.depth} clicks from / (max recommended: 3)`,
      );
      visitedPages.set(path, crawled);
    } else if (res.status === 200) {
      visitedPages.set(path, { depth: 99, res });
    }
  }

  // Verify 1:1 parity between crawled indexable HTML pages and sitemap.xml
  const titles = new Map();
  const descriptions = new Map();
  const h1s = new Map();
  const canonicals = new Map();
  let ogImageChecked = false;

  for (const [path, { res }] of visitedPages.entries()) {
    stats.pagesAudited++;
    const html = res.body;
    const expectedCanonical = canonicalOrigin + path;
    const metas = parseTags(html, "meta");
    const links = parseTags(html, "link");

    // No meta refresh redirect!
    const refreshMeta = metas.find(
      (m) => (m["http-equiv"] || "").toLowerCase() === "refresh",
    );
    check(
      "no-redirects",
      !refreshMeta,
      `${path} contains <meta http-equiv="refresh"> ("Page with redirect" trap!): ${JSON.stringify(refreshMeta)}`,
    );
    check(
      "no-redirects",
      !/window\.location\s*=|location\.replace\s*\(/i.test(html),
      `${path} contains JS redirect (location.replace / window.location=)`,
    );
    check(
      "cloudflare-mangling",
      !html.includes("/cdn-cgi/l/email-protection") && !html.includes("__cf_email__"),
      `${path} contains Cloudflare email-obfuscation mangling (/cdn-cgi/l/email-protection) — wrap content in <!--email_off-->...<!--/email_off-->`,
    );

    const robotsValues = extractMeta(metas, "name", "robots");
    const isNoindex = robotsValues.some((v) => /noindex/i.test(v));

    if (sitemapSet.has(expectedCanonical)) {
      check(
        "robots-meta",
        !isNoindex,
        `Sitemap URL ${expectedCanonical} has noindex meta tag!`,
      );
    } else if (!isNoindex) {
      fail(
        "sitemap-parity",
        `Indexable crawled page ${expectedCanonical} is missing from sitemap.xml`,
      );
    }

    if (isNoindex) continue;

    // Basic HTML head hygiene
    check(
      "html-head",
      /^<!doctype html>/i.test(html.trimStart()),
      `${path} missing <!doctype html>`,
    );
    check(
      "html-head",
      /<html\b[^>]*\blang=["']en["']/i.test(html),
      `${path} missing <html lang="en">`,
    );
    check(
      "html-head",
      metas.some((m) => (m.charset || "").toLowerCase() === "utf-8"),
      `${path} missing <meta charset="utf-8">`,
    );
    check(
      "html-head",
      extractMeta(metas, "name", "viewport").length === 1,
      `${path} missing <meta name="viewport">`,
    );
    check(
      "robots-meta",
      robotsValues.length === 1 && /\bindex\b/i.test(robotsValues[0]),
      `${path} missing explicit indexable <meta name="robots"> (got: ${JSON.stringify(robotsValues)})`,
    );

    // Canonical check
    const canonicalLinks = links.filter(
      (l) => (l.rel || "").toLowerCase() === "canonical",
    );
    check(
      "canonical",
      canonicalLinks.length === 1,
      `${path} has ${canonicalLinks.length} canonical links (expected exactly 1)`,
    );
    const canonHref = canonicalLinks[0]?.href ?? "";
    check(
      "canonical",
      canonHref === expectedCanonical,
      `${path} canonical is "${canonHref}" (expected self-referencing "${expectedCanonical}")`,
    );
    if (canonicals.has(canonHref)) {
      fail(
        "canonical",
        `Duplicate canonical "${canonHref}" on ${path} and ${canonicals.get(canonHref)}`,
      );
    } else {
      canonicals.set(canonHref, path);
    }

    // Title check (unique, 20..60 chars)
    const titleMatches = [...html.matchAll(/<title>([\s\S]*?)<\/title>/gi)];
    check(
      "title",
      titleMatches.length === 1,
      `${path} has ${titleMatches.length} <title> tags (expected 1)`,
    );
    const title = decodeHtml(titleMatches[0]?.[1] ?? "").trim();
    check(
      "title",
      title.length >= 20 && title.length <= 60,
      `${path} <title> length is ${title.length} chars (expected 20–60): "${title}"`,
    );
    if (titles.has(title)) {
      fail(
        "title",
        `Duplicate <title> "${title}" on ${path} and ${titles.get(title)}`,
      );
    } else {
      titles.set(title, path);
    }

    // Meta description check (unique, 110..160 chars)
    const descValues = extractMeta(metas, "name", "description");
    check(
      "description",
      descValues.length === 1,
      `${path} has ${descValues.length} meta description tags (expected 1)`,
    );
    const desc = (descValues[0] ?? "").trim();
    check(
      "description",
      desc.length >= 110 && desc.length <= 160,
      `${path} meta description length is ${desc.length} chars (expected 110–160): "${desc}"`,
    );
    if (descriptions.has(desc)) {
      fail(
        "description",
        `Duplicate meta description on ${path} and ${descriptions.get(desc)}`,
      );
    } else {
      descriptions.set(desc, path);
    }

    // Heading hierarchy & single unique H1
    const headings = parseHeadings(html);
    const pageH1s = headings.filter((h) => h.level === 1);
    check(
      "headings",
      pageH1s.length === 1 && pageH1s[0].text.length > 0,
      `${path} has ${pageH1s.length} <h1> tags (expected exactly 1 non-empty <h1>)`,
    );
    if (pageH1s.length === 1) {
      const h1Text = pageH1s[0].text;
      if (h1s.has(h1Text)) {
        fail(
          "headings",
          `Duplicate <h1> "${h1Text}" on ${path} and ${h1s.get(h1Text)}`,
        );
      } else {
        h1s.set(h1Text, path);
      }
    }
    let prevLevel = 0;
    for (const h of headings) {
      if (prevLevel > 0 && h.level > prevLevel + 1) {
        fail(
          "headings",
          `${path} skips heading level: <h${prevLevel}> -> <h${h.level}> ("${h.text}")`,
        );
      }
      prevLevel = h.level;
    }

    // Internal #fragment links exist on page
    const pageIds = extractIds(html);
    for (const a of parseTags(html, "a")) {
      if (a.href?.startsWith("#") && a.href.length > 1) {
        const frag = a.href.slice(1);
        check(
          "fragments",
          pageIds.has(frag),
          `${path} has broken fragment link ${a.href} (no element with id="${frag}")`,
        );
      }
    }

    // OpenGraph & Twitter Card checks
    const og = (prop) => extractMeta(metas, "property", prop)[0] ?? "";
    const tw = (name) => extractMeta(metas, "name", name)[0] ?? "";
    const isHub = path === "/" || path === "/docs/" || path === "/compare/";
    check(
      "opengraph",
      og("og:type") === (isHub ? "website" : "article"),
      `${path} og:type is "${og("og:type")}" (expected "${isHub ? "website" : "article"}")`,
    );
    check(
      "opengraph",
      og("og:url") === expectedCanonical,
      `${path} og:url is "${og("og:url")}" (expected "${expectedCanonical}")`,
    );
    check(
      "opengraph",
      og("og:title") === title,
      `${path} og:title does not match <title>`,
    );
    check(
      "opengraph",
      og("og:description") === desc,
      `${path} og:description does not match meta description`,
    );
    check(
      "opengraph",
      Boolean(og("og:locale")) &&
        Boolean(og("og:site_name")) &&
        og("og:image").startsWith(canonicalOrigin + "/") &&
        Boolean(og("og:image:alt")),
      `${path} missing required og:locale / og:site_name / og:image / og:image:alt`,
    );
    check(
      "twitter",
      tw("twitter:card") === "summary_large_image" &&
        tw("twitter:title") === title &&
        tw("twitter:description") === desc &&
        tw("twitter:image") === og("og:image") &&
        Boolean(tw("twitter:image:alt")),
      `${path} missing or mismatched Twitter Card tags`,
    );

    if (!ogImageChecked && og("og:image")) {
      ogImageChecked = true;
      const imgRes = await rawFetch(og("og:image"), { binary: true });
      check(
        "opengraph-image",
        imgRes.status === 200,
        `og:image ${og("og:image")} returned HTTP ${imgRes.status}`,
      );
      check(
        "opengraph-image",
        (imgRes.headers["content-type"] || "").includes("image/png"),
        `og:image Content-Type is "${imgRes.headers["content-type"]}" (expected image/png)`,
      );
      const dims = parsePngDimensions(imgRes.body);
      check(
        "opengraph-image",
        dims &&
          String(dims.width) === og("og:image:width") &&
          String(dims.height) === og("og:image:height"),
        `og:image binary dimensions ${dims?.width}x${dims?.height} do not match og:image:width/height (${og("og:image:width")}x${og("og:image:height")})`,
      );
    }

    // JSON-LD Structured Data checks
    const ldBlocks = extractJsonLd(html);
    check(
      "json-ld",
      ldBlocks.length === 1,
      `${path} has ${ldBlocks.length} JSON-LD scripts (expected 1)`,
    );
    if (ldBlocks.length === 1) {
      let ld = null;
      try {
        ld = JSON.parse(ldBlocks[0]);
      } catch (e) {
        fail("json-ld", `${path} invalid JSON-LD: ${e.message}`);
      }
      if (ld) {
        check(
          "json-ld",
          ld["@context"] === "https://schema.org" && Array.isArray(ld["@graph"]),
          `${path} JSON-LD missing @context=https://schema.org or @graph array`,
        );
        const graph = ld["@graph"] || [];
        const findType = (t) => graph.find((n) => n["@type"] === t);
        const orgNode = findType("Organization");
        const siteNode = findType("WebSite");
        const appNode = findType("SoftwareApplication");
        const expectedPageType =
          path === "/"
            ? "WebPage"
            : path === "/docs/" || path === "/compare/"
              ? "CollectionPage"
              : "TechArticle";
        const pageNode = findType(expectedPageType);
        const crumbNode = findType("BreadcrumbList");

        check(
          "json-ld",
          Boolean(orgNode?.name && orgNode?.url && orgNode?.logo),
          `${path} JSON-LD Organization missing name/url/logo`,
        );
        check(
          "json-ld",
          Boolean(siteNode?.name && siteNode?.url),
          `${path} JSON-LD WebSite missing name/url`,
        );
        check(
          "json-ld",
          Boolean(
            appNode?.name &&
              appNode?.applicationCategory &&
              appNode?.operatingSystem &&
              appNode?.softwareVersion &&
              appNode?.offers?.price !== undefined &&
              appNode?.offers?.priceCurrency,
          ),
          `${path} JSON-LD SoftwareApplication missing required fields (offers.price / priceCurrency / softwareVersion)`,
        );
        check(
          "json-ld",
          Boolean(
            pageNode &&
              pageNode.url === expectedCanonical &&
              pageNode.headline &&
              pageNode.description &&
              /^\d{4}-\d{2}-\d{2}$/.test(pageNode.dateModified || ""),
          ),
          `${path} JSON-LD missing valid ${expectedPageType} node with url=${expectedCanonical} and YYYY-MM-DD dateModified`,
        );

        if (path === "/") {
          check(
            "json-ld",
            !crumbNode,
            `Home page / should not emit BreadcrumbList`,
          );
        } else {
          check(
            "json-ld",
            Boolean(crumbNode && Array.isArray(crumbNode.itemListElement)),
            `${path} missing JSON-LD BreadcrumbList`,
          );
          if (crumbNode?.itemListElement) {
            const elems = crumbNode.itemListElement;
            check(
              "json-ld",
              elems.length >= 2 &&
                elems.every((el, idx) => el.position === idx + 1 && el.name && el.item) &&
                elems[elems.length - 1].item === expectedCanonical,
              `${path} invalid BreadcrumbList positions or final item != ${expectedCanonical}`,
            );
            for (const el of elems) breadcrumbItems.add(el.item);
          }
        }
      }
    }

    // Security headers on HTML
    check(
      "headers",
      (res.headers["x-content-type-options"] || "").toLowerCase() === "nosniff",
      `${path} missing X-Content-Type-Options: nosniff`,
    );
    check(
      "headers",
      Boolean(res.headers["referrer-policy"]),
      `${path} missing Referrer-Policy header`,
    );
    check(
      "headers",
      Boolean(res.headers["x-frame-options"]),
      `${path} missing X-Frame-Options header`,
    );
  }

  // Verify every BreadcrumbList item URL returns direct HTTP 200
  for (const item of breadcrumbItems) {
    const res = await rawFetch(item);
    check(
      "breadcrumbs",
      res.status === 200,
      `Breadcrumb item ${item} returned HTTP ${res.status} (must be direct 200 OK!)`,
    );
  }

  // -------------------------------------------------------------------------
  // 5. Soft 404 Checks (MUST return real HTTP 404 + noindex, NEVER 200 or 3xx)
  // -------------------------------------------------------------------------
  for (const probe of [
    "/this-page-does-not-exist-seo-audit",
    "/docs/this-page-does-not-exist-seo-audit",
    "/compare/this-page-does-not-exist-seo-audit",
  ]) {
    const res = await rawFetch(probe);
    check(
      "soft-404",
      res.status === 404,
      `Missing URL ${probe} returned HTTP ${res.status} (Soft 404! Expected HTTP 404)`,
    );
    if (res.status === 404) {
      const metas = parseTags(res.body, "meta");
      const links = parseTags(res.body, "link");
      check(
        "soft-404",
        extractMeta(metas, "name", "robots").some((v) => /noindex/i.test(v)),
        `404 page for ${probe} missing <meta name="robots" content="noindex...">`,
      );
      check(
        "soft-404",
        !links.some((l) => (l.rel || "").toLowerCase() === "canonical"),
        `404 page for ${probe} must NOT contain <link rel="canonical">`,
      );
    }
  }

  // -------------------------------------------------------------------------
  // 6. Single-Hop Redirect Hygiene (zero redirect chains)
  // -------------------------------------------------------------------------
  const singleHopChecks = [
    ["/docs", "/docs/"],
    ["/compare", "/compare/"],
    ["/docs/quick-start", "/docs/quick-start/"],
    ["/docs/benchmarks", "/docs/benchmarks/"],
    ["/benchmarks", "/docs/benchmarks/"],
    ["/benchmarks/", "/docs/benchmarks/"],
    ["/sql-server", "/compare/sql-server/"],
    ["/quick-start", "/docs/quick-start/"],
  ];
  for (const [from, expectedTo] of singleHopChecks) {
    stats.redirectsChecked++;
    const res = await rawFetch(from);
    const okStatus = res.status === 301 || res.status === 308;
    check(
      "redirects",
      okStatus,
      `Redirect check ${from} returned HTTP ${res.status} (expected 301 or 308 -> ${expectedTo})`,
    );
    if (okStatus) {
      const loc = res.headers.location || "";
      const locPath = new URL(loc, canonicalOrigin).pathname;
      check(
        "redirects",
        locPath === expectedTo,
        `Redirect ${from} points to "${loc}" (expected "${expectedTo}")`,
      );
      const dest = await rawFetch(locPath);
      check(
        "redirects",
        dest.status === 200,
        `Redirect chain detected! ${from} -> ${locPath} returned HTTP ${dest.status} (expected 200 OK on 1st hop)`,
      );
      if (dest.status === 200) {
        const destMetas = parseTags(dest.body, "meta");
        const destRefresh = destMetas.find(
          (m) => (m["http-equiv"] || "").toLowerCase() === "refresh",
        );
        check(
          "redirects",
          !destRefresh,
          `Redirect chain detected! ${from} -> ${locPath} returns 200 OK with <meta http-equiv="refresh"> ("Page with redirect" trap!)`,
        );
      }
    }
  }

  // Live-only HTTP -> HTTPS and www -> apex checks
  if (isLive && targetOrigin.startsWith("https://")) {
    const httpUrl = targetOrigin.replace(/^https:\/\//, "http://") + "/";
    try {
      const httpRes = await fetch(httpUrl, { redirect: "manual" });
      check(
        "https-redirect",
        httpRes.status === 301 || httpRes.status === 308,
        `${httpUrl} returned HTTP ${httpRes.status} (expected permanent 301/308 redirect to HTTPS)`,
      );
      const loc = httpRes.headers.get("location") || "";
      check(
        "https-redirect",
        loc.startsWith(targetOrigin + "/"),
        `${httpUrl} redirects to "${loc}" (expected ${targetOrigin}/)`,
      );
    } catch (e) {
      warn("https-redirect", `Could not probe ${httpUrl}: ${e.message}`);
    }

    const host = new URL(targetOrigin).hostname;
    if (!host.startsWith("www.")) {
      const wwwUrl = `https://www.${host}/`;
      try {
        const wwwRes = await fetch(wwwUrl, { redirect: "manual" });
        const loc = wwwRes.headers.get("location") || "";
        if (
          !(
            (wwwRes.status === 301 || wwwRes.status === 308) &&
            loc.startsWith(targetOrigin + "/")
          )
        ) {
          warn(
            "www-redirect",
            `${wwwUrl} returned HTTP ${wwwRes.status} (Location: "${loc}"). Recommend a single-hop 301 redirect to ${targetOrigin}/`,
          );
        }
      } catch {
        warn(
          "www-redirect",
          `${wwwUrl} has no DNS record. Optional: add a proxied Cloudflare CNAME for "www" + 301 Redirect Rule to ${targetOrigin}/$1 so www links never fail.`,
        );
      }
    }
  }

  // -------------------------------------------------------------------------
  // 7. llms.txt & Crawl Hygiene Headers
  // -------------------------------------------------------------------------
  const llms = await rawFetch("/llms.txt");
  check(
    "llms.txt",
    llms.status === 200,
    `/llms.txt returned HTTP ${llms.status} (expected 200)`,
  );
  check(
    "llms.txt",
    (llms.headers["content-type"] || "").includes("text/plain"),
    `/llms.txt Content-Type is "${llms.headers["content-type"]}" (expected text/plain)`,
  );
  if (llms.status === 200) {
    const llmsUrls = [
      ...new Set(
        [...llms.body.matchAll(/https:\/\/pockettsql\.com[^\s)]+/g)].map(
          (m) => m[0],
        ),
      ),
    ];
    check(
      "llms.txt",
      llmsUrls.length >= 20,
      `/llms.txt lists only ${llmsUrls.length} canonical URLs (expected >= 20)`,
    );
    for (const u of llmsUrls) {
      const r = await rawFetch(u);
      check(
        "llms.txt",
        r.status === 200,
        `URL in /llms.txt returned HTTP ${r.status}: ${u}`,
      );
    }
  }

  for (const noindexAsset of [
    "/search.json",
    "/assets/jakarta-license.txt",
    "/assets/mono-license.txt",
  ]) {
    const r = await rawFetch(noindexAsset);
    check(
      "crawl-hygiene",
      r.status === 200,
      `${noindexAsset} returned HTTP ${r.status}`,
    );
    check(
      "crawl-hygiene",
      /noindex/i.test(r.headers["x-robots-tag"] || ""),
      `${noindexAsset} missing X-Robots-Tag: noindex header (got "${r.headers["x-robots-tag"] || ""}")`,
    );
  }

  // -------------------------------------------------------------------------
  // 8. Local Assets (200 OK, immutable cache on /static/*)
  // -------------------------------------------------------------------------
  for (const assetPath of localAssets) {
    stats.assetsChecked++;
    const r = await rawFetch(assetPath, { binary: true });
    check(
      "assets",
      r.status === 200,
      `Local asset ${assetPath} returned HTTP ${r.status} (expected 200)`,
    );
    if (assetPath.startsWith("/static/")) {
      check(
        "cache-headers",
        /immutable/i.test(r.headers["cache-control"] || ""),
        `Fingerprinted asset ${assetPath} missing immutable Cache-Control (got "${r.headers["cache-control"] || ""}")`,
      );
    }
  }

  // -------------------------------------------------------------------------
  // Summary Report
  // -------------------------------------------------------------------------
  console.log(
    `Audited ${stats.pagesAudited} pages, ${stats.linksChecked} internal links, ${stats.assetsChecked} assets, ${stats.redirectsChecked} redirect rules (${stats.checksRun} assertions).`,
  );

  if (warnings.length > 0) {
    console.log(`\n⚠️  ${warnings.length} Advisory warning(s):`);
    for (const w of warnings) {
      console.log(`   [${w.category}] ${w.message}`);
    }
  }

  if (failures.length > 0) {
    console.error(`\n❌ ${failures.length} SEO failure(s) detected:`);
    for (const f of failures) {
      console.error(`   [${f.category}] ${f.message}`);
    }
    process.exitCode = 1;
  } else {
    console.log(`\n✅ ALL ${stats.checksRun} TECHNICAL SEO CHECKS PASSED!`);
  }
}

try {
  await runAudit();
} finally {
  if (server) server.close();
}
