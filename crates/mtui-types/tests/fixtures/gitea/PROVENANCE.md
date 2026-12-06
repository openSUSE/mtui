# Product and package pull request fixtures — provenance

**Real captures, reduced.** On 2026-12-06 read-only `GET`s of
`/api/v1/repos/<owner>/<repo>/pulls/<n>` and of `<html_url>.diff` were
captured from src.suse.de for two products/SLFO maintenance pull requests and
the package pull request each one bumps.

| File | Captured from | Kept | Changed |
| --- | --- | --- | --- |
| `product_pull_11108.json` | products/SLFO PR 11108 (open, base `slfo-1.1`) | `number`, `html_url`, `state`, `merged`, `title`, `body`, `head.sha`, `base.ref`, `merge_commit_sha`, values verbatim | every other key dropped |
| `product_pull_11108.diff` | its `.diff` | the `curl` submodule hunk verbatim; the `_patchinfo` file header | `_patchinfo` cut to 5 lines, hunk count set to match |
| `pool_curl_28.json` | pool/curl PR 28 (open, base `slfo-1.1`) | as `product_pull_11108.json` | `body` replaced by a placeholder |
| `pool_curl_28.diff` | its `.diff` (7345 lines) | a few lines each of `curl.changes`, `curl.spec`, a deleted and an added tarball (LFS pointers), a deleted and an added patch, verbatim | packager and patch author names and e-mails replaced (`example.com`); other hunk ranges kept from the capture and not recomputed for the cut bodies, which mtui does not read |
| `product_pull_7787.json` | products/SLFO PR 7787 (merged, base `slfo-1.2`) | as `product_pull_11108.json` | every other key dropped |
| `product_pull_7787.diff` | its `.diff` | the `389-ds` submodule hunk verbatim; the `_patchinfo` header with its `prepare-update` comment | `_patchinfo` cut to 5 lines, hunk count set to match |
| `pool_389-ds_8.json` | pool/389-ds PR 8 (merged) | as `pool_curl_28.json` | `body` replaced by a placeholder |
| `product_pull_11120.json` | products/SLFO PR 11120 (open, base `slfo-1.3`), which adds a package | as `product_pull_11108.json` | every other key dropped |
| `product_pull_11120.diff` | its `.diff` | the `.gitmodules` hunk and the new submodule verbatim; the `_patchinfo` file header | `_patchinfo` cut to 5 lines (the packager's login dropped), hunk count set to match |
| `pool_nvidia-open-driver-G06-signed_15.json` | pool/nvidia-open-driver-G06-signed PR 15 (open, base `slfo-1.3`) | as `pool_curl_28.json` | `body` replaced by a placeholder |

What the captures show, and mtui relies on:

- A product pull request's diff moves one submodule per package, a
  `diff --git a/<pkg> b/<pkg>` hunk of `-Subproject commit <old>` /
  `+Subproject commit <new>`, and adds a `patchinfo.<stamp>/_patchinfo`.
- Its `body` names the package pull requests, one `PR: pool/<pkg>!<n>` line
  each. In a live read of the 150 most recent products/SLFO pull requests on
  2026-12-06, 88 were not on `slfo-main`; 84 of those carried `PR:` lines, and
  the other four were titled as patchinfo or maintainer-list fixes (their
  diffs were not read). The name after `pool/` is the submodule path exactly,
  mixed case included (`ClusterTools2`, `nvidia-open-driver-G06-signed`).
- A pull request that adds a package adds a `.gitmodules` entry (`url =
  ../../pool/<pkg>`) and the submodule as `new file mode 160000` with only a
  `+Subproject commit` (11120); the package pull request's head is that commit.
- The `+Subproject commit` is the package pull request's `head.sha` while it
  is open (curl 28) and its `merge_commit_sha` once merged (389-ds 8, where
  the two are equal).
- The `_patchinfo` comment `<!--generated with prepare-update from request
  pool/<pkg>#<n>-->` is in 7787's diff but not in 11108's, so mtui does not
  read it.
- A missing repository or pull request is an HTTP 404 with body
  `{"message":"not found","url":"https://src.suse.de/api/swagger"}`.
