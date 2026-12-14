# TG Archive release checklist

The release owners run these steps together. Merge the rename into the v10 cut-over branch only. Keep that branch unmerged and untagged until the release owners approve the switch. Stop at the first failed check. Never reuse the former GitHub repository name, because existing clones depend on its redirect.

Use a clean checkout of the approved tree. Commands below use Bash, gh, curl, jq, Python and Docker Buildx. Keep the current repository ID for comparison.

```bash
set -euo pipefail
old=Telegram-Archive
new=TG-Archive
repo=GeiserX/$new
id=$(gh api "repos/GeiserX/$old" --jq .id)
work=$(mktemp -d)
site=https://geiserx.github.io
hub=https://hub.docker.com/v2/repositories/drumsergio
```

## Before the switch

- [ ] Confirm two consecutive full upgrade runs passed, the production rehearsal was approved and completed, and the 9.x migration preview shipped. Check the evidence linked from [the plan](PLAN.md). Verify the 9.x Unraid templates already use `:9`. Confirm the iOS 0.2.6 build containing `0892e19a` is available before enabling v10 anywhere.

```bash
for suffix in '' -viewer; do
  curl -fsSL "https://raw.githubusercontent.com/GeiserX/docker-templates/main/drumsergio/telegram-archive$suffix.xml" |
    grep -F "<Repository>drumsergio/telegram-archive$suffix:9</Repository>"
  docker buildx imagetools inspect "drumsergio/telegram-archive$suffix:9"
done
curl -fsSL "https://itunes.apple.com/lookup?id=${IOS_APP_ID:?set the public App Store ID}" |
  jq -e '.results[0].version | split(".") | map(tonumber) | . >= [0,2,6]'
```

- [ ] Confirm the cut-over branch carries the parts of the rename that need the release switch. The root `pyproject.toml` and `uv.lock` name the project `tg-archive`. `release.yml` publishes `tg-archive` and runs the one-time `telegram-archive` bridge job after the `wheels` job. The root `Dockerfile`, `README.md`, `docker-compose.yml`, `CLAUDE.md` and the user docs use the new names with `10.x` pins. The 9.x package smoke runs the `tg-archive` command. Before the switch these stay on the 9.x names, and `wheel.py` accepts the old root name only below 10.0.0.

```bash
grep -Fx 'name = "tg-archive"' pyproject.toml
grep -F 'pypi-bridge:' .github/workflows/release.yml
grep -F 'drumsergio/tg-archive:10.' docker-compose.yml
```

- [ ] Confirm ownership or availability of both new Docker Hub names and the new PyPI project before the GitHub move. A 404 alone does not establish availability. Confirm the names in each publisher dashboard. Save the current Pages root and 404 page for rollback.

```bash
for url in "$hub/tg-archive/" "$hub/tg-archive-viewer/" https://pypi.org/pypi/tg-archive/json; do
  curl -sSL -o /dev/null -w '%{http_code} %{url_effective}\n' "$url"
done
gh api repos/GeiserX/geiserx.github.io/contents/404.html --jq .sha
```

## Release day

1. **GitHub.** In repository settings rename the project to `TG-Archive`, keep the original repository ID and update the homepage to the new Pages URL. Update remotes, rulesets, required checks, webhooks, the Codecov and CodeRabbit installations and any external Actions allowlists. Funding uses account names and stays unchanged. Check the redirect and the new origin before proceeding.

    ```bash
    test "$(gh api "repos/$repo" --jq .id)" = "$id"
    git remote set-url origin "https://github.com/$repo.git"
    git ls-remote --exit-code origin refs/heads/main
    test "$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/GeiserX/$old")" = "https://github.com/$repo"
    gh api "repos/$repo" --jq .homepage | grep -Fx "$site/$new/"
    ```

2. **Docker Hub.** Create public repositories `drumsergio/tg-archive` and `drumsergio/tg-archive-viewer`. Keep both existing repositories. Grant the existing publisher and README sync access to all four. Verify access in Docker Hub and the public listings below. Leave 9.x pins unchanged.

    ```bash
    for name in tg-archive telegram-archive; do
      for suffix in '' -viewer; do
        curl -fsSL "$hub/$name$suffix/" | jq -e '.is_private == false'
      done
    done
    ```

3. **PyPI.** Configure the new project or a pending publisher for `tg-archive`. Update the trusted publisher for `telegram-archive` too. Both must point at `GeiserX/TG-Archive`, workflow `release.yml`, environment `pypi`. Verify the two entries in PyPI's publishing settings and the required GitHub reviewers. Keep the legacy project for the final 10.0.0 compatibility wheel.

    ```bash
    gh api "repos/$repo/environments/pypi" |
      jq -e 'any(.protection_rules[]; .type == "required_reviewers" and (.reviewers | length > 0))'
    ```

4. **Pages.** Enable Actions publishing for the renamed project. In the separate `GeiserX/geiserx.github.io` repository add a `Telegram-Archive/index.html` landing page with a visible link to the new site. Include this script there and in the existing root `404.html`. Preserve the OwnGenome rule. The landing page handles the root and the 404 handler covers old deep links. Deploy them with the new site. Do not create another project at the old repository name.

    ```html
    <script>
    const oldDocs = "/Telegram-Archive";
    const path = location.pathname;
    if (path === oldDocs || path.startsWith(oldDocs + "/")) {
      location.replace("https://geiserx.github.io/TG-Archive" +
        (path.slice(oldDocs.length) || "/") + location.search + location.hash);
    }
    </script>
    ```

    ```bash
    gh api "repos/$repo/pages" --jq .html_url | grep -Fx "$site/$new/"
    curl -fsSL "$site/$old/" | grep -F "$site/$new"
    curl -sSL "$site/$old/viewer/access/" | grep -F "$site/$new"
    printf '%s\n' "$site/$old/viewer/access/?from=upgrade#access"
    ```

    Open the printed address in a browser. Confirm the new URL retains the entire suffix, query and fragment. Verify the root, an unrelated missing page and the existing OwnGenome redirect too.

5. **Umami.** Rename the existing website entry to TG Archive. Keep its website ID and domain `geiserx.github.io` so historical counts stay together. Update saved path filters and shared dashboards to include both project paths. Open the new site once and verify a page view under `/TG-Archive/` in Realtime. Check the built page uses the existing ID and still excludes queries and hashes.

    ```bash
    curl -fsSL "$site/$new/" | grep -F 'a8721a86-d29b-42ca-b38e-fb0d7c158dc6' |
      grep -F 'data-exclude-search' | grep -F 'data-exclude-hash'
    ```

6. **Release and image promotion.** After approval, publish the numbered `v10.0.0-rc.N` candidates and verify them before the stable release. Keep `latest` on stable. Only the release owners approve the cut-over merge, `v10.0.0` tag and PyPI publishing job. Check the release notes start with the upgrade link, the README badges work, both architectures are present and every Docker alias below has the same index digest across names. Repeat for every 10.x release. Run the Docker Hub description workflow and verify all four pages.

    ```bash
    gh release view v10.0.0 -R "$repo" --json body --jq .body | head -1 | grep -F '#upgrading-to-100'
    gh run list -R "$repo" --workflow dockerhub-description.yml --limit 1 --json conclusion --jq '.[0].conclusion' | grep -Fx success
    digest() { docker buildx imagetools inspect "$1" --format '{{json .Manifest}}' | jq -er .digest; }
    for suffix in '' -viewer; do
      for name in tg-archive telegram-archive; do
        curl -fsSL "$hub/$name$suffix/" | jq -e '.full_description | contains("TG Archive")'
      done
      for tag in 10.0.0 10.0 10 latest; do
        d=$(digest "drumsergio/tg-archive$suffix:$tag")
        [[ $d =~ ^sha256:[0-9a-f]{64}$ ]]
        test "$d" = "$(digest "drumsergio/telegram-archive$suffix:$tag")"
        docker buildx imagetools inspect "drumsergio/tg-archive$suffix:$tag" --raw |
          jq -e '[.manifests[].platform | select(.os=="linux") | .architecture] | contains(["arm64","amd64"])'
      done
    done
    ```

    Check both pip names from outside the repository on a supported platform. The old project owns only the old command and import namespace. It must depend on the new project. Future releases publish only `tg-archive`.

    ```bash
    python3 -m venv "$work/venv"
    (cd "$work" && . venv/bin/activate &&
      python -m pip install telegram-archive==10.0.0 tg-archive==10.0.0 &&
      python -m pip check && tg-archive --version && telegram-archive --version &&
      python -c 'from importlib.metadata import distribution as d; p=d("telegram-archive"); n=d("tg-archive"); assert {e.name for e in p.entry_points}=={"telegram-archive"} and {e.name for e in n.entry_points}=={"tg-archive"} and not set(p.files).intersection(n.files) and any(r.startswith("tg-archive") for r in p.requires)')
    ```

7. **Unraid Community Applications.** Publish the two new templates in `GeiserX/docker-templates` under `drumsergio/`. Use `TG Archive` and `TG Archive Viewer` in descriptions, `tg-archive` and `tg-archive-viewer` as Docker names, the new project and support URLs and the `:10` tags. Leave existing appdata paths and legacy `:9` templates intact. Refresh CA and confirm both listings show the right images.

    ```bash
    for suffix in '' -viewer; do
      curl -fsSL "https://raw.githubusercontent.com/GeiserX/docker-templates/main/drumsergio/tg-archive$suffix.xml" > "$work/template.xml"
      grep -F "<Repository>drumsergio/tg-archive$suffix:10</Repository>" "$work/template.xml"
      grep -F "<Project>https://github.com/$repo</Project>" "$work/template.xml"
      grep -F '/mnt/user/appdata/telegram-archive/backups' "$work/template.xml"
    done
    ```

8. **Listings and mobile apps.** Update Glama, OwnData and any awesome-list entries. Get each published listing URL from its maintainer, then check the destination. Have both mobile maintainers update the files below, verify links in the installed builds and update localized product descriptions, support, privacy and marketing URLs, screenshots and review notes in App Store Connect and Play Console.

    ```bash
    for listing in "${GLAMA_URL:?}" "${OWNDATA_URL:?}" "${AWESOME_RAW_URL:?}"; do
      curl -fsSL "$listing" | grep -Fi "$repo"
    done
    for app in TG-Archive-iOS TG-Archive-Android; do
      gh repo clone "GeiserX/$app" "$work/$app" -- --depth=1
      if git -C "$work/$app" grep -iE "(GeiserX/|geiserx.github.io/)$old" -- .; then exit 1; else test "$?" = 1; fi
    done
    curl -fsSL "https://itunes.apple.com/lookup?id=$IOS_APP_ID" | jq -e '.results[0].trackName | contains("TG Archive")'
    curl -fsSL "https://play.google.com/store/apps/details?id=${ANDROID_APP_ID:?}&hl=en" | grep -F 'TG Archive'
    ```

    - iOS at `0892e19a` has two runtime links in `TGArchive/Features/Connect/ConnectView.swift:14–15`, to the project root and `blob/main/docs/viewer/access.md`. Change the demo clone URL in `scripts/demo-server.sh:25`. Review `AGENTS.md:4`, `README.md:5,13,24,58`, `docs/DESIGN.md:7,11,213,215`, both `docs/app-store/description.{en,es}.md:39` files and `docs/app-store/review-notes-template.md:11`.
    - Android at `94c6aac` has the same two runtime links in `feature/connect/ConnectScreen.kt:93,110`. Review `AGENTS.md`, `README.md`, `docs/API.md`, `docs/DESIGN.md`, the English and Spanish string resources and both launcher XML files.

## Through 10.x

Keep pushing identical digests to both image names. Keep the old Pages redirects and the final PyPI compatibility package available. Before v11 warn operators that the old Docker names stop receiving updates and the 9.x command and setting aliases retire. Never remove old tags needed for rollback.
