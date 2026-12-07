# Gitea pull request fixtures — provenance

| file | source | trimmed |
|---|---|---|
| `slfo_pull_7787.json` | Real capture, 2026-12-06: read-only `GET /api/v1/repos/products/SLFO/pulls/7787` on `src.suse.de` (Gitea API v1), the pull request of RRID `SUSE:SLFO:1.2:7787` (codestream 1.2), HTTP 200. | Only the keys mtui reads (`state`, `created_at`, `base.ref`, `head.sha`) and two that identify the read (`number`, `base.label`) are kept, with their values unchanged. Title, body, users, labels, repository objects and every other key are dropped. |
| `slfo_pull_11108.json` | Real capture, 2026-12-06: read-only `GET /api/v1/repos/products/SLFO/pulls/11108` on `src.suse.de` (Gitea API v1), HTTP 200; an open maintenance pull request (`Pull request for security update for curl`), base `slfo-1.1`. | As `slfo_pull_7787.json`. |
| `slfo_pull_11120.json` | Real capture, 2026-12-06: read-only `GET /api/v1/repos/products/SLFO/pulls/11120` on `src.suse.de` (Gitea API v1), HTTP 200; an open maintenance pull request (`Pull request for security update for nvidia-open-driver-g06-signed`), base `slfo-1.3`. | As `slfo_pull_7787.json`. |

What the base-branch rule rests on, from captures of the same day:

- An SLFO RRID `SUSE:SLFO:<cs>:<n>` names pull request `<n>`: `review_state`
  refuses a published document whose `update.origin.api` names another
  number, and `updates --live` pairs its rows with pull requests the same
  way. Both fixture documents in `crates/mtui-testreport/tests/fixtures/pairs/`
  name `products/SLFO`.
- 7787 and 7810, the two pull requests tied to an RRID by those documents
  (both codestream 1.2), have base `slfo-1.2`.
- 11108 and 11120 are tied to their RRIDs by TeReGen, read-only on
  2026-12-07: the metadata of `SUSE:SLFO:1.1:11108` and of
  `SUSE:SLFO:1.3:11120` names `products/SLFO/pulls/11108` and `…/11120` as
  its pull request, and `SUSE:SLFO:1.2:11108` has no template. Their bases
  are `slfo-1.1` and `slfo-1.3`, with `base.ref` equal to `base.label`.
- A maintenance pull request is one whose base is not `slfo-main`. Every
  `slfo-main` pull request seen is titled `Forwarded PRs: <pkg>`; the others
  are titled `Pull request for <kind> update for <pkg>` (head
  `maintenance-update-<n>`) or are patchinfo or maintainer-list fixes. On the capture
  date, 2026-12-06, the 500 most recent `products/SLFO` pull requests had
  bases `slfo-1.0` (26), `slfo-1.1` (36), `slfo-1.2` (155), `slfo-1.3`
  (115) and `slfo-main` (168); that listing is not committed, and those
  counts say what was open or recent that day, nothing more.
