# Archive-TG release checklist

## Before release day

- [ ] **Lead** requests ONE CodeRabbit review per PR on its final head.
  Each repository has its own hourly slot. Include TG-Archive-iOS #43,
  TG-Archive-Android #78, docker-templates #32, referrals #17, GeiserX #547
  and telegram-archive-mcp #89.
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

### 2. Check the two image repositories

The Docker images keep their names. Create no new repository.

- [ ] **Lead** verifies publishing access to `drumsergio/telegram-archive` and
  `drumsergio/telegram-archive-viewer`. Record the top-level digests of `:9`
  and `:latest` for both from `docker buildx imagetools inspect IMAGE:TAG`.

### 3. Merge `rust/v10-switch` to main and verify both sites

- [ ] **Lead** merges `rust/v10-switch` into `main` only after steps 1 and 2
  pass. The branch already holds the rename. The push runs `docs.yml` and publishes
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

`telegram-archive` stays the package with the program. `archive-tg` is an empty
wheel that depends on the same version of it.

- [ ] **Account owner** changes the trusted publisher of the existing
  `telegram-archive` project to the repository name from step 1.
- [ ] **Account owner** opens <https://pypi.org/manage/account/publishing/> and
  adds a pending publisher, because the project `archive-tg` does not exist yet.
  The first upload creates it. A pending publisher does not reserve the name:
  open <https://pypi.org/project/archive-tg/> on release day and require a 404.
- [ ] **Lead** checks that both records name owner `GeiserX`, repository
  `Archive-TG`, workflow `release.yml` and environment `pypi`, and that the
  pending one names the project `archive-tg`.
- [ ] **Lead** confirms that both 9.14.2 upgrade jobs passed on the release
  commit.

### 6. Push the release tag and verify the uploads

- [ ] **Lead** checks the version and approved commit, then pushes the
  `v10.0.0` tag. Approve the `pypi` environment after the checks pass.
  On every stable release `release.yml` uploads `telegram-archive` first and
  `archive-tg` second. The lead approves and verifies, never uploads by hand.
  If only the `archive-tg` upload fails, correct its publisher and rerun the
  job. It skips the files that PyPI already has.
- [ ] **Lead** checks the PyPI listings: five platform wheels for
  `telegram-archive`, one `py3-none-any` wheel for `archive-tg`, the same
  version. Install each project in a separate clean environment. Run
  `pip check`, import `telegram_archive` and verify both `archive-tg --version`
  and `telegram-archive --version` print Archive-TG 10.0.0. Repeat with
  `pip install -U telegram-archive` over 9.14.2.
- [ ] **Lead** checks both command names in each image. For each image,
  `:10.0.0`, `:10.0` and `:10` must have one digest. `:9` and `:latest` must
  still have the digests from step 2.

## After the release: move `latest` to 10.x

`latest` stays on 9.x until 10.0 has proved stable. `LATEST_MAJOR` in
`.github/scripts/release_aliases.py` names the major that owns it. A release
tag runs the script from its own commit, so the 9.x line and the 10.x line each
need the right value.

- [ ] **Lead** adds the script with `LATEST_MAJOR = 9` and its tests to the
  branch of the 9.x line before the first 9.x release after `v10.0.0`. The
  script in 9.16.2 gives `latest` only to the highest release of all, so a
  9.x fix would not get it.

When 10.0 is stable, complete these steps in order.

- [ ] **Lead** sets `LATEST_MAJOR = 10` on the branch of the 9.x line first.
  Otherwise the next 9.x fix takes `latest` back. The tests that came with the
  script expect 9, so update that branch's `tests/test_image_tags.py` in the
  same change.
- [ ] **Lead** sets `LATEST_MAJOR = 10` on `main` and updates
  `tests/repo/test_image_tags.py`. In the same change, correct the `latest` texts in
  `docs/operations/upgrading.md` and `docs/getting-started/unraid.md`.
  This merge moves no published tag. The `promote` job runs only for a pushed
  release tag, and the next stable 10.x release then gets `latest` by itself.
- [ ] **Lead** moves the tag by hand if no 10.x release is due. A manual run of
  the image workflows does not help: it rebuilds the image and skips `promote`.
  Check that no release is running, log in to Docker Hub and run:

  ```sh
  set -eu
  for image in drumsergio/telegram-archive drumsergio/telegram-archive-viewer; do
    digest=$(docker buildx imagetools inspect --format '{{json .Manifest}}' "$image:10" |
      python3 -c 'import json, sys; print(json.load(sys.stdin)["digest"])')
    docker buildx imagetools create --tag "$image:latest" "$image@$digest"
    docker buildx imagetools inspect --format '{{json .Manifest}}' "$image:latest" |
      python3 .github/scripts/check_manifest_arches.py "$image:latest" "$digest"
  done
  ```

- [ ] **Lead** checks for both images that `:latest` and `:10` have one digest
  and that `:9` did not change.
- [ ] After the switch, nobody reruns a publish or `promote` run that is older
  than the switch. A rerun uses the script of its own old commit, so a 9.x run
  can take `latest` back, for one image or for both. To publish a 9.x image
  again, push a new 9.x tag. If an old run did move `latest`, move the tag by
  hand as above and check both images again.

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
- [ ] **Lead** at v11 retires the old CLI alias. The PyPI package
  `telegram-archive` stays.
