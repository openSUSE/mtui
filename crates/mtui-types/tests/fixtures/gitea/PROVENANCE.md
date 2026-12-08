# Product and package pull request fixtures — provenance

**Real captures, reduced.** On 2026-12-06 read-only `GET`s of
`/api/v1/repos/<owner>/<repo>/pulls/<n>` and of `<html_url>.diff` were
captured from src.suse.de for two products/SLFO maintenance pull requests and
the package pull request each one bumps.

| File | Captured from | Kept | Changed |
| --- | --- | --- | --- |
| `product_pull_11108.json` | products/SLFO PR 11108 (open, base `slfo-1.1`) | `number`, `html_url`, `state`, `created_at`, `merged`, `title`, `body`, `head.sha`, `base.label`, `base.ref`, `merge_commit_sha`, values verbatim | every other key dropped |
| `product_pull_11108.diff` | its `.diff` | the `curl` submodule hunk verbatim; the `_patchinfo` file header | `_patchinfo` cut to 5 lines, hunk count set to match |
| `pool_curl_28.json` | pool/curl PR 28 (open, base `slfo-1.1`) | as `product_pull_11108.json`, and `merge_base` | `body` replaced by a placeholder |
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
- The `-Subproject commit` is the package pull request's `merge_base`, open
  (curl 28) and merged (389-ds 8, whose `base.sha` has by then moved to the
  merged head). The package pull request JSON fixtures keep `merge_base`
  verbatim for this.
- The `_patchinfo` comment `<!--generated with prepare-update from request
  pool/<pkg>#<n>-->` is in 7787's diff but not in 11108's, so mtui does not
  read it.
- A missing repository or pull request is an HTTP 404 with body
  `{"message":"not found","url":"https://src.suse.de/api/swagger"}`.
- Both captures with a `-Subproject commit` show `merge_base` equal to it,
  one open and one merged with a merge commit. A package pull request merged
  by squash or rebase may have another `merge_base`; none was captured, and
  its diff is then reported as not starting where the product diff moves
  from, so not reviewed.

The three `product_pull_*.json` reads are also what `review_state`'s
base-branch rule is tested on, which rests on these facts from captures of
the same day:

- An SLFO RRID `SUSE:SLFO:<cs>:<n>` names pull request `<n>`: `review_state`
  refuses a published document whose `update.origin.api` names another
  number, and `updates --live` pairs its rows with pull requests the same
  way. Both fixture documents in `crates/mtui-testreport/tests/fixtures/pairs/`
  name `products/SLFO`.
- 7787 is the pull request of RRID `SUSE:SLFO:1.2:7787` (codestream 1.2).
  7787 and 7810, the two pull requests tied to an RRID by those documents
  (both codestream 1.2), have base `slfo-1.2`.
- 11108 and 11120 are tied to their RRIDs by TeReGen, read-only on
  2026-12-07: the metadata of `SUSE:SLFO:1.1:11108` and of
  `SUSE:SLFO:1.3:11120` names `products/SLFO/pulls/11108` and `…/11120` as
  its pull request, and `SUSE:SLFO:1.2:11108` has no template. Their bases
  are `slfo-1.1` and `slfo-1.3`, with `base.ref` equal to `base.label`.
- A maintenance pull request is one whose base is not `slfo-main`. Every
  `slfo-main` pull request seen is titled `Forwarded PRs: <pkg>`; the others
  are titled `Pull request for <kind> update for <pkg>` (head
  `maintenance-update-<n>`) or are patchinfo or maintainer-list fixes. On the
  capture date, 2026-12-06, the 500 most recent `products/SLFO` pull requests
  had bases `slfo-1.0` (26), `slfo-1.1` (36), `slfo-1.2` (155), `slfo-1.3`
  (115) and `slfo-main` (168); that listing is not committed, and those
  counts say what was open or recent that day, nothing more.
