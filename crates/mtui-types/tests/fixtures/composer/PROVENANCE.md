# Product-composer fixtures — provenance

**Real captures, reduced.** Captured 2026-12-19 with read-only `GET`s of the
Gitea raw-file endpoint (`/api/v1/repos/<repo>/raw/<path>?ref=<branch>`) on the
configured Gitea (`[gitea] url`). Each branch head was read before and after
the files and had not moved, so all files of a directory are from one commit.

| Directory | Repository | Branch |
| --- | --- | --- |
| `sles-16.0/` | `products/SLES` | `16.0` |
| `sl-micro-6.2/` | `products/SL-Micro` | `6.2` |

| File | Path in the repository |
| --- | --- |
| `groups.yml` | `000package-groups/groups.yml` |
| `default.productcompose` | `000productcompose/default.productcompose` |
| `unsorted.yml` | `000productcompose/unsorted.yml` |
| `PackageHub.productcompose` | `PackageHub/PackageHub.productcompose` (`sles-16.0/` only: `products/SL-Micro` 6.2 answers 404 for it) |

Kept verbatim, every other line dropped:

- the package lines (and, in `default.productcompose`, the commented `#-  <name>
  not found on …` lines) of `rsyslog-devel`, `tree-sitter-ruby`, `openssl-3`,
  `crmsh`, `SAPHanaSR-angi`, `python-falcon-doc` and `PackageHub-release`;
- in `groups.yml`, the header comment and each group key that lists one of
  them; `OUTPUT`, which is not a group and is not read, is kept as an empty
  list;
- in the `.productcompose` files, only what the evaluator reads: the top-level
  `name`, every flavor with its `architectures`, `name`,
  `product_directory_name` and `content`, and every packageset with its
  `name`, `flavors`, `architectures`, `add`, `sub` and `intersect`.

What the full files gave for those names, and the trimmed ones still give:

| Binary | `products/SLES` 16.0 | `products/SL-Micro` 6.2 |
| --- | --- | --- |
| `openssl-3` | `sles_common`; composed on SLE-BCI-16.0, SLES-16.0, SLES-16.0-Full, SLES-SAP-16.0 | composed on SL-Micro-6.2, SL-Micro-Packages-6.2 |
| `crmsh` | `ha`; composed on SLES-16.0-Full, SLES-HA-16.0, SLES-SAP-16.0 | unsorted |
| `SAPHanaSR-angi` | `sap`; composed on SLES-16.0-Full, SLES-SAP-16.0 | unsorted |
| `rsyslog-devel` | `sles_common`; composed on SLE-BCI-16.0, SLES-16.0, SLES-16.0-Full, SLES-SAP-16.0 | absent |
| `python-falcon-doc` | `sles_common`; not composed (`#-  python-falcon-doc not found on …`) | absent |
| `tree-sitter-ruby` | unsorted | unsorted |
| `PackageHub-release` | unsorted; composed on PackageHub-16.0 by `PackageHub.productcompose` | absent |

`rsyslog-devel` was listed but not composed when the update
`SUSE:SLFO:1.2:6543` was looked at; at the captured commit both files carry it,
so `python-falcon-doc` stands in for the listed-but-not-composed case.
