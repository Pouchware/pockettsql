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

Run `npm run dev` and open `/compare/` to switch between the current landing page and earlier designs at `/v1/`, `/v2/` and `/v3/`. These pages share the documentation, examples and benchmark data. Run `npm run preview` to refresh them after edits. The production build excludes the comparison UI and all three previous designs.

## Search and loading checks

Edit page titles and descriptions in `seo.mjs`. The build generates JSON-LD, canonical links, `robots.txt` and `sitemap.xml`. Tests check the sitemap against the published routes and simulate delayed font downloads on three pages.

Enable compression on the host. The generated `_headers` sets a one-year immutable cache for fingerprinted files under `/static/`. Configure the same rule manually if the host ignores this file. Allow HTML to revalidate.

After the production site serves the generated sitemap over HTTPS, submit https://pockettsql.com/sitemap.xml in the verified Search Console property.
