import { gzipSync } from "node:zlib";
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { extname, resolve, sep } from "node:path";
const types = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css",
  ".js": "text/javascript",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".json": "application/json",
  ".woff2": "font/woff2",
  ".xml": "application/xml",
};
export const server = createServer(async (req, res) => {
  try {
    const url = new URL(req.url, "http://localhost");
    const path = decodeURIComponent(url.pathname);
    const file = resolve(
      "dist",
      "." + path + (path.endsWith("/") ? "index.html" : ""),
    );
    if (!file.startsWith(resolve("dist") + sep)) throw Error();
    const data = await readFile(file);
    const compress =
      /\bgzip\b/.test(req.headers["accept-encoding"] || "") &&
      /\.(html|css|js|json|svg|txt|xml)$/.test(file);
    res.writeHead(200, {
      Vary: "Accept-Encoding",
      ...(compress ? { "Content-Encoding": "gzip" } : {}),
      "Cache-Control": path.startsWith("/static/")
        ? "public, max-age=31536000, immutable"
        : "no-cache",
      "Content-Type": types[extname(file)] || "text/plain",
    });
    res.end(compress ? gzipSync(data) : data);
  } catch (e) {
    if (e.code === "EISDIR") {
      res.writeHead(302, {
        Location:
          "./" +
          new URL(req.url, "http://localhost").pathname.split("/").pop() +
          "/",
      });
    } else res.statusCode = 404;
    res.end("Not found");
  }
});
server.listen(Number(process.env.PORT ?? 4173), "127.0.0.1", () =>
  console.log("http://127.0.0.1:" + server.address().port),
);
