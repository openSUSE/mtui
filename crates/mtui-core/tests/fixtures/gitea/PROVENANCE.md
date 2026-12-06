# Gitea pull request fixtures — provenance

| file | source | trimmed |
|---|---|---|
| `slfo_pull_7787.json` | Real capture, 2026-12-06: read-only `GET /api/v1/repos/products/SLFO/pulls/7787` on `src.suse.de` (Gitea API v1), the pull request of RRID `SUSE:SLFO:1.2:7787` (codestream 1.2), HTTP 200. | Only the keys mtui reads (`state`, `created_at`, `base.ref`, `head.sha`) and two that identify the read (`number`, `base.label`) are kept, with their values unchanged. Title, body, users, labels, repository objects and every other key are dropped. |

What the base-branch rule rests on, from captures of the same day:

- The two pull requests tied to an RRID through the repository's fixture
  documents (`crates/mtui-testreport/tests/fixtures/pairs/`), 7787 and 7810,
  both codestream 1.2, have base `slfo-1.2`.
- Over the 500 most recent `products/SLFO` pull requests, the maintenance
  pull requests' bases follow `slfo-<cs>` for codestreams 1.0 to 1.3
  (`base.ref` equal to `base.label`). Those are branch names seen on pull
  requests, not tied to RRIDs.
- `slfo-main` holds only `Forwarded PRs: <pkg>` pull requests, which are not
  maintenance updates.
