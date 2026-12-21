// The release list behind /releases.json: what `koi update` and the daily
// release notice read to learn which version is the newest.
//
// GitHub's API allows 60 requests an hour per IP address without a token, so
// koi asks this site instead. The site asks GitHub with its own token and the
// CDN keeps the answer for a few minutes, so users never reach the API.
// The answer keeps the shape of GitHub's release list, cut down to the
// fields koi reads (crates/koi-shared/src/notify.rs).

export const releasesApi =
  "https://api.github.com/repos/getkoi/koi/releases?per_page=20";

// Fresh for five minutes at the CDN; after that the CDN answers with the old
// list while it fetches a new one, for up to a day. Nothing is kept by
// browsers or by koi's curl.
export const releasesCache =
  "public, max-age=0, s-maxage=300, stale-while-revalidate=86400";

export type Release = {
  tag_name: string;
  draft: boolean;
  prerelease: boolean;
  assets: { name: string }[];
};

const text = (value: unknown) => (typeof value === "string" ? value : "");

// GitHub's release list → the fields koi reads. Throws when the document is
// not a list, so a bad answer is never cached as an empty one.
export function slim(list: unknown): Release[] {
  if (!Array.isArray(list)) throw new Error("the release list is not a list");
  return list
    .filter((r) => r && typeof r === "object" && text(r.tag_name))
    .map((r) => ({
      tag_name: text(r.tag_name),
      draft: r.draft === true,
      prerelease: r.prerelease === true,
      assets: (Array.isArray(r.assets) ? r.assets : [])
        .map((a: { name?: unknown }) => ({ name: text(a?.name) }))
        .filter((a: { name: string }) => a.name),
    }));
}

// Answers GET /releases.json. `token` is the site's GITHUB_TOKEN; without it
// the request counts against the hosting provider's shared addresses.
export async function releasesResponse(
  token: string | undefined,
  get: typeof fetch = fetch,
): Promise<Response> {
  try {
    const upstream = await get(releasesApi, {
      headers: {
        accept: "application/vnd.github+json",
        "user-agent": "koi.hypolabs.co",
        "x-github-api-version": "2022-11-28",
        ...(token ? { authorization: `Bearer ${token}` } : {}),
      },
      signal: AbortSignal.timeout(8000),
    });
    if (!upstream.ok) throw new Error(`GitHub answered ${upstream.status}`);
    return Response.json(slim(await upstream.json()), {
      headers: { "cache-control": releasesCache },
    });
  } catch (error) {
    // Not cached: the CDN keeps serving the last good list, and koi falls
    // back to GitHub's API when it gets this.
    return Response.json(
      { error: error instanceof Error ? error.message : "lookup failed" },
      { status: 502, headers: { "cache-control": "no-store" } },
    );
  }
}
