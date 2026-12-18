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
  const routes = ["/", "/v1/", "/v2/", "/v3/", ...docs.map((d) => d.url)];
  for (const url of routes) {
    await page.goto(origin + url);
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
      if (href.startsWith("/")) assert(routes.includes(href), url + href);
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
    await page
      .locator(".scenarios")
      .getByRole("button", { name: "16", exact: true })
      .click();
    assert.match(await page.locator(".numbers").innerText(), /6,443 QPS/);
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
  await page.goto(origin + "/compare/");
  await page.getByText("Yan yana").click();
  assert.equal(await page.locator("iframe:visible").count(), 4);
  await page.getByText("V3 · Engineering", { exact: true }).first().click();
  await page.getByText("Telefon").click();
  assert.equal(await page.locator("iframe:visible").count(), 1);
  await page.goto(origin);
  await page.click("#menu");
  assert(await page.isVisible("nav"));
  await page.click("#menu");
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
  await page.locator("summary").click();
  await page.locator('.mobile a[href="/docs/benchmarks/"]').click();
  await page.waitForURL("**/docs/benchmarks/");
  await page.locator(".switches").getByText("UPDATE").click();
  await page
    .locator(".scenarios")
    .getByRole("button", { name: "64", exact: true })
    .press("ArrowLeft");
  assert.match(await page.locator(".numbers").innerText(), /6,443 QPS/);
  const data = await page
    .locator("article table")
    .first()
    .locator("tbody tr")
    .evaluateAll((rows) =>
      rows.map((r) => [...r.cells].map((c) => c.textContent)),
    );
  for (const path of ["/", "/docs/benchmarks/"]) {
    await page.goto(origin + path);
    const seen = new Set();
    for (const op of await page.locator(".switches button").all()) {
      await op.click();
      for (const btn of await page.locator(".scenarios button:visible").all()) {
        await btn.click();
        const key =
          (await op.textContent()) + " · " + (await btn.textContent());
        const row = data.find(
          ([name]) =>
            name.replace(/ clients?/, "").replace(", ", " · ") === key,
        );
        seen.add(key);
        const displayed = await page
          .locator(".numbers strong")
          .allTextContents();
        assert.deepEqual(
          displayed,
          row.slice(-displayed.length).map((n) => n + " QPS"),
        );
        assert(
          await page
            .locator(".perf")
            .evaluate((el) => el.scrollWidth <= el.clientWidth),
        );
      }
    }
    assert.equal(seen.size, data.length);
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
