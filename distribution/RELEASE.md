# Releasing PocketTSQL

Run the **Release** workflow manually to rehearse the build. Manual runs never
publish, even from tags. Download the release artifact and check SHA256SUMS.
Test the formula on Apple Silicon and validate the singleton manifest with
`winget validate --manifest Pouchware.PocketTSQL.yaml` on Windows.

## One-time setup

Protect release tags and restrict workflow edits to trusted maintainers.
Use repository Actions variables and secrets. Never commit credentials.

| Setting | Kind | Purpose |
| --- | --- | --- |
| DOCKERHUB_USERNAME | Variable | Account with push access to pouchware/pockettsql |
| DOCKERHUB_TOKEN | Secret | Docker Hub write token |
| NUGET_USER | Variable | NuGet username that configured the Pouchware trusted publisher |
| HOMEBREW_TAP_TOKEN | Secret | Fine-grained contents write access only to Pouchware/homebrew-tap |
| CRATES_BOOTSTRAP | Variable | Set to true for the first publication |
| CRATES_BOOTSTRAP_TOKEN | Secret | Short-lived crates.io token permitted to publish new crates |
| RELEASE_ENABLED | Variable | Set to true only after rehearsal and registry setup |

Initialize Pouchware/homebrew-tap with a default branch that permits the tap
token to update Formula/pockettsql.rb. Configure NuGet Trusted Publishing
for Pouchware/pockettsql and release.yml with Pouchware as the package owner.
Check Docker Hub repository access and GHCR package permissions. Confirm the
crates.io account email and availability of every workspace package name.

## Stable release

Match the workspace version, internal dependency requirements and Cargo.lock.
Review the exact commit before pushing its vX.Y.Z tag. Tag publication creates
the GitHub release first. Docker Hub and GHCR receive versioned tags only.
NuGet, crates.io, containers and the Homebrew tap update independently.
WinGet submission remains manual. Place the generated YAML under
`manifests/p/Pouchware/PocketTSQL/X.Y.Z/` in microsoft/winget-pkgs.

After initial publication configure crates.io Trusted Publishing on each
crate for Pouchware/pockettsql and release.yml. Add github:pouchware:maintainers
as a team owner for each crate and verify membership. Revoke and remove the
bootstrap token and remove CRATES_BOOTSTRAP before the next release.

## Recovery

The release is not atomic. Check the successful destinations and published
versions before retrying failed jobs. Never move a released tag or replace
published archives. For a partially published workspace check each crate
and publish only the missing versions in dependency order from the same commit.
Configuration checks detect missing values, not invalid credentials or policies.

## Enable install commands on the website

Before publication run `PREVIEW_PACKAGES=1 npm test` in website to exercise
the package picker. Production builds ignore this preview override.
After checking all four public installs, change the README marker from
`<!-- packages: pending -->` to `<!-- packages: live -->`, replace the
coming-soon paragraph and update the version examples for each release.
Run `npm test && npm run build` in website and deploy the updated site.

Smoke-test the root action from a separate workflow using the release tag
on each supported runner. Listing the action on Marketplace is a separate
publication step.

## Before enabling publication

After the repository becomes public, review existing tag rules and install
the administrator-only release tag ruleset once with
`gh api --method POST repos/Pouchware/pockettsql/rulesets --input distribution/tag-rules.json`.
Verify the actor is the repository administrator role before enabling releases.

Use `python3 distribution/publish_crates.py` without flags to inspect missing
versions. The crates job skips exact checksum matches on retry. If an existing
archive differs or is yanked the job stops. Investigate before any further push.
The release contains a source SPDX inventory. Verify a downloaded archive with
`gh attestation verify FILE --repo Pouchware/pockettsql`.

The macOS binary requires Developer ID signing and notarization for distribution
under Gatekeeper. Check the downloaded executable with `spctl -a -vv -t execute FILE`.
Until a signed build passes, recommend a local source build on macOS.

## Additional package candidates

The manual rehearsal builds a separate package-candidates artifact.
Use npm install on the .tgz or pip install on the .whl in an isolated
environment and run pockettsql --version. Both bundle the same four
server binaries as the .NET tool. The wheel includes a Python launcher
that checks platform support at runtime. Test Linux glibc compatibility,
Windows x64 and signed Apple Silicon binaries before registry submission.
Check package ownership and registry size limits before publishing.

After the Windows archive is available, test the Scoop manifest and run
choco pack in the chocolatey folder on a clean Windows x64 runner.
These candidates are deliberately excluded from automated publication.
