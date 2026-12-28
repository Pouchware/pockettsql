# PocketTSQL website

Run from this directory with Node.js 24 and npm.

```sh
npm ci
npm run dev
```

Open http://127.0.0.1:4173. Run `npm run build` after edits to refresh the static files. Override `PORT` to use another local port.

## Editing

- Edit the landing page and the guide list in `build.mjs` and `designs/build.mjs`.
- Quick start, migration and compatibility use the root README. Architecture and testing draw from `ARCHITECTURE.md` and `docs/testing.md`.
- Other guides live in `content/`. The benchmark chart reads the results table. Update the landing page stats and benchmark text together when a new reference run is chosen.
- Public links target the GitHub repository. Source links require repository access until launch.

## Test and publish

Run `npm test` with Google Chrome installed. Alternatively install Playwright Chromium with `npx playwright install chromium` and run `CHROME_CHANNEL=chromium npm test`.

Build from a full checkout with `npm ci && npm run build` in `website/`. Serve only `website/dist/` at the site root on a static host supporting directory indexes. Canonical URLs use https://pockettsql.com. The preview server binds to loopback and is for local development only.

## Landing page design review

Run `npm run dev` and open `/design-compare/` to switch between the current landing page and earlier designs at `/v1/`, `/v2/` and `/v3/`. These pages share the documentation, examples and benchmark data. Run `npm run preview` to refresh them after edits. The production build excludes the design-switcher UI and all three previous designs (while `/compare/` serves the public database comparison hub).

## Search and loading checks

Edit page titles and descriptions in `seo.mjs`. The build generates JSON-LD, OpenGraph/Twitter tags, canonical links, `404.html`, `_redirects`, `_headers`, `robots.txt`, `sitemap.xml` (with `<lastmod>`), and `llms.txt`.

Run the automated SEO and web quality audit suite locally against the built site or live against production:

```sh
npm run audit           # full battle-tested suite: build + html-validate + linkinator + seo-audit + Google Lighthouse CI
npm run seo-audit       # fast check without Chrome: build + html-validate + linkinator + seo-audit
npm run seo-audit:live  # audits https://pockettsql.com live over HTTPS (seo-audit + linkinator)
```

Tests (`npm test`) run Playwright layout/interaction checks across 5 viewports and delayed-font CLS checks, then run the full `npm run audit` suite (W3C HTML5 via `html-validate`, recursive link crawling via `linkinator`, technical SEO invariants via `seo-audit.mjs`, and Google Lighthouse CI assertions via `@lhci/cli`).

Enable compression on the host. The generated `_headers` sets security headers, a one-year immutable cache for fingerprinted files under `/static/`, and `X-Robots-Tag: noindex` on `/search.json` and license files. Configure the same rules manually if the host ignores `_headers`. Allow HTML to revalidate.

After the production site serves the generated sitemap over HTTPS, submit https://pockettsql.com/sitemap.xml in the verified Search Console property.
