# Archive-TG release checklist

## Before release day

- [ ] **Lead** requests ONE CodeRabbit review per PR on its final head.
  Each repository has its own hourly slot. Include this repository's rename
  PRs (#733, #735 and #737), TG-Archive-iOS #43, TG-Archive-Android #78,
  docker-templates #32, referrals #17, GeiserX #547 and telegram-archive-mcp #89.
  Match each review to the final commit and handle every finding before merge.
- [ ] **Lead** verifies a green CI build job from `ci.yml` on `pull_request`
  for the final commit of each app PR. Compare both run SHAs with the PR heads.

## Release day

Work down this list on release day. Stop at any failed check. Keep the previous
images and releases available. Do not change environment variables, data paths,
the database, the Python import or `.telegram-archive.lock`.

## Repository names and links

- [ ] **Sergio** renames `GeiserX/Telegram-Archive` to `GeiserX/Archive-TG`,
  `GeiserX/TG-Archive-iOS` to `GeiserX/Archive-TG-iOS` and
  `GeiserX/TG-Archive-Android` to `GeiserX/Archive-TG-Android`. Check each new
  project with `gh repo view OWNER/REPO --json nameWithOwner`. Open each old
  repository URL and check that it leads to the corresponding project.
- [ ] **Sergio** renames `GeiserX/telegram-archive-mcp` to
  `GeiserX/archive-tg-mcp` before merging MCP #89. Check the new repository
  URL and confirm that the old Git URL resolves to the same HEAD. GoReleaser
  and postinstall need the new repository.
- [ ] **Lead** verifies all four new names, then merges iOS #43, Android #78
  and profile #547. Follow the links from each README to all four repositories.
- [ ] **Lead** deploys the docs at `https://geiserx.github.io/Archive-TG/`.
  GitHub Pages does not redirect after a rename. Publish `site/legacy-pages/index.html` as the redirect
  separately at `https://geiserx.github.io/Telegram-Archive/` from the account
  Pages site. Configure its 404 handler to serve the same file for old
  documentation paths. Open the old URL and a bookmarked guide with a query
  and fragment. Verify the destination, page title, query and fragment.
- [ ] **Lead** updates the Unraid Overview link in docker-templates from
  `https://geiserx.github.io/Telegram-Archive/` to
  `https://geiserx.github.io/Archive-TG/` including any page suffix. Open the
  link in the rendered template. Leave the image name alone for now.
- [ ] **Lead** moves the MCP Pages site from
  `https://geiserx.github.io/telegram-archive-mcp/` to
  `https://geiserx.github.io/archive-tg-mcp/`. Update incoming links and
  check the new home page and a documentation link.

## Images and Unraid

- [ ] **Sergio** creates public Docker Hub repositories
  `drumsergio/archive-tg` and `drumsergio/archive-tg-viewer`. Add descriptions
  to both and link the old listings to them. Check all four pages signed out.
- [ ] **Lead** copies the multi-platform manifests for `:9`, `:9.14` and
  `:9.14.2` from `drumsergio/telegram-archive` to `drumsergio/archive-tg`
  and from `drumsergio/telegram-archive-viewer` to `drumsergio/archive-tg-viewer`.
  Compare the top-level Digest from `docker buildx imagetools inspect IMAGE:TAG`
  for all six pairs. Pull each new `:9` before changing any template.
- [ ] **Lead** merges docker-templates #32 to change the Unraid Repository from
  `drumsergio/telegram-archive:9` to `drumsergio/archive-tg:9` and the viewer
  equivalent only once the new `:9` images exist. Never rename template files.
  Existing installs follow their saved TemplateURL. Refresh an existing install
  and check the same TemplateURL, image and data mounts.
- [ ] **Lead** checks the release workflows and Docker Hub permissions for
  both sets of names. On the 10.0.0 release, compare each old and new digest
  for the version tag and each promoted tag (minor, major and latest). Run
  both command names with `--version` in the images.

## PyPI

- [ ] **Sergio** configures PyPI Trusted Publishing for both projects with
  `GeiserX/Archive-TG`, `release.yml` and environment `pypi`. Verify both
  publisher records before approving the stable v10.0.0 release.
- [ ] **Lead** publishes the native wheels for `archive-tg` first. Check the
  workflow's exact-version download from PyPI and the platform files on the
  10.0.0 release page. If the upload or visibility check fails, stop here.
- [ ] **Lead** publishes the final `telegram-archive` 10.0.0 shim. Check that
  its only requirement is `archive-tg>=10,<11`. Install the shim in an empty
  environment, run `pip check`, import `telegram_archive` and check that both
  `archive-tg --version` and `telegram-archive --version` print Archive-TG 10.0.0.

## MCP server (archive-tg-mcp)

- [ ] **Lead** verifies the MCP rename from `GeiserX/telegram-archive-mcp` to
  `GeiserX/archive-tg-mcp` above before merging #89.
  Check that the registry job stays closed when its opt-in variable is unset.
  Tag the release and verify that the release binaries and postinstall URLs
  resolve under `GeiserX/archive-tg-mcp`.
- [ ] **Sergio** checks out that tag in a clean tree, verifies the package
  name and version, logs in with a browser and OTP and runs
  `npm publish --access public` by hand. Check `npm view archive-tg-mcp version`.
  The package must exist before npm can bind a publisher.
  Now bind Trusted Publishing on npmjs.com to `GeiserX/archive-tg-mcp` and
  `release.yml`. Verify the saved publisher on the newly created package.
- [ ] **Sergio** publishes the final `telegram-archive-mcp` compatibility
  package with a deprecation message and an exact pin to the published version.
  Publish manually if 2FA requires it. Check `npm view telegram-archive-mcp dependencies`
  and run the old command to verify the message.
- [ ] **Sergio** runs `npm deprecate telegram-archive-mcp "Renamed to archive-tg-mcp"`.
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
- [ ] **Sergio** updates App Store Connect in English and Spanish with the
  “Archive TG” name, description, support and privacy URLs. Preview both
  locales, test the URLs, submit and check the review status.
- [ ] **Lead** bumps Android versionCode and versionName, folds changelog.d
  into CHANGELOG and the fastlane changelogs, then tags the build. Check
  the signed AAB's version and unchanged application ID. Both apps retain
  `io.github.geiserx.tgarchive`.
- [ ] **Sergio** uploads the AAB and Play listing with title “Archive TG”
  and full description. Verify the release notes and listing preview, submit
  and check the review status in Play Console.
- [ ] **Lead** merges referrals #17 and updates the referrals hub and awesome lists. Follow links
  from those pages and the profile README to the project, sites and stores.
- [ ] **Lead** compares old and new Docker digests on every 10.x release.
  At v11 stop pushing both legacy image names and retire the old CLI alias.
  Check that the legacy tags still resolve to their final 10.x digests and
  that only the new repositories receive v11.
