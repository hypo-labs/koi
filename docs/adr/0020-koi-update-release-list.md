# `koi update` reads the release list from the koi site, not from GitHub's API

Status: accepted. Changes how [ADR-0015](0015-koi-cli.md) decision 5 finds and installs a release.

## Context

`koi update` used axoupdater, which finds a release through `api.github.com`. Without a token GitHub
allows 60 requests an hour per IP address. One update costs two requests, but an address is often
shared (an office, a VPN, a carrier NAT), so users were refused through no use of their own. The
daily release notice read the same API. axoupdater cannot look a release up anywhere else: its only
other backend, axo Releases, no longer exists.

Only the lookup is limited. Release assets (`github.com/getkoi/koi/releases/download/…`) are served
without the API.

## Decision

1. **The site serves the release list.** `https://koi.hypolabs.co/releases.json` answers with GitHub's
   release list for getkoi/koi, cut down to `tag_name`, `draft`, `prerelease` and each asset's
   `name`. The route asks GitHub with the site's own `GITHUB_TOKEN`, and the CDN keeps the answer
   for five minutes, then serves the old one while it fetches a new one. A failed lookup is a 502
   that is never cached. A new release shows up when the cache expires; the release workflow has
   no step for it.
2. **`koi update` picks the version itself.** It reads that list and takes the newest installable
   release above the running koi (prereleases while koi is one, or with `--prerelease`).
3. **`koi update` runs the release installer.** It downloads `koi-installer.sh` for that version
   from the release and runs it over the folder the install receipt names
   (`CARGO_DIST_FORCE_INSTALL_DIR`, `KOI_INSTALL_DIR`), with `KOI_NO_MODIFY_PATH=1`. This is what
   axoupdater does after its lookup, and what `koi setup` already does for yokai. yokai's version
   is koi's, so its installer is fetched with no lookup at all.
4. **GitHub's API is the fallback.** When the list or an installer cannot be fetched, axoupdater
   runs as before, with `GITHUB_TOKEN`, `GH_TOKEN` or the `gh` login when there is one. A token is
   read only then. A failed installer is an error, not a reason to fall back.
5. **The daily notice reads the same list**, trying GitHub's API second.
6. **`KOI_RELEASES_URL` names another list** for both, in place of the site and the API.

## Consequences

- An update depends on koi.hypolabs.co being up; when it is not, the update behaves as it did before
  this decision.
- The site needs a `GITHUB_TOKEN` in its hosting environment. Without one the route still works,
  from the host's shared addresses, and can be refused.
- The receipt is still read with axoupdater, and a koi that is not the receipt's install is still
  left alone.
- After an update the receipt records `modify_path: false`. Later updates never touched shell
  profiles in practice, since the first install had already added the folder to `PATH`.
- The list holds the 20 newest releases; an install more than 20 releases behind still finds the
  newest one, which is all it needs.
- `koi agents install` still reads GitHub's API for other repositories' checksums.
