import { gzipSync } from "node:zlib";
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { existsSync, readFileSync, statSync } from "node:fs";
import { extname, resolve, sep } from "node:path";

const types = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".json": "application/json; charset=utf-8",
  ".woff2": "font/woff2",
  ".xml": "application/xml; charset=utf-8",
  ".txt": "text/plain; charset=utf-8",
};

function parseHeadersFile() {
  const file = resolve("dist/_headers");
  if (!existsSync(file)) return [];
  const rules = [];
  let current = null;
  for (const raw of readFileSync(file, "utf8").split("\n")) {
    const line = raw.replace(/\r$/, "");
    if (!line.trim() || line.trim().startsWith("#")) continue;
    if (!/^\s/.test(line)) {
      const pattern = line.trim();
      const regex = new RegExp(
        "^" +
          pattern
            .replace(/[.+?^${}()|[\]\\]/g, "\\$&")
            .replaceAll("*", ".*") +
          "$",
      );
      current = { regex, headers: {} };
      rules.push(current);
    } else if (current) {
      const idx = line.indexOf(":");
      if (idx > 0) {
        current.headers[line.slice(0, idx).trim()] = line.slice(idx + 1).trim();
      }
    }
  }
  return rules;
}

function parseRedirectsFile() {
  const file = resolve("dist/_redirects");
  if (!existsSync(file)) return [];
  const rules = [];
  for (const raw of readFileSync(file, "utf8").split("\n")) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const parts = line.split(/\s+/);
    if (parts.length >= 2) {
      rules.push({
        from: parts[0],
        to: parts[1],
        status: Number(parts[2] || 301),
      });
    }
  }
  return rules;
}

const headerRules = parseHeadersFile();
const redirectRules = parseRedirectsFile();

function applyCustomHeaders(pathname, out) {
  for (const rule of headerRules) {
    if (rule.regex.test(pathname)) {
      Object.assign(out, rule.headers);
    }
  }
  return out;
}

export const server = createServer(async (req, res) => {
  const url = new URL(req.url, "http://localhost");
  const path = decodeURIComponent(url.pathname);
  const distRoot = resolve("dist");

  const redir = redirectRules.find((r) => r.from === path);
  if (redir) {
    res.writeHead(
      redir.status,
      applyCustomHeaders(path, { Location: redir.to }),
    );
    res.end();
    return;
  }

  const candidate = resolve(
    distRoot,
    "." + path + (path.endsWith("/") ? "index.html" : ""),
  );
  if (!candidate.startsWith(distRoot + sep)) {
    res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    res.end("Not found");
    return;
  }

  // Mirror Cloudflare Pages 308 redirect for directory without trailing slash
  if (
    !path.endsWith("/") &&
    existsSync(candidate) &&
    statSync(candidate).isDirectory() &&
    existsSync(resolve(candidate, "index.html"))
  ) {
    res.writeHead(
      308,
      applyCustomHeaders(path, { Location: path + "/" }),
    );
    res.end();
    return;
  }

  try {
    const data = await readFile(candidate);
    const compress =
      /\bgzip\b/.test(req.headers["accept-encoding"] || "") &&
      /\.(html|css|js|json|svg|txt|xml)$/.test(candidate);
    const headers = applyCustomHeaders(path, {
      Vary: "Accept-Encoding",
      ...(compress ? { "Content-Encoding": "gzip" } : {}),
      "Cache-Control": path.startsWith("/static/")
        ? "public, max-age=31536000, immutable"
        : "no-cache",
      "Content-Type": types[extname(candidate)] || "text/plain; charset=utf-8",
    });
    res.writeHead(200, headers);
    res.end(compress ? gzipSync(data) : data);
  } catch {
    const notFoundFile = resolve(distRoot, "404.html");
    if (existsSync(notFoundFile)) {
      const body = await readFile(notFoundFile);
      res.writeHead(
        404,
        applyCustomHeaders(path, { "Content-Type": "text/html; charset=utf-8" }),
      );
      res.end(body);
    } else {
      res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Not found");
    }
  }
});

server.listen(Number(process.env.PORT ?? 4173), "127.0.0.1", () =>
  console.log("http://127.0.0.1:" + server.address().port),
);
