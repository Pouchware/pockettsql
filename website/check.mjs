import { chromium } from "playwright";
import assert from "node:assert/strict";
import { once } from "node:events";
process.env.PORT = "0";
const { server } = await import("./serve.mjs");
await once(server, "listening");
const origin = "http://127.0.0.1:" + server.address().port;
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
try {
  const page = await browser.newPage({
    permissions: ["clipboard-read", "clipboard-write"],
  });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("response", (r) => {
    if (r.status() >= 400) errors.push(r.url());
  });
  const docs = await fetch(origin + "/search.json").then((r) => r.json());
  const hubs = ["/docs/", "/compare/"];
  const routes = ["/", ...hubs, "/v1/", "/v2/", "/v3/", ...docs.map((d) => d.url)];
  const allowedLinks = new Set([...routes, "/llms.txt"]);
  const domain = "https://pockettsql.com";
  const robots = await fetch(origin + "/robots.txt").then((r) => r.text());
  assert(robots.includes("Sitemap: " + domain + "/sitemap.xml"));
  const sitemap = await fetch(origin + "/sitemap.xml").then((r) => r.text());
  const live = ["/", ...hubs, ...docs.map((d) => d.url)];
  assert.deepEqual(
    [...sitemap.matchAll(/<loc>(.*?)<\/loc>/g)].map((m) => m[1]).sort(),
    live.map((path) => domain + path).sort(),
  );
  const titles = new Set(),
    descriptions = new Set();
  const slow = await browser.newPage({ viewport: { width: 768, height: 960 } });
  await slow.addInitScript(() => {
    window.shift = 0;
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries())
        if (!entry.hadRecentInput) window.shift += entry.value;
    }).observe({ type: "layout-shift", buffered: true });
  });
  await slow.route("**/*.woff2", async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 450));
    await route.continue();
  });
  for (const path of ["/", "/docs/quick-start/", "/docs/benchmarks/"]) {
    await slow.goto(origin + path);
    await slow.evaluate(() => document.fonts.ready);
    await slow.waitForTimeout(200);
    assert(
      await slow.evaluate(() => window.shift < 0.01),
      path + " shifted with delayed fonts",
    );
  }
  await slow.close();
  for (const url of routes) {
    await page.goto(origin + url);
    if (live.includes(url)) {
      assert.equal(
        await page.locator('link[rel="canonical"]').getAttribute("href"),
        domain + url,
      );
      const schema = JSON.parse(
        await page.locator('script[type="application/ld+json"]').textContent(),
      );
      const expectedType =
        url === "/"
          ? "WebPage"
          : hubs.includes(url)
            ? "CollectionPage"
            : "TechArticle";
      assert(
        schema["@graph"].some(
          (node) => node.url === domain + url && node["@type"] === expectedType,
        ),
        url + " missing " + expectedType,
      );
      const title = await page.title(),
        description = await page
          .locator('meta[name="description"]')
          .getAttribute("content");
      assert(
        title &&
          description &&
          !titles.has(title) &&
          !descriptions.has(description),
        url,
      );
      titles.add(title);
      descriptions.add(description);
    } else
      assert(
        (
          await page.locator('meta[name="robots"]').getAttribute("content")
        )?.includes("noindex"),
        url + " missing noindex",
      );
    await page.evaluate(() => document.fonts.ready);
    for (const width of [1440, 975, 768, 390, 320]) {
      await page.setViewportSize({ width, height: 860 });
      assert(
        await page.evaluate(
          () => document.documentElement.scrollWidth <= innerWidth,
        ),
        url + " overflow " + width,
      );
    }
    for (const href of await page
      .locator("a")
      .evaluateAll((links) => links.map((a) => a.getAttribute("href")))) {
      if (href.startsWith("/")) assert(allowedLinks.has(href), url + " -> " + href);
      if (href.startsWith("#"))
        assert(
          await page.evaluate(
            (h) => !!document.getElementById(h.slice(1)),
            href,
          ),
          href,
        );
    }
  }
  for (const variant of ["/", "/v2/", "/v3/"]) {
    await page.goto(origin + variant);
    await page.locator(".switches").getByText("UPDATE").click();
    assert.match(await page.locator(".numbers").innerText(), /14,364 QPS/);
    assert.match(await page.locator(".numbers").innerText(), /16,462 QPS/);
    await page.locator(".tabs button").nth(1).click();
    assert.match(
      await page.locator(".sample:visible").innerText(),
      /SQLCMDPASSWORD/,
    );
    if (variant === "/v2/") {
      await page.locator(".theme").click();
      assert(await page.locator("body.light").count());
    }
  }
  await page.goto(origin);
  await page.locator(".theme").click();
  await page.locator(".layer-link").nth(1).click();
  await page.waitForURL("**/docs/architecture/");
  assert.equal(await page.locator("html").getAttribute("data-theme"), "light");
  await page.locator(".theme").click();
  await page.goto(origin);
  assert.equal(await page.locator("html").getAttribute("data-theme"), "dark");
  await page.goto(origin + "/design-compare/");
  await page.getByText("Yan yana").click();
  assert.equal(await page.locator("iframe:visible").count(), 4);
  await page.getByText("V3 · Engineering", { exact: true }).first().click();
  await page.getByText("Telefon").click();
  assert.equal(await page.locator("iframe:visible").count(), 1);
  await page.goto(origin);
  await page.click("#menu");
  assert(await page.isVisible("nav"));
  await page.click("#menu");
  await page.locator(".tabs button").first().click();
  const options = page.locator(".install-options button");
  const methods = await options.allTextContents();
  const published = methods.includes("NuGet");
  assert.deepEqual(methods, published ? ["Docker", "Cargo", "NuGet", "Homebrew"] : ["Cargo", "Docker"]);
  for (const method of methods) {
    const choice = options.getByText(method, { exact: true });
    await choice.click();
    assert.equal(await choice.getAttribute("aria-pressed"), "true");
    await page.locator(".copy:visible").click();
    const command = await page.evaluate(() => navigator.clipboard.readText());
    assert(command.includes({
      Cargo: published ? "cargo install" : "cargo run",
      Docker: published ? "pouchware/pockettsql:" : "docker build",
      NuGet: "dotnet tool install",
      Homebrew: "brew install",
    }[method]));
    assert(command.includes("14333") && command.includes("--memory"));
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  }
  await page.getByText("Query", { exact: true }).click();
  await page.locator(".copy:visible").click();
  assert.match(
    await page.evaluate(() => navigator.clipboard.readText()),
    /DECLARE @scores/,
  );
  await page.route("**/search.json", async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 180));
    await route.continue();
  });
  await page.keyboard.press("Control+k");
  await page.fill("dialog input", "bacpac");
  await page.keyboard.press("Enter");
  await page.waitForURL("**/docs/migration/");
  await page.keyboard.press("/");
  await page.keyboard.type("jkg");
  assert.equal(await page.inputValue("dialog input"), "jkg");
  await page.fill("dialog input", "");
  await page.waitForSelector("#search-results a");
  const press = async (key, expected) => {
    await page.keyboard.press(key);
    assert.equal(
      await page.evaluate(() =>
        [...document.querySelectorAll("#search-results a")].indexOf(
          document.activeElement,
        ),
      ),
      expected,
      key,
    );
  };
  await press("Control+n", 0);
  await press("j", 1);
  await press("k", 0);
  await press("Control+p", docs.length - 1);
  await press("ArrowDown", 0);
  await press("Shift+g", docs.length - 1);
  await press("g", docs.length - 1);
  await press("g", 0);
  await page.keyboard.press("i");
  assert(await page.locator("dialog input:focus").count());
  await page.fill("dialog input", "sql");
  await press("Escape", 0);
  assert.equal(await page.inputValue("dialog input"), "sql");
  await press("j", 1);
  await page.keyboard.press("Escape");
  await page.waitForSelector("dialog", { state: "hidden" });
  await page.keyboard.press("/");
  await page.fill("dialog input", "zzz-no-match");
  await page.keyboard.press("Escape");
  await page.waitForSelector("dialog", { state: "hidden" });
  await page.locator("summary").click();
  await page.locator('.mobile a[href="/docs/benchmarks/"]').click();
  await page.waitForURL("**/docs/benchmarks/");
  await page.locator(".switches").getByText("UPDATE").click();
  await page.locator(".switches").getByText("UPDATE").press("ArrowLeft");
  assert.match(await page.locator(".numbers").innerText(), /63,777 QPS/);
  const data = await page
    .locator("article table")
    .first()
    .locator("tbody tr")
    .evaluateAll((rows) =>
      rows.map((r) => [...r.cells].map((c) => c.textContent)),
    );
  for (const path of ["/", "/docs/benchmarks/"]) {
    await page.goto(origin + path);
    assert.equal(data.length, 6);
    for (const [name, context, a, b, c, unit] of data) {
      await page.locator(".switches").getByText(name, { exact: true }).click();
      assert.deepEqual(
        await page.locator(".numbers strong").allTextContents(),
        [a + " " + unit, b + " " + unit, c + " " + unit],
      );
      assert.equal(
        await page.locator(".conditions span").first().textContent(),
        context,
      );
      assert(
        await page
          .locator(".perf")
          .evaluate((el) => el.scrollWidth <= el.clientWidth),
      );
    }
  }
  assert.deepEqual(errors, []);
  console.log(
    routes.length +
      " pages passed across 5 viewport sizes. Navigation, copy and search passed.",
  );
} finally {
  await browser.close();
  server.close();
}
