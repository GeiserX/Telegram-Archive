# Archive-TG release checklist

## Before release day

- [ ] **Lead** requests ONE CodeRabbit review per PR on its final head.
  Each repository has its own hourly slot. Include this repository's rename
  PRs (#733, #735 and #737), TG-Archive-iOS #43, TG-Archive-Android #78,
  docker-templates #32, referrals #17, GeiserX #547 and telegram-archive-mcp #89.
  Match each review to the final commit and handle every finding before merge.
- [ ] **Lead** verifies a green CI build job from `ci.yml` on `pull_request`
  for the final commit of each app PR. Compare both run SHAs with the PR heads.

- [ ] **Lead** may merge docker-templates #32 at any time after review. It only
  changes Name, Overview and README. Check that Repository still points to
  `drumsergio/telegram-archive:9` and `drumsergio/telegram-archive-viewer:9`.
  Verify the new Overview links when Pages goes live in step 3.

- [ ] **Lead** checks every row of `docs/rust-rewrite/9x-port-ledger.md` on
  the release head against the ledger's cut-over rule. A row with status `GAP`
  or `pending` blocks the release. A row with status `gap, after v10` does not
  (today row 75). A row that names its own release condition blocks until that
  condition holds (today row 14: the Windows wheel job, until #806 lands).
  Every other status passes, such as `carried`, `same as 9.14.2` and
  `not applicable`.
- [ ] **Lead** checks that the pending ledger rows are fixed on the release
  head: row 31 (the `CHECKPOINT_INTERVAL` port) and row 63 (users keep a
  removed username, last name or phone). Each one blocks the release.
- [ ] **Lead** checks, once `rust/v10-switch` and `rust/batch-5-next` have
  joined, that the upgrading link from #790 resolves. It points to the
  `upgrading-to-100` anchor on the upgrade page from #798, which lands in #821.
  #790 reaches `rust/batch-5-next` only after #821 reaches `rust/v10-switch`,
  so the link works only after the two branches join.
- [ ] **Lead** checks that step 5 of the 10.0 upgrade guide explains an empty
  session `-wal`. The TA_TEST_PYTHON follow-up PR adds that entry. If that PR
  misses the release, add the entry to the guide before the tag. It says: if
  the first start refuses because a `-wal` file is next to the 9.x session,
  stop 9.x. Never remove a `-wal` file that is not empty. Remove the `-wal`
  and `-shm` files only when `lsof <SESSION_NAME>.session` prints nothing and
  the `-wal` file is 0 bytes.

## Release day

Complete these steps in order. **Stop if the previous step or any check failed.**
Keep the previous releases available. Preserve environment variables, data paths,
the database, the Python import and `.tg-archive.lock`.

### 1. Rename all four repositories

- [ ] **Account owner** renames the repositories under `GeiserX` in this order.
  - `Telegram-Archive` → `Archive-TG`
  - `telegram-archive-mcp` → `archive-tg-mcp`
  - `TG-Archive-iOS` → `Archive-TG-iOS`
  - `TG-Archive-Android` → `Archive-TG-Android`
- [ ] **Lead** verifies each name with `gh repo view OWNER/REPO --json nameWithOwner`.
  Check that each old repository URL redirects and both Git URLs resolve to the
  same HEAD. GoReleaser and postinstall need the new MCP repository before #89 lands.

### 2. Create the image repositories and copy the 9.x manifests

- [ ] **Account owner** creates public Docker Hub repositories
  `drumsergio/archive-tg` and `drumsergio/archive-tg-viewer`. Add descriptions,
  link the old listings to them and check all four pages signed out.
- [ ] **Lead** verifies publishing access to all four repositories. Copy the
  multi-platform manifests for `:9`, `:9.14` and `:9.14.2` from
  `drumsergio/telegram-archive` to `drumsergio/archive-tg` and from
  `drumsergio/telegram-archive-viewer` to `drumsergio/archive-tg-viewer`.
  Compare the top-level digests from `docker buildx imagetools inspect IMAGE:TAG`
  for all six pairs. Confirm linux/amd64 and linux/arm64 and pull both new `:9` tags.

### 3. Merge the stack to main and verify both sites

- [ ] **Lead** merges the reviewed stack (#733, #735 and #737) into `main`
  only after steps 1 and 2 pass. The push runs `docs.yml` and publishes
  `:edge`. Check the deployment at `https://geiserx.github.io/Archive-TG/`,
  the upgrade guide, the Docker Hub links and both image descriptions.
- [ ] **Lead** waits for the first Pages deployment after the rename.
  Check `LOGIN_DOCS_URL` in `rust/packaging/python/telegram_archive/__init__.py`
  and every README docs link under `/Archive-TG/`. Run
  `curl -sS -o /dev/null -w '%{http_code}\n' "$url"` for each URL.
  Require HTTP 200 for every page.
- [ ] **Lead** merges MCP #89 and verifies the new site at
  `https://geiserx.github.io/archive-tg-mcp/`. Open a guide and update the
  incoming links. Check the Unraid Overview links to the new docs site.
  Merge iOS #43, Android #78 and profile #547. Follow their repository and
  image links to verify all four names and both listings.

### 4. Publish the two old Pages paths

GitHub Pages does not redirect project sites after a repository rename.

- [ ] **Lead and account owner** create the redirect stub at `/Telegram-Archive/`
  on release day. Publish `.github/pages-redirect.html` in the account Pages
  repository `GeiserX/geiserx.github.io` as `Telegram-Archive/index.html`
  and `telegram-archive-mcp/index.html`.
- [ ] **Lead** adds branches for `/Telegram-Archive/` and `/telegram-archive-mcp/`
  to the **existing** account `404.html` alongside `/Personal-Genome-Pipeline/`.
  Never replace that file. Use the same prefix mapping as the redirect page.
- [ ] **Lead** repeats the step 3 curl check for both old roots after deployment.
  Expect HTTP 200 for each stub. Open both roots and bookmarked deep links
  in a browser to run the JavaScript. Verify that each `/Telegram-Archive/`
  bookmark opens the same page under `/Archive-TG/`. Check the MCP site too.
  Preserve the path after the prefix, query and fragment. Verify the OwnGenome
  redirect still works and an unrelated missing URL stays a plain 404.

### 5. Configure both PyPI trusted publishers

- [ ] **Account owner** registers **a pending trusted publisher** for the new
  `archive-tg` project and confirms the existing `telegram-archive` publisher.
  Verify that both records specify `GeiserX/Archive-TG`, workflow `release.yml`
  and environment `pypi`. **Lead** confirms the 9.14.2 in-place upgrade and
  mixed-install recovery jobs passed on the release commit.

### 6. Push the release tag and verify the uploads

- [ ] **Lead** checks the version and approved commit, then pushes the
  `v10.0.0` tag. Approve the `pypi` environment after the checks pass.
  `release.yml` uploads full native wheels to both PyPI projects on every
  stable 10.x release. The lead approves and verifies, never uploads by hand.
- [ ] **Lead** compares both PyPI listings for the same version and five
  platforms. Install each project in a separate clean environment. Run
  `pip check`, import `telegram_archive` and verify both `archive-tg --version`
  and `telegram-archive --version` print Archive-TG 10.0.0. Repeat with
  `pip install -U telegram-archive` over 9.14.2.
- [ ] **Lead** checks both command names in each image. Compare the old and
  new digests for `:10.0.0`, `:10.0`, `:10` and `:latest` for both images.

### Follow-up Unraid Repository change

- [ ] **Lead** verifies both `:9` digest pairs from step 2 again, then opens
  a separate docker-templates PR to change Repository to
  `drumsergio/archive-tg:9` and `drumsergio/archive-tg-viewer:9`. Never rename
  the template files. Refresh an existing install and check its saved
  TemplateURL, image tags and data mounts.

## MCP server (archive-tg-mcp)

- [ ] **Lead** verifies the MCP rename from `GeiserX/telegram-archive-mcp` to
  `GeiserX/archive-tg-mcp` and the merge of #89 in step 3.
  Check that the registry job stays closed when its opt-in variable is unset.
  Tag the release and verify that the release binaries and postinstall URLs
  resolve under `GeiserX/archive-tg-mcp`.
- [ ] **Account owner** checks out that tag in a clean tree, verifies the package
  name and version, logs in with a browser and OTP and runs
  `npm publish --access public` by hand. Check `npm view archive-tg-mcp version`.
  The package must exist before npm can bind a publisher.
  Now bind Trusted Publishing on npmjs.com to `GeiserX/archive-tg-mcp` and
  `release.yml`. Verify the saved publisher on the newly created package.
- [ ] **Account owner** publishes the final `telegram-archive-mcp` compatibility
  package with a deprecation message and an exact pin to the published version.
  Publish manually if 2FA requires it. Check `npm view telegram-archive-mcp dependencies`
  and run the old command to verify the message.
- [ ] **Account owner** runs `npm deprecate telegram-archive-mcp "Renamed to archive-tg-mcp"`.
  Check `npm view telegram-archive-mcp deprecated`.
- [ ] **Lead** sets the repository variable required by the registry job's
  opt-in condition and dispatches the registry publish for the tag. Verify that
  the registry API search returns `io.github.GeiserX/archive-tg-mcp` as latest
  with the published version.
- [ ] **Lead** updates Glama and verifies the new installation command, then
  refreshes third-party badges in the MCP repository's `docs/related.md`.
  At the image switch update `server.json` (`websiteUrl`) and
  `dockerhub-description`. Open every badge and site link and pull the listed image.

## Stores and discovery

- [ ] **Lead** bumps iOS MARKETING_VERSION and CURRENT_PROJECT_VERSION, keeps
  the provisioning profile named “TG Archive App Store” and tags the build.
  Install from TestFlight and check “Archive TG” and the existing bundle ID.
- [ ] **Account owner** updates App Store Connect in English and Spanish with the
  “Archive TG” name, description, support and privacy URLs. Preview both
  locales, test the URLs, submit and check the review status.
- [ ] **Lead** bumps Android versionCode and versionName, folds changelog.d
  into CHANGELOG and the fastlane changelogs, then tags the build. Check
  the signed AAB's version and unchanged application ID. Both apps retain
  `io.github.geiserx.tgarchive`.
- [ ] **Account owner** uploads the AAB and Play listing with title “Archive TG”
  and full description. Verify the release notes and listing preview, submit
  and check the review status in Play Console.
- [ ] **Lead** merges referrals #17 and updates the referrals hub and awesome lists. Follow links
  from those pages and the profile README to the project, sites and stores.
- [ ] **Lead** compares old and new Docker digests on every 10.x release.
  At v11 stop publishing `telegram-archive` on PyPI, stop pushing both legacy
  image names and retire the old CLI alias.
  Check that the legacy tags still resolve to their final 10.x digests and
  that only the new repositories receive v11.
