# Changelog

All notable user-visible changes to MTUI are documented in this file.

The format is based on [Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]

### Added

- `[obs] user` and `[obs] sshkey` name the OBS login and its SSH key in mtui's
  own config, so mtui no longer needs an `oscrc`. `sshkey` takes the same values
  as there: a file name under `~/.ssh`, a path, or the `SHA256:…` fingerprint of
  a key in the ssh-agent. With both set the oscrc is not read; one that is unset
  or blank is still read from it. An error about a missing login names the key
  to set. `config show` lists them as `obs_user` and `obs_sshkey`, and `whoami`
  at the REPL says where the login came from. When the login cannot be read,
  `whoami` now says `OBS login: unreadable` instead of `oscrc: unreadable`,
  and a TeReGen write `could not read the OBS credentials` instead of
  `could not read oscrc credentials`.
  Errors about a protected or unusable SSH key no longer print its path.
  **MCP note:** `config_show` refuses both attributes, as it does other
  operator-local values (#1350).
- `review_state`, `updates --live` and `list_metadata` name the built
  binaries no product composes when the report document lists them in
  `install.not_composed`: `review_state` adds a `not composed: <update>:
  <binaries>` line under the row's `composed:` line (`none` when the list
  is empty; ten names, then `, and <n> more`), a minimal report's included,
  `updates --live` ends the `composed` cell `(<n> built binaries not
  composed)` (`(1 built binary not composed)`, or `(every built binary
  composed)` when the list is empty), a minimal report's included, and
  `list_metadata` ends the `Composed` row `(not composed: <binaries>)` or
  `(every built binary is composed)`, a minimal report's included. A report
  without the key keeps the `(built set unknown: …)` suffix and the `note:`
  line, which now says that such a report does not tell which those are. **MCP note:**
  `review_state --json` gives `composition.not_composed` as `{"status":
  "known", "value": [<binary>…]}` for a report that lists them, every name
  included;
  `updates --live --json` gives it a `count` instead of the names (#958).
- `review_state --route` routes the built binaries the report document
  lists in `install.not_composed` beside its install targets', so a binary
  no product composes is shown with where the composer files put it, and
  a minimal report that lists any reads the composer files for them instead
  of printing `none` (#958).
- `review_state` and `updates --live` show TeReGen's code for the failed
  generation job of a missing template: the template cell reads `missing
  (<code>): <error>`, and `--json` gives the `template` object a `code`
  (in `updates --live` under the row's `live.review`). A code mtui does not
  know is passed on, and none is derived from the error text. For
  `no_qa_rpms`, none of the update's RPMs being in its QA repositories,
  `review_state` also names the repositories TeReGen searched, in a
  `no_qa_rpms: <update>: TeReGen searched <repositories>` line (at most ten,
  then the count of the rest; no line when TeReGen names no repository and
  sent no list of packages) and, with `--json`, as `searched` beside the
  `code`, with the count of the rest as `searched_omitted`; when TeReGen
  names the binaries and source packages built, they follow in the line and
  as `binaries` and `src_rpms`. A list TeReGen did not send is left out,
  which is not an empty one. Without a code from TeReGen the output is unchanged. **MCP
  note:** the `review_state` tool's `json` description and the `updates`
  tool's `live` description name the keys; no parameter changes (#957).
- `approve` and `reject` record when the decision was made, as
  `statistics.time.timeline.decided_at` of the report (UTC, to the second),
  once OBS or Gitea has accepted it and while TeReGen serves the section.
  The latest accepted decision wins: a `decided_at` TeReGen's copy holds is
  replaced. Only a `decided_at` the client wrote with
  `report_statistics_write` in this session is kept, sent or not, until the
  template is reloaded, and nothing is stamped then. The stamp is one more
  upload, of TeReGen's current copy with only that value set, and never
  fails the decision: stored, it prints nothing; not stored (schema drift, a
  refused upload) it prints `note: decided_at <time> was not recorded in the
  report's statistics: <cause>` after the usual lines. Given up after 15
  seconds without an answer or on a cancel during it, or failed in a way
  that does not show the upload was refused (an unexpected status, an answer
  that cannot be read, a connection error), the line reads `may not have
  been recorded` and ends `; if the next commit of this template is refused
  as changed, reload it`, as an upload already sent is not recalled. The 15
  seconds are per template under `--all-templates`; the save to disk of
  uncommitted edits after a stored stamp is outside them and does not watch a
  cancel. Nothing is stamped or
  printed when no report document is loaded. The document's `revision` is
  unchanged by it. Uncommitted edits saved to disk move to the stored
  copy's `ETag` once the stamp, or `report_statistics_sync`, was stored and
  answered on the copy the session holds and the saved edits were made on,
  so they still restore after a restart; after another client's change they
  stay, and the conflict is still reported. After an upload whose answer
  was lost they stay on the older `ETag` as well, so if it was stored they
  do not restore after a restart. **MCP schema note:** no parameter changes; the `approve` and
  `reject` tool descriptions name the upload, when nothing is stored and
  the `note:` line.
- MCP: `report_statistics_read` returns the parts mtui reads of the report's
  `statistics` section as `commit` would send it now:
  `report_statistics_write`'s parts laid over what mtui measured, laid over
  TeReGen's copy, or null when mtui has nothing to add and read nothing.
  A `harness`, a `model` name or a `by_tool` item (its counts too) of
  TeReGen's holding a character `report_statistics_write` drops a text for
  is not shown.
  `served` is whether TeReGen's schema was confirmed to serve the section;
  when it was not, `statistics` is what mtui read of TeReGen's copy alone
  and `not_served` says so. **MCP schema note:** a new read-only tool, in
  the `core` profile.
- `review_state`, `updates --live` and `list_metadata` show which products
  compose an SLFO update's binaries, read from the report document's
  `install.targets`: `review_state --json` adds each row's `composition`
  (`groups` of binaries by the products, versions and architectures
  composing them) and the text a `composed: <update>: SLES-SAP 16.0 only`
  line per SLFO row,
  `updates --live` a `composed` cell after `template`, and `list_metadata` a
  `Composed` row, which `list_metadata --json` lists as the first `metadata`
  row, ahead of the existing ones. In `updates --live --json` the row's
  `live.review.composition` carries the status without the groups.
  Without a document, or with one not at the pull request head, it is
  unknown with the reason, as it is for a pull request URL, which prints
  `composed: <url>: unknown: ...`; maintenance and PI updates are `n/a` and
  print no `composed:` line. The binaries no product composes are not read
  unless the document lists them in `install.not_composed` (see above); where
  a composition is known and that key is absent, the text says that only the
  binaries some product composes are named: a `note:` line in `review_state`
  and `updates --live` (for `updates --live` also in `notes` with `--json`),
  a suffix on the `Composed` row. The text summary ignores architectures.
- `approve`, `reject`, `request_review` and `export` take `--if-revision
  REVISION`, as `commit` does: when the loaded document is no longer the one
  that revision names (`…; nothing was uploaded or posted`, `…; nothing was
  posted to Slack or uploaded`, `…; nothing was written`), or no document is
  loaded, the command is refused before anything is uploaded, posted or
  written. A revision names one template's document, so `--if-revision`
  with `--all-templates` is refused, by `commit` too, and `export
  --if-revision` never fans out: in the REPL it writes the active template
  unless `-T` names another, and over MCP with several templates loaded it
  needs `template`. Given the flag, each of the four also prints the
  revision the document then has, as `document revision: <revision>`: `export` after it wrote or
  skipped, `request_review` after the marker is recorded or the warning
  that recording it failed, `approve` and `reject` after their records and
  before the backend post, and also when a record, a cancel or the post
  then fails, so a failed run still shows the
  revision a stored reviewer or override reason left. Output without the
  flag is unchanged. **MCP schema note:**
  `approve`, `reject`, `request_review` and `export` gain an optional
  `if_revision`.
- `review_state --route` (and `--binary NAME`, repeatable) says where each
  binary of an SLFO update ships, by the product-composer files of the
  products its codestream feeds: `composed` (with the media, such as
  `SLES-HA-16.0`), `listed, not composed`, `unsorted`, `PackageHub` or
  `not found`, which never means "not shipped". The names are the given ones,
  else the published document's while the template is current, so a pull
  request without a template is routed with `--binary`. The files are read
  through the Gitea client and kept for the session, so a later change to
  them is seen only by a new session; a failed read fails the call and is
  tried again by the next one. A route names the products it read and shows
  at most 20 binaries, those no composer file composes first, counting the
  rest by class; the routes of one call show at most 40 binaries between them, in the order the
  updates are named, and a note says when that cut one, so a large update
  is routed in a call of its own. An answer lists at most 10 groups and 10
  media. The number of updates in a call is not bounded, and these bounds do
  not cut a row's `composition`. The codestream-to-products table is the new `[composer] products` option.
  **MCP schema note:** `review_state` gains the `route` and `binary`
  properties.
- `review_state`, `updates --live` and `list_metadata` show that a report is
  a minimal one (`install.no_targets` and no install target): where they
  named the composing products they print `none (minimal report with nothing
  to install: no product composes this update)`, or `TeReGen gave the reason
  "<reason>"` for another reason, in place of `no install targets in the
  document`; `review_state` and `list_metadata` add `; TeReGen searched
  <repositories>` inside the brackets when any is named. `--json` gains the key
  `nothing_to_install: {"reason", "searched", "searched_omitted"?}` for such
  a report only (at most ten repositories, then the count of the rest): on
  the row in `review_state`, at the top level in `list_metadata`, and under
  the row's `live.review` in `updates --live`, there with `reason` alone; no
  `status` value changes. A reason or repository that holds an `@` shows only
  `***@` and what follows its last `@`, here and in the notes and errors of
  other commands, so no URL userinfo is shown there; a mail address, or an `@`
  in a URL's path, hides the text before it too. The `report_*` tools still
  return the document as it is. Rows of minimal reports alone get no `note:` about
  binaries no product composes. A document that is not at the pull request
  head, or a template loaded stale, stays `unknown` and gets no key. **MCP
  schema note:** the descriptions of `review_state`'s and `list_metadata`'s
  `json` and of `updates`' `live` name the key.
- `review_state --route` without `--binary` reads no composer file for a row
  with `nothing_to_install` and a `current` template, and its line is `route:
  <update>: none (minimal report with nothing to install: <reason>)`, with the
  row's reason. With `--json` the row's `route` keeps its keys, with
  `products_read` and `binaries` empty. The report document is no longer
  fetched a second time for such a row, and composer files that cannot be read
  no longer make the call fail for it. An SLFO_Kernel update, or a codestream
  without composer data, stays `n/a`.
- MCP: `report_statistics_write` merges a client's parts of the report's
  `statistics` section into this session's copy for a loaded template, part
  by part over TeReGen's, dropping and naming each part the schema refuses
  or mtui cannot read (a `null` included), each key mtui does not model,
  alone and at its own pointer, and each text holding a control character
  other than tab, newline and carriage return, an invisible format character
  (a bidi control or a zero-width character, say) or a line or paragraph
  separator (U+2028, U+2029; with a `by_tool` name goes its item).
  A `rounds` or `by_tool` list whose items were all dropped is not written,
  one sent empty is, and an object the schema accepts, outside a list,
  counts as nothing when it holds nothing. The call is refused when nothing
  fits and while TeReGen's schema is not confirmed to serve the section;
  mtui adds
  `waits.session_busy` and per-host `host_time` (prepare counted as install,
  downgrade as cleanup);
  `commit` and `report_statistics_sync` measure the waits again as they
  start.
  `report_statistics_sync` writes the statistics of every loaded template
  TeReGen serves the section for, decided ones included, onto TeReGen's
  current copy on each call, skipping a template whose copy already holds
  the section (`nothing to send`, its `ETag` unchanged) and refusing one
  whose section is not an object mtui can write into; it stops before the
  next template on a cancel, and is refused with no report loaded.
  **MCP schema note:** two new tools, both in the `core` profile.
- MCP: the report write tools (`report_section_write`,
  `report_section_clear`, `report_field_write`, `report_field_patch`,
  `report_issue_write`, `report_new_issue_write`, `report_new_issue_delete`)
  take an optional `writer` tag, so clients sharing a session can tell who
  is editing a template. The first tagged write holds the template: a write
  with another tag, or none, is then refused, naming the holder.
  `takeover="<holder>"` with `writer` replaces that holder and is refused
  when a third tag holds the template by then. A refused write never takes
  or moves the hold, which lasts until the loaded copy is unloaded or
  replaced by a reload (a `load_template` that only reactivates an unchanged
  template keeps it) and shows as `writer` in `session_info`'s `reports`
  rows. The tag is
  self-declared, not a security boundary, and nothing changes until a client
  sends one. No other tool takes the two: `report_statistics_write`,
  `report_statistics_sync`, `commit` and `export` among them refuse a
  `writer` as an unknown argument. **MCP schema note:** the seven tools gain
  the optional string properties `writer` and `takeover`, each with
  `minLength` 1, `maxLength` 64 and a `pattern` for the allowed characters,
  and the `session_info` description names the new row key.
- MCP: `session_info` adds `reports`, one row per loaded template with its
  `rrid`, its report document's current `revision` (`null` without a
  document), `dirty` and `busy`, so a client can see that its read is stale
  without reading the report. A template a running call holds is `busy` with
  `revision` and `dirty` `null`, and `reports` is `null` while an exclusive
  call holds the session; `session_info` still waits for neither. **MCP
  schema note:** the `session_info` description names the new key; no
  property changed.
- `commit` sends the report's `statistics` while TeReGen serves the section,
  writing mtui's parts into TeReGen's section and sending every other part of
  it back as it came, keys mtui does not model included. A section mtui
  cannot read goes back unchanged, without mtui's parts, and `commit` says
  so. A statistics part TeReGen refuses is not stored: the document is stored
  with TeReGen's own section and `commit` names the refused pointers. Without
  the section on the server, `commit` writes none of mtui's. A document that
  could not be read whole is no longer refused only because TeReGen serves
  the section.
- `report_check` warns `statistics-malformed` for each part of the report's
  `statistics` section mtui leaves out of what it reads, other than a key it
  does not model or an empty object the schema accepts, naming its pointer
  and the reason: a negative duration, say, or a round numbered 0. A part the
  report schema accepts can be among them: a list holding a count written
  as a float (`2.0`) or too large (`1e30`), or a `harness` holding a
  character `report_statistics_write` drops a text for. A section that is
  not JSON mtui can read is one warning. `commit` sends such a part back as
  it came, unless a part the client wrote or mtui measured replaces it. A
  key mtui does not model is not malformed: it gets no line at any depth,
  the values beside it are still read, and `commit` sends it back as it
  came, unless it is inside a list (`rounds`, `by_tool`) the client wrote
  differently from what mtui read of TeReGen's, which replaces that list.
  When mtui takes over a copy, each such part is a WARN line in the log and
  the keys mtui does not model share a DEBUG line; a section that is not
  JSON is a WARN line too, its parse error at DEBUG. On the
  `local` copy these are the parts of the section as TeReGen last sent it
  (at the load, a refresh, a `commit` or a `report_statistics_sync` that
  stored something); with `--source server`, those of the copy read. It is
  never an error, it is listed after the other warnings, and a report
  without the section, or with one read whole, gets no line. `commit` and
  `export` count it in their `report_check: <n> errors, <m> warnings` line;
  `commit`'s count is of the copy held before its upload.
- After each report-document upload, mtui reads TeReGen's SVN mirror state
  once and prints it in place of the fixed "SVN mirror pending — teregen
  commits it itself within ~10 min" line. Every command that uploads the
  document does so: `commit`, `approve --reviewer`, `reject --reviewer`,
  `approve --override` (recording its reason in the report comment) and
  `request_review` (recording the Slack review marker), over MCP too. The
  line is `SVN mirror: commit pending`, `published`, `disabled`, `state
  unknown` when TeReGen has no recent mirror commit recorded, or the state
  TeReGen sent when this mtui does not know it, a warning naming the job and
  its error when the mirror commit failed, and a warning when TeReGen's
  mirror queue is degraded.
  A TeReGen without the mirror endpoint gives `SVN mirror: mirror state
  unavailable (no mirror endpoint on this TeReGen)`, and a read that fails
  otherwise names why; the upload never fails on it.
  `commit --wait-published [--publish-timeout SECS]` (1 to 3600, default
  900) then polls every 10 s until the mirror has published this upload. It
  fails on a failed mirror commit, on a timeout, when TeReGen's document
  changed after the upload (another ETag), on a `404` from the mirror
  endpoint, and on the fourth failed read in a row (a `503` is retried
  without counting); a cancel stops the wait and says the upload is stored. The wait is
  REPL-only: the MCP `commit` tool does not offer `wait_published` or
  `publish_timeout`, since the call would hold the template's lock for the
  whole wait.
  **MCP schema note:** new read-only tool `published_status` (full profile,
  like the other `published_*` tools), whose `rrid` defaults to the active
  template's; poll it after `commit` to follow the mirror.
- `put` and the MCP `put` tool record each upload in the host's command
  log: an entry `put <path>` with the size and sha256 of the bytes sent,
  and the content when it is UTF-8 text of at most 256 KiB without
  credentials in a URL (files over 8 MiB are not recorded). A report
  comment's `{{file:<host>:<path>[:upload=<k>]}}` expands to that content
  with its sha256 in a sealed block (the last upload by default), and is
  refused, writing nothing, for a path not uploaded in the session, a path
  holding whitespace or braces, an upload whose content was not kept, or a
  bad `k`; `commit` and the `edit` editor refuse an unexpanded one as they
  do `{{log:`, naming which kind. `report_check` gains the
  **error** `file-mismatch` for a file block that was edited, carries no
  seal, does not have its stated hash or, on the `local` copy, differs from
  the recorded upload, and on the `local` copy warns `log-unverified` for a
  file block whose upload no log records; `unshown-script` accepts a file block of the script,
  or of a copy whose quoted `sha256sum` on the same host prints its hash.
  **MCP schema note:** no parameter changes; the report writer descriptions
  change.
- MCP: every `call_log` entry carries `queued_ms`, how long the call waited
  to hold the session's locks (`0` when it never waited, its wait until
  refusal when refused); a job's terminal entry carries its worker's wait,
  and the per-tool summary sums it for foreground calls and under `jobs`.
  A template's `queued_ms` plus `jobs.queued_ms` is the time its calls lost
  to a busy session; across templates only bounds exist, since a call over
  several templates is filed as `fanout` copies that each carry its whole
  wait: the sum over every template counts it per template, the sum over
  entries without `fanout` not at all.
  **MCP schema note:** output only; `call_log`'s description changes, its
  input schema does not.
- `package_diff [-t HOST]` lists the packages added, removed and changed
  (`old -> new`) on each host since mtui connected it, and writes the list
  to the host's log as a `mtui package_diff` entry that a report can quote
  with `{{log:HOST:N}}`. mtui reads each host's package set (`rpm -qa`,
  without `gpg-pubkey`) once at connect, a transactional host's from its
  btrfs default snapshot; a host whose listing failed or came back
  incomplete gets an exit-1 entry naming why, and the connect goes on.
  **MCP schema note:** new tool `package_diff`, in the `core` profile.
- `report_check` judges each `Not on host:` line's reason against the refhost
  inventory and the hosts' locks: `no host`, `busy: <host> (<holder>)`,
  `locked: <host>` and `down: <host>` (each optionally followed by `,
  <text>`), matching the line's product to a test platform's `base.class`
  and a host name to the inventory's ignoring case, a short name to its FQDN.
  `down` holds only while another probed host answers. A reason that no
  longer holds, or a slot with another free host, is a `not-on-host-reason`
  warning naming the host. A reason that cannot be checked (free text, an
  unreadable or empty inventory, a slot no or two test platforms declare, an
  unanswered host, a `down` host when no host answers) is listed on a
  `note:` line and in `--json`'s new `gap_reasons` object, never read as
  fine. Probing the named hosts can take up to `[connection] probe_timeout`.
- MCP: the `report_*` read and write tools return `revision`, a token of
  the loaded document's content (a `source: "uncommitted"` read, which
  returns the saved copy, carries none), and every `report_*` write accepts an
  optional `if_revision`: when the document is no longer the one that
  token names, the write is refused (`the report changed since you read
  it (revision r3f9c2a1b77d0, now r8d01e77ac2f4)`) and nothing is
  written, so two clients of one session no longer overwrite each other
  silently. A write's reply carries the new `revision` for the next
  write, and a read cut to `[mcp] max_output_bytes` keeps its `id` and
  `revision`; writes without `if_revision` behave as before. `commit` takes
  `--if-revision` the same way and uploads nothing on a mismatch.
  **MCP schema note:** `report_section_write`, `report_section_clear`,
  `report_field_write`, `report_issue_write`, `report_new_issue_write`,
  `report_new_issue_delete`, `report_field_patch` and `commit` gain
  `if_revision`.
- `updates --live` also lists the open pull requests of the new
  `[gitea] kernel_pulls_repo` (for example `products/SLFO_Kernel`) that
  request a judged group's review and are not in TeReGen's testing list
  under a `SUSE:SLFO_Kernel` RRID, as a second untracked list with its own
  summary line; `--json` carries it as `untracked_kernel`, shaped as
  `untracked`. Unset, the list is not
  read and the text listing does not mention it (#1085). **MCP schema
  note:** no property changes; the `live` description of `updates` names
  the new setting.
- `report_check` now judges `leftover-vacuous` and
  `leftover-mark-after-prepare` from the document alone where this
  session's protocol cannot: on `--source server` (a sealed block
  included), and on the local copy for a block whose host has no
  matching log here, as after a restart.
  The quoted `(log:<host>:<n>)` entry numbers decide. A `--leftover`
  block is vacuous when its own output holds the `leftover mark:` line
  of its file before `leftover since the mark`, or the block quoted as
  entry n-1 of that host does. Its mark is late when the quoted mark run
  of its file has a higher entry number than a quoted block of that host
  that patches, or installs a package of the update; such an install
  counts even from `prepare --installed`, which the protocol does not
  count, as its quote cannot be told from a plain prepare's. A mark run
  or install that is not quoted is not guessed at, and the `mark taken`
  time is not compared. A dry run (`--dry-run`, `-D`) and a block whose
  quoted exit code is a failure (other than zypper's `102` and `103`)
  are not a prepare. A block of a host this session's protocol compared
  is judged from the protocol, as before; one there whose seal broke is
  only its `log-mismatch`.
- RRIDs of the form `SUSE:SLFO_Kernel:<x.y>:<pr>` (short kind `K`, as in
  `S:K:1.0:420`) name a pull request of the `products/SLFO_Kernel` Gitea
  repository; `<x.y>` is its base branch `slfo-kernel-<x.y>`. They load,
  and assign/unassign/approve/reject/comment/show_diff/review_state and the
  openQA and QEM Dashboard lookups treat them as SLFO pull requests, on the
  pull request the report document names. review_state fails a row whose
  base branch is not slfo-kernel-<x.y>. checkers has no results for them.
  TeReGen has to serve the report document: until it does, load_template
  relays its refusal, and review_state takes the pull request URL (#1085).
  **MCP schema note:** no property changes; review_state's descriptions
  mention the new form.
- Command logs are kept per RRID in `command_logs/<RRID>.jsonl` under the
  data directory (mode 0600, appended after each command) and read back on
  load, so `show_log`, `{{log:}}` references and `report_check`'s block
  comparison still answer for a host after `unload`, a reload, `regenerate`
  or a restart. A host attached again starts a new log; its earlier ones
  stay comparable, and are quoted while it is not attached.
  `report_check --json` gains `log_blocks.from_kept`. Command output is
  kept on disk for 90 days after the file's last write, and only
  `scheme://user:pass@` URL userinfo is masked in it; any other secret a
  command prints is stored as printed. Set `[mtui] keep_command_logs =
  false` to keep the logs in memory only, as before.
  **MCP schema note:** the `report_check` `json` description names
  `from_kept`.
- `openqa_jobs --summary` prints, instead of the job rows, one line per
  result with its count and every job id, e.g. `failed (9): 101, 102, …`,
  and a `still pending` line, so a count and the ids it names come from one
  list. It honours `--failed`, `--all` and the setting filters, is never cut
  by the row budget, and refuses `--limit`, `--offset` and `--history`.
  `softfailed` is not a failure: read its line without `--failed`.
  **MCP schema note:** `openqa_jobs` gains the boolean `summary`.
- MCP: new `report_field_patch` changes part of one text field of the
  report document: `old_text`, which must occur exactly
  `expected_occurrences` times (default 1), or `old_block` (`<host>:<n>`,
  a quoted log block as stored), is replaced by `new_text`, in which
  `{{log:<host>:<n>}}` expands as in `report_field_write`. The rest of the
  field is never sent or rewritten; a text that does not match, or matches
  another number of times, refuses and changes nothing. The reply lists
  the quoted blocks removed and added. The `core` profile keeps it.
- MCP: `report_section_read` and `report_issue_read` take `source`: `local`
  (default, the loaded document) or `uncommitted`, the edits an earlier run
  saved in `document.uncommitted.json`, so they can be read before
  `load_template --discard-authored` deletes them. The reply adds `differs`
  against the loaded document, `saved_at`, and for a section `differing`
  and `restorable`. It reads the copy checked at load, takes no lock and
  changes nothing; no waiting copy, an unreadable one, or one another
  running mtui owns is refused. A restore refused over a changed server
  copy now says to read the saved values before the discard. **MCP schema
  note:** both tools gain the optional enum `source` (#1027).
- MCP: `report_field_read` takes the same `source`, so a saved field larger
  than `[mcp] max_output_bytes` pages whole instead of reading cut off. Its
  `uncommitted` reply adds `"source": "uncommitted"` and `differs`, and
  carries no `revision`. An over-budget `uncommitted` read of a section, an
  issue or a container field elides its largest text fields as a `local`
  one does, and each stub carries `"source": "uncommitted"` to pass back to
  `report_field_read`. A reply that cannot elide enough and is cut keeps
  `source` and `differs`, and its notice names `source: "uncommitted"`; a
  cut `published_report` or `published_files` reply keeps its `source`.
  **MCP schema note:** `report_field_read` gains the optional enum `source`
  (#1068).
- Host log entries record when each command started (UTC, RFC 3339 with
  milliseconds). `{{log:}}` blocks end `[exit code N, runtime S s, started
  <ts>]`, `show_log` prints `[runtime S s, started <ts>]` under each
  command, and `install_logs/<host>.log` headers read `# [<ts>] <command>`.
  Blocks quoted before keep passing `report_check`. `show_log --timing`
  prints one JSON document `{command, template, entries: [{host, n, cmd,
  started, runtime, exit, timed_out, truncated, detached}]}` for one
  template and refuses `--all-templates`; `timed_out` tells a timeout from
  a transport failure, both `exit: null`. Over MCP a reply that would pass
  `[mcp] max_output_bytes` keeps the entries that fit and adds `truncated:
  true` and `next: [{host, offset}]` instead of being cut mid-document.
  **MCP schema note:** `show_log` gains `timing`.
- `show_log --timing` names each entry's mtui command (`via`) and phase and
  sums each host's runtime per phase (`host_time`: install =
  prepare/install/set_repo, update, test = run, cleanup =
  downgrade/uninstall, reboot, other), over the whole log regardless of
  `--offset`/`--limit`, timed-out entries included since the host was held
  for the wait. `host_time` is kept in a reply cut at `[mcp]
  max_output_bytes`. A reboot logs one entry measured from dispatch to the
  confirmed reconnect, with a null exit when the reboot was not confirmed.
  The reboot phase counts only an explicit `reboot` command: a
  transactional reboot (every reboot on SLE Micro) and the rollback inside a
  failed `update` count with the command that ran them, so `reboot: 0` does
  not mean no reboot time.
  **MCP schema note:** `show_log`'s `timing` description changes.
- MCP: new read-only `call_log` lists, per template, the session's tool
  calls since it opened: tool, start (UTC), duration, result size, whether
  it was refused as `session busy`/`template busy`, outcome, and each
  background job's finish. Without `template` it sums them per tool. Kept
  in memory, the last 2048 per template. The `core` profile keeps it.
- MCP: new read-only `report_field_read` reads one field of the report
  document by its RFC 6901 `pointer`; `offset`/`limit` page a text field by
  line, and a reply that stops early carries `next_offset` (and `next_byte`,
  passed back as `byte`, when it stops inside a long line), so a field
  larger than `[mcp] max_output_bytes` is read whole in pages, byte for
  byte. The `core` profile keeps it.
- `assign --all-groups` takes, on an OBS request, every open qam group
  review of a group you belong to in one call and names what it took;
  run again it takes only what is still open, and a failure part-way
  names the groups already taken. `load_template` now prints
  `open QAM reviews: qam-sle (you), qam-teradata (unassigned)`, read from
  OBS while the template loads (at most 10 s; nothing without oscrc
  credentials), and `report_check` repeats it as a note with its age;
  `assign` and `unassign` refresh it. After `approve`, a group
  of yours still open reads `still open: review by group <group> (yours:
  assign -g <group>, then approve again)`, and the `approve -g` refusal
  names that route: one approval covers every group review assigned to
  you. The group in the suggested command, and the groups a partly failed
  `assign` says to run it again for, are named whole however long they are
  (#1229). Gitea is unchanged. **MCP schema note:** `assign` gains
  `all_groups`.

- `report_check` warns `leftover-mark-after-prepare` when a quoted
  `host_baseline_check.sh --leftover` block compares with a mark taken
  after the host's first `prepare` or `update`, which hides the packages
  they installed. mtui now records in each host's command log where and
  when the first of them that applied was dispatched. If the log holds
  the `--mark` run of the same file (`leftover mark: … lines in <file>`),
  the order of entries decides; otherwise the helper's
  `mark taken <UTC time>` line is compared with the end of that dispatch
  by this machine's clock, with 60 seconds of slack. Only the local copy
  and blocks that match the protocol are judged; `mark taken unknown` and
  a host with no `prepare` or `update` in this session are not.
  It also warns `leftover-vacuous` when the check runs in the entry right
  after the `--mark` run of its file, or in the same command: nothing ran
  in between, so it shows nothing.

- Uncommitted report-document edits now survive the end of the process:
  every write (the `report_*` tools, the REPL `edit`, `export`,
  `openqa_overview`) saves the whole document, the ETag it was based on, the
  time and the writing process to
  `<template_dir>/<RRID>/document.uncommitted.json` (atomic, mode 0600). A
  write that cannot be saved says so (`unsaved` in the MCP reply, a
  `warning:` line in the REPL): the directory is another user's, or another
  running mtui owns the copy, which an advisory lock beside it decides
  (`regenerate --discard-authored` leaves such a copy too). mtui clears
  group and other write bits on a report directory it owns, so umask 002
  still saves; a copy that is not the user's own and private is not read
  back. `commit`, and `checkout`/`unload`/`regenerate`/`load_template`
  with `--discard-authored`, delete it. `load_template` of an RRID with a
  saved copy says `uncommitted edits from <time> by <writer> found (<n>
  sections: …)`, and the report reads as uncommitted (`approve`, `reject`
  and `commit` refuse) until `--restore-uncommitted` restores it or
  `--discard-authored` deletes it; meanwhile `report_*` writes, `edit`,
  `export` and `openqa_overview --export` refuse. A copy made on an older
  or unknown server copy is never restored: `--restore-uncommitted` fails,
  naming the sections that differ, as it does when nothing can be restored.
  `regenerate` refuses an RRID with a saved copy unless
  `--discard-authored`, and now refuses an argument that does not parse as
  an RRID before naming any path or sending a request. `mtui -a/-k` at
  startup reports a saved copy as `load_template` does, and `approve`/`reject
  --reviewer` over a pending copy is refused as that, not as a failed
  TeReGen upload. `quit` names the saved copy holding the edits, or
  says they were never saved to disk and are lost, and the MCP close logs
  the same. **MCP schema note:** `load_template` gains the boolean
  `restore_uncommitted`; the `report_*` write tools' descriptions now say
  the edit is saved to disk and what `unsaved` means.

- `[connection] reboot_poll_interval` (seconds, default `0` = off) polls for a
  rebooted host every N seconds after `reboot_timeout` instead of the growing
  backoff. The total wait is unchanged. `config set reboot_poll_interval N`
  changes it at runtime.

- Operation locks and pool claims carry a lease, `lease=<instance>` as the
  comment's last word, renewed every `[lock] lease_age / 5` seconds by a
  `touch` on the host (new key, default 900; `0` turns leasing off). A lease
  unrenewed for longer, by the host's clock, is expired: your user's expired
  leases are reaped when met, but not one this process still renews, such as
  a pool claim it took over (#1320), while another user's is only reported,
  until its timestamp passes `stale_age`. A live lease is never reaped by a
  release that reads leases; older releases still reap by timestamp past
  `stale_age`. A reap runs under a `<lockfile>.reap` mutex file and removes
  the lock in place. A leased operation lock belongs to its process, not
  its PID. New `list_refhosts --mine` and `unlock --expired`; `whoami` says
  whether leases are on, and `config show` lists `lock_lease_age`
  (read-only). MCP: `list_refhosts` gains `mine`, `unlock` gains `expired`,
  and each `lock_holder` / `pool_holder` gains `lease`, `renewed_secs_ago`,
  `instance`, `mine` and `this_process`.

- `report_check` warns `host-unaccounted` on the manual workflow when the
  report directory holds an install log `<host>.log`, which `commit`
  uploads, for a host that no `testing.install.checks` row and no
  tester-written field (a comment, or the title of an issue the tester
  filed) names, so a host used for a re-test or as a stand-in is not left
  out of the report. Only the local copy is judged: with `--source server`
  the reply says the rule was not evaluated, in a note line and the new
  `not_evaluated` key of `--json`; `commit`'s count includes it. A manual
  report without install checks now has its install logs read too, so an
  install logs directory `commit` cannot collect (unreadable, or a bad file
  name) fails the check, and `commit` prints
  `report_check: could not run (…)`.
  **MCP schema note:** the `report_check` `json` description names
  `not_evaluated`; no property changed.

- `report_check` warns `fix-evidence-one-build` when a `FIXED` issue's
  comment quotes `{{log:}}` blocks that all ran on one side of the host's
  `update`: none on the update, or none on the released build (or after a
  rollback). mtui now records in each host's command log where its `update`
  ran the patch and where a `downgrade` (the update's rollback included)
  succeeded, and a block's build is read from that; a patch that timed out,
  lost the host or found nothing to patch, a failed downgrade, and on a
  transactional host a reboot that did not happen, leave the host on the
  build it was on; after a reboot the host did not come back from, a command
  aborted during the reboot, or a later reboot by mtui while the snapshot may
  still be staged, its build is unknown. Only the local copy is judged, and
  only when every block of the issue matches this session's command log; any
  other block's build is unknown and the issue is not judged. The warning
  counts in `commit`'s and `export`'s `report_check` line; the `report_check`
  MCP tool gains no field.

- `approve` and `reject` on OBS recover from a review accept/decline that
  timed out: mtui re-reads the user's review on the request. Applied, the
  command succeeds and first prints `OBS answered slowly: …`. Still pending,
  it waits 30 s, 60 s, then 120 s between attempts within `[obs]
  request_timeout`, re-reading before every resend, so a change OBS applied
  late is never sent twice; when the budget runs out it fails saying the
  change was not applied and is safe to retry. When the re-read fails it
  fails saying the state is unknown and sends nothing more. A maintenance
  `reject` sends its first decline once it has written the reject reason,
  even when cancelled meanwhile; a decline that then fails, or whose retry
  is cancelled, names that reason, since running `reject` again would add
  it a second time. A reject-reason write that times out says the reason
  may already be in `MAINT:RejectReason` and to check before re-running.
  Otherwise a cancel stops the wait, and no accept/decline is sent after
  one: the command now ends `cancelled: obs reject stopped: …` (or
  `approve`). Only a read timeout is retried. **MCP note:** the `approve`/`reject` result gains that first line
  only after a slow answer; no schema changed.
- `[obs] write_timeout` (seconds, default 120) sets how long an OBS call
  that changes state waits for its answer: the review accept/decline behind
  `approve` and `reject`, the reject-reason update, `assign`, `unassign` and
  `comment`. They used to give up after the 30 s every call reads with, so a
  slow IBS failed `reject` with `read timeout`; reads keep 30 s.
- `report_artifact_put` attaches a file to the report on TeReGen as a
  reproducer, such as a crafted input or the source of a probe compiled on a
  reference host: `--host <h> --path <p>` reads it from a host over SFTP, as
  `get` does (from an MCP session only with the new opt-in `[report]
  artifact_put_host_mcp = true`), and `--content <text>` takes it as text;
  from an MCP session either is capped by `[mcp] max_input_bytes` too. The
  name is a path under `reproducers/`, which it may begin with; TeReGen keeps
  uploads in one flat directory, so `bsc1234567/probe.c` is stored as
  `reproducers__bsc1234567__probe.c`, and a name that could not be kept apart
  that way is refused (a leading `reproducers/` is optional, so `reproducers`
  and `reproducers/reproducers` are one file). A file above TeReGen's 16 MiB
  artifact cap is refused before anything is sent. The command uploads the
  file, keeps a copy in the report's `results/`, which `commit` uploads again,
  then prints the artifact's URL first: TeReGen serves the stored file there
  to anyone, without credentials; `report_files` and `report_file_read` list
  and read it under `results/`. It attaches to one report, so
  `--all-templates` is refused. It is also an MCP tool, without
  `all_templates`, which the `core` profile keeps. **MCP schema note:** the
  new tool `report_artifact_put`; no other tool changed.
- `session_info` adds `locks`: each call holding or waiting on the session's
  registry gate, a template lock or the session itself, with its tool, RRID,
  job id, gate mode, state, start time and age. It waits for none of them,
  so it answers while the session is stuck. A wait on any of them past 30
  seconds is logged at WARN, naming the waiter and the holders. **MCP schema
  note:** the `session_info` description names the new key; no property
  changed.
- `approve` takes `--override <reason>` for a report that `[report]
  approve_check` refuses: when TeReGen's copy owes `report_check` errors
  (and only then), the line `approve --override [via mcp ]by <user> on <UTC
  time>: approving over <n> report_check errors (<code> <pointer>, ...):
  <reason>`, naming the session user (`via mcp` for an MCP session) and the
  errors of the loaded document it uploads, is appended to the report's top
  `comment` and committed, then the approval is posted. A failed record, or
  a cancel after it, posts nothing; a post that fails after it leaves the
  line. A re-run appends the line again only when the user, the surface, the
  reason or the errors changed, not for its time; otherwise it prints
  `approve_check override already recorded: <stored line>` and, when
  TeReGen still holds the loaded copy and the report directory holds no
  artifact, uploads nothing; otherwise it uploads the copy and every
  artifact again, as `commit` does, and approves only once all are stored,
  so a re-run after a failed artifact upload retries it. The approval is
  then posted only on the revision of the report the line was recorded on:
  the verdict check's read of TeReGen's copy must carry the strong `ETag`
  the record's upload left, or the one that confirmed the stored line.
  Otherwise nothing is posted and no `decided_at` is stamped (the recorded
  line can stay on the report), also when the
  later edit left the errors as they were, or a tag is missing or weak:
  `report document for <RRID> changed after the override was recorded on
  it, so no approval was posted; reload the template and review the report
  before approving again`, or `cannot verify that the report document for
  <RRID> is the revision the override was recorded on, …` without a strong
  tag. Neither names a tag. The verdict must
  still be `PASSED`; with `approve_check` off, a reason of fewer than 10
  non-space characters or over 500 characters or one holding `{{log:`, or
  on a Product Increment `--override` is refused before anything is sent.
  An MCP session may pass `override` only with the new opt-in key `[report]
  approve_override_mcp = true` (off by default; the REPL does not read it);
  off, it is refused before anything is sent, naming the key. Without
  `--override`, `approve` is unchanged. **MCP schema note:** the `approve`
  tool gains an optional string `override`.
- `report_check` gains three policy warnings: `softfail-unexplained` (an
  openQA softfail in an evidence field whose paragraph does not name its
  module and its reason), `leftover-unchecked` (a package the update added
  to a host that quotes a package removal, not `zypper rr`, not shown gone
  by a query or a leftover check after it) and `trigger-without-reproducer`
  (`reproducer` false while the bug's title or L3 summary says what
  triggers it; nothing is fetched). An install-only openQA job outside
  `testing.openqa.install` is still not judged: the document cannot tell
  one apart. `reproducer-unclaimed` now quotes multi-line L3 steps on one
  line.
- `check_hosts` also checks `dependencies` (`zypper verify --dry-run`: `ok`
  only on zypper's "satisfied" answer, anything else `unknown`, never `fail`),
  `patches` (`zypper lp`: `warn` with the count of needed patches) and
  `reboot` (`zypper needs-rebooting`: `warn` on exit `102`, zypper's
  documented code for a needed reboot, not a captured answer; on a read-only
  root also `warn` when the default snapshot is not the booted one). A held
  ZYpp lock (exit `7`), exit `106` and any output it cannot read are
  `unknown`. On SLE 11, whose zypper has no `needs-rebooting`, `reboot` is
  listed as not checked for the host instead, and not sent. These probes run
  zypper, which holds the ZYpp lock for their duration, so the host's
  operation lock is read before each of them (never taken or reaped): where
  another session holds it, that probe is not sent and its check is
  `unknown`, naming the holder and its lock time and saying that, if no other
  mtui is claiming it, `unlock -t <host> --force` removes it, or it is reaped
  once older than `[lock] stale_age`. Each runs under the host's
  `timeout --kill-after=5 50` where it has one (SLES 11-SP4's coreutils 8.12
  does), which sends zypper SIGTERM
  after 50 s and SIGKILL 5 s later, before mtui stops waiting at 60 s; that
  the ZYpp lock is free afterwards is not verified on a host.
  That keeps them off a transaction already under way; a zypper of another
  tester's `update` or `prepare` that starts within one probe's window still
  exits `7`. `--json` keeps `unchecked` for compatibility, always empty, and
  the text summary no longer names unchecked checks. The snapper snapshot
  count is still not read. **MCP schema note:** the `check_hosts` tool
  description names the new checks and the ZYpp lock; no property changed.
- `report_check` reads the evidence a report quotes. On the local copy each
  block a log reference wrote is compared with the command protocol entry it
  names: another command, or an edited output, stderr, exit code or runtime,
  is a `log-mismatch` error; an entry the host's log lacks, or a host the
  template never had, is a `log-unverified` warning. The blocks of a host
  whose log is empty or matches none of them (after a restart), of a
  template with no host yet, and of the server copy are counted as not
  compared, never as clean; on the local copy each such host is also a
  `log-unverified` warning. New warnings on either copy:
  `unreferenced-evidence`, `run-order`, `borrowed-evidence`,
  `teardown-evidence`, `no-final-health-check`, `slot-owed` and
  `flag-conflict`; a `slot-owed` slot on an architecture in the new `[lint]
  accepted_gap_arches` that no install check row names a host on is a
  `slot-gap-accepted` note, a new severity that counts as neither. QE policy
  warnings: `fixed-without-before-after`, `reproducer-unclaimed`,
  `not-on-host-form`, `not-on-host-ran`, `install-only-cover`,
  `openqa-claim-without-job`, `unshown-script`, `secret-in-text` and
  `placeholder-bug-id`; no finding quotes a secret unmasked. `commit`'s
  count line counts the new warnings; `approve`'s gate is unchanged. **MCP
  schema note:** the `report_check` `json` property's description names the
  new `notes`, `log_blocks` and `omitted.notes` keys; no property changed.
- Report writers quote the command protocol verbatim: `show_log` ends each
  command line with the entry's `(log:<host>:<n>)` reference (n counts the
  host's whole log from 1, as `--offset` does), and `report_section_write`,
  `report_field_write`, `report_issue_write` and `report_new_issue_write`
  replace `{{log:<host>:<n>}}` in a comment field with a fenced block holding
  the host, the command as issued, its stdout and stderr, the recorded exit
  code (or `no exit code recorded`) and the runtime. `:lines=<a>-<b>`,
  `:head=<n>` or `:tail=<n>` trims stdout, with a marker line for each cut.
  Text the section and issue writers send back as stored is kept as it is
  (a filed bug is matched by its `id`), while `report_field_write` and
  `report_new_issue_write` always read their values; a reference newly
  written outside a comment field, one that does not resolve, an entry that
  records no command, or a `{{log:` in an object key refuses the whole write
  and nothing is written; a removed host's retained log resolves until
  `unload`. The `edit` editor refuses to save a `{{log:` typed into a field,
  and `commit`, `approve --reviewer` and `request_review` refuse to upload a
  document with one in a comment field.
  **MCP schema note:** the descriptions of those four tools gain a sentence
  on log references; no property changed.
- `mtui-mcp` gains explicit session handles for stateless HTTP clients. The new
  tools `session_open`, `session_close` and `session_info` open a session, end
  it and describe it; every other tool takes an optional `session` argument (or
  the `_meta` key `org.opensuse.mtui/session`, which the argument overrides)
  carrying the handle `session_open` returned (`null` counts as absent). Over
  stdio and a legacy HTTP connection, which already have one session,
  `session_open` returns that session's own handle, `session` may be omitted,
  and `session_close` is refused. Handle sessions count towards `[mcp]
  session_cap` and the idle sweep (`[mcp] session_idle_timeout`) like
  connection sessions. **MCP schema note:** three new tools, in the `core`
  profile too, and an optional string `session` property on every other tool
  (about 70 bytes each).
- `updates --live` checks each shown row (after `--limit`/`--offset`) against
  the live review gate, reading it as `review_state` does, and adds its
  `owner`, `gate`, `since`, `created` and `template`. A row is judged on the
  `-G` groups (compared ignoring case) its own review groups name (all of them
  when it names none), else on the qam groups TeReGen lists it for, and a pull
  request is read for each of them; a `-G` naming an automation group is
  refused before any request. The unassigned and `--mine` views drop the rows
  whose verdict every judged group gave, or whose request left review, and
  count them by reason; a group with no review, or groups that disagree, leave
  the row listed as not concluded. The unassigned view lists apart the rows
  the live read finds held, and `--mine` the rows it does not give to you, so
  a row is unassigned only when TeReGen and the live read agree. A row whose
  read fails is listed apart with `?` and the reason, and the command then
  fails naming it; a cancel prints the rows read. `--live --json` prints one
  document with a `summary`, the rows with their cells and typed read under
  `live`, `held`, `unsettled`, `live_failed` and `dropped`. With the new
  `[gitea] pulls_repo` setting it also lists the open pull requests of that
  repository that request a judged group's review and that TeReGen's testing
  list has no row for, each read like a row (at most 30 listing pages, and
  reading stops at 20 candidates still owed or 60 read; drafts are not part of
  the list; a list cut short says `PARTIAL`, a failed listing fails the
  command; under `--embargoed yes` or `no` it is not read, since an untracked
  pull request's embargo state is unknown); without the setting `--live` says
  the untracked list was not read. With `--embargoed` or `-F Embargoed` the
  embargo filter runs first, so a row it drops costs no live read; the default
  layout shows `embargoed=<state>`, a filter that leaves no row prints the
  empty live listing and still reads the untracked list, and a dashboard that
  cannot be read fails the call after the listing. Without `--live` the output
  and the requests are unchanged (#890). **MCP schema note:** the `updates`
  tool gains an optional boolean `live`.
- `report_check` lists what the report document still owes before it can be
  approved: owed fields left `null` or blank (`unanswered`), a
  `testing.install`/`testing.regression` the workflow needs or a `review` a
  maintenance or SLFO copy lacks (`missing-section`), a `PASSED` report over a
  `FAILED` part (`contradiction`) and a `FAILED` one without a comment
  (`reject-reason`), plus warnings for install rows that show no update, a
  kernel regression comment of only the export's block, `openqa_overview` rows
  still running and install checks without an install log. `--source server`
  checks TeReGen's stored copy, the one `approve` reads; a failed read fails
  the command. The workflow is the loaded template's (`set_workflow`), and
  each `testing` `missing-section` names it. `--json` prints one object with
  the counts first and at most 50 findings, every error before any warning,
  with how many of each were left out. **MCP schema note:** new read-only tool
  `report_check` with `source`, `json`, `template` and `all_templates`.
- `openqa_jobs --history N` (0-50, default 0: off) adds one indented line
  under each listed red row: how the job's scenario (`DISTRI`, `VERSION`,
  `FLAVOR`, `ARCH`, `TEST`, `MACHINE`) did on the newest `N` builds other than
  the update's own (every `BUILD` of the incident's Dashboard settings), as
  result counts, passing first, followed by the newest build with its result
  and job URL. Each build counts once, by its newest finished job that is not
  obsoleted, and a scenario shared by several rows is read once; jobs without
  a `BUILD` setting are counted as `N jobs without a build`. A scenario no
  other build ran says `other builds: none` with the filter and the number of
  jobs read; a read that stopped before every job was read says so. A lookup
  that fails, or is still unread after two minutes, prints `history: lookup
  failed: <reason>` on its row and a `warning:` line before the summary, and
  fails the command after the listing. A cancel keeps the listing: rows still
  print, unread scenarios say `history: not read: cancelled`, and the command
  ends cancelled. Cost: one or more requests per distinct red scenario among
  the printed rows (at most 100, the row budget), up to 51 pages each, four
  scenarios at a time, and two minutes in all (#904). **MCP schema note:**
  the `openqa_jobs` tool gains an optional integer `history`, and its
  description mentions the failed modules and `history`.
- `list_metadata` opens with the QEM Dashboard's embargo flag for the loaded
  update: `Embargoed: yes`, `no`, or `unknown (<reason>)` — no paired
  incident, a pull request URL that names another pull request, no boolean
  flag, a dashboard that could not be read (the command still succeeds) or a
  cancel; it is never `no` unless the dashboard said so.
  New `list_metadata --json` prints `{"rrid", "embargoed",
  "embargoed_reason", "metadata": [{"label", "value"}]}` for one template.
  Each call now reads the dashboard's incident list once per template.
  **MCP schema note:** `list_metadata` gains an optional boolean `json`, and
  its result gains the `Embargoed` line.
- `updates -F Embargoed` and `updates --embargoed yes|no|unknown|all` show
  and filter on the QEM Dashboard's embargo flag, read from its incident list
  once for the whole queue and only when asked for; the filter applies before
  `--limit`/`--offset`, `no` never matches an unknown row, every row shows
  the state (a `-F` list without `Embargoed` gets it added), and `--json` rows
  gain `qem_embargoed` and `qem_embargoed_reason` under `--embargoed`. An
  SLFO row is paired by its review id within the repository its `URL`
  names when that is a pull request URL of the row's own review id on the
  configured Gitea origin (`[gitea] url`); without such a URL the incident
  must share a source package with the row, since pull request numbers
  repeat across repositories, and it is never paired by number alone. When
  the dashboard cannot be read every row is `unknown`, a warning leads the
  listing, and the command fails after it. **MCP schema note:** `updates`
  gains an optional `embargoed` enum and its `field` description names
  `Embargoed`.
- New `check_hosts` command and MCP tool: a read-only health check of the
  connected hosts (or those named with `-t`), with or without a loaded report.
  Per host it reports `packages` (the core set, `[target] required_packages`
  and at least one kernel flavour installed), `root_space` (free space on `/`
  against `[target] min_root_free`), `failed_units` and `test_repositories`
  (an `issue-…` repository of an earlier session still configured, read from
  `/etc/zypp/repos.d`; the loaded update's own are not counted), each `ok`,
  `warn`, `fail` or `unknown`, and a verdict that is the worst of them; the
  first line of the text output is the overall verdict. A probe that failed,
  timed out (60 s per probe and host) or gave output it cannot read is
  `unknown`, never `ok`; a disabled, unconnected or YUM-family host is
  `unknown` and named. `failed_units` does not apply to SLE 11 and is listed
  as not checked there. The command takes neither the operation lock nor a
  pool claim, writes no history row, keeps its probes out of `show_log` and
  `export`, changes no package or repository, and sends its zypper probes
  only to a host whose operation lock no other session holds.
  It fails when any host is `fail` or `unknown`. After a cancel it still
  fails, naming the hosts, when any host could not be checked or any check
  that ran ended `fail` or `unknown`; only the checks the cancel stopped are
  left out. The first four probes' outputs are verified on
  SLES 15-SP6, 12-SP5 and 16.0 x86_64 hosts; other architectures are not
  yet. `--json` prints one
  document for one template: the one `-T` names, else the only one loaded
  (in the REPL, the active one); with several loaded and no `-T` it is
  refused as ambiguous over MCP, and `--all-templates` is refused. **MCP
  schema note:** new tool `check_hosts` (`hosts`, `json`, `template`,
  `all_templates`, `background`), not advertised read-only (#900).
- New `[target] required_packages` (a list of package names, read like
  `protected_packages`) and `[target] min_root_free` (MiB, default `1024`)
  config keys, used by `check_hosts`. `config show` prints them as
  `target_required_packages` and `target_min_root_free`; neither can be `set`
  (#900).
- New read-only MCP tools `published_report`, `published_files` and
  `published_file_read` read TeReGen's published copy of a report by `rrid`,
  with nothing loaded: the section list and completeness or one section, the
  server's file listing with the path each file is read from, and one server
  file under `report_file_read`'s path rules, byte caps and decoding.
  TeReGen's 404 on the document answers `"published": false` with "No report
  is published for <RRID>"; every other failure is an error naming its cause.
  An empty file says so (`"empty": true`). Every result carries `"source":
  "published"`, and a `note` when the session holds unsaved report-document
  edits to the same update. Nothing loaded and no host is touched, and only
  anonymous GET requests are sent. `checkers` gains `--rrid <RRID>`, reading
  the checker runs of an update that is not loaded, once, whatever is loaded,
  without waiting on a loaded template's lock. **MCP schema note:** three new tools, and the `checkers` tool gains
  an optional string `rrid`.
- New read-only `coverage` command (MCP tool `coverage`): one row per declared
  test-platform slot of the loaded report (each `install.test_platforms[]`
  entry and arch) as `checked` (an install check's `refhost` is a host the
  refhosts inventory resolves for that slot, named in the row), `no-refhost`
  (the inventory resolves no host for it), `owed`, `not expected` (uncovered
  in the kernel workflow) or `unreadable` (the platform could not be read back
  from the document), then the recorded checks that count for no slot and why.
  Hosts are matched with the testplatform query `add_host` builds, and a check
  counts for one slot at most. A report declaring no test platforms is an
  error; an inventory that cannot be read or holds no hosts is named first and
  leaves no slot `checked` or `no-refhost`. In the auto workflow openQA
  install jobs are not counted. **MCP schema note:** new tool `coverage` with
  no arguments beyond the shared template ones.
- New read-only `review_state <RRID|PR-URL>...` command and MCP tool: for each
  update, without loading it, who holds its QA review, the state of the
  group's review and when it got there, when the update was created, the pull
  request head and base branch, and whether the template is `current`,
  `stale`, `generating` or `missing` (with the generation job's first error
  line). An SLFO RRID's pull request is the one its published document names.
  A value that cannot be read is `?` (never `-`, which means nothing), a
  source that cannot be read is named under the table, and the command then
  fails; a cancel prints the rows already read. `--json` prints typed rows
  (`{"status": ...}` objects, no in-band `?`/`-`), `--mine` adds whether you
  hold each one (#889). **MCP schema note:** new tool `review_state`.
- `list_refhosts --summary` (MCP: `summary: true`) prints one row per slot
  instead of one per host: the slot and its host count, and with `--free` the
  free, locked, pool-claimed and unreachable counts, the free hosts' names and
  a verdict — `free` (a host has no operation lock and no pool claim), `busy`
  (every host was reached and is taken), `unknown` (no free host, and one could
  not be probed) or `none` (no host serves the slot). With `--testplatform` the
  slots are keyed as pool selection keys that one testplatform, one per
  requested arch, so an arch no host serves gets a `none` row instead of
  disappearing; without it hosts are grouped by their full (product, version,
  arch, addons) slot, a different and stricter key. The verdict is a
  point-in-time survey of one testplatform, not a promise that `add_host` will
  draw that host: across an update's testplatforms one host can be the only
  free candidate for two slots, a host pool-claimed by your own update shows as
  taken (the probe knows no RRID), and a pool claim that cannot be read counts
  as no claim. `--json` gives `[{"slot": {"product", "version", "arch",
  "addons"}, "hosts", "free", "locked", "pool", "unreachable", "verdict"}]`,
  every key always present and the counts `null` without `--free`; when
  `--limit`/`--offset` or the row budget cut rows it is
  `{"rows", "window"?, "truncation"?, "probe"?}`. `--free` probes every host
  of each slot it prints, read-only, and notes the hosts it left unprobed.
  `--summary` refuses `--pool` and `--verbose`. **MCP schema note:** the
  `list_refhosts` tool gains an optional boolean `summary`.
- `show_update_repos --check` fetches the repository of each of the report's
  install targets (`repodata/repomd.xml`, then the primary metadata it names)
  and reports each as `ok` (packages, and every binary the targets list for
  it at that `version-release.arch`), `missing` (the listed binaries that are
  not, by name), `empty` (published with 0 packages), `not published`
  (`repomd.xml` answered 404) or `no answer` (a timeout, a TLS or transport
  failure, any other HTTP status, a redirect or primary location outside the
  repository, metadata that is truncated, oversized or not rpm-md, a
  `repomd.xml` without a primary entry, or primary metadata compressed with
  anything other than gzip or zstd). Rows carry the product as the document
  names it. A report without install targets has its update repositories
  checked for being published and non-empty only, and says so. Repository
  URLs are printed with their credentials masked, and redirects are followed
  only within the repository. The command fails when any repository is not
  `ok`, after listing all of them, and when there is nothing to check; it
  needs no connected host. A cancel lists only the repositories already
  checked and fails with "…; stopped after K of M" when one of them was not
  `ok`, otherwise as cancelled. `--json` (with `--check`) prints one JSON object
  `{source, total, checked, not_ok, ok, repositories: [{product, version,
  arch, repository, status, packages, missing, reason}]}` for one template
  and never fans out: with several loaded, the REPL uses the active one and an
  MCP call needs `template`. **MCP schema note:** the
  `show_update_repos` tool gains optional booleans `check` and `json`.
- `update` gains `--allow-removal`, and both prepares it runs now go through
  the removal guard like the standalone `prepare`. A host the first prepare
  refuses (its dry run would remove a protected package, or cannot be read) is
  not prepared and is left out of the patch: the reply gives the reason once,
  as `<host>: its prepare was refused: …`, however the update ends, and the
  update fails naming the host while the other hosts are patched. A host the
  `--newpackage` prepare refuses is named in a warning and the update stands.
  A host neither prepare could check is named once. A cancel during the first
  prepare now stops the update before any repository is added or lock taken,
  and any host failure collected before a cancel (a refused, uncomposed or
  unreached host) is reported as that failure rather than as a cancellation.
  **MCP schema note:** the `update` tool gains an optional boolean
  `allow_removal`.
- New `[target] protected_packages` config key: a list of package names the
  removal guard protects on top of its built-in list (another kernel flavour, a
  site's network service). Names match exactly, and the built-in list always
  applies. Across config files the list is not merged: a later file's list
  replaces an earlier one's, and `[]` clears it. A malformed entry is dropped
  with an error while the rest still apply; a value that is not an array, or
  holds no valid name, is ignored and the earlier file's list stays.
  `config show target_protected_packages` prints it (#878).
- `install`, `uninstall`, `prepare` and `downgrade` now resolve each host's
  transaction with a `zypper --dry-run` before committing it, and refuse it on
  a host where the solver would remove a protected package the command did not
  name (the kernel, `systemd`, `glibc`, `rpm`, `zypper`/`libzypp`, `openssh`,
  `grub2`, `dracut`, `bash`, `pam`, …), or where the dry run fails, times out
  or cannot be read. A dry run that exits `104` ("not found", which commits
  nothing) is judged like a clean one, so the real command runs and fails on
  its own, and an update that adds a package still patches its hosts. A
  refused host's transaction is not run and the host fails the command by
  name; the other hosts carry on. Other removals are reported
  per host. The new `--allow-removal` flag commits the transaction anyway. The
  check is best-effort: the real command resolves the transaction again.
  Transactional (SL Micro, transactional SLES 16) hosts are checked as the
  #877 entry under Changed describes; SLE 11 and YUM hosts are not checked,
  and the command
  output names each unchecked host; `run` is not checked either. The guard's dry runs
  stay out of the exported install logs, and `show_log` omits the XML of
  a successful dry run. See "Removal guard" in the docs (#873). **MCP schema
  note:** the four tools gain an optional boolean `allow_removal`.
- `report_check` warns `arch-not-in-template` for an architecture the
  build log (`review.build_log.results`) or a composed target
  (`install.targets`) names while no entry of `install.test_platforms`
  lists it: one finding per architecture, naming where it was seen. An
  install check row or a `Not on host:` line on that architecture clears
  it. `noarch`, `src` and `nosrc` are not architectures, an `i586` or
  `i686` build counts as `x86_64`, and a build whose every binary is
  `noarch`, or a document with no test platform, is not judged.
  `load_template` prints the same as a `note:` line, and `review_state`
  as a note for an SLFO update, whose document it already reads. The
  rule reads the document only: whether the template generator dropped
  the architecture is TeReGen's to answer.

### Changed

- `load_template -a` and `add_host` without `-t` pick reference hosts only
  from the report's declared test platforms. The hosts its earlier
  installation checks name (`testing.install.checks[].refhost`) are evidence
  only: a load no longer connects them, and they no longer change how a drawn
  host is treated, so one under another tester's operation lock yields its
  slot to a sibling, as a primary or a backup, like any other draw. A report
  that declares no test platform connects no host on load. `add_host -t
  <host>` still attaches a previous host on purpose, with its usual claim and
  refusal rules. Loading leaves the checks as they are; with fewer hosts
  connected, a whole-group `export` can drop the rows of the hosts no longer
  connected, while `export -t` keeps the rows of the hosts it does not select.
  Older releases still connect the hosts from the same report. Over MCP too;
  the report format is unchanged.
- Commands say when the loaded report is a minimal one, which TeReGen serves
  for an update no product composes (`install.no_targets`). `load_template`
  adds a `note:` line naming the repositories TeReGen searched, also when it
  only activates an unchanged copy, and so do `regenerate`'s reload when it
  loaded the report and the `mtui -a`/`-k` startup load. `prepare`,
  `update` and `downgrade` refuse with `<RRID> is a minimal report: no
  product composes this update, so there is nothing to install; <command>
  ran nothing on any host`, the first two in place of the advice to check
  `list_packages -w`. `add_host` without `-t` on a report that also names no test platform
  refuses before it switches the workflow to manual, where it used to switch
  and print `no reference hosts resolved/connected`; `add_host -t` is
  unchanged. `export` on a manual
  template with no host and no openQA results gives this reason for its skip
  and no longer advises adding hosts and running `update`. `list_packages`
  without `-p` gives the reason in place of `TestReport not loaded`;
  `list_packages -w`, `list_versions`, `show_update_repos` (with `--check`
  too) and `coverage` append it in brackets to their line or error. Over MCP
  too. A fan-out over several templates skips a minimal template that has no
  host like any other host-less one, without giving the reason.
- mtui uploads to a minimal report (`install.no_targets`) only when the
  tester asked. Once a product composes the update, TeReGen replaces a
  minimal report with the full one, but only until an upload changes it.
  While the loaded copy holds no tester content, `approve -r`, `approve
  --override`, `reject --reviewer` and `request_review` refuse before any
  request, Slack post or edit: ``<command> refused: <RRID> is a minimal
  report: no product composes this update, so there is nothing to install,
  and the loaded copy holds no tester content yet; recording <the
  reviewer|the override|the request> would upload it, and TeReGen replaces a
  minimal report with the full one only until an upload changes it. Set the
  verdict and `commit` first, or reload the template if it was committed
  elsewhere``. With uncommitted edits that hold no tester content the text reads `holds
  uncommitted edits but no tester content` and ends at ``Set the verdict and
  `commit` first``; while a saved copy is pending, the refusal is the
  saved-copy one (`… load_template --restore-uncommitted restores them,
  --discard-authored deletes them`). Plain `approve` and `reject` of a
  minimal report with uncommitted edits, no saved copy pending and no tester
  content end at ``set the verdict and `commit` first`` and do not offer
  `--reviewer`. A verdict written locally and not yet committed counts as
  content. `commit --all-templates` over several
  templates skips a minimal one whose loaded copy holds no tester content,
  no uncommitted edit and no artifact to upload, with ``skipped: the loaded
  copy holds no tester content and there is no artifact to upload, and an
  upload that changes it stops TeReGen replacing a minimal report with the
  full one; a `commit` of this template alone uploads it (<RRID> is a
  minimal report: …)``; a `commit` of one template uploads as before. MCP
  `report_statistics_sync` reports a minimal template whose TeReGen copy
  holds no tester content, with statistics to send, as ``skipped: a minimal
  report with no tester content yet, which this write would stop TeReGen
  replacing with the full report; the statistics go with the next `commit`
  of this report, do not commit for them alone`` and writes the others.
  Every upload that stored an artifact or a changed document on a minimal
  report (`commit`, `report_artifact_put`, and the records of `approve`,
  `reject` and `request_review`) prints ``note: <RRID> is a minimal report
  that was written to, so TeReGen keeps it and will not replace it with the
  full report when a product composes the update; `regenerate --force` asks
  for the full report``. The note ends instead in `` `regenerate --force
  --discard-authored` asks for the full report and discards what this one
  holds `` when the loaded copy holds no verdict, tester or tester-filed
  issue but has other tester content or a pending saved copy, and in
  ``TeReGen refuses `regenerate` once its copy holds a verdict, a tester
  or a tester-filed issue`` when it holds one of those three. With
  uncommitted edits and no saved copy pending mtui cannot tell whether
  TeReGen's copy holds one, so the `--discard-authored` ending goes on
  `, but TeReGen refuses it if its copy already holds a verdict, a tester
  or a tester-filed issue`.
  **MCP schema note:** the description of `report_statistics_sync` names
  the skip; no schema changes.
- `report_check` no longer reports a missing `/testing/install` on a minimal
  report under the manual workflow, as there is nothing to install;
  `/testing/regression` stays owed. With `[report] approve_check` on,
  `approve` of a finished minimal report needs no `--override`.
- `set_repo` on a minimal report: `-A` appends the reason in brackets to its
  `set_repo added no repository to any selected host (<hosts>)` failure, and
  `-R`, which still refreshes and succeeds, prints `<host>: this update has
  no repository to remove` where it printed `<host>: ok`. Over MCP too.
- `set_repo -A` and `-R` on a minimal report with no host to run on append the
  reason in brackets to their `No refhosts defined` error, unless the call
  fans out over several templates, which skips one without a host. Over MCP
  too.
- mtui ships TeReGen's report schema that allows a report with nothing to
  install: `install.no_targets` (a reason and the product repositories
  searched) beside empty `install.targets` and `update.products`. Such a
  report loads, every upload sends `install.no_targets` back unchanged, and
  `edit` does not change it. A TeReGen still serving the schema without it
  is not schema drift, so writes work against either server. Releases before
  this one refuse every write once TeReGen serves the new schema.
- mtui shows `install.not_composed` of a report whose TeReGen serves it: the
  packages the update built that no product repository of the update lists,
  on any architecture, each with every `version-release.arch` built. An
  empty map means there are none; a report without the key does not say. A
  package listed for only some architectures is not named. `edit` shows it
  read-only, every upload sends it back as served, and a TeReGen whose schema
  lacks it is not schema drift (#958). **MCP note:** the `data` of
  `report_section_read` for `install` gains `not_composed` when the report
  has it, and `report_field_read` reads it; no schema change, and the section
  stays read-only.
- `commit --if-revision REVISION` is refused with `--all-templates`, also
  with one template loaded: `--if-revision names one template's document;
  drop --all-templates and pick one with -T`, and over MCP `if_revision names
  one template's document; drop all_templates and pick one with
  template=<RRID>`.
- MCP: an exclusive call (`unload`, a full reload, `regenerate`, the setters,
  a fan-out) waiting for the session no longer has later calls overtake it:
  a call that arrives while one waits, a background job included, waits for
  it to hold and release the session, be refused or be cancelled: at most 60
  seconds before the exclusive call gets the session, then for as long as it
  holds it. Calls already running or queued before it are not held back,
  and the release of host locks after a call is aborted does not yield to a
  waiting exclusive call itself, but it still waits for a same-template call
  that holds the template's lock. An exclusive call behind a running
  background job is still refused at once. `session_info`
  gains `waiting_exclusive`: each exclusive call waiting for the session, with
  its `tool`, `rrid`, `job` and `waited_s`.
- MCP: a read-only tool (`list_*`, `show_*`, `openqa_*`, `report_check`,
  `coverage`, `checkers`, …) that fans out over several loaded templates no
  longer takes the session exclusively, so a background job no longer has it
  refused with `session busy`. It takes each of those templates' locks, then
  the session shared, and runs alongside calls on other templates. While a
  call runs on one of its templates, a background job included, it waits
  holding none of their locks, however long that call runs. Only when, 60 s or
  more after it started, it takes one and finds another busy does it take them
  one by one in sorted order, holding those it has taken, so templates kept
  busy in turn cannot starve it; `session_info`'s `locks` lists it `holding`
  on each of those. Pass `template=` to read one template without waiting for
  the others. A call whose template does not resolve now takes no template
  lock and no gate and fails with its own error: `template=` naming a template
  that is not loaded (`Template not loaded: …`), or a tool that acts on one
  template (`run`, `update`, `downgrade`, …) called with no `template=` while
  several are loaded (`more than one template is loaded (…)`).
  `session_info`'s `locks` lists a call holding several templates' locks once
  per template, and a call whose template did not resolve with `gate` `null`.
  A write that fans out over several templates (`all_templates=true`,
  `check_hosts`, `reload_openqa`, `set_host_state`, …) and any call with
  nothing loaded still take the session exclusively.
- MCP: a background job whose template does not resolve is refused with
  `not started: …`, naming the fix, and no job id. Before, it started a job
  that failed at once, or that reported `session busy` when another
  background job held the session. This covers a named template that is not
  loaded, and no template named while several are loaded for a tool that
  never fans out on its own (`run`, `update`, `install`, `set_repo`,
  `add_host`, …; a plain `check_hosts` still starts one job per template).
  `all_templates=true` on a call that accepts it, and foreground calls, are
  unchanged.
- MCP: a `session busy` refusal now times each holder from when it took the
  session, not from when it asked for it, so `holding 697s` is how long a job
  has held the session.
- `load_template` of an RRID that is already loaded, with none of
  `--reload`, `--force-continue`, `--discard-authored` and
  `--restore-uncommitted`, now only makes it active again when TeReGen
  answers its stored `ETag` with "not modified", it is on the kernel
  workflow exactly when `-k` is asked for (a manual template with openQA
  results, such as one `add_host` switched to manual, is reactivated by
  `-a` and stays manual; a manual template with no openQA results is
  reloaded in full under `-a`, asking openQA again) and its template hash
  still holds. Hosts, logs and document
  edits are kept, and the reply is `activated <RRID>, already loaded and
  unchanged on the server (N hosts connected); openQA and QEM results and
  the review state were not re-read, --reload re-reads them` instead of
  `loaded …`; arch notes are not re-read either. The new `--reload` (MCP:
  `reload`) forces the full reload. A cancel while TeReGen or Gitea is
  still answering stops the call as cancelled, activating nothing. Over
  MCP this runs under that template's own lock rather than the exclusive
  gate, so a background job on another template no longer refuses it; a
  changed copy is reloaded under the exclusive gate as before (#1014).

- `load_template` of an already-loaded update, and `regenerate`'s reload,
  now refuse like `unload` while an update this session applied, or
  packages its `prepare` ran for, are not rolled back on one of the loaded
  report's hosts: the reload closed those hosts and dropped that record, so
  a later `remove_host` or `unload` no longer refused. The refusal comes
  before any request and names each such host. `load_template --force`
  (`force=true`) and `regenerate --force-reload` (`force_reload=true`;
  `regenerate --force` stays TeReGen's overwrite) reload anyway and still
  warn; `regenerate --no-wait` does not reload and is never refused.
  **MCP schema note:** `load_template` gains `force`, `regenerate` gains
  `force_reload`.
- `remove_host` and `unload` compare each enabled host's packages with
  those it held at connect before disconnecting it, and print
  `warning: HOST: packages changed since mtui connected it: added N, removed N,
  changed N` when they differ, or `warning: HOST: packages not compared with
  those at connect: <why>` when the connect-time or current listing failed
  or the host gave no answer within the 45 s the close has; neither ever
  refuses. `remove_host` also writes the comparison to the host's log as the
  `mtui package_diff` entry, which `show_log` and `{{log:HOST:N}}` still
  reach after the removal; a host that did not answer in time gets no entry. `quit`, `unlock`, a reload
  and an MCP session close do not compare.
- REPL and MCP: the warning a host's history gives at attach for an update
  or prepare that nothing later settled now says whether that session is
  still testing, from the host's pool claim of the same user and RRID: a
  live lease is named with when it was renewed, an expired one says the
  session is gone, and a host with no such claim says so (a host named by a
  template never carries one) and keeps `unless that session is still
  testing`, as does a claim without a lease or whose age cannot be read. The lease is
  aged by the host's clock, and a process killed less than `[lock]
  lease_age` ago still reads as live. The history and the claim are now read
  before this session takes its own lock, and the claim only when the
  history records an open entry.
- `report_check`: `unreferenced-evidence` is now an **error** and covers
  issue comments too: a fenced block with a command line (`$ `, a shell
  prompt or `run`'s `<host>:-> cmd [n]`) in `testing.install.comment`,
  `testing.regression.comment` or an issue's `comment` must be written by
  a `{{log:}}` reference. A block that is no run on a reference host says
  so on its first line, `[not from the mtui log: <why>]`, and is then not
  judged. `approve`'s gate is unchanged. A block a `{{log:}}` reference
  writes now ends `[exit code <n>, runtime <s> s, started <time>, seal <16
  hex>]`: the seal is a checksum of the block, its start time included
  when the entry records one, so an edited block is a `log-mismatch`
  error on the `server` copy and on any machine. It catches edits, not
  forgery: a block whose `, seal <hex>` clause is deleted is an unsealed
  block, so the `server` copy gives it only a `log-unverified` warning.
  Blocks an older mtui wrote carry no seal: the `local` copy
  compares them with the protocol as before, the `server` copy names
  them in one `log-unverified` warning per host. `report_check --json`
  gains `log_blocks.sealed`. **MCP schema note:** no parameter changes;
  the `report_check` and report writer descriptions change.
- `downgrade` now appends two rows to a host's `/var/log/mtui.log`: a
  `downgrade-sent` row once the command was sent (before a transactional
  reboot, where the `downgrade` row used to go) and the `downgrade` row,
  its bytes unchanged, only on a host whose rollback was verified. A
  failed, cancelled or unverified downgrade, a host that did not come
  back from its reboot, or one whose `rpm -q` after the downgrade did not
  answer, no longer settles the connect-time warning about an earlier
  update; the warning then reads `...; a downgrade was sent by <user> on
  <time> UTC but none is recorded as completed; ...`. A host whose
  `rpm -q` did not answer now also fails `downgrade` with `package version
  query after the downgrade failed`, naming it. A new or multiversion
  package (the kernel) never verifies, so that warning stays
  for 14 days or until a later `update` of a shared package.
  `list_history -e downgrade` lists both rows, on older releases too
  (#1044). **MCP note:** no schema change.

- A TeReGen report schema that only adds optional properties, a new `$defs`
  entry without an `$anchor`/`$id`/`$recursiveAnchor`, or an annotation
  (`description`, `title`, `$comment`, `examples`, `default`, `deprecated`)
  no longer stops `commit`, `approve` and `reject`: unknown properties are
  kept where they can be paired with the typed model and sent back, and one
  that cannot (its list entry was changed or removed) is logged as a
  warning naming it; the `report_*` tools neither show nor write them.
  Anything else (a removed or changed property, a new required one or a new
  enum value, a property added under `new_issues` items, under a conditional,
  or to a node that had no `properties`) still refuses writes until mtui is
  upgraded. Writes are also refused when the loaded document could not be
  read whole and the live schema adds properties or could not be fetched at
  load (previously they went through, silently dropping keys).

- `uninstall` now likewise appends an `uninstall-sent` row to a host's
  `/var/log/mtui.log` once the command was sent, and the `uninstall` row,
  its bytes unchanged, only on a host whose check passed and that came
  back from its reboot, so a failed uninstall is no longer recorded as
  done. `list_history` lists both rows, on older releases too, which read
  no `uninstall` row at connect. **MCP note:** no schema change.

- A `prepare` row in `/var/log/mtui.log` now names the update,
  `prepare:<RRID>:<packages>` (the layout of an `update` row), unless the
  prepare ran with `--installed` or no update is loaded. A connect warns
  about such a row that no later `update`, verified `downgrade` or
  `uninstall` follows: `warning: <host>: history records a prepare for
  <RRID> by <user> on <time> UTC (<packages>) with no later update,
  downgrade or uninstall; its packages may still be installed, unless
  that session is still testing`, so packages a killed session's
  `prepare` installed are seen by the next one (#1043). Only a completed
  `uninstall` counts; its `uninstall-sent` row settles nothing. **MCP
  note:** no schema change.

- `remove_host` and `unload` now refuse while an update this session
  applied, or packages its `prepare` ran for, are still recorded on a host
  they would drop: no completed `downgrade` (or, for `prepare` packages,
  `uninstall`) followed. Nothing is removed, on any host; the reply names
  each host and what is on it, as the warning did (`<host>: <RRID> applied
  (<packages>) and not rolled back`), and how to go on: `downgrade` first,
  or the new `--force`, which removes anyway and still prints the warning.
  Where a `downgrade` cannot complete (a new or multiversion package, a
  host that is down or disabled), `--force` is the way out. Other
  leftovers (locks, test repositories, `install` packages) and an update
  the host's history records from an earlier session still only warn;
  `quit`, Ctrl-D, a reload and an MCP shutdown or session close are never
  refused. `unload --discard-authored` on a template another call holds
  now answers `template busy` at once unless `--force` is given too.
  **MCP schema note:** `remove_host` and `unload` gain the optional
  boolean `force`.
- MCP: a `report_section_read` or single-issue `report_issue_read` reply
  over `[mcp] max_output_bytes` keeps its JSON shape (the issue index is
  still cut), as does a `report_field_read` of a section or other
  container. The largest text fields are replaced by
  `{"elided": true, "pointer", "bytes", "lines"}` stubs, listed under
  `elided` beside `truncated` and `size`, instead of the reply being cut
  mid-JSON into `content`. `report_section_write` and `report_issue_write`
  refuse a value holding a stub.
- `update`, `prepare`, `install`, `downgrade` and `add_host` refuse on a
  loaded update whose review you do not hold, before any host is touched:
  nobody holds it (`assign it first`), another user does (`held by
  <user>`), or it could not be read, which never counts as held. The
  review is read fresh on each call (30 s at most): on Gitea the group's
  last assign marker, on OBS every open qam group review of a group you
  belong to, all of which you must hold; the refusal names the ones you
  do not. `--allow-unassigned` skips the check and is logged. `uninstall`
  and `add_host` with nothing loaded are not checked. After your own OBS
  approval you hold nothing, so later host work needs the flag.
  **MCP schema note:** the five tools gain `allow_unassigned`; its use
  is in the audit record's `args`.
- MCP `get` reads at most the per-host share of `max_output_bytes` from each
  host, instead of up to `max_input_bytes`, so a large log no longer crosses
  the wire in full to return a few kilobytes. A file whose first non-UTF-8 byte
  lies beyond the returned window is now returned as text (`content`) rather
  than as `content_b64`. No schema change.

- The removal guard now checks `install`, `prepare`, `downgrade` and
  `update`'s prepares on transactional hosts (SL Micro, transactional SLES
  16), with a `zypper -x -n --no-refresh in --dry-run` on the booted root.
  `install` is checked when the booted snapshot is the default one; `prepare`
  and `downgrade`, which build on the snapshot their repository refresh made,
  when that snapshot holds the same packages as the booted one. Otherwise the
  host runs unchecked and the reply gives the reason. A checked host whose
  dry run removes a protected package, stops at a solver problem, times out,
  or (except in `install`) fails or cannot be read is refused and fails the
  command by name. No refresh precedes `install`'s dry run, so one that
  fails otherwise or cannot be read leaves the host unchecked instead. A real
  `transactional-update` transaction on SL Micro 6.1 and SLES 16.1 removed
  what the dry run listed; no downgrade transaction was committed, only its
  dry run. The dry run reads cached repository metadata, so the real
  command, which refreshes first, can resolve differently (#877). **MCP
  note:** no schema change; these tools can now fail a transactional host by
  name.

- `add_host`, a `load_template` autoconnect and a pool backup sibling warn,
  once a host is attached, about each `update` row of the host's
  `/var/log/mtui.log` that no later `downgrade` row follows, so an update a
  killed session left applied is seen by the next one: `warning: <host>:
  history records an update of <RRID> by <user> on <time> UTC (<packages>)
  with no later downgrade; it may still be applied, unless that session is
  still testing`. An `update` row records a dispatch, not an outcome, and
  cannot tell a dead session from a live one. Only the last 64 KiB and the last 14 days are
  read, at most three entries are named per host, and an unreadable history
  names nothing and never fails the connect. **MCP note:** the `add_host` and
  `load_template` tool results can carry these lines; no schema changed.
- `mtui-mcp` job ids and session handles carry the process's random instance
  id (`update-3.k7f2ab`, `mtui_s_k7f2ab.<secret>`), so an id from before a
  restart can no longer name a job of the new process. `job_status`,
  `job_result` and `job_cancel` answer another instance's id with `job <id>
  belonged to another mtui-mcp instance <x> (this is <y>, started <time>);
  its outcome is unknown here, so check the hosts (list_locks,
  list_history)`, one of the newest `max_completed_jobs` evicted ids with
  `no such job: <id> (evicted: …)`, and a handle of another instance names
  both instances. `whoami` prints an
  `instance: <id>, started <time>` line. **MCP note:** job ids and handles
  change shape; `session_info` gains `instance` and `instance_started`, and
  the `session_info` and `whoami` tool descriptions change.
- `report_artifact_put` takes only names in the reproducer name standard,
  `<bug>/<bug>-<kind>-<slug>[-<build>][-<arch>].<ext>` under
  `reproducers/`, so TeReGen can tell from a name which bug, kind, build
  and arch a file holds. The bug (`bsc1234567`, or `jscPED_1234` for
  `jsc#PED-1234`) must be one of the report's issues or filed bugs, and
  with no document loaded nothing is attached; a refusal names the first
  rule broken. A scratch run of `/tmp/<slug>.<ext>` counts as shown by any
  attachment but a `capture`. `report_check` warns `reproducer-name` for
  each attachment named otherwise (on the server copy, one for a filed bug
  not yet committed says to commit), and now reads the artifact listing or
  `results/` on every check, so an unreadable `results/` fails it.
  **MCP schema note:** the `report_artifact_put` `name` description states
  the standard; no property changed.

- `remove_host`, `unload`, `quit` and a reload of a loaded update also warn
  about an `update` this session applied to a host and did not roll back,
  first among that host's lines: `warning: <host>: <RRID> applied (<packages>)
  and not rolled back`, or `may be partly applied` where the patch failed its
  check or its result is unknown. Only a `downgrade` (or the failed update's
  own rollback) that completed on that host clears it. Packages a `prepare`
  ran for, with no `update` recorded, get their own line until a completed
  `downgrade` or an `uninstall` of them follows. The record is in the
  session's memory only, and the teardown is never refused. **MCP note:** the
  `remove_host` and `unload` tool results can carry these new lines.

- `commit` prints each `host-unaccounted` warning of the document it
  uploads as its first lines, before the upload output, so a host left out
  of the report is seen even when the reply is cut short; its
  `report_check: <n> errors, <m> warnings` line is unchanged. **MCP note:**
  the `commit` tool's result may start with these lines; no schema changed.

- `report_check` judges what a host's rollback left. For a host of
  `testing.install.checks` that quotes both a rollback and a cleanup, every
  package its rows changed (new, or above its `before`) is owed by a quoted
  block after the host's last rollback or package removal: an `rpm -q` of
  it, the version query `downgrade` runs after its rollback, or any check
  `leftover-unchecked` reads as showing it gone. The new
  `rollback-unshown` warning names the packages no such block answers for;
  the new `rollback-incomplete` **error** names those shown at or above the
  update's version by rpm's comparison, or still installed when the update
  added them, so `report_check` now fails on such a copy (a multiversion
  package such as the kernel is one too, as `downgrade` reports it). It
  refuses no approval. **MCP note:** `report_check` findings may carry the
  two new codes; no schema changed.
- `report_check` lets a `Not on host:` line name the openQA install job that
  ran on its slot: `cover: install-only <job id>[, <job id>…]`, or the job's
  id in the line's reason, raises no `install-only-cover`, which a bare
  `cover: openQA <install job id>` still does. Two new warnings:
  `install-only-unlisted`, an `install-only` job that is not one of
  `testing.openqa.install`'s on the line's version and architecture, and
  `cover-unnamed-install-job`, `cover: none` on a slot a
  `testing.openqa.install` job ran on (read from its
  `<distri>_<version>_<arch>[_<flavor>]` scenario) while the reason names
  none of its ids, so a report that was clean may now count a warning
  (a warning still does not fail `report_check`).
  The MCP tool's schema is unchanged; its findings may carry the new codes.
- Filing a bug refuses a placeholder id such as `bsc#pending`, `bsc#TBD` or
  `bsc#0`: after `bsc#`, `bnc#` or `boo#` only a bug number (no leading zero)
  is accepted, after `jsc#` or `ijsc#` only a Jira key such as `PED-1234`.
  The refusal names the id. It applies to `report_new_issue_write`, to a
  `report_section_write` of `new_issues` that adds a bug, and to filing a bug
  in the `edit` report editor; a bug already in the report, placeholder or
  not, can still be retitled and deleted. **MCP schema note:** no tool
  schema changed.
- `[obs] request_timeout` defaults to 600 s (was 180 s), so a review
  accept/decline that timed out after the 120 s `write_timeout` has room to
  be read back and resent. The budget is still checked only between calls,
  so other OBS operations, which finish in a few calls, are unaffected.
- `report_check`'s `unshown-script` covers compiled sources: a file under
  `/tmp/` or `/var/tmp/` given to `cc`, `gcc`, `g++`, `c++`, `clang`,
  `clang++`, `gfortran` or `gccgo`, each also with a `-<n>` version suffix
  such as `gcc-7` (not a tool such as `gcc-ar`), is a source the report owes,
  never the `-o`/`--output` output, a redirection's target, nor the value of
  an option such as `-I`, `-L`, `-D`, `--sysroot` or `-T` (a header `-include`
  pulls in is owed), and a program a quoted compile built owes only its
  sources; a wrapped (`time`, `ccache`) or cross-prefixed compiler is
  not recognised. Such a run in a reproducer, the comment of an issue whose
  `reproducer` is true or that the tester filed, is the new
  `reproducer-unshown` **error** instead, one finding per file. A reproducer
  attached with `report_artifact_put` shows a source: on the server copy a
  `reproducers__` upload of that basename, on the local copy the copy the
  command keeps in `results/`, so an upload made from another machine counts
  on the server copy only. Both messages name `report_artifact_put`, and on
  the local copy say that an attachment stored from another machine is seen
  only with `--source server`. `commit` never refuses on the error and counts
  it in its line; `approve`'s `[report] approve_check` gate does not run these
  rules.
- On a Gitea-workflow (SLFO) update `show_diff` and `analyze_diff` follow the
  product pull request to the package pull requests it bumps or adds: each
  submodule the product diff moves is matched to the `PR: pool/<repo>!<n>`
  line of the product pull request's description (of several such lines, the
  first that passes; a repeated line counts once and at most 4 per package are
  asked for, the next 10 named and the rest counted), and that pull request's
  diff is read when its
  head (or merge commit) is the commit the submodule moves to and its
  `merge_base` the commit it moves from. A `PR:` line outside `pool/` is not
  followed, and at most 32 packages and 64 MiB of package diffs are read (a
  diff larger than what is left is named, not read; the text shown is built
  from them and can be larger). `show_diff` shows the product diff, then each
  package diff under a `==== pool/<repo>!<n> ====` line; `analyze_diff`
  reports on each package diff as on an OBS `source.diff` (archives, patches,
  version changes, changelog references) under `Source diff analysis of
  pool/<repo>!<n>:`. A package with no such line, at or based on another
  commit, not found, not readable or past those bounds, and a submodule the
  product diff changes in another shape, is named first on a `warning: the
  source of <package> was not reviewed: <why>` line. Both commands fail when
  no package diff was read (`no package source was reviewed: …`), and succeed,
  repeating those warnings last, when some were. A cancel stops between
  package pull requests and names the diffs read. With a report document the
  product diff is read live on every run (and still written to `source.diff`,
  with a warning when it cannot be), falling back to that file with a `may be
  stale` warning when the live read fails; a report without one reads its
  checkout's `source.diff` and names that file when a package pull request has
  moved past it. **MCP note:** both tools' descriptions changed with their
  help text; no property changed (#893).
- `export` prints `commit`'s `report_check: <n> errors, <m> warnings` line
  for the document as exported (or `report_check: could not run (<why>)`),
  before its other summary lines, and still succeeds whatever it counts.
  **MCP note:** the `export` result gains that line.
- `report_check` fails when the copy it checked owes an error: it still
  prints the whole report (or the whole `--json` object) first, then fails
  with `report_check: the copy checked owes <n> errors`. Warnings and notes
  alone keep it successful. Before, it succeeded whenever it ran. **MCP
  note:** such a `report_check` call is now an error result whose text is the
  report followed by that line; with `json` the object comes first, whole,
  and the line follows it.
- `regenerate` and template loads notice a finished TeReGen job sooner: they
  poll after 1 s, 2 s and 4 s, then every 5 s as before. The 600 s limit is
  unchanged.
- `uninstall` now runs the removal guard on transactional hosts (SL Micro,
  transactional SLES 16) too: a `zypper -x -n --no-refresh rm --dry-run` on
  the booted root, run only when the booted snapshot is the btrfs default one,
  so a removal that would take a protected package is refused there as
  elsewhere. When another snapshot is the default or the check cannot be read,
  the host runs unchecked and the reply says why, as `<host>: <reason>, so
  what the transaction removes was not checked`. **MCP note:** the `uninstall`
  result can now fail a transactional host by name, and carries the new
  unchecked reasons (#877).
- `review_state` judges an SLFO pull request's base branch: for
  `SUSE:SLFO:<codestream>:<n>` it must be `slfo-<codestream>`. Any other
  branch, or none, is a `gitea` failure under the table (`pull request <n>'s
  base branch is <actual>, not slfo-<codestream>`), the row's cells are `?`
  and the command fails. A bare pull request URL names no RRID, so its base
  branch is still only shown. `updates --live` reads its SLFO rows the same
  way, so it lists such a row with `?` under "could not read". **MCP note:**
  the tools' results change as described; their schemas do not.
- `mtui-mcp --transport http` advertises protocol revisions up to 2026-07-28
  instead of declining it, and a stateless request (one that carries its own
  `_meta` and no `Mcp-Session-Id`, at any version) that names no session is
  refused with a tool error pointing at `session_open`. Before, such a request
  was served on a throwaway session, so a loaded template, connected hosts and
  background jobs were gone by the next call. On stateless HTTP a client that
  drops the response stream cancels the call; run long work with
  `background=true`.
- The MCP `core` profile includes `set_workflow`: `approve`'s refusal under
  `[report] approve_check` names it as the way to judge a report under
  another workflow.
- `approve` can refuse a report that still owes something: with the new config
  key `[report] approve_check = true` (off by default; `config set
  report_approve_check true`) it refuses while TeReGen's copy of the report
  document has a `report_check` error, naming up to five findings, and posts
  nothing. A missing `testing` section names the workflow it was judged under
  and `set_workflow`; a copy without `review` says to regenerate the document
  or report it to TeReGen, since `commit` cannot add the section. It checks
  the document the verdict gate already reads, on OBS and Gitea, so no extra
  request is made; warnings never refuse, `reject` is unchanged, and a Product
  Increment is not checked. With the key off `approve` behaves as before.
- `commit` prints `report_check: <n> errors, <m> warnings` (plural nouns at
  any count) after the document is stored, from the same check as
  `report_check` on the committed document; it never refuses on them. When
  the check cannot run the line says `report_check: could not run (…)`
  instead. MCP clients see the extra line in the `commit` result.
- `openqa_jobs` ends each red row (the rows `--failed` keeps) with the names of
  the job's failed modules, at most five and `+N` for the rest, read from the
  job listing it already fetches, so it makes no extra request. A red job with
  no failed module shows openQA's `reason`, `no failed module; openQA gives no
  reason` when the listing gives it empty, or `no failed module (reason not in
  the listing)` when the listing has none; a job the listing gives no module
  list for says its failed modules are `unknown`. Module names (cut at 80
  characters, `?` when unnamed) and reasons (cut at 200) are printed without
  control or bidi characters. Passing and pending rows are unchanged (#904).
  **MCP note:** no schema change; the `openqa_jobs` result's red rows are
  longer.
- `show_diff` and `analyze_diff` show the characters a source diff can hide its
  intent behind (bidirectional overrides, isolates and marks, zero-width
  characters, the BOM, Unicode tag characters, and control characters other than
  a tab and a line-final carriage return) as `<U+XXXX>`, in the REPL and over
  MCP alike, instead of passing them on unseen or, in the REPL pager, dropping
  them or letting an escape sequence swallow the text after them; output lines
  call them hidden characters. A `<` that starts a literal `<U+` in the diff is
  written as `<U+003C>`, so every `<U+XXXX>` in the output stands for one
  character of the diff; whenever one is, both commands say so, even in a diff
  with no hidden character (`show_diff` then prints a `note:` line, first and
  last, and claims no count). `show_diff` puts a `warning:` line with the count
  before the diff, so it survives an MCP reply cut at `[mcp] max_output_bytes`
  and a pager quit early, and ends with one that also names the first five diff
  lines holding one (numbered in the diff, not in the output); on a
  Gitea-workflow update the count line follows the `warning:` line saying the
  source was not reviewed, which stays first, and the product diff is revealed
  the same way before the command fails. `analyze_diff` reports the count and
  first diff lines per section, the text it quotes from the diff is revealed the
  same way, and its findings are unchanged: it still parses the diff as it is;
  on a Gitea-workflow update it still refuses before fetching anything. A clean
  diff prints none of this (#894). **MCP schema note:** `show_diff`'s
  description now also says invisible and control characters are written as
  `<U+XXXX>`; its schema does not change.
- The built-in default for `[qem_dashboard] api` is now
  `https://dashboard.qam.suse.de/api` instead of the plain `http://` URL, so
  dashboard reads are encrypted and, unless `ssl_verify = false`, the reply is
  authenticated against the trust store `ssl_verify` selects. Where that store
  lacks the dashboard's issuing CA (a custom bundle in `ssl_verify`, or a host
  without it), dashboard reads now fail with a certificate error until the CA
  is added or `api` is set. A config that sets the `http://` URL explicitly
  keeps using it.
- The `checkers` MCP tool is advertised read-only (`readOnlyHint: true`): it
  only reads TeReGen. As for every read-only tool, the audit log keeps its
  outcome record but no longer writes a pre-dispatch `intent` record for it.
  **MCP schema note:** `checkers`' `readOnlyHint` changes from false to true.
- `list_refhosts --pool` labels the slot of a host with no product version
  `sles x86_64` instead of `sles- x86_64`: the trailing hyphen is gone.
- `list_refhosts --testplatform` refuses a query that requests no slot — no
  `arch=[…]` segment, one that does not parse, or an empty arch in it
  (`arch=[]`, `arch=[x86_64,]`, which matched every arch) — with the reason,
  instead of printing `no refhosts match` or hosts of arches nobody asked for.
  **MCP note:** the `list_refhosts` tool returns that refusal as an error; its
  schema is unchanged.
- On a Gitea-workflow (SLFO) update the only diff mtui fetches is the product
  pull request's, which carries no package's spec or changelog; mtui does not
  follow it to the package pull requests. `analyze_diff` now fails there, where
  it printed `No spec mentioned in source.diff` and exited 0, with `the source
  of <packages> was not reviewed: only the product pull request <url> was read,
  not the package pull requests`, without fetching the diff (so without asking
  for a Gitea token). `show_diff` still shows the product diff, under that line
  as a `warning:`, and then fails with the same message. Over MCP both are
  error results, which still carry the output printed before the error. OBS
  updates are unchanged: `analyze_diff` on an OBS `source.diff` without a spec
  section still prints `No spec mentioned in source.diff` and succeeds. The two
  commands' descriptions (help and MCP tool descriptions) now name both
  workflows (#893).
- mtui now names what it ignores in its config: each key or table of an
  `mtui.toml` that no option reads (by file, table and key, never its value;
  at most 20 per file, the rest counted), and an existing `~/.mtuirc` when no
  TOML file was loaded. They are logged at `WARN` once at start-up and printed
  as `note:` lines at the top of `config show` (REPL) and `config_show` (MCP,
  with paths under the home directory shown as `~/…`). Files with such keys
  still load as before (#899).
- After an OBS approval (maintenance and PI), `approve` reads the request again
  and names each QA group review still open on it as
  `still open: review by group <group>`, an automation group's (`qam-auto`,
  `qam-openqa`) as `still open: review by group <group> (automated)`, and the
  acting user's own as `still open: review by user <user>` (at most ten, then a
  count). Only when none is open does it print
  `no QA review left open on <rrid>`. If that read fails it prints
  `approved <rrid>; could not re-read its reviews (<cause>), check them` and
  still succeeds. The reply is text only, on MCP too: there is no structured
  `open_reviews` field. The Gitea path is unchanged (#898).
- `run`'s description (its help and its MCP tool description) now says that
  package transactions belong in `install`/`uninstall`, where the removal check
  applies (#873).
- `updates` refuses `--assignee`, `--mine` and `--all-assignees`, and an
  assignment-derived `-F` field, with any `--status` other than `testing`,
  `--status all` included, before a query is sent. The assignment flags with
  any such status, and the field with a named one, used to list the testing
  queue and now fail; the field with `--status all` was already refused, and
  only its message changed. 26.4.1 shipped this refusal but listed it under
  Fixed, together with the wrong-queue fix it belongs to.
- Two changes that 26.4.1 shipped without a note. `regenerate` counts any 2xx
  reply from TeReGen as an enqueued job, whatever its body: a 2xx whose JSON
  body carried an `error` key, or a non-`202` 2xx without a JSON object body,
  was read as a refusal. Library: `mtui_datasources::RegenOutcome` has a new
  public field, `failed` (a request TeReGen answered with an error status
  other than 409), so code building it with a struct literal must name it or
  use `..Default::default()`.
- `openqa_overview` and `export` fetch the openQA job-group list once per
  session and openQA URL and reuse it for 10 minutes, where each call fetched
  it again. A job group created on openQA inside that window shows as a
  `missing` row ("no openQA job group found for version …") until the list
  expires; restart mtui or open a new MCP session to see it at once.
- `downgrade` rolls each host back in one transaction over exactly the
  packages its dry run judged, instead of one zypper transaction per package,
  and without `--force-resolution`: a rollback the solver cannot resolve
  without removing a package now fails before anything changes, as `<host>:
  the rollback's dry run stops at a dependency problem that only
  --force-resolution resolves …`. `--allow-removal` skips the dry run and puts
  `--force-resolution` back. A non-transactional host whose downgrade exits
  with an error status now fails the command (`downgrade command failed`)
  instead of passing. A cancel now stops `downgrade` before its transaction on
  every host, transactional ones included, and is reported as a cancel rather
  than as `downgrade not completed` on a loaded update. The automatic rollback
  of a failed `update` runs the same single transaction.
  **MCP schema note:** the description of `downgrade`'s `allow_removal`
  changes; no property is added or removed.

### Removed

- MCP: the tool-call keys that 26.4 dropped from the schemas are now refused
  as `unknown argument(s): …` instead of being ignored with a server-log
  warning: `template` and `all_templates` on `unload`, `list_templates`,
  `list_refhosts`, `updates`, `whoami` and `set_log_level`; `all_templates` on
  `regenerate`; `url_openqa`, `url_dashboard_qam`, `url_qam`, `test_pattern`
  and `no_fetch` on `openqa_overview`; `url_openqa` and `url_dashboard_qam` on
  `openqa_jobs`. **MCP schema note:** no schema changes; a call that still
  sends one of these keys now fails.

### Fixed

- `unlock` and `lock` name the disabled hosts given with `-t` in a line
  `skipped disabled: <hosts>`. They skip a disabled host, but said nothing, so
  `unlock --force -t <host>` read as if the lock was gone while it was still
  there. A skipped host does not fail the call, and without `-t` they still leave
  disabled hosts out without a line. `unlock --expired`, which checks such a host
  too, is unchanged (#1347). **MCP note:** no schema change.
- A reservation (`lock -c`) or a Product Increment's testing lock is put back
  after a reboot outside mtui. The reboot removes the lock file, and the next
  `run`, `set_repo`, `update`, `prepare`, `downgrade`, `install` or
  `uninstall` took a lock of its own instead and released it at its end, so
  the host was free for others without a word. The next of these commands, or a
  `lock` without a comment, now restores the reservation with its comment and
  logs a warning, because others could lock the host in the meantime; when it
  cannot, the one after it tries again. This also undoes an `unlock --force` by
  another user, template or MCP session: a forced removal of a reservation lasts
  only until the owner's next operation, and the owner's `unlock` or end of
  session gives the reservation up. A plain `unlock` that finds another owner's
  lock in its place now also forgets the reservation, so that it does not come
  back later (#1341).
- When an operation lock does not release, the advice of `run`, `lock`,
  `set_repo`, `update`, `prepare`, `downgrade`, `install` and `uninstall` is now
  to retry `unlock -t <host>`, for each host named. It was to retry `unlock`,
  which acts on every enabled host of the template and so also removed the
  reservations and testing locks this session held on the others (#1322).
- The reply to a forced `job_cancel`, and the error of a call that was aborted by
  force, now say that `unlock --force` without `-t` releases every enabled host
  of its template. They said the whole group of every loaded template, but the
  call acts on one template unless `all_templates=true` is passed, is refused when
  several are loaded and none is named, and skips disabled hosts (#1345).
- A second Ctrl-C while a command runs now says that pool claims, not only
  operation locks, may remain on the update's hosts, and how to release them
  (`unlock -t <host> --pool`). Such an exit skips the teardown that releases
  the claims of the loaded updates. The notice of the first Ctrl-C names them
  too (#1336).
- The warning about an operation lock or pool claim left on a host by
  `remove_host`, `unload`, `quit` or a reload now names the host in the command
  that removes it, `unlock -t <host> -f` (`unlock -t <host> -p -f`), and says
  that the host has to be attached first, by `add_host -t <host>` with no update
  loaded. The errors of a forced exit (a second Ctrl-C) now do the same, with
  `<host>` to fill in.
  Without `-t`, `unlock -f` removes the operation locks, and `unlock -f -p` the
  pool claims, of every enabled host of the template, those of other testers
  too (#1332).
- Advice to remove one host's lock by force now names the host, as in
  `unlock -t <host> --force` (`unlock -t <host> --pool --force` for a pool
  claim). Without `-t` the command removes the operation locks, or the pool
  claims, of every enabled host of the template, those of other testers too.
  This changes the error for an empty or damaged lock or claim file and the
  line of `unlock` for a host this session has not locked (#1328).
- After a forced abort, by a `job_cancel` or a cancelled call past its grace or
  a panic, one host that does not finish releasing its operation lock in time no
  longer hides the others. The whole template was reported as `lock state
  unknown on <rrid>`, also where most of its hosts had been unlocked, or their
  release had failed. The reply now reports the hosts that finished and names
  the others: `lock state unknown on <host> of <rrid>`, or `lock state unknown on
  <host>, attached with no report loaded`. Its advice is now `unlock -t <host>`,
  as `unlock` alone also removes the reservations and testing locks of every
  other host, and it says so (#1318).
- A host that an `update`, `prepare`, `downgrade`, `install` or `uninstall`
  was never sent to, because mtui could not reconnect to it, no longer gets a
  row for that command in its history when it answers again by the time the
  rows are written. `list_history` then showed a command that never ran there.
  Where the command may have reached the host, as after a lost session or a
  timeout, the row is still written (#1330).
- With two sessions of one process on the same Product Increment, an operation
  lock that a cut-off `add_host` of one session left on a host made `update`
  and the other operations refuse in the session that attached the host since.
  The first session's next `add_host` left the lock there, and so did its
  `unload`. Both now remove it, if the host answers, and leave the pool claim
  to the other session. That session does not take a testing lock of its own on
  the host afterwards (#1298).
- The package version query no longer depends on the host's locale. On a
  host whose system language rpm has a translation for, such as French or
  Czech, a package that is not installed was reported as `not checked`
  (#1285).
- On Ubuntu hosts a package that was removed but not purged is no longer
  reported as installed in its old version (#1285).
- The package commands of `prepare`, `update`, `install`, `uninstall` and
  `downgrade`, their dry runs and the reset of a staged snapshot now run under
  `LC_ALL=C`, as mtui looks for English messages in what they print. On a host
  with another system language a `prepare` that only skipped a repository
  failed, and an `install` could pass over an error printed with exit `0` or,
  on a transactional host, run although its dry run had stopped at a
  dependency problem. The logged commands now carry `LC_ALL=C`, and their
  output is in English; adding, removing and refreshing the test repositories
  is unchanged (#1306).
- An `update` aborted while its patch runs, by a `job_cancel` or a cancelled
  call past its grace, a panic or a server shutdown, is now recorded as one
  that may be partly applied, since the patch may finish on the host. `unload`
  and `remove_host` now refuse on such a host and name the update; before,
  nothing said that it may be on the host. A host whose
  turn had not come, or that mtui could not reconnect to, is not recorded
  (#1326). The abort still leaves no `update` row in the host's history, so a
  later session is warned only of what earlier rows record, such as its
  `prepare` (#1279).
- An `update`, `prepare`, `downgrade`, `install`, `uninstall`, `set_repo` or
  `remove_host` that is aborted mid-operation, by a `job_cancel` or a
  cancelled call past its grace, a panic or a server shutdown, no longer
  detaches the hosts of its template. They were gone from `list_hosts`, the
  operation locks and pool claims stayed on them, and the reply named no lock.
  The hosts now stay in the template, and their operation locks are released
  and named as for an aborted `run`; pool claims are kept, except that a
  shutdown releases them too. A cancelled `remove_host` can leave a host it
  was disconnecting listed, by then without its pool claim; run it again
  (#1268).
- `update`, `prepare`, `downgrade`, `install`, `uninstall` and `set_repo` with
  a `-t` host that is not connected no longer detach every host of the
  template. The command was refused, but the hosts were gone from
  `list_hosts`, their pool claims and reservations stayed on them, and
  `unload` neither released nor named them. It is now refused with the hosts
  left as they were (#1267).
- `update`, `prepare`, `downgrade`, `install`, `uninstall` and `set_repo` name
  each host whose operation lock did not release when they give up because
  another host could not be locked: ``Hosts locked: h2: held by alice since …;
  the operation lock did not release on h1: <reason> (check with `list_locks`
  and retry `unlock -t <host>` once the host is reachable)``. The reply named
  only the host that could not be locked, while the lock left on the other one
  could keep other testers off it. A lock file that a failed attempt left on the
  refused host itself and could not remove is named too, with how to remove it
  (#1271).
- The same commands no longer remove a commented lock (`lock -c`) that another
  template or session of the same mtui process holds on a host they refuse for
  it. That happened where mtui did not recognise the holder, for example a host
  attached under two names (#1271).
- `load_template` and `add_host` on a Product Increment now say when a host was
  attached without a confirmed testing lock, because someone else holds it or
  mtui could not write it: `warning: <host>: attached without a confirmed
  testing lock (<why>)`. The host was reported as attached like any other, and
  only the log hinted at it. The reply to a forced abort of such a call, whose
  own output is lost, names the host in the same words, and so does the reply to
  one that panics (#1310, #1338).
- `run` and `lock` release the operation lock on a host they report as failed
  to lock, where the lock file had been created before a later step failed,
  such as the write that finishes its lease. The lock stayed on the host
  without a word and could keep other testers off it. Where the release fails,
  the reply names it, for `run` as ``h1: lock FAILED (<error>; the operation
  lock did not release on h1: <reason> (check with `list_locks` and retry
  `unlock -t <host>` once the host is reachable))``. A lock held from before is
  kept. Where the creation itself gets no answer, an empty lock file can stay:
  the reply names it, with how to remove it, but gives only the error where the
  host cannot be read afterwards (#1288).
- `reboot` names each host that came back but on which it could not take a
  Product Increment's testing lock again where the session held no lock before
  the reboot: `h1: re-take of the operation lock (<comment>) failed; <reason>`.
  It said nothing before, also not when another tester held the host. A testing
  lock whose file was created but whose lease write then failed stays on the
  host, and a plain `unlock` releases it (#1288).
- A lock file whose line could not be written, for example on a full disk, no
  longer stays on the host. The file names no owner, so it kept every tester
  off the host, the mtui that made it included, until someone removed it by
  force or it was reaped as stale. mtui now removes the file it has just
  created, for the operation lock and the pool claim; when it cannot, the error
  says that the file may still be there and how to remove it. A file whose
  creation itself got no reply, or whose call was aborted meanwhile, can still
  stay. A lock or pool claim whose line was written, with only the reply lost,
  is now held when mtui can read the line back, instead of reported as failed.
  `add_host` gives the error after `pool claim failed`, and it and the `lock
  file … is invalid` error of a pool claim say how to reach a host that is not
  attached (#1290).
- `list_refhosts --free` no longer shows a host as free that another template or
  session of the same mtui process holds without a claim on the host itself,
  for example after `unlock --pool`: `add_host` refuses it. It now counts as
  pool-claimed, in the table (`pool <RRID> held by this mtui process`, with
  `another session's <RRID>` for a template of another session), in
  `--summary`'s counts and verdict, and for `--mine`; with `--json`, `pool` is
  the holding RRID and `pool_holder` has `this_process: true` and `since:
  "unknown"`, whichever session holds the host. A host your own template holds
  this way shows as taken too, as it does with its claim file, although that
  template has it attached and can go on using it. `report_check` judges a `Not
  on host:` line's `busy` the same way, except that an in-process claim of the
  report's own template does not count.
  **MCP note:** no key is added or removed (#1311).
- `add_host` says when a template of the same mtui process holds the host, where
  `unlock --pool` does not free it: `claimed by <RRID> in this mtui process,
  freed by remove_host or unload there`, and `all <n> candidates claimed in this
  mtui process (…)` for a slot. A template of another session reads `another
  session's <RRID>`, as it can be the caller's own update. Before, neither said
  so, and with `-t` it read the same as a claim found on the host (#1311).
- `list_history -e uninstall` lists the `uninstall-sent` and `uninstall` rows
  of a host's history; the value was refused, so they showed only in an
  unfiltered listing. **MCP schema note:** the `event` enum of `list_history`
  gains `uninstall` (#1258).
- The MCP audit record no longer keeps the password in, for example,
  `<ESC>[31mhttps://a\x@<ESC>[?/user:password@host/p`, where a colour code or
  an invisible character stands right before a URL or in its scheme, and a
  `/`, `?`, `#` or whitespace that is not shown stands before a later `@`. The
  first of the two masks took the `://` with it, so the second one found no
  URL. It now reads on from a `***` too, also from one that a client sent, and
  where such a hidden character stands between it and a later `@` or `***`,
  writes the count of words removed in its place. A password can still stay
  where the first mask took the start or the end of an escape sequence
  (#1254).
- A masked URL no longer names a host it does not point at where a `\`
  stands before its `@`: `https://attacker.example\x@good.example/p` was shown
  as `https://***@good.example/p`, while a URL parser reads `attacker.example`
  and a shell that unquotes the `\` reads `good.example`. It is now shown as
  `https://***/p` in the build-check log URL, host command logs, the stored
  host log, cleaned output and the MCP audit record, there with the count of
  words removed where that is written. Text joined to the host, such as a
  command, can stay, and so can the host or part of it where the host is
  quoted, or where an escape sequence or whitespace stands in the URL or right
  before it or its `://`. The build-check log URL also keeps
  `https:attacker.example/x@good.example`, which holds no credentials, as it
  is; it was shown as `***@good.example` (#1239).
- An `install` that is aborted while its command runs, by a `job_cancel` or a
  cancelled call past its grace, a panic or a server shutdown, or that fails
  but may have installed something (a lost session, a timeout, a failed
  commit), now has its packages recorded, so `remove_host`, `unload` and the
  other teardowns warn that `install` ran for them, as after a completed one.
  Before, such a host was let go without a word. An `install` whose exit code
  or output shows that it installed nothing, such as for a package not found,
  is still not recorded, nor is one that was never sent to the host, because
  mtui could not reconnect to it or the abort came before its turn (#1299,
  #1326).
- `run` names each host whose operation lock did not release, after the
  command or when it gives up because another host could not be locked:
  ``the run operation lock did not release on <host>: <reason> (check with
  `list_locks` and retry `unlock -t <host>` once the host is reachable)``. The
  reply said nothing before, while the lock could keep other testers off the host.
  Whether `run` succeeds does not change (#1262).
- `update`, `prepare`, `downgrade`, `install`, `uninstall` and `set_repo` say
  the same about each host they leave with their operation lock, also when
  they fail or are cancelled: `set_repo` on a line of its own, the others as
  a degradation, which their `completed on` line counts. Where another host
  could not be locked, the error still names it instead. Before, the reply
  said so only where another host could not be locked, or for the repository
  cleanup at the end of an `update`; everything else was only in the log. A
  lock that a later step of the same `update` got off the host is not reported
  as left behind, though the error of a step in between may still mention it.
  Whether the command succeeds does not change (#1303).
- A URL password is no longer kept in clear in the test report's build-check
  log URL, host command logs or the stored host log where a terminal escape
  sequence in its user name or password, or right after `scheme://`, holds a
  `/`, `?` or `#`, such as `https://user:pa<ESC>[?mss@host/`: a terminal hides
  that sequence and shows `https://user:pass@host/`, and it is now masked as
  `https://***@host/`. A host command log also masks a URL with any other
  control character or escape sequence before its `@`, but a NUL or any
  whitespace (carriage return, form feed and Unicode spaces included) still
  ends the URL there, also inside such a sequence, and so does a `"` that
  closes a JSON string before colour codes. Only hidden whitespace right after
  the `://` does not, where a `/` or `\` is shown next, or where a hidden one
  follows it and the word shown next holds an `@`. A special scheme such as
  `https` right after an escape sequence is now found with an extra `/` after
  its `://` too (#1248).
- A credential in a URL with a `/` or `\` right after `scheme://`, such as
  `https:///user:password@host/p`, which a URL parser still reads as the
  userinfo, is no longer shown in clear in the test report's build-check log
  URL, the MCP audit record, host command logs, the stored host log or the
  REPL's paging: all after the scheme up to the last `@` of the authority
  that parser reads is masked. This holds too where an escape sequence or
  invisible character in the scheme, or right after its `://`, hides that
  shape from mtui but not from a terminal, and everywhere but in host
  command logs and the stored host log where one splits the `://` itself.
  The build-check log URL is also masked where a tab splits the `//` of any
  scheme a URL parser reads credentials of, such as
  `foo:/<tab>/user:password@host/`.
  In free text a URL still ends at whitespace, so one with a tab or newline
  in it, such as `HTTP://<tab>/user:password@host/p`, is not masked there
  (#1244).
- `downgrade` and the rollback of a failed `update` find the released version
  to go back to whatever the host's language. On a host set to a language such
  as Czech or French, the installed update could be taken for that version, so
  its packages were not downgraded (#1291).
- The REPL's question `command '…' timed out on <host>; keep waiting?` and the
  log lines written while a command runs on a host show the command as one
  clean line: terminal escapes, invisible characters, carriage returns and
  other control characters are dropped, a line feed, tab or Unicode line
  separator becomes a space, and the user name and password of a URL that an
  escape or invisible character hid from the masking are masked. An escape in
  the command acted on the terminal, and a line break split the question. The
  command that runs, the stored command log and the update checks' `command
  failed` lines are unchanged. MCP: the tool name in the
  `audit log: outcome record lost` warning is cleaned and masked the same way,
  and one cut at 1,024 characters now ends in `…[truncated]` (#1227).
- `downgrade`, and `update`'s automatic rollback, judge the removal of the
  update's repositories on a read-write host by the removal itself, not by the
  `zypper ref` that follows it. A failed refresh, such as one an unrelated
  broken repository causes, no longer fails a host whose rollback worked: it
  is a warning, and the host gets its `downgrade` history row and no longer
  counts as carrying the update. On any host, a refresh that exits 0 but
  writes to stderr, as `transactional-update` can, no longer fails the
  downgrade either. A failed removal that a working refresh hid now fails the
  host by name (`removing repo <url> failed; no downgrade was run`), and
  nothing is downgraded there, as the repository left behind could offer the
  update's own version (#1265).
- A URL from a document or a server is no longer shown with a host it does
  not have where a terminal escape sequence holds the `/`, `?`, `#` or `\`
  that ends its authority: `https://go<ESC>]/<BEL>od.example/p` was shown as
  `https://good.example/p`. The scheme and authority are now found as a URL
  parser finds them in the input, past leading controls and spaces, so a
  sequence that takes a scheme letter with it no longer changes them. Where
  one of these characters, or a character of the scheme, its `:` or the
  slashes after it, is dropped up to the end of the authority, or the text
  as shown reads another authority, only the URL's plain scheme, if any,
  and `***` are shown. A `file` URL is now read as a URL parser reads it:
  its authority follows exactly two `/` or `\` and ends at `\` too, so one
  with no `//` after its scheme or a `\` in its authority is masked as an
  `https` one is, while `file:///path` has an empty authority and is shown
  as before (#1241).
- MCP: `report_statistics_write` refuses a value with no part to store and
  none dropped, such as `{}` or `{"time": {}}`, with a text that says it is
  empty. The refusal ended in `fits: []`, which gave no reason. A value whose parts were all dropped is
  refused with their list as before (#1206). **MCP note:** no schema change.
- `unlock --pool` now says when a template loaded in the same mtui process, the
  sessions of one `mtui-mcp` server included, still holds the host: it removes
  the claim file on the host, but `add_host` from another template of that
  process stays refused until `remove_host` or `unload` there. The reply read
  only `pool claim removed`, and the documentation advised `unlock --pool
  --force` for that case too (#1295). **MCP note:** no schema change.
- `request_review` refuses before anything is posted to Slack while edits an
  earlier run saved wait to be restored or discarded, with the text that
  names `load_template --restore-uncommitted` and `--discard-authored`. It
  posted the message, warned that recording it failed and succeeded, so
  `approve` did not see the request and a re-run posted a second message.
  Only a minimal report with no tester content was refused before the post
  (#1211). **MCP note:** no schema change; the call now fails.
- `list_packages` no longer prints `not installed` for a package it got no
  usable answer for, such as after a lost link, a timeout, a query that failed
  without naming the package, a name given with its version (`bash-5.1`), or a
  version mtui cannot read: its state is now `not checked`. A host whose
  command ended without an exit code is also named in a
  `no complete answer from: <hosts>` line, since its output may be cut short.
  `list_versions` and `list_history` name such hosts the same way. Without any
  output from a host, `list_versions` left it out, and printed
  `No matching package versions found.` even if no host had answered, and
  `list_history` listed it like a host without history. The three commands
  still succeed (#1275).
- `list_bugs`, `updates` and `checkers` show text a server sent as clean
  lines. A line break in an issue title, in a field or review role of a
  queue row, or in a checker's run label, status or check name added a line
  that could pass for another row, and `list_bugs` and `updates` also passed
  terminal escapes on. Each value is now one line without escapes or
  invisible characters, cut at 300 characters (200 in `checkers` and in the
  fields `updates -F` reads from OBS); one of these from TeReGen that is not
  empty but has nothing printable in it is shown as `?`. `updates -F` also
  showed, as `Package-Streams`, `Issues` or `Comments`, text a queue row
  brought itself when its id could not be read, or under `--live` when OBS
  could not be read; that text is no longer shown, and a row with no usable
  id shows `-`. `updates --json` keeps each row's values as they came, and
  ordinary output prints as before (#1214). **MCP note:** no schema change.
- A host whose `/etc/products.d/baseproduct` is not a symlink, for example
  after the link was replaced by a copy of the product file, is handled like
  one without the link: mtui warns that it `is missing or not a symlink` and
  goes on with the base product `unknown`. The product read failed instead, so
  a connect dropped the host after its retries and `reload_products` reported
  it as failed and kept the products it had. While an update is loaded such a
  host is still not attached, now with the reason `base product unreadable
  (/etc/products.d/baseproduct is missing, dangling or not a symlink)`; a
  missing or dangling link gives the same new wording, also in the warning
  that a host's products differ from `refhosts.yml`. Any other error reading
  the link still fails the read (#1209).
- A Unicode line or paragraph separator (U+2028, U+2029) in server text that
  mtui logs with its line breaks written as `\n`, such as the reason TeReGen
  refused a regeneration, is now written as `\u{2028}` or `\u{2029}`: a log
  viewer that breaks the line there showed the rest as a record of its own
  (#1180).
- `--version` of a build from a git checkout names the new commit after a
  commit on the checked-out branch. It kept the one from before until the next
  branch switch or clean build.
- When `export` refuses because no selected host has recorded package versions,
  it names apart the disabled hosts that track packages of the update and gives
  the `set_host_state -t <host> enabled` command to run before `update`. It told
  the user to run `update` for them too, which leaves a disabled host out and
  fails with `No refhosts defined` when no selected host is enabled (#1213).
- A pointer TeReGen names when it refuses a document on `commit` as invalid
  stays on one line also when it holds a Unicode line or paragraph separator
  (U+2028, U+2029): each is shown as a space (#1157).
- MCP: `report_statistics_write` drops a list, or any other value that is no
  object, where the report schema asks for an object, and names it in
  `dropped` at its own pointer; what stands beside it is kept. A list was
  taken by position, so `{"time": {"wall": [5]}}` was stored as a `total` of
  5, and a number cost the whole part. A `null` inside a list is dropped and
  named too, and an item's pointer holds its place in the list as it was
  sent. A round of `tokens` whose `counts` was dropped is kept with empty
  `counts`. TeReGen's section is read the same way: `report_check` can show
  more `statistics-malformed` lines for it, and `commit` still sends such a
  value back as it came unless a part the client wrote or mtui measured
  replaces it (#1212). **MCP note:** no schema change.
- `lock -c` with a line break in the comment keeps the reservation. The next
  `run` or `update` used to remove the lock without a word, and the lease of
  such a lock was not renewed. White space at the end of the comment did the
  same on a host where mtui writes locks without a lease. Each newline is
  now written as a space and white space at the end is dropped, so a blank
  comment is the same as none; `lock` then says that it makes no reservation,
  unless an earlier one still stands on the host (#1263).
- `list_history` and `list_sessions` show the text a host sent as clean
  lines: a carriage return, terminal escape or invisible character in a
  history row or in the session probe's output is dropped, and a tab or
  Unicode line separator becomes a space. `list_history` cuts a row's user
  at 80 characters and its event at 8,192, and counts the rows a host
  sends beyond the 50 (10 from three hosts on) it was asked for as
  `(rows not shown: N)`; a row is still skipped when its timestamp as read
  does not parse. `list_sessions` cuts each line at 300 characters and
  shows 100 lines, then `(lines not shown: N)`. Ordinary output prints as
  before (#1169). **MCP note:** no schema change.
- `list_metadata` shows each value as one clean line. A line break in a text
  of the report, such as the category, the packager or the reviewer, added a
  line that could pass for another field, and a terminal escape reached the
  terminal. Line feeds and tabs are now spaces, escapes, other control
  characters and invisible ones are dropped, and a value with nothing
  printable in it is shown as `?`. The category, rating, packager, reviewer,
  Slack review, product and test platform are cut at 300 characters; the
  repository, pull request, build check and test report URLs and the lists of
  packages, bugs and Jira issues are not cut, and the reason beside
  `Embargoed` is not either. A user name and password in those URLs are shown
  as `***`, and a carriage return in them is a space too, so no two parts of
  a link join into another. `--json` is unchanged, and other ordinary output prints as
  before (#1228). **MCP note:** no schema
  change.
- `list_history` names the disabled hosts it was to list in a last line,
  `skipped disabled: <hosts>`, and prints no header for them. The command
  never reached a disabled host, so it was listed with a header and no rows,
  like a host without history. It also counted towards the three hosts from
  which each is asked for 10 rows instead of 50; only enabled hosts count now
  (#1205). **MCP note:** no schema change.
- A background job whose command returns success within the one-second grace
  of `job_cancel` ends `done` with its output. It was recorded as
  `cancelled` and `job_result` said only that, so the reply of a cancelled
  `regenerate` or `request_review --watch` was lost, and so was that of an
  `update` that finished in that second. A job that fails in it, rather than
  stopping on the cancel, ends `failed` with its error; it was recorded as
  `cancelled` too. So does one that panics, unless releasing its locks outlasts
  that second. The reply of `job_cancel`, the audit record and the shutdown's
  log line follow the job's end too, and a shutdown now waits, within its
  `shutdown_timeout`, for a `job_cancel` under way, names its job and takes
  over the release of its locks. The reply to a forced abort no longer gives
  the length of the grace, which a shutdown cuts short.
  **MCP note:** a job being cancelled now stays `running`, and keeps its
  `max_active_jobs` slot, until it has stopped or is aborted, so `job_status`
  and `job_result` never show a final state that changes later, and a second
  `job_cancel` in that time answers `job <id> is already being cancelled`
  (#1266).
- When a host's SFTP subsystem dies or gets stuck while mtui reads the host's
  products on connect, the retry uses a new subsystem. The retries went back
  to the one that had just failed, so the host could be dropped although SSH
  was still up (#1186).
- A reference host that accepts SSH but whose products or root mode cannot be
  read is no longer reported as `unreachable`. `add_host` gives its reason as
  `products unreadable: <error>`, the error as one clean line cut at 300
  characters, and `load_template`, which printed nothing for it, prints
  `skipped <host>: products unreadable: <error>`. The error of a file that
  cannot be read or parsed now names the host and the file, also in
  `reload_products`' `reload failed (...)` line. A host that cannot be
  connected, or whose connection is down when the last try fails, is still
  `unreachable`; one whose reads time out on a connection that is still open
  is `products unreadable`, as it may be only its SFTP server that hangs
  (#1185).
- After `reload_products` gives up on a host whose SFTP subsystem hangs
  (`reload not completed within 45s`), the next SFTP request to that host uses
  a new subsystem. The hung one was kept, so each further `reload_products`
  could fail the same way. The same holds for other commands cut off during
  an SFTP request. When the server closes the subsystem between `unlock`'s
  read of a lock file and its removal, the removal still fails, but the closed
  subsystem is no longer kept: the next request, such as that of a second
  `unlock`, opens a new one instead of failing on the closed one first (#1210).
- Only a base product file that does not exist is taken for a dangling
  `baseproduct` link. Any other error opening or reading it was logged as one
  too, and after a permission error or a failed read the host was read with a
  base product that has no version or arch. Such an error now fails the read,
  as it does for an addon's product file. A connect tries the read up to four
  times and, if no try succeeds, logs the error and drops the host, also when
  no update is loaded. With an update loaded, a host read without a version
  was refused before too, as `base product unreadable (...)`; now `add_host`
  and `load_template` give its reason as `products unreadable: <error>`.
  `reload_products` reports the host as failed and keeps its previous
  products (#1174).
- The upload warnings `could not read the advertised SFTP limits (...)` and
  `uploaded, but the empty staging directory remains: ...` show the SFTP
  server's error as one clean line cut at 80 characters. A line break or
  bidirectional control in it reached the log as it came, with no limit on the
  length. The second warning's `dir` is cleaned the same way but not cut; with
  a relative destination it starts with the directory the server names, and a
  terminal escape in it reached the log too. An ordinary error of up to 80
  characters logs as before (#1192).
- One broken repository on one read-write host no longer ends `prepare`, and
  the prepare that starts a default `update`, for the whole group. When the
  update's repository was added or removed and only the `zypper ref` after it
  failed, the host goes on with its peers, and the result names it with
  `repository refresh failed on <host> …`: its metadata may be stale, after an
  add also that of the update's repository. A repository that could not be
  added or removed, and a failed refresh on a host with a read-only root,
  still end the prepare (#1282).
- After an `update`, a host whose test repository was removed but whose
  refresh then failed is reported as that, no longer as `failed to remove the
  test update repo` with the advice to run `set_repo --remove`, which failed
  again on the same refresh. On a read-only root where a `--newpackage` step
  failed before it, the line adds that a snapshot staged earlier could still
  have the repositories (#1282).
- `update` says when it could not undo its repository add on a read-write
  host it left out (`undoing the add failed too (…)`), and on any host when it
  stopped before the patch, such as on a cancel, and names the hosts that may
  still have the update's repositories. When it stopped there and the undo
  failed on a read-only root, it now also runs `transactional-update -n
  rollback`, so the snapshot staged with the repositories is not left as the
  default (#1282).
- `upload to ... refused on ...` shows the directory it names as clean text:
  without terminal escapes and other control or invisible characters, and with
  a space for a line break. With a relative destination that directory starts
  with the one the host's SFTP server names, and the REPL's `put` printed it
  as it came. The error does not cut the directory, but MCP `put` still cuts a
  host's whole error at 2000 characters, so a very long directory can push the
  reason past the cut. An ordinary path prints as before (#1187).
- A package version a host reports, and the version the loaded report requires,
  is shown as one clean line cut at 300 characters and marked `…[truncated]`
  in `list_packages` (also with `-w`, whose product headers are cut at 80
  characters), in the package check's log lines and the version findings of
  `update`, in the packages `downgrade` logs as not rolled back, and in the
  required versions `reload_products` names: a terminal
  escape, other control character or invisible format character in it is
  dropped, a line break or tab becomes a space, and a version with nothing left
  is shown as `(unprintable)`, and so, except in the `-w` listing, is a
  version with an empty version part (`-1`). Versions are still compared as
  read, so one that only prints like the update's
  version can read `too recent`. `export` leaves a host's version that holds
  such a character, is longer than 300 characters, or has an empty version
  part, out of `testing.install.checks`, prints a `WARNING:` line naming
  the host and its packages with such a version, and records the host as
  undecided, or as `FAILED` when a version did not rise, instead of `PASSED`.
  Ordinary versions print and export as before (#1191). **MCP note:** no
  schema change.
- `report_check` no longer says the update added a package that a
  `testing.install.checks` row which is not `PASSED` has in `after` but not in
  `before`, unless a `PASSED` row of the host has it so too: `export` also
  leaves a version it could not record out of such a row. For such a package
  `leftover-unchecked` asks no proof that it is gone, and
  `rollback-incomplete` names it only when it is shown at or above the version
  in `after` and, unless another row shows that the update raised it, says
  that the row has no earlier version. For a host that quotes a rollback and a
  cleanup, `rollback-unshown` now names the packages that such a row has in
  `before`, no row of the host has in `after` and no `PASSED` row of the host
  has in `before`, as their rollback is not judged. `PASSED` rows are judged as
  before (#1202). **MCP note:** no schema change.
- An `sftp error on <host>: ...` message shows its reason as one clean line
  cut at 300 characters. The reason can be the text the host's SFTP server
  sent with a status, and a line break, terminal escape or bidirectional
  control in it could add a line to the output or drive the terminal, as in
  `reload_products`' `reload failed (...)` line and the connect warning.
  Where the reason names a local file of `get` or `put`, the cause now comes
  before the path (`read failed: No such file or directory (os error 2):
  <path>`), so the cut takes the end of a long path and not the cause. The
  cause in `write failed: ...` can be the text the server sent with a failing
  read; it is cut at 80 characters on its own, so the path still follows it.
  A remote file without a size is refused as `refusing an unbounded read:
  server reported no size for <path>`. `unsafe SFTP entry name from ...`
  shows the first 300 characters of the name, an upload refusal the first
  80 of an unexpected `id -u` output and `got weird format in lockfile: bad
  pid ...`, an error no command prints, the first 24 of the pid. They are
  escaped as before, so the shown text can be longer than that. The `upload
  to ... failed` and `... may or may not have been published` errors are
  covered by the next entry (#1170).
- `upload to ... failed on ...` and `upload to ... may or may not have been
  published` show each SFTP error in their reason as clean text cut at 80
  characters: without terminal escapes and other control or invisible
  characters, and with a space for a line break. The text of a status comes
  from the host's SFTP server and was printed as it came. The directories the
  reason names, also those of staging files left behind, are cleaned the same
  way but not cut. MCP `put` now cuts a host's error at 2000 characters, not at
  200, which could drop the staging files even under a short path; a very long
  path can still push them past the cut. An upload to a relative destination
  fails when the server names a start directory longer than 4096 bytes (#1173).
- An `add_host` without `-t` that was cut off by a cancel no longer leaves its
  slots taken for served: the next one draws them again instead of printing
  `no reference hosts resolved/connected` with no reason, until `unload`
  (#1272).
- A cancel during `add_host`, or during the autoconnect of `load_template`, no
  longer leaves pool claims and Product Increment locks on hosts that had
  connected but were not attached yet. A host is attached as soon as it is
  ready, and the locks of one that is not are removed at once or, where that
  fails, by the next `add_host` or the teardown of the template. `unload`
  counts the ones still running when their time was up as `<n> lock release
  unfinished`, which read `pool-claim release unfinished` before, and the ones
  that failed, if any, as `<n> lock release failed`; its `<n> failed` is now
  `<n> failed to disconnect`. The log says
  `remote lock release on <host> failed`, or `did not succeed within <n> seconds`
  where it was still running when its time was up; for a pool claim that had not
  finished it read `pool-claim release on <host> unfinished after <n> seconds`
  before (#1272, #1324, #1345).
- `add_host` and the autoconnect of `load_template` now stop at a cancel, the
  REPL's Ctrl-C included, and end as cancelled, saying which hosts were added
  or how many are connected. A host whose locks are being taken finishes that
  first, which on a Product Increment can last as long as `[lock] wait` while
  someone else holds its operation lock. An `add_host` that does not stop
  within the grace of an MCP cancel is still aborted without that list; the
  reply then names the hosts left with a lock possibly written. A loaded
  template stays loaded (#1272).
- A Unicode line or paragraph separator (U+2028, U+2029) is now shown as a
  space, as a line break already was, in TeReGen's reason for rejecting an
  id, in the reason a template failed to load, in the refusal of a document
  `checkout` fetched, in a finding an `approve` refusal names, in the OBS
  group names an `assign` error lists, and in the project name a `reject`
  error repeats in its note on the reject reason. In the error of a failed
  TeReGen lookup in `checkers` and `updates`, a line break or tab becomes a
  space too (#1176).
- The user and comment in a host's lock file are shown as one clean line each,
  the user cut at 80 characters and the comment at 300: in `list_locks`, in
  `list_refhosts --free`, in the messages and log lines that say who holds a
  host's operation lock or pool claim, and in the line `unlock --expired`
  removed. `list_versions` shows the package names and versions a host
  reports the same way, each cut at 300 characters. A terminal escape,
  carriage return or invisible character is dropped, and a tab or Unicode
  line separator becomes a space. White space around a lock's user or comment
  is dropped; a user that this leaves empty reads `an unknown owner`, and such
  a comment is left out. Who owns a lock and how versions sort are still
  decided by the text as read, and lock files are written as before.
  A `lock -c` comment has no length limit, so one longer than 300 characters
  now prints cut (#1177).
  **MCP note:** no schema change; in `list_refhosts --free --json`, `user`,
  `comment` and `pool` carry the shown text, so do not compare them to decide
  who owns a lock; `mine` still compares the user as read.
- The summary OBS sends with an error status is shown as one clean line, cut
  at 300 characters, in the error and in the logged warning: a line break or
  terminal escape in it could add a line or drive the terminal. The refusals
  of `assign`, `unassign` and `approve` clean the request id, and those for a
  group already accepted or held also the group, the reviewer and the date,
  each cut at 80 characters, except in the command such a refusal suggests
  (#1179).
- MCP: the audit record, in the file and over OTLP, now masks in most cases the
  user name and password of a URL that a terminal escape sequence, or a control
  or invisible character that mtui drops for display, hid from the masking;
  `docs/src/mcp.md` lists what is still missed. A URL that only the new mask
  finds is recorded as `https://<words redacted: N>@host`: everything from its
  `://` to the last `@` before the next whitespace, `/`, `?` or `#` that is
  shown is removed. Inside an escape sequence nothing is shown, so this can
  remove whole commands that ran, and `N` counts the words removed. The same
  mark stands for the userinfo of a URL that is not the first in its word.
  Argument names, the name of an unknown tool, `rrids`, `tracestate` and the
  `mtui.tool`, `mtui.template` and `mtui.job_id` attributes are now masked as
  argument values are; a name that this makes equal to another gets a number,
  as in `name (2)`. The arguments beside the content of `put` and of the tools
  that write to the report now follow the same size limits, and the same
  redaction of a secret-named argument, as those of any other tool (#1181).
- A terminal escape sequence or an invisible character in a URL no longer
  hides its user name and password from the masking where mtui itself logs
  or prints that URL (#1161).
- `prepare` no longer reports a host as failed when zypper ended with one of
  its informational exit codes (100-103, 106, 107, such as 107 for a failed
  package script) and wrote nothing else to stderr: the packages are
  installed, so the host counts as completed, as it does for `install`, and
  `update` no longer reports its own prepare as a host failure there. What
  zypper prints about a repository it had to skip does not fail the host
  either; it is reported as `zypper skipped repository <name> of <host> during
  the prepare because of an error, so nothing was installed from there`. On a
  host that completed, and on one whose `prepare` failed but may have
  installed something (a lost session, a timeout, a failed commit) or was
  aborted while it installed, the packages are now recorded (not for `prepare
  --installed`), so `remove_host` and `unload` refuse, and a teardown warns,
  until a completed `downgrade` or `uninstall` follows. A `prepare` whose exit
  code or output shows that it installed nothing, such as for a package not
  found or a locked update stack, is still not recorded, nor is one on a host
  whose turn had not come or that mtui could not reconnect to (#1326). A
  `downgrade` that finds a recorded package absent drops it from the record,
  except on a transactional or RHEL host or where its repository step or
  version probe failed. Transactional and RHEL hosts still count any exit code
  but 0 as a failure (#1280).
- A URL from a document or a server that holds a control or invisible
  character is no longer shown with the text after an `@` in its path,
  query or fragment as its host, for example in `show_update_repos`,
  `openqa_overview`, `openqa_jobs` and a failed repository removal. Where the text between a
  plain scheme at its start and its first `/`, `?` or `#` is not empty and
  all printable ASCII but `\`, only an `@` in that text ends userinfo, and
  a URL with no `@` there is shown filtered with its own host. Otherwise
  the last `@` of the URL ends userinfo, and where a `/`, `?`, `#` or `\`,
  even one an escape sequence hides, stands between the scheme and that
  `@`, only its plain scheme, if any, and `***` are shown (#1238).
- A URL without control or invisible characters is no longer shown with
  a host it is not fetched from. This covers an `http`, `https`, `ws`,
  `wss` or `ftp` URL with no `//` after its scheme, with an extra `/` after
  its `//`, or with a `\` in its authority, and any URL whose first `:`
  does not start its `://`. Such a URL is masked as one holding such a
  character is: where a `/`, `?`, `#` or `\` stands before the `@` that
  ends its userinfo, only its plain scheme, if any, and `***` are shown.
  `https:///user:password@host/` no longer shows its user name and
  password (#1239).
- A line of host output that `run` or `show_log` pages in the REPL, and the
  reason of a failed untracked list in `updates --live`, no longer show the
  user name and password of a URL that a terminal escape sequence, or a
  control or invisible character that mtui drops for display, hid from the
  masking, or whose `@` such a sequence took with it. A line or reason with
  anything so dropped is masked from each `://` to the last `@` before the
  next whitespace, `/`, `?` or `#` that is shown (#1167).
- A host's product name, version and arch are shown as one clean line in
  the host lines of `list_hosts`, `list_timeout`, `list_history`,
  `list_sessions`, `list_locks`, `list_versions` and `list_packages`, in
  `list_products` and `reload_products`, in the product-drift warning when a
  host is attached, in `install`'s `Missing Installer for ...` and
  `uninstall`'s `Missing Uninstaller for ...` error, and in the log lines
  naming a host's system or product, the warning about a dangling
  `baseproduct` link included. A line break or terminal escape in the host's
  product file or link could add a line to that output or drive the terminal;
  each field is cut at 80 characters, which `check_hosts` now applies to an
  unknown product's name too. Ordinary names print as before. The error for a
  product file that does not parse, or that is listed and cannot be found, is
  one clean line as well, with the file's text or path it quotes cut at 300
  characters; `reload_products` and the connect warning print it. Every
  `sftp path not found on …` and `sftp request timed out on …` error shows
  its path that way, whatever file it names (#1156).
- MCP: a command tool's `more than one template is loaded (…)` refusal names
  only tool arguments, and only those the refused call accepts. It ends `pass
  template=<RRID>`, plus `, or all_templates=true to run it on all N` where
  the call accepts that; it used to end `pass -T/--template <RRID>
  (template=<RRID> over MCP)` and to add `--all-templates` for every tool
  that declares it. `all_templates` is no longer offered to
  `report_artifact_put`, to `check_hosts`, `list_metadata`, `report_check`
  or `show_update_repos` with `json=true`, or to `show_log` with
  `timing=true`, which act on one template; nor is it offered to `commit`,
  `approve`, `reject`, `request_review` or `export` with `if_revision`. With
  `all_templates=true` those arguments are refused with `json reports one
  template; drop all_templates and pick one with template=<RRID>` (`timing
  reports …`, `if_revision names one template's document; …`). In the REPL
  the same refusals of `--json`, `--timing` and `report_artifact_put` now
  share one form, which `--if-revision` already had: `--json reports one
  template; drop --all-templates and pick one with -T`, `--timing reports
  one template; …` and `report_artifact_put attaches to one report; …`.
  `checkers` given `rrid` with `template` or `all_templates` answers `rrid
  names its own update; it takes no template or all_templates` over MCP. A
  background call refused because several templates are loaded offers
  `all_templates=true` by the same rule. A background `regenerate` with
  several templates loaded and neither `template` nor `rrid`, or naming a
  `template` that is not loaded, is refused with `not started: …` and no
  job id; so is a background `check_hosts` with `json=true` and
  `all_templates=true`, and a background `request_review` with
  `if_revision` and `all_templates=true`. **MCP schema note:**
  `regenerate`'s `rrid` description no longer says it defaults to the loaded
  template whatever is loaded: with several loaded, `template` must name it
  (#1146).
- A host's product name and version are shown as one clean line in `update`,
  `prepare` and `downgrade` errors, in `set_repo`'s per-host result and in the
  reason a connected host is unusable: a line break or terminal escape in the
  host's product file could add a line to the text or drive the terminal. A
  name, version or arch is cut at 80 characters (#1149).
- `downgrade` now fails on an enabled YUM host, naming it as not downgraded:
  with no version probe for `yum` no command was sent there, yet the run could
  still report success. The same holds for an enabled host mtui cannot
  classify, which has no downgrader. Other hosts in the group still roll back,
  and `update`'s automatic rollback likewise names a YUM host as not rolled
  back (#1138, #1143).
- `downgrade`'s error names a host whose version probe failed even when
  another host failed for a different reason; it used to name only the other
  host (#1143).
- MCP: with several templates loaded, `regenerate` called with neither
  `template=` nor an RRID is refused with `more than one template is loaded
  (…); pass template=<RRID>`, taking no template lock and not the session
  exclusively, instead of regenerating whichever template was active; if any
  other call is using the session at that instant, it waits for the session
  exclusively as before, and is then refused the same way, or with
  `session busy` if it does not get it. The `report_*` tools, `get` and `put`
  called with no `template=` are refused too before taking any template
  lock, instead of first waiting for any call running on the active template
  (#1139).
- `downgrade` on a report that names no package versions now fails, as
  `prepare` and `update` do. It used to log a warning, send no host a command
  and print `downgrade completed on <hosts>`, over MCP too.
- Rollback checks order blocks by start time and entry. Unstamped blocks
  precede stamped blocks and are ordered by entry number. Findings give each block's start time
  when it is recorded.
- Document-backed report links in `list_metadata`, `commit`, and OBS
  approve/decline comments use the document viewer; legacy report links and PI
  review comments retain their respective text-log views. Testreport and Build
  checks URLs trim trailing slashes from the configured reports base URL (#1120).
- `report_check` no longer reads a script run after `sh -c "cd DIR"` from
  `DIR`: a `cd` inside `sh -c`/`bash -c` ends with that script, and a
  `sudo cd` or `env cd` leaves the directory unknown.
- A password containing shell metacharacters such as `$`, `(`, `)`, `;` or
  `'` in a URL's userinfo is now masked in command text and output (command logs, the display, MCP
  replies and exported logs); it was shown in clear. An `@` later in the
  same whitespace-separated word is now read as userinfo, so text after a
  bare-host URL can be masked (`https://host;echo@x` becomes
  `https://***@x`); a `"` closing a JSON string still ends the URL.
- `downgrade` refuses a host whose dry run would remove any package outside
  the update's package list, before anything is sent there; `--allow-removal`
  overrides it as before. Until now only a protected package was refused and
  any other removal merely reported, so a rollback could remove `docker`,
  `container-selinux` and the SELinux policy to satisfy the solver.
  `uninstall` still only reports such removals. `selinux-policy` and
  `selinux-policy-targeted` are now protected for every guarded command.
  **MCP schema note:** the description of `downgrade`'s `allow_removal`
  changes; no property is added or removed.
- MCP: refusals quoting a caller's argument, job id, host, `wait_seconds`,
  `summary` or `source`, `get`/`put` per-host failures, and the `published_*`
  tools' invalid-`rrid` error, are cleaned and cut like the report document
  tools' (#1061). A command's usage or error message,
  clap's multi-line usage text included, now comes back as one clean line, cut
  at `max_output_bytes` (0 disables the cut).
- `mtui-mcp` no longer aborts when its signal forwarder or idle-session
  sweeper panics, or exits past the teardown when its service loop (under
  HTTP, the HTTP server) fails: it shuts down as on a signal, releasing the
  hosts of every session it still holds, then exits 1, naming the task that
  ended, and the error where it returned one. A session the sweeper had
  already taken out to close when it panicked keeps its locks until they are
  reaped.
- TeReGen's report schema now carries an optional `statistics` section, and
  mtui accepts it as its own: loading a report no longer logs schema drift
  for it, and `cargo xtask schema-check` passes. A server whose schema lacks
  exactly that section is not drift either.
- `commit` no longer aborts on an install log above TeReGen's 16 MiB
  artifact cap: a `.log` over the cap in the install-log directory or
  `results/` is gzipped to `<name>.log.gz`, the plain file removed, before
  anything is collected, and that name is uploaded. `export` packs an
  oversized log it writes the same way, and a fresh plain log replaces an
  earlier `.log.gz`. `checkers.log` is never packed. What is still over the
  cap is refused, naming every such file with its size. Packing changes the
  working directory even when `commit` then refuses for another reason;
  rerunning it is a no-op, and it removes the temp file a killed packing
  run left behind. `report_check` counts a `.log.gz` as an install
  log. `report_file_read` and `published_file_read` read a gzip file
  decompressed (`[mcp] max_input_bytes` bounds the decoded bytes; a torn
  gzip file reads as its decoded prefix with its own notice) and read
  `<name>.log` as its `.log.gz` when no plain copy exists; on the server,
  where an upload never deletes the other name, the newer of the two in one
  directory is read (#1032). **MCP schema note:** no property changes;
  `report_files` and `published_files` add `"encoding": "gzip"` to a packed
  file's entry, and the four tools' descriptions say so.
- With `ssl_verify` set to a CA bundle path that cannot be read, host
  selection, `list_refhosts`, `coverage` and `hosts_unlock` still resolve
  the refhosts inventory from the local `refhosts.path` file or a fresh
  download cache; only a download that is actually needed fails. A failed
  resolve is now always reported as `refhosts resolve failed: ...` (it was
  `refhosts resolver init failed: <CA error>` for this case); the cause is
  in the log.
- Adding an update's repositories fails on a host where its alias already
  holds a different repository URL, such as a stale repository or the
  other update of an SLFO/SLFO_Kernel pair with the same number, or where
  the alias's listing shows no readable URL, instead of testing against that
  repository. For an SLFO or SLFO_Kernel update,
  `check_hosts`' `test_repositories` line says it counts the update's own
  repositories by number, which the other kind's update can share.
- Uploads (`put` in the REPL and the MCP `put` tool) no longer fail on SFTP
  servers that advertise a maximum write or packet length below what a
  32 KiB write needs: writes now fit the advertised limits.
- A command that timed out or failed on its host records the real wait, in
  whole seconds, as its log entry's runtime instead of `0`, as the
  `{{log:}}` footer reports it. `report_check`'s leftover-mark
  check counts that wait as the first prepare or update's run, so a mark
  taken while a timed-out update still ran no longer warns.
- MCP: the report document tools' refusals no longer echo a caller's
  text raw or whole. A `pointer`, `issue_id`, `section`, `path` or
  `template` that is refused, the keys a section write is refused for,
  the reference and host of a `{{log:…}}` reference that does not
  expand, and a value of the wrong type are now printed on one line,
  without terminal control sequences or invisible characters, and cut
  with `…[truncated]` (80 characters for an id, path, host or log
  reference, 200 for a pointer, 300 for a schema message; a list names
  its first 10 entries and counts the rest). Ordinary refusals read as
  before. The report editor's "invalid issue key" message is bounded
  the same way (#1059).

- MCP: a panic inside one tool call no longer ends the `mtui-mcp` process
  and every session it serves. The call fails with `internal error:
  <tool> panicked at <file:line>`, the operation lock it held is released
  and the reply names the hosts, a background job ends `failed`, and the
  audit record's `outcome` is `panic`. Release binaries now unwind on a
  panic instead of aborting and are larger for it; `mtui` itself still
  aborts on one, as before (#998).
- MCP: after a tool that is not read-only panics, the templates it ran on
  are quarantined until they are unloaded or loaded again: every other
  tool that changes one is refused with `template <RRID> is quarantined`.
  Read-only tools, `unlock` and `unload` still run. `session_info` lists
  them under the new `faults` (`rrid`, `tool`, `location`). **MCP schema
  note:** the `session_info` description names `faults` (#998).
- `report_check` no longer reports `reproducer-unshown` or `unshown-script`
  for a program whose quoted compile ran after a `cd`: a relative `-o`
  output, source or script path is read against a `cd <dir>` earlier in
  the same command line, `sh -c` scripts included, so `cd /tmp/x; gcc -o
  probe probe.c` builds `/tmp/x/probe` from `/tmp/x/probe.c`, and a shown
  or attached `probe.c` covers both. A relative run such as `cd /tmp/x &&
  ./repro.sh` is now judged like `/tmp/x/repro.sh`, and the sources of a
  program run in a reproducer are owed as that reproducer's, so a compile
  quoted in another field no longer turns the error into a warning.

- NUL and other C0 controls (all but tab, newline, carriage return) in the
  report text mtui models no longer reach TeReGen, which fails every read of
  a report holding one. The
  `report_*_write` tools, `report_field_patch` and the REPL editor refuse a
  write that adds one, naming the field, line and code point (a patched
  field is judged whole, so a patch must take out a control it already
  holds); `commit`, and the uploads of
  `approve --reviewer` and `request_review`, refuse a document whose
  tester-writable text holds one and send nothing, keeping the saved edits.
  `report_check` reports it as a `control-character` error, or, in
  pipeline-owned text no mtui write can change, a
  `pipeline-control-character` warning to report to TeReGen (commit and
  approve are not blocked by it); a bug you filed is named once, by its
  `new_issues` pointer. An unknown key under `testing` or `testing.openqa`
  is kept in the document and checked like its section; any other unknown
  key, which `commit` grafts back as TeReGen served it, is not checked.
  Ownership follows the report's sections rather than
  who wrote the text: pipeline pre-filled text in a tester-writable section
  (such as `testing.openqa` or `review`) still counts as tester text,
  refused and fixed with a section write that drops it. A `{{log:}}` block
  shows such a byte as `\xNN`
  (`\x00`), and `report_check` compares blocks the same way.
  `approve`/`reject --reviewer` refuses a name holding one before sending
  anything.

- Closing a host no longer removes a pool claim another session holds for the
  same update. A stale claim this session never took is now left to the next
  pool claim, `pool_stale_age` or `unlock --pool`.

- `mtui-mcp`: a shutdown (stdin EOF, `SIGINT`, `SIGTERM`, `SIGHUP`) no
  longer waits out running jobs and calls before releasing the hosts. It
  refuses every new call, job and HTTP session, gives running jobs and
  calls one second (a quarter of the budget, if less) to stop and then
  aborts them, and tears down every session and template at once within
  the new `[mcp] shutdown_timeout` (default 8 s, at most 45), so a
  container stop's 10 s grace is enough to release pool claims and
  operation locks. It logs each
  interrupted job, leftover and discarded document edit at WARN, and every
  other close now logs leftovers too. A repeat of the same signal at least
  500 ms later exits at once with 128 plus the signal number. Under stdio
  a finished shutdown exits with that status too (0 on stdin EOF), even
  while the client keeps stdin open.
  **MCP schema note:** no tool schema changed; the audit `outcome` gains
  `interrupted`, on the terminal record of a job the shutdown stopped.

- `mtui-mcp`: `load_template` of a template the session does not hold yet
  no longer waits for the whole session, so calls on other templates, a
  background job or a slow `list_refhosts` alike, cannot keep it refused
  with `session busy: …`. It takes only that template's lock: it runs
  alongside every other call, a second load of the same template waits for
  it and then reloads it, and a call on the template waits until its hosts
  are connected. A reload, `unload` and the other exclusive calls still wait
  for every running call. A load running when the session closes fails and
  releases the pool claims and hosts it attached, so it cannot leave a
  template, its hosts and its pool claims behind that no teardown reaches.
- `list_refhosts --free` no longer runs for minutes over dead or slow
  hosts. The whole probe now stops after `[connection] probe_timeout`
  (seconds, default 30), each host gets one connect attempt of at most 10 s
  (or `connect_timeout`, if lower), and the probe no longer parses each
  host's system, which it retried. A host not read in time shows as
  `unknown`; a first-line warning names how many, and `--json` returns the
  envelope with `stopped`, `unresolved` and `deadline_secs` in `probe`. A
  cancel now stops the probe too, and the call ends `cancelled: …`.
  **MCP note:** the `list_refhosts` result gains that warning and envelope
  only after a cut probe; no schema changed.
- `report_check`'s `secret-in-text` no longer panics on an `=` that follows
  a multibyte character, such as the U+FFFD that lossily decoded host output
  carries. The panic aborted the whole `mtui-mcp` process, ending every
  session it served. **MCP schema note:** no tool schema changed.
- Answering a tester-filed bug's reproducer or status with
  `report_issue_write`, or rewriting `issues` with `report_section_write`,
  no longer drops its `new: true` when the value leaves `new` out. The bug
  was committed as a pipeline issue, so after a reload
  `report_new_issue_delete` refused it as not tester-filed. A bug already
  committed that way stays a pipeline issue. **MCP schema note:** no tool
  schema changed.
- `mtui-mcp`: one busy template no longer stalls every call on the session.
  A call waiting for a busy template now holds no session-wide lock, and
  `load_template`, `unload`, `regenerate`, the setters and multi-template
  fan-out, which wait for every running call, no longer hold up the calls
  that arrive after them. They retry for up to 60 seconds and then fail with
  `session busy: …` naming the calls they waited for, or fail at once,
  naming the job, while a background job runs: wait for it or stop it with
  `job_cancel`, then retry. Under steady overlapping traffic such a call may
  not get its turn within the 60 seconds.
- `unload`, and a reload of a loaded template, no longer wait forever for a
  template another call still holds: after 45 seconds they fail with
  `template busy: <RRID>` and the template stays loaded with its hosts.
- `unload`, `load_template`, `regenerate`, `checkout`, `approve` and
  `reject` on a template another call holds fail with `template busy:
  <RRID>` instead of `cannot check <RRID> for uncommitted document edits;
  retry`.
- `report_check` reads quoted commands as testers write them: a redirection
  (`2>&1`, `>&`, `&>`, `> log`, `>|`, `>&-`, or one glued to a word, as in
  `hi>log`) stays with its command instead of being split off at its `&`
  or `|`, read as a command of its own or left inside a word, and `zypper
  --root`/`-R <dir>` is classed by the verb after the directory, so `zypper
  --root /mnt rm x` is a cleanup and `zypper --root /mnt patch` an update.
  The commands `teardown-evidence`, `no-final-health-check` and
  `unshown-script` judge change with it: a quoted `>` or `<` stays a
  word, and a script `cat` writes counts as shown for `unshown-script`
  only from a heredoc (`cat > /tmp/x.sh <<EOF`), not when copied from
  another file.
- `approve`, `reject` and `assign` refuse a Gitea pull request the review
  group has already decided ("PR was already approved/rejected"), although
  Gitea keeps listing the group as a requested reviewer after its verdict.
  A decision comment now stands unless the group's reviews, read as
  `review_state` reads them, show its review owed again (requested with no
  verdict since, or the verdict made stale by a push). Reviews that cannot be
  read, or a group listed as requested with no review at all, refuse with
  the reason instead of guessing (#920).
- A Gitea pull request's head is accepted only as a 40- or 64-character
  lowercase hex commit id; anything else fails the read with "malformed
  head.sha" and is not shown: `approve` refuses, loading a git-backed
  template stops as a failed Gitea call (saying to check the pull request,
  then load again) instead of offering to regenerate, and `review_state`
  reports the pull request's row as failed. Wherever these show or compare
  the pull request's head — `approve`'s mismatch prompt, its `PR head is …`
  refusal, the moved-head error and its log, and `review_state`'s head and
  stale-review check — it is therefore a validated commit id, and
  `--accept-head` takes it exactly as git prints it. Where a report that
  compares nothing offers the hash it records as the head, `approve` refuses
  one that is not a commit id without showing it; elsewhere the recorded
  hash is shown cleaned to one line, as before.
- On a Gitea pull request, `assign -u` / `unassign -u` (REPL and MCP tool)
  refuse a user that is not a Gitea login (letters, digits, `-`, `_` and `.`,
  starting with a letter or digit) before sending anything. The name is
  written into the assignment comment, so a value with spaces or line breaks
  could carry a review decision phrase past `approve` / `reject`.
- On a Gitea pull request, `reject -m` (REPL and MCP tool) refuses a message
  that contains `@<group>-review:`, the rule `comment` applies, before the
  reviewer upload or any request: the decline comment would otherwise carry a
  second, contradicting decision line.
- On a Gitea pull request, `comment` (REPL and MCP tool) now refuses, before
  sending anything, text containing `@<group>-review:` for the review group
  (anywhere in the text, in any letter case, with or without spaces before the
  colon), and points to `approve` / `reject`. The review bot
  ([`group-review`](https://src.opensuse.org/git-workflow/autogits/src/branch/main/group-review/main.go#L33-L79))
  reads such a line as an approval when `LGTM` or `approve` follows the colon
  and as a decline otherwise, so posting it recorded a decision without any of
  the checks those commands make. A comment that only mentions the group
  without the colon, or names another group, still posts; OBS comments are
  unchanged, since there a comment never changes a review.
- `commit` cleans the pointers TeReGen names when it refuses a document as
  invalid: escape sequences, control characters and bidirectional overrides
  are dropped and a newline shows as a space, so each pointer stays on one
  line. Each is quoted, so a comma in one or an empty one cannot pass for
  another entry; at most 20 are shown, each cut to 200 characters and the
  whole list to 2048 bytes, and the rest, with any entry that is not text,
  are counted as `(+N more)`. A refusal that names no location says so.
  `regenerate`'s refusal and failure lines likewise keep TeReGen's text on
  one line. Library: `mtui_datasources::TeregenV2WriteError::Invalid`, which
  26.4.1 shipped, has a new public field, `omitted`, so code building or
  destructuring the variant must name it (or use `..` in a pattern), and its
  `pointers` are now the cleaned and bounded list, no longer the server's
  text verbatim.
- A config file that fails to parse is now reported by file, line, column and
  reason only, without quoting the offending source line, so a mistake on
  `[gitea] token` or `[slack] token` no longer prints the token to the terminal
  or the log. A type mistake keeps its kind and expectation but no longer
  quotes the value (`invalid type: string, expected a boolean`), wherever the
  value was put.
- openQA's, the QEM Dashboard's and the build-check logs' text is sanitised
  before mtui shows it: escape sequences, control characters and bidirectional
  overrides no longer reach the output of `openqa_jobs`, `openqa_overview` or
  `openqa_summary`. A newline or tab in a build, job name, setting, version
  label or build-check line is shown as a space, so it can neither pass for a
  row of its own nor shift a column, and Dashboard text in mtui's log stays on
  one line. Credentials embedded in `[url] testreports` are masked in the
  build-check URLs these commands print and in the ones `openqa_overview
  --export` and `export` write into the report document, and credentials in
  the configured openQA URL are masked in the job URLs `openqa_summary`
  prints.
- The filter mtui runs over text it did not author before showing or logging
  it (the REPL pager, checker output, OBS and TeReGen text, masked
  URLs) now also drops the invisible format characters, not only the
  bidirectional overrides and isolates: zero-width characters (U+200B–U+200D,
  the word joiner, the BOM), the soft hyphen, the directional marks (LRM, RLM,
  ALM), the Unicode tag characters (U+E0000–U+E007F), which carry an invisible
  copy of ASCII text, and the other format characters that draw nothing. The
  zero-width joiner and non-joiner go too, so an emoji sequence built with
  U+200D shows as its separate emoji, and Persian and Indic text that uses
  them loses them. The format characters that draw a sign (the Arabic number
  signs and their kin) are kept, and so are variation selectors. Output that
  does not pass through this filter, such as headless and MCP `run`,
  `show_log` and `show_diff`, is not changed.
- `export` no longer logs credentials embedded in the configured openQA URL
  when an install log fails to download.
- More of TeReGen's text is sanitised before mtui shows it: escape sequences,
  control characters and bidirectional overrides no longer reach the output
  of `load_template`, `checkout`, `commit` or the MCP `report_file_read` tool
  through TeReGen's reason for rejecting an id or an upload; nor `regenerate`'s
  message for a job that did not finish (its state and error, each now cut to
  500 characters like the refusal), `commit`'s refusal over a drifted report
  schema, a failed load's reason, which can quote the document's `id`, or the
  hash the report records, which `approve` shows on one line, cut to 120
  characters, in its line, prompt and refusal for a PR head that differs from
  it. A document value that fails to parse is quoted on one clean line
  wherever the parse error is shown: a failed load, `checkout`, `regenerate`'s
  check for tester-authored content, `commit`'s upload and the OBS
  `approve`/`assign` refusal. A newline or tab in any of this text is shown
  as a space, so a message stays on one line.
- A newline in TeReGen's text no longer starts a new line in mtui's log, where
  it could pass for a record of its own: it is written as `\n` in the log
  lines that carry TeReGen's text and in the error logged for each template a
  command fails on. The same holds for the report document's `id`, the
  recorded hash `approve` logs on a mismatch, and the key names logged when a
  `checkers` reply does not match the expected shape.
- `approve` and `reject` on a Gitea pull request (every SLFO update) now check
  the report document's verdict as they do on OBS: `approve` refuses unless
  TeReGen's copy says `PASSED`, `reject` unless it says `FAILED` with a
  non-blank top `comment`, and a plain `approve` or `reject` refuses while the
  loaded document has uncommitted edits, naming `commit` or `--reviewer`. The
  verdict is read immediately before the `LGTM` or `decline` is posted (after
  `approve -r` / `reject --reviewer` uploads the document); the PR head pin
  stays the last check. Nothing stops the document changing on TeReGen
  between that read and the post. A document TeReGen cannot serve (404, 5xx,
  unreachable) refuses and names the cause. A refusal, or a cancel during the
  read, posts nothing to the pull request. On both backends TeReGen's error
  text in that refusal is now one line with control characters, escape
  sequences and bidirectional overrides removed, and cut at 4096 characters
  (TeReGen's own detail, capped at 2048 bytes, still arrives whole). OBS
  output differs only where that text carried such characters, or was longer,
  as when a document that fails to parse repeats a huge value. Before, a Gitea
  approval went through with a `null` or `FAILED` verdict (#896).
- The hint after "Gitea API token is not configured" names what mtui reads:
  `-g/--gitea-token`, or `token` under `[gitea]` in the config file in use
  (the `--config`/`$MTUI_CONF` file, else the per-user one). It used to name a `GITEA_TOKEN` variable and a `~/.mtuirc`
  file mtui never reads, and misspelled the flag as `--gitea_token` (#899).
- `update` no longer confirms a bare success on a host where a tracked
  package did not end at the update's version, or whose version query did not
  answer: the REPL output and the MCP tool result name each such package with
  the host and its versions before and after the patch and in the update, and
  the confirmation is qualified with the degradation count (#903).
- TeReGen's text no longer reaches mtui's log unfiltered. Escape sequences,
  control characters and bidirectional overrides are stripped, as the display
  already did, and each text is cut to 500 characters, in: the schema-drift
  warning any load can log; the Gitea error a failed hash check logs; and,
  when a stale template is regenerated on load, the reason a regeneration was
  refused or failed, the job's state and error, and a failed reload's reason.
  Every URL mtui shows with its credentials masked now also drops those
  characters, and newlines and tabs, so the document's PR API URL is clean in
  every line a failed Gitea call or a refused Gitea origin writes.
- A Ctrl-C or MCP `job_cancel` now stops `load_template` while it waits for
  TeReGen — to finish generating the document or to regenerate a stale
  template — instead of only after the wait of up to ten minutes ends. The
  command fails as cancelled and loads nothing; a cancel during the
  regeneration says that the requested regeneration continues on the server,
  and a regeneration job that fails is still reported as the failure.
  `regenerate` still treats a cancel during its own wait as success, but a
  cancel during its reload of the finished template now fails the command as
  cancelled, noting that the regeneration completed (#868).
- A failed `update` no longer says the test update repositories are left on a
  host where the update script already removed them, and neither does the
  `warning:` line a later `remove_host`, `unload`, `quit` or reload prints.
  The update script now ends with a `mtui: test repository cleanup: removed`,
  `…: failed` or `…: unmatched` line (visible in `show_log`), and both
  messages, plus the one for a failed lock before the post-update removal,
  follow it:
  - a host whose update stopped before that step, whose cleanup reported a
    failure, or whose later checked removal failed is named as "the test
    update repositories are still configured on <hosts>";
  - a host where nothing reported the outcome (its output was lost, carried
    no such line, or its listing matched none of the repositories), a
    transactional host whose script removed them from the running system
    (the staged snapshot its next boot activates may still list them), and a
    host whose checked removal never answered get a new "may still be
    configured on <hosts> (their removal is not confirmed; …)" clause, and
    the teardown a matching "may still be configured" warning;
  - a host the script reported clean, or one this session added no
    repositories to, gets no repository clause at all.

  The update failure message names hosts instead of saying "there", and no
  longer says "left in place … for retry/diagnosis"; a host the automatic
  rollback reverts is named, if at all, in a separate `after the rollback, …`
  line once the rollback has run. The teardown line now reads "the test update
  repositories are still configured" and no longer says "(this session's last
  repository change there was an add)". The lock-failure diagnostic names only
  the hosts whose record still carries the repositories, instead of "left
  configured on every host" (#879).
- `add_host` without `-t`, and the autoconnect after `load_template`, no
  longer skip a test-target slot because a host drawn for another slot also
  matches it, such as an `SLE_HPC` host carrying the `SLES-LTSS` addon. Slots
  are now matched to hosts so that each gets a host of its own whenever the
  free candidates allow it, a host stays with the slot it was drawn for when a
  later `add_host` meets the slots in another order, and a backup host is
  tried for a slot whose own host failed to connect even when another slot's
  host is one of its candidates. `add_host` names a slot whose every
  candidate already serves another slot as `unserved slot <slot>: every
  candidate already serves another slot (<hosts>)`, and a slot whose other
  candidates are claimed by another RRID as `unserved slot <slot>: all <n>
  candidates claimed (<host> by <RRID>, …) or already serving another slot
  (<hosts>)` (#880, #882).
- A TeReGen reason that is only whitespace counts as no reason. A failed
  `checkers` or `updates` read says `TeReGen answered 502 Bad Gateway`
  instead of ending in `: `, and a `regenerate` refusal with a blank reason
  says `Regeneration refused: HTTP 409` instead of leaving the reason blank
  (#863).
- `regenerate --no-wait` no longer prints `Regeneration job ? enqueued` when
  TeReGen names no job id, or a non-id value, in its reply; it says
  `Regeneration job enqueued for <id> (TeReGen named no job id)`. A string job
  id is printed without JSON quotes when it is 1 to 100 letters, digits, `.`,
  `_`, `:` or `-`; any other string, one with whitespace or control
  characters included, counts as no job id (#863).
- MCP: each `report_files` `server_only` entry carries the `path` that
  `report_file_read` reads that copy from, or null when no path does: a
  same-named file in `uploads` is read in place of the pipeline's
  `install_logs` copy, a server that names no `dir`, or a `dir` other than
  `build_checks`, `install_logs` and `uploads`, has no endpoint for a single
  file, and neither has a name that is not a plain file name. The description
  claimed every such file could be read.
  **MCP schema note:** additive only — a `path` key in `server_only` entries,
  and the `report_files` tool description names it (#863).
- `remove_host`, `unload`, `quit`, and a reload of an already-loaded update
  (`load_template`, `regenerate`) no longer report a clean teardown when
  something was left on a host. The reply now carries one `warning: <host>: …`
  line for each operation lock or pool claim the session still holds after the
  close (the link was down, the release failed, or the teardown was
  abandoned), with how it goes away, or that it now belongs to another owner
  and the close did not release it; for the update's repositories when the
  session's last repository change on that host was an add; and for packages
  the session's `install` put there that no later `uninstall` removed. The
  teardown itself is still never refused, and the check runs nothing on the
  host (#874).
- The teardown that `quit`, Ctrl-D, `SIGHUP` and `SIGTERM` run now gives
  releasing the pool claims the same 45-second budget that closing the hosts
  gets. The budget covers all hosts at once, and each host whose release has
  not finished when it ends is named. The other hosts' claims are released
  and the close still runs on every host. The close retries a hung release,
  so each loaded template can take up to 90 seconds, one after another.
  Before, one host that stopped answering during the release held the
  teardown forever, and after a hangup nothing could end it but `SIGKILL`,
  leaving every lock and claim not yet released. `unload` bounds the release
  the same way and counts those hosts in its summary line. The `mtui-mcp`
  session close gives a hung release half of its budget, so the close still
  runs on every host (#858).
- The `downgrade` row that `downgrade`, and `update`'s automatic rollback,
  append to `/var/log/mtui.log` now names only the packages a downgrade
  command was sent for on that host. A host a cancel stopped between packages,
  or one with no earlier version of some package, no longer gets a row listing
  packages it never downgraded. A host that downgraded every package gets the
  same row as before (#864).
- `mtui-mcp` no longer delays startup by up to ~50 s when the OTLP collector is
  unreachable: the export probe runs in the background while the server answers.
- The automatic rollback of a failed `update` now goes through the removal
  guard like `downgrade`: a host whose rollback dry run would remove a
  protected package or any package outside the update's package list, or stops
  at a dependency problem, is not rolled back and is left on the update, named
  with the removals in the `the update failed and the automatic rollback also
  failed (…)` degradation, while the other hosts roll back. Until now the
  rollback forced its downgrade through unchecked. `update --allow-removal`
  skips the check for the rollback too and forces it as before. On a
  transactional host the rollback's dry run usually cannot run, because the
  default snapshot holds the failed update and the booted one does not; the
  host is named as unchecked and its rollback runs without
  `--force-resolution`, so that transaction can now fail; the host is then not
  rebooted and `transactional-update -n rollback` resets its default snapshot,
  or the warning says the failed update could still be activated by a reboot.
  **MCP schema note:** the description of `update`'s
  `allow_removal` changes; no property is added or removed.

### Security

- `serde_json` is updated to 1.0.157, fixing `RUSTSEC-2026-0649` and
  `RUSTSEC-2026-0650` (stack overflow while parsing untrusted JSON) and
  `RUSTSEC-2026-0659`. `p521` (through `russh`) is updated to 0.14.1, fixing
  `RUSTSEC-2026-0662`, which could leak a private key. The yanked `serde`,
  `serde_core`, `serde_derive` and `ecdsa` releases are replaced.
- `russh` is updated to 0.67.1. A host that presents a different host key when
  the connection is rekeyed is now rejected (`GHSA-2g9f-8rqf-xc75`), and so
  are channels the host opens on its own (`GHSA-m769-ww2m-fh88`). The
  `diffie-hellman-group15-sha512` to `group18-sha512` key exchanges are no
  longer offered, so a host that accepts only those can no longer be reached.
- `zbus`, the D-Bus client behind the opt-in `notify` feature, is updated to
  6.11.1, fixing `RUSTSEC-2026-0740` (one message could cut the program off
  from D-Bus or use up its memory).

## [26.4.1] - 2026-11-25

### Added

- `list_refhosts --free` now shows who holds a locked host. Each row names
  the operation lock's holder, start time and comment, and the pool claim's
  RRID, holder and start time, in `list_locks`'s `since <time> by <user> :
  <comment>` shape. `--json` adds `lock_holder` (`user`, `since`, `comment`)
  and `pool_holder` (`user`, `since`), each `null` when nothing is held or the
  lock file is unparseable; `lock` and `pool` keep their values. Before, a
  locked host showed only `locked` until it was attached and listed with
  `list_locks` (#851).
- MCP `put` takes `hosts`, a list of connected hostnames, and writes only to
  those, as `get` already did. An unknown or disabled name refuses the call
  before anything is written, and the reply lists only the hosts written.
  Without `hosts` it still writes to every enabled host. `put` also writes to
  a host whose operation lock another owner holds, because an upload is not a
  zypper transaction; its description and the MCP docs now say so, and that
  `hosts` or `set_host_state` is how to leave such a host out (#849). `get`
  now refuses a named disabled host before reading anything, where it used to
  read the other hosts first; the message is unchanged. **MCP schema note:**
  additive only — a new optional `hosts` on `put`.
- SLES 16 hosts with a read-only root can now be prepared, updated,
  downgraded, installed and uninstalled. They use SL Micro's
  `transactional-update` commands and checks, and reboot into the new snapshot
  afterwards. Before, `prepare`, `update`, `downgrade`, `install` and
  `uninstall` stopped with `missing preparer: <host> (SLES 16.1,
  transactional)` (or the matching missing updater, downgrader, installer or
  uninstaller) on any group holding one. A pool draw can pick such a host for a
  plain SLES 16 slot. SLES 16 hosts with a read-write root keep their zypper
  commands. A SLES 16 host that carries `transactional-update.conf` but whose
  mount table gives no answer for `/` is refused by name (`… root mode
  unknown`), not given `transactional-update`: read-write SLES 16 hosts carry
  that file too. That covers `set_repo` and the repository add around
  `update`/`prepare` as well, which now run no command on such a host, and
  `list_hosts` labels it `root mode unknown` instead of `transactional`. SL
  Micro, which has no read-write variant, is still driven as transactional in
  that case (#830).
- New MCP tool `report_field_write` sets one field of the report document by
  its RFC 6901 `pointer`, as `report_sections` lists it under `unfilled`, such
  as `/testing/regression/comment` or a check row's `verdict`, without sending
  the rest of the section back. Setting `testing.regression.comment` used to
  mean re-sending all of `testing`, `export`'s check rows included, which on a
  product increment runs to tens of kilobytes. It accepts exactly the fields
  the REPL report editor lets a tester change, so a check row's `refhost`,
  `before` and `after` and `testing.openqa` stay `export`'s, and the next
  `export` rewrites every covered host's check row, its `verdict` included. An
  absent `testing.regression` is created with its keys `null` first. A JSON
  `null` clears a field, but the declared schema has no null arm, so a client
  that builds its call from the schema clears a nested one with
  `report_section_write` instead, and `verdict` or `comment` with
  `report_section_clear`. The tool joins the core profile, and the audit
  log records its `value` only as `{bytes, sha256}` (#833). **MCP schema
  note:** additive only — one new tool taking `pointer`, `value` (string or
  boolean) and `template`; `report_section_write` is unchanged.
- New MCP tool `report_section_clear` sets `verdict` or `comment` back to
  unanswered (`null`), so `report_sections` lists it as unfilled again; any
  other section is refused. No `value` that `report_section_write` declares
  could do this: its schema has no null arm, and the string `"null"` is refused
  as a verdict and stored as a comment's text. The tool joins the core profile
  (#792). **MCP schema note:** additive only — one new tool taking `section`
  and `template`; `report_section_write` is unchanged.
- MCP `put` takes a `source`: an absolute path of a file on the `mtui-mcp`
  server, uploaded byte for byte without passing through the call, so a file
  such as a baseline-check script no longer has to be reproduced by the model.
  It works on both transports and is off until `[mcp] put_dirs` lists the
  directories it may read; the file must resolve to a regular file inside one
  of them. `filename` defaults to the basename, and the reply carries
  `source: {path, bytes, sha256}` (#778). **MCP schema note:** additive only —
  a new optional `source`, `filename` no longer required, a `source` object on
  the reply, and an `upload` field on the audit `call` record.
- New command and read-only MCP tool `openqa_summary` prints the QEM
  Dashboard's `Results from openQA jobs` block (per-group counts, failing jobs
  listed) for the loaded update, the same text `export` writes into the report,
  without touching the report document. It queries the dashboard on every call
  and joins the core profile. **MCP schema note:** additive only — one new tool
  with no arguments.
- `report_file_read` falls back to the server's copy of a file the report
  directory lacks, such as pipeline `build_checks/` or a tester upload from
  another machine, and marks that result `"source": "server"`. The read is
  bounded by `[mcp] max_input_bytes` through an HTTP `Range` request. It needs
  a teregen that serves `GET /reports/{id}/artifacts/{dir}/{name}` and tags
  each artifact listing entry with its `dir`; an older teregen still gets the
  "exists only on the server" refusal. **MCP schema note:** additive only — a
  `source` key on the result, and updated `report_files`/`report_file_read`
  descriptions.
- Tester-filed bugs (`new_issues`): the report document models the list teregen
  derives from `new: true` issues and keeps it in step with `issues` on every
  write, so an edit made through `issues` is not reverted by the upload. New
  MCP tools `report_new_issue_write` (file or update a bug) and
  `report_new_issue_delete` (remove one) join the core profile;
  `report_section_read`/`report_section_write` take a `new_issues` section,
  and `report_issue_read` rows carry `new`. In the `edit` editor `a`, or Enter on
  the `new_issues` row, files a bug on the issues tab and `d` deletes one you
  filed.
- `show_log` still answers for removed hosts: `remove_host` keeps their
  verbatim command protocol in the session (marked `detached`) until
  `unload` — or a reload of the same template — drops it with the template
  (#632). The retained log only keeps `show_log` from skipping the template
  in a `-t` fan-out; other commands skip a template holding just the log.
- `whoami` also prints the oscrc principal and signing-key fingerprint that
  OBS review actions and teregen v2 writes authenticate as (secret-free on
  both surfaces); at the REPL it adds the key path, oscrc source, teregen
  base and token-cache age. A new REPL-only `teregen_login` command forces a
  fresh mint and prints the principal, key, base, verdict and previous-token
  age, so a broken login is found without writing a report (it writes only
  the token cache) (#731, #732).
- `openqa_jobs` filters by `--test <GLOB>`, `--flavor` and `--version`, pages
  with `--offset`/`--limit`, and shows each job's VERSION, FLAVOR and MACHINE.
  Over 100 rows the listing is capped by the shared row budget like `updates`
  and `list_refhosts`: failed, then pending jobs are kept ahead of passing
  ones, a truncation notice names the narrowing flags, and the header still
  counts every matching job (#643).
- `--allow-stale` on `reject` (with `--reviewer`) and on `request_review`, to
  publish a report that loaded with a stale Gitea hash anyway (#685).
- `approve --accept-head <sha>` answers a Gitea checkout-hash mismatch
  non-interactively and pins the PR head: the approval goes ahead only if `<sha>`
  is exactly the head as Gitea reports it now, stale report or not, and
  otherwise refuses naming that head. Without it a mismatch still prompts at
  the REPL and refuses over MCP (#668).
- `edit` with no argument opens a full-screen editor over the loaded report
  document (a form per section, checked against the report schema as you type;
  `Ctrl-S` saves, `q`/`Ctrl-C` quits). Saving marks the document edited but not
  uploaded, so `commit` uploads it and `unload`/`regenerate` guard it. The
  `update` and `install` sections are read-only, as are the fields the pipeline
  or `export` fills in. `edit FILE` still opens `$EDITOR`; `edit` with no
  argument on a report without a document refuses. REPL only; MCP clients keep
  the `report_*` tools.
- `export` now reports which report document sections it updated (e.g.
  `document: testing.install, people.testers updated`), printed after the
  install-logs line so both the REPL and MCP result surface it.
- New config key `[teregen] api_v2` (default `https://qam.suse.de/api/v2`):
  the TeReGen v2 report/queue API base URL, read by `config show`/`config set`
  and by `xtask corpus-survey`/`xtask schema-check`.
- `job_status`/`job_result` accept `wait_seconds` (0-120, default 0): the call
  blocks until the job is terminal or the budget lapses, then replies exactly as
  before in shape (the `running` snapshot, the output, or a "still running"
  error that now points at `wait_seconds`), so a short background job costs two
  turns instead of a poll loop (#624). Keep it under the client's request
  timeout; a value above 120 is refused, not clamped. Heartbeats fire while
  parked if the client sent a `progressToken`, and `notifications/cancelled`
  interrupts the wait. **MCP schema note:** additive only — an optional
  `wait_seconds` on both.

- New `[mcp] audit_log` key: a file path enabling a durable audit record of
  `mtui-mcp` tool calls (versioned JSONL, created `0600` and fsynced before the
  response returns): one or two records per call — an `intent` before and an
  outcome after for a tool without `readOnlyHint`, an outcome alone for a
  read-only one — plus a terminal record per background job. An outcome record
  carries the schema version, arrival timestamp, sequence number, session id,
  transport, reserved `principal: null`, tool name, arguments, outcome
  (`ok`/`error`/`unknown-tool`),
  duration, and the RRIDs and host names the call resolved to; an `intent`
  record carries the same header and the same arguments; a `terminal` record
  carries no arguments and joins its dispatch by job id. Host names are
  best-effort — empty while the session is busy with an exclusive background
  job, because a record write never waits on the work it records; `rrids` are
  always recorded. Unset (the default)
  disables auditing with byte-identical behaviour. A tool not advertised
  `readOnlyHint` writes an `intent` record before it runs and is refused if
  that write fails, so a refusal now means nothing ran; its outcome record
  carries `intent: <seq>`. A lost *outcome*
  record is reported in band — the executed result comes back with a trailing
  `[audit: outcome record lost (<reason>)]` block, or the same text appended to
  an error message — never by discarding the result. A configured sink that
  cannot be opened refuses to start the server, naming the path on stderr,
  instead of loading quietly and failing on the first tool call. The sink is
  opened `O_NOFOLLOW` and refused unless it is a regular file owned by the
  serving user, so a planted symlink or FIFO cannot
  divert the append — or the `0600` tightening — onto another file; that covers
  the path's final component only, so the sink's directory must be writable by
  the serving user alone. The record is durable and append-only but not
  tamper-evident: there is no hash chain or HMAC, so ship it off-host (see the
  OTLP bullet) if that is needed. `config_set` never records the value, so
  secrets cannot leak into the log; file-body payloads (`put` `content`/`content_b64`,
  `report_section_write`/`report_issue_write` `value`) record
  `{bytes, sha256}` instead of the bytes, always fingerprinted regardless of
  size. Free-text arguments — `run`/`comment` argv included, at any nesting —
  are masked rather than trusted: URL userinfo is stripped through the shared
  `sanitize_url`, and the value of a secret-named flag or key (`--password`,
  `DB_PASSWORD=`, `x-api-key:`, `Authorization: Bearer …`) becomes
  `<redacted>`, through the quoting a shell line or a JSON payload wraps it in.
  It keys on the name beside the value, so what it cannot catch is stated
  rather than implied: a bare secret with no key beside it, a single-letter
  flag whose meaning is per-program (`sshpass -p`, `curl -u user:pass`), a
  value attached to one (`-pSECRET`, `-U user%pass`), and anything passed by
  environment, stdin or a file. The seam is `mtui-mcp`'s `call_tool` dispatch
  only — `mtui-core` has no session-key/transport notion, so the REPL is not
  covered. Every record carries `principal: null`, reserved for a future
  authenticated caller identity: under HTTP every client acts with the
  server's credentials, so records attribute to a session, never a person,
  and nothing client-declared may ever populate it (#411, #412).

- New `[mcp] audit_log_max_bytes` key (default `268435456`, 256 MiB): the size
  at which the audit sink rotates to `<path>.1`, keeping five generations and
  discarding the oldest — archiving beyond that is the operator's job. `0`
  disables rotation, which makes bounding the sink yours to arrange; any other
  value below `4096` is raised to it with a warning. Rotation is housekeeping:
  it happens on the next append past the cap, never blocks the dispatch worker
  and never refuses a call. An advisory lock on the file serialises two
  processes sharing one path, but it is never waited on, and a lock it cannot
  take or a rename it cannot perform warns once and keeps appending past the
  cap (#411).

- OTLP/HTTP LOGS export of the same audit record (hand-rolled protobuf over the
  workspace `reqwest`/rustls stack, no new shipped crates): one log record per
  audit event, body = the verbatim JSONL line (already redacted and
  fingerprinted as above), with closed `mtui.*` attributes
  and resource `service.name`. Env-only configuration (`OTEL_EXPORTER_OTLP_ENDPOINT`
  / `..._LOGS_ENDPOINT`, `..._HEADERS` / `..._LOGS_HEADERS`,
  `..._PROTOCOL` / `..._LOGS_PROTOCOL` as `http/protobuf` only, `OTEL_SERVICE_NAME`
  defaulting to `mtui`); unset-or-empty disables. OTLP-only (endpoint set,
  `audit_log` unset) still builds the JSONL line in memory. Export never gates a
  tool call: a startup probe latches collector health, but an unhealthy or full
  exporter only warns and accounts the record's sequence number, which the
  exporter reports as an `audit_gap` once the collector returns — the call itself
  still runs and still answers. No new TOML keys (#411).

- `regenerate --discard-authored`: overrides mtui's own guard against
  regenerating the *loaded* template once its document already carries
  tester-authored content (a verdict, any tester, or install/regression
  results — `testing.openqa` alone does not count, since the pipeline
  pre-fills it). Without the flag, mtui refuses before any HTTP call and
  suggests `commit` first; teregen itself still separately refuses on a
  verdict or testers regardless of this flag. An explicit RRID that is not
  the loaded template is never affected. **MCP schema note:** additive only —
  a new optional `discard_authored` boolean on `regenerate`.

- `load_template`, `unload` and `checkout` take `--discard-authored`. On the
  report-document path, re-loading an RRID, unloading it, or refreshing it with
  `checkout` would drop document edits that `export` authored but no `commit`
  has uploaded; each now refuses, before any I/O, until those edits are
  committed or the flag is passed. A report that cannot be read at that moment
  (held by another call) refuses too, asking to retry. **MCP schema note:**
  additive only — a new optional `discard_authored` boolean on each.
- `checkout` re-fetches the report document (conditional on its stored
  `ETag`), printing `document unchanged (etag …)` or `document refreshed (etag …)`; a newer
  document is adopted and re-applied, and a refusal from the server (missing,
  stale, still generating) is reported with the local document left as it was.
  With `--discard-authored` the fetch is unconditional, so the server's copy
  replaces the local edits even when it is unchanged.

- Five MCP tools edit a report loaded from a document as data:
  `report_sections` (sections, sizes, which still hold a `null`, completeness
  with the pointer of every unfilled leaf, and whether edits await `commit`),
  `report_section_read`, `report_section_write`, `report_issue_read` and
  `report_issue_write`. A write is validated against the typed schema before
  it lands and refused with the offending pointers, `update`/`install` are
  read-only, and an `issues` write cannot add or drop an issue; `commit`
  uploads what was written. A report without a document refuses. **MCP schema note:** additive only — five new tools, all in
  the `core` profile.

- Two read-only MCP tools expose a document-loaded report's files:
  `report_files` lists `build_checks/`, the install-log directory, `results/`
  and `checkers.log`, merged by name with teregen's artifact listing (each file
  shows the server's copy, and `server_only` names what only the server holds;
  a failed server listing leaves the local list with `server_error`), and
  `report_file_read` pages one of them by line window. Files that exist only on
  the server cannot be read until teregen can serve them. **MCP schema note:**
  additive only — two new tools, both in the `core` profile.
- `updates -F` now serves `Package-Streams`, `Issues` and `Comments`, read
  live from OBS per shown row (after `--limit`/`--offset`, so narrow large
  queues with `--limit`); non-OBS (SLFO) rows render `n/a`, a row OBS refuses
  renders `unavailable` in all three (an unreadable comments document marks
  `Comments` alone), all three are
  terminal-sanitised, and comments are capped to the newest five by timestamp
  per row with the omitted count marked; every other field still comes from
  the TeReGen queue listing, and `--json` stays the raw rows (#415).
- Container image (`ghcr.io/opensuse/mtui`, mirrored to
  `registry.opensuse.org/opensuse/mtui` once the mirror is configured):
  openSUSE-based, non-root, ships both
  binaries; see Installation for the credential bind-mounts and the
  `mtui-mcp --transport http` run line (#469).

- Audit records echo the client's W3C `tracestate` alongside `trace` when it
  validates (1..=512 bytes, `key=value` members with joined empties skipped
  and at most 32 kept, keys at most 256 characters — tenant id 241, system
  id 14 — values at most 256, read from the canonical `context.meta`);
  malformed or oversized values are dropped, never stored, and a background
  job's terminal record carries neither. **MCP schema note:** additive only
  — an optional record field, no version bump (#413).

### Changed

- On SL Micro and SLES 16 hosts with a read-only root, a failed repository
  step leaves the host out instead of building on whatever snapshot was
  staged before. Where transactional-update reports a failed refresh (5.5 and
  later, e.g. SLES 16), `update` now fails on that host with the repository
  failure instead of patching it with a degradation; older ones (SL Micro
  6.0/6.1) do not report a failed `zypper ref`, and the operation goes on from
  the refresh snapshot as before. A failed refresh or repository removal also
  leaves the host out of `downgrade` and of `update`'s rollback, not
  rebooted. A host left out there, and one `update` excluded whose repository
  undo failed too, gets `transactional-update -n rollback`, which makes the
  booted snapshot the default again and, on success, schedules a
  re-registration check for the host's next boot. A read-write host still
  goes on with stale metadata (#845).
- `updates -G` takes the bare name (`qam-sle`) or the review login
  (`qam-sle-review`) and sends every group in one query, where it sent one per
  group and merged the answers: TeReGen serves the union of a repeated
  `review_group` and treats both name forms alike. `--mine` still asks once per
  login. **MCP schema note:** only the `updates` `review_group` description
  changes.
- A refused TeReGen login or write names the cause TeReGen reports with its
  `401`, where it said the cause could not be told apart: an expired or used
  challenge, a rejected signature (the principal is not listed, has no usable
  key, or the key does not match; TeReGen does not say which), a key-list
  outage, or a missing, unknown or expired bearer token. A refusal without a
  known cause keeps the list of possible causes. A challenge refused as expired
  or already used is retried once with a new one, and bearer requests now ask
  for JSON, which is the only form on which TeReGen names a missing token.
- While an update is loaded, a reference host that `prepare`, `update`,
  `downgrade`, `install` and `uninstall` cannot drive is no longer attached.
  That covers a host whose key has no command set, such as SLES 15 with a
  read-only root, and every host whose base product mtui does not map, such as
  SLE Micro 5.x, Leap or Leap Micro, or whose `baseproduct` link is missing or
  dangling. The check runs once the host is connected and before any claim or
  lock is written; the first `update` used to be the first to say so. The
  reason names the problem: `no command set for <Product version>, <root
  mode>` (for example `no command set for SLES 15-SP6, transactional`; the
  root mode is as detected, and a SLES 16 host whose root mode is unknown reads
  `no command set for SLES 16.1, transactional-update.conf but root mode
  unknown`), `unrecognised product opensuse-leap 15.6`, `base product unreadable
  (/etc/products.d/baseproduct is missing or dangling)`, or `base product SLES
  has no version`. A pool-drawn host counts as a failed draw and its slot goes
  to a sibling; `add_host` names a slot no sibling serves. `add_host -t` and a
  template's named host are refused; there is no override. `load_template`
  and `add_host` print `skipped <host>: <reason>` for every host they refused,
  including a pool host whose slot a sibling then served, and a refused host's
  `refhosts.yml` drift is still printed. With nothing loaded, hosts attach as
  before, so a run-only session keeps them for `run`, `get` and `put` (#832).
  **MCP note:** with an update loaded, `add_host -t` of such a host fails the
  call; with none loaded it attaches as before. `add_host`'s error now reads
  `could not attach any requested host: <host> (<reason>)`, for every refusal
  (it said `could not connect`), and `add_host`/`load_template` output can carry
  the new reasons.
- `updates --mine` asks for the logins assignments are recorded under: the
  `user` of the oscrc section for `[obs] api_url`, which needs no signing key,
  and, with `[gitea] token` set, that token's Gitea login, merging the two like
  `-G`. It asked for the local session user (`[mtui] user`, else `$USER`), so
  a tester whose local login differs got "No updates in the queue". When one
  login source fails, such as an oscrc without that section, a `note:` line
  names the source and the fault and the other login is listed alone; under
  `--json` that fails the call, and with neither login it fails. The empty
  answer of `--mine` and `--assignee` names the logins it asked for:
  `No updates assigned to <login> in the queue`. **MCP schema note:** the
  `updates` `mine` description only (#819).
- A partial `install`, `uninstall`, `prepare` or `downgrade` still fails naming
  the hosts it failed on, and now first prints `<verb> completed on <hosts>`
  for the hosts it completed on, so they are not run again. So does an
  `update` that left its patched hosts in place because a peer's patch never
  ran, could not work out what to patch, or did not come back from its reboot
  (#801).
- A connected host tracks only the packages of the update's targets whose
  product it carries, matched the way its update repositories are; a host
  carrying none of them tracks nothing. It tracked the packages of every target
  sharing its base version, including another product's, which the update never
  installs there, so `export` could mark the host FAILED. SLFO and PI updates
  still track every package on every host (#788).
- An `update` that excluded a host but patched the others still fails naming
  the excluded host, and now first prints `update completed on <hosts>` for the
  hosts it did patch, so they are not run again (#790).
- `report_section_write` and `report_issue_write` refuse a string `value` for
  an object or array target (every writable section but `verdict` and
  `comment`, and every issue) that does not decode to one, without repeating
  the value: a string that is not valid JSON names the parse error and its
  position (`` `value` is a string that is not valid JSON: trailing characters
  at line 1 column 572 ``), and one holding a JSON string, number, boolean or
  `null` names that kind. Such a value was already refused, but the schema
  check's refusal quoted the whole value (`invalid type: string "…"`) (#786).
- MCP `get` and `put` work with no report loaded: they act on the hosts added
  with `add_host`, as the REPL `put` does, instead of refusing with "no report
  loaded". A fleet pass no longer needs an unrelated update loaded as a
  carrier. **MCP schema note:** the `get` and `put` descriptions only (#781).
- `openqa_jobs` lists only the newest non-obsoleted attempt of each scenario
  (DISTRI, VERSION, FLAVOR, ARCH, TEST, MACHINE; not the job group) by default,
  as openQA's `latest=1` does; a note counts the earlier attempts it left out.
  `--all` lists every attempt as before (#643).
- Bare `add_host` now reports each test-target slot it left without a host and
  why: no matching refhost, every candidate claimed by another RRID, no
  candidate connected (unreachable or claimed remotely), retry budget spent, or
  refhosts inventory unavailable. It still returns success (#684).
- A lock held by another template or session of the same `mtui`/`mtui-mcp`
  process is now named as such (`held by this mtui process (<RRID>), another
  template or session`) in contended `lock`/`run`/`update` reports, in the
  `unlock` skip line and in `list_locks` (previously `by me`), and no longer
  suggests `unlock --force` for it (#670).
- Reports load from TeReGen API v2 (`[teregen] api_v2`) only. No SVN checkout
  is made, and `<template_dir>/<RRID>/` is just a scratch directory for install
  logs and results; an old checkout there is no longer read. A report with no
  document on the server fails to load with "run `regenerate` first" (the server
  answered 404 or 409); TeReGen at commit `d564571` or later is required.
  - `export` authors the report document and writes the install logs; it no
    longer writes the text template.
  - `commit`, `approve` and `request_review` upload the document plus its
    artifacts; `approve` refuses if that fails.
  - `checkout` only refreshes the document. `openqa_overview --export` authors
    `testing.openqa`. `show_diff` fetches and caches `source.diff`.
  - The load warns when TeReGen's report schema differs from the one this mtui
    ships, and writes are refused until mtui is upgraded.
- `edit` with no argument and no loaded report document refuses; every command
  that reads or writes the document (`commit`, `checkout`, `export`,
  `openqa_overview --export`, `approve --reviewer`) now refuses the same way,
  with "no report document loaded — run load_template or regenerate".
  `request_review` still posts, and warns that recording the marker failed.
- Declining a stale-hash load keeps `<template_dir>/<RRID>/`; the "Delete
  checked out template" prompt is gone.
- `approve` and `reject` on a Maintenance request refuse, before contacting OBS
  or TeReGen, when the report has edits that no `commit` has uploaded, and name
  `commit` (or `--reviewer`) as the way forward. Their verdict refusals now name
  `commit` too. `reject` gains `--reviewer NAME` (long form only; `-r` is
  `--reason`): it records the reviewer on the report document and uploads it,
  as `approve -r` does, then rejects. **MCP schema note:** additive only — an
  optional `reviewer` on `reject`.
- Re-running `export` on a loaded report document keeps the tester's
  `testing.install` and `testing.regression` verdicts and comments instead of
  replacing them. The install checks are still rewritten from the connected
  hosts, and the kernel openQA results sit in a marked block inside the
  regression comment that each export rewrites in place, after any text the
  tester wrote.
- `regenerate` also reads the server's copy of the report document before
  wiping it. If the loaded document or the server's holds tester-authored
  content (a verdict, comment, tester, reviewer name, issue answer, review
  comment, or install/regression result), the REPL asks `[y/N]` (default no)
  and MCP refuses; `--discard-authored` skips the check and the read. A `404`
  or `409` from the server means there is nothing to lose; any other failure to
  read it refuses, naming `--discard-authored`. **MCP schema note:**
  `--discard-authored`'s description changed; no property was added or removed.
- `regenerate`'s guard (`--discard-authored`) also refuses over document edits
  that were never committed, including `testing.openqa`-only authoring and a
  loaded-but-inactive RRID; one flag lifts both checks.
- `quit`/`exit`/`EOF` print `warning: uncommitted document edits for <rrid>
  discarded` for each report holding such edits. Quitting is never refused.
- `commit` uploads the report document (conditional on its stored `ETag`) and
  its logs (`install_logs/`, `results/`, `checkers.log`) to teregen's v2 API. A stale
  document (reloaded elsewhere since) refuses with no upload attempted; a
  failed artifact upload does not block the others, and the command reports
  how many of them failed so `commit` can simply be re-run to retry.
- Parallel fan-out outputs fold identical success spam: consecutive identical
  lines collapse to `…[N identical lines folded]` and identical per-host blocks
  share one `h1, h2:-> …` body with `…[output identical on N hosts folded]`;
  `reboot` prints `rebooted & reconnected on h1, h2` and identical `FanOut`
  failures list as `a, b: boom`. Only clean-success folds: a failed host's
  lines stay verbatim even without signal keywords, `Diagnostic::degradation`
  never folds, and clean empty output shares one banner. Verdicts, per-host
  banners and error/errors/warning/warnings/`warn`/trace/traceback/stacktrace/
  `keyerror`/assertionerror/`valueerror`/`typeerror`/`runtimeerror`/panic/
  panicked/panics/fatal/critical/exception/timeout/cancel lines never fold and
  stay at the head so `max_output_bytes` truncation preserves them. Signal
  words match on word boundaries plus CamelCase transitions, so `IndexError`
  and kin block as a class while `liberror`, `strace`, `timeouts`,
  `warningsummary` and `perl-Error` still fold; CSI and OSC escapes are
  stripped before the scan, so highlighted warnings, colored remote errors and
  hyperlink-wrapped signals still block folding. Runs of blank lines fold,
  single separators survive.
  Identical-block sharing and identical-error
  grouping both keep first-seen order, so hosts can regroup as `h1, h3` before
  `h2` and the detail can read `a, c: boom; b: other` while headers keep
  fan-out order. Output text only; MCP schemas unchanged.
- Commands that address no template — `load_template`, `unload`, `list_templates`,
  `list_refhosts`, `updates`, `config`, `whoami`, `set_log_level`, and the REPL-only
  `quit` (`exit`/`EOF`) and `switch` — no longer accept `-T/--template` or
  `--all-templates`, which were inert there; on `load_template`, `-T` even failed
  the call before it ran (#597). `regenerate` keeps `-T` but drops the equally
  inert `--all-templates`. `whoami` and `set_log_level` now run exactly once
  headlessly with several templates loaded instead of fanning out N identical
  copies, and join the commands the #524 busy refusal
  leaves alone: with the active template's entry held by another dispatch they
  answer instead of failing with `template busy: <rrid>`, since neither reads
  it. A backgrounded `load_template` is no longer pinned to whichever template
  was active when it was queued. **MCP schema note:** the `template` and
  `all_templates` properties are gone from the `load_template`, `unload`,
  `list_templates`, `list_refhosts`, `updates`, `whoami` and `set_log_level`
  tools, and `all_templates` from `regenerate`. `load_template` refuses a call
  still passing one with `unknown argument(s): …`; the others accept and ignore
  it for one release (see Deprecated).
- The `--all-templates` help — the MCP `all_templates` description on every
  fan-out-capable tool — states each scope's default in one clause instead of
  restating the whole fan-out contract (#597): about 2.7 KB less on every
  `tools/list`. Wording only; the resolver is unchanged.
- MCP token nudges, no behaviour change: the docs and example config recommend
  `profile = "core"` for agent clients (36 tools on every request vs 65 in
  `full`), with a `tools_deny = ["updates", "openqa_overview"]` recipe for
  workflows that never use them; the `updates -F`/`--json` helps point at
  `--limit`, and the `get`/`put` tool descriptions are terser wordings of the
  same contracts.
- Unbounded listings now crush to a row budget — first-40 + last-10 + top-severity
  anomaly rows, exact-deduped, hard cap 100 — instead of dumping thousands of
  rows into the client's context: `updates` (anomaly: non-`testing` status,
  `failed`/`blocked` outrank the rest, unknown/missing/null status kept; narrow
  with `--limit/--offset/--field/-G`), `list_refhosts` (anomaly: non-`free` lock
  or pool claim, `locked`/claimed outrank the rest; narrow with
  `--limit/--offset/--name/--arch/--product/--version/--addon`), and
   `openqa_overview` (anomaly: non-`passed` version rows, `failed` outranks the
   rest, build checks with matches; display only, `--export` still writes the
   full overview; narrow with
   `--no-aggregated/--aggregated-groups/--days/--test-pattern`). `--json`
   over-cap stdout is a JSON envelope `{"rows": [...], "truncation": {...}}`
   so stdout stays valid JSON (CLI and MCP alike; also in `--json` help).
   Anomaly counts cover the full dataset and the notice omits
   `(K/L anomalies kept)` when none exist.
   Any middle slice is
  recoverable via pre-crush `--offset`/`--limit` paging (chosen over an
  explicit-window notice as it fits the existing `--limit` plumbing).
  `list_refhosts --free` windows before probing, so paging reduces the SSH
  probe cost; windowing order is the matched inventory order and the
  footer stays pre-window totals. A pure window emits only a probe note
  (`…[probed X of Y hosts; …]` human, `"probe"` object in JSON), never a
  truncation notice with anomaly counts over unprobed hosts.
  Row-cap is not byte-cap: MCP `max_output_bytes` can still cut mid-array on
  huge rows; `openqa_overview` per-section caps sum to ~600 rows total.
  **MCP schema note:** additive only — `updates` gains `offset`, `list_refhosts`
  gains `limit`/`offset`; no renames/removals.
- `approve`/`reject` on Maintenance requests check the report document's
  `verdict` (and `comment` for `reject`) on TeReGen v2 instead of the
  `SUMMARY:`/`comment:` lines of the qam.suse.de text log, which mtui no longer
  writes. The document is fetched fresh on every call; a missing, stale or
  unreadable document refuses and names the cause. `assign` still needs the
  text log to exist.
- `whoami` and `teregen_login` print the SHA256 fingerprint for a file-backed
  `sshkey` (from `<path>.pub` or the public half of an unencrypted private
  key) instead of `file key` (#731).
- `teregen_login` is REPL-only (MCP deny-list): every call spends one of ~20
  challenges/60s for the principal, so a looping client would lock the tester
  out of `commit`/`approve` (#732).

### Deprecated

- MCP: the `template` and `all_templates` keys on the `unload`, `list_templates`,
  `list_refhosts`, `updates`, `whoami` and `set_log_level` tools, and
  `all_templates` on `regenerate`. Gone from the schemas (see Changed), they are
  still accepted — ignored, with a warning in the server log — so a client
  pinned to the old schemas keeps working; 26.5 refuses them as
  `unknown argument(s): …` (`crates/mtui-mcp/src/tools.rs::DEPRECATED_KWARGS`).

### Removed

- MCP: the `config_set` tool is permanently denied (#410). It wrote operator
  config — endpoints, credentials, identity, timeouts — retargeting the
  infrastructure the session trusts with no operator-visible artifact, so it no
  longer appears in `tools/list`, a call is refused as an unknown tool
  (`-32601`), and `[mcp] tools_allow` cannot restore it. `config_show` stays
  exposed for verification and the REPL `config set` is unchanged. This
  completes #410: the headless `config show` filtering (bulk dump and
  operator-local values refused, endpoint URLs userinfo-stripped) already
  landed. The `openqa_overview` and `openqa_jobs` tools also lose their
  operator override arguments (`url_openqa`, `url_dashboard_qam`, `url_qam`,
  `test_pattern`, `no_fetch`): absent from the schemas at once, while a sent
  one stays accepted and ignored for one release per the MCP schema contract
  (refused as `unknown argument(s)` from 26.5); the REPL keeps every flag.
  **MCP schema note:** one tool gone; five properties gone from
  `openqa_overview`, two from `openqa_jobs`; the full surface is 64 tools.
- The SVN load and commit path, and with it `svn` as a runtime dependency of
  the code: no command checks out, updates or commits a working copy, and the
  text template (`log`, `metadata.json`, `project.xml`) is no longer read or
  written.
- `export FILENAME` and `commit -m/--msg`, removed outright from the REPL and
  from the MCP `export` and `commit` tools (no deprecation window: no release
  ever shipped them deprecated).
- MCP: the five `testreport_*` tools (`testreport_read`, `testreport_logs`,
  `testreport_patch`, `testreport_write`, `testreport_fill`); use the
  `report_*` and `report_file*` tools. **MCP schema note:** five tools gone.
- The `[svn] path` config key and the `svn_path` attribute of `config`. An
  `[svn]` table left in `mtui.toml` is ignored, not an error.
- The dead `[openqa] distri` (`openqa_install_distri`) config key has been
  dropped. It was loaded and shown by `config` but never read: openQA queries
  always send `distri=sle`. `config show openqa_install_distri` now fails with
  `unknown attribute: openqa_install_distri` instead of printing a no-op value,
  `config set openqa_install_distri <value>` answers `unknown or read-only
  attribute`, and `config show` with no argument now lists 38 attributes
  instead of 39. Scripts that call `config set openqa_install_distri` now
  fail. An existing `mtui.toml` still carrying `[openqa] distri` keeps loading
  without error — no config edit is required.
- Packaging: the `mtui` and `mtui-mcp` packages (deb, rpm, OBS) no longer
  recommend `subversion`.
- The `mtui-vim-plugin` subpackage and `dist/vim-plugin/` (the text report
  format it highlighted is gone); upgrading `mtui` obsoletes the subpackage.
  The release tarball no longer carries a `vim-plugin/` directory.
- SLFO updates served through the OBS/IBS workflow. Every SL Micro / SLFO update
  is now a Gitea pull request, so a report document with `kind: slfo` and
  `workflow: obs` is refused at load ("SLFO updates are Gitea pull requests
  only"), and the IBS staging repo layout (`slrepoparse`) and the OBS-only
  skips for SLFO are gone. PI updates still skip the `qam.suse.de` testreport
  checks.

### Fixed

- On SL Micro 6.0 and 6.1, a `prepare` that has nothing to install is no
  longer reported as `prepare command failed`, and `update` no longer adds
  `prepare before update reported a host failure` to its degradations for it.
  Their transactional-update 4.8 writes `Removing snapshot #N...` to stderr
  when it discards the unused snapshot, and any stderr counted as a failure.
  On a host with a read-only root that notice alone is no longer a failure;
  any other stderr still is, as is a non-zero exit. SLES 16 was not affected:
  its transactional-update writes the notice to stdout (#856).
- `downgrade`, and `update`'s automatic rollback, now append their `downgrade`
  row to `/var/log/mtui.log` only on hosts a downgrade command was sent to. A
  host whose package version probe failed, one for which it found no version
  to go back to, and one a cancel stopped before its first package no longer
  get a row claiming a downgrade that never ran there; this includes a run in
  which every probe failed. The row itself is unchanged.
- On SL Micro and SLES 16 hosts with a read-only root, the package commands
  of `prepare`, `update` and `downgrade` now build on the snapshot their
  repository refresh just made instead of discarding it, so a signing key the
  refresh imported is kept. Each of these operations now starts from the
  booted snapshot, so a staged snapshot that was never booted (a failed
  `prepare` or `downgrade`, or another tester's failed transaction) is dropped
  instead of being activated by the next reboot; `install` and `uninstall`
  also branch off the booted snapshot. transactional-update's "has been
  created from a different base" warning moves from the package command to
  the refresh that drops such a snapshot, which includes the one `update`'s
  own repository cleanup leaves, so it is normal on the first refresh after an
  update. `update`'s rollback of a host whose patch passed, but which a peer's
  failure kept from rebooting, no longer boots it into the update it reported
  undoing (#845).
- The REPL tears down on `SIGHUP` and `SIGTERM` the way `quit` does: it
  releases the pool claims and the operation locks and disconnects the hosts,
  then exits with 129 or 143. A command running at the time is cancelled at
  its next checkpoint first, like on the first Ctrl-C, and a command-timeout
  question after the signal is answered no. The same teardown runs when the
  terminal fails while mtui waits for a command. Before, a closed terminal or
  a `kill` ended mtui at once and left every lock until `unlock -f` or
  `[lock] stale_age` (#851).
- `mtui-mcp` tears down on `SIGHUP` like on `SIGTERM`. Before, a closed
  terminal or parent ended it without releasing its pool claims and operation
  locks (#851).
- Under `--transport http`, a session that ends without the server's own
  teardown, after a client's `DELETE` or when the transport's keep-alive gives
  up on it, now releases its pool claims and operation locks and disconnects
  its hosts. Before, only the idle sweep and server shutdown did, so such a
  session's holds stayed until `[lock] stale_age` (#851).
- The `lock -c` help no longer says the comment keeps the lock "effective
  across sessions". A commented lock is a reservation the session's own
  `run`, `update`, `install` and `prepare` leave in place, and it is still
  released when the session exits (#851).
- MCP: `set_log_level` now changes `mtui-mcp`'s log level. Before, it answered
  `Log level set to <level>` and changed nothing. The level belongs to the
  server, so under `--transport http` a call from one client changes it for
  every session, and the log still goes to the server's stderr, not to the
  client. The OTLP tracing diagnostics keep the startup level. A reload
  replaces the whole filter, so per-target `RUST_LOG` directives do not survive
  it, as in the REPL. Where no log-level control is installed, `set_log_level`
  now fails with `log level unchanged: this process has no runtime log-level
  control` instead of claiming success (#846).
- A pool draw no longer attaches a reference host whose operation lock
  (`/var/lock/mtui.lock`) another owner holds, including another mtui process
  of the same user. `load_template` and `add_host` without `-t` used to attach
  it, after which `run` refused it with `could not lock: <host>` and the update
  flows failed with `Hosts locked: …`. The host is now skipped before its pool
  claim is written and its slot goes to a sibling, in the first draw and in the
  backup step alike. A slot no sibling serves is named with the reason
  `<host>: operation lock held by <user> since <time>`, and `load_template` and
  `add_host` print `skipped <host>: operation lock held by <user> since <time>`
  for a skipped host whose slot a sibling served. A stale lock is still reaped
  on connect first, and a host named with `add_host -t` or in the template
  attaches as before (#850).
- `regenerate` calls only a 409 a refusal. A 400 or a 5xx from TeReGen was
  reported as `Regeneration refused: HTTP 500` with a hint to retry with
  `--force` or `--ignore-inconsistent`, which cannot lift it. It now says
  `Regeneration request for <id> failed: TeReGen answered 500 Internal Server
  Error: <reason>`, with TeReGen's `error` text, or a validator's messages, and
  no hint; it still returns success, as it does when TeReGen is unreachable.
  TeReGen's text is stripped of terminal control sequences. The
  `--discard-authored` help now says TeReGen itself also refuses when testers
  filed issues (`new_issues`), besides a verdict or testers. **MCP schema
  note:** only the `regenerate` `discard_authored` description changes.
- `report_files` keeps same-named files in different server directories
  apart. It matched server files to local ones by name alone, so a log present
  in both `uploads` and `install_logs` was listed once, a local
  `build_checks/x.log` borrowed the `uploads/x.log` entry, and a local
  install log reported the pipeline's copy instead of the committed one that
  `report_file_read` reads. `server` is now the copy for that path, and
  `server` and each `server_only` entry carry their `dir`. **MCP schema note:**
  additive only — a `dir` key in `report_files` output, and the `report_files` tool description names it.
- Reading a report from TeReGen while it commits an earlier upload (`503`
  `busy`) says so (`teregen is committing an earlier upload; retry shortly`)
  and `load_template` waits it out, as it does a generation in progress. All
  three reads, the document and the two artifact reads, called it "still
  generating", which is what a `503` with any other body still reads as.
- `updates --status <status>` lists that status. With any status other than
  `testing` it still sent the testing queue's assignment parameters, and
  TeReGen answered with the queue in testing, so `--status tested` listed
  updates that are not tested. The unassigned default and the assignment views
  belong to `testing` alone, as TeReGen scopes assignment to it, so
  `--assignee`, `--mine` and `--all-assignees` are now refused with any other
  status, `--status all` included, before a query is sent. An assignment field
  requested with another status is refused the same way. **MCP schema note:**
  only the `updates` `status` description changes.
- `--connection-timeout` (both binaries) is documented as overriding
  `connection.connection_timeout`, the table the key lives in, not
  `mtui.connection_timeout`. The MCP `--host` help now says the bind address is
  not restricted, while rmcp's DNS-rebinding guard answers 403 to a request
  whose `Host` header is not loopback. Man pages and completions are
  regenerated.
- MCP: `report_file_read` on a file that exists only on the server now says
  TeReGen has no endpoint for a single server-only file, where it cited an
  internal ticket id. `commit` likewise ends its note about the legacy log
  view lagging behind the uploaded document without the ticket id.
- `update`'s automatic rollback reaches only the patched hosts it can repair.
  A host the update excluded (its products compose none of the update's
  packages, no repository of the update reaches it, or its test update
  repository failed to register), a peer that could not work out what to
  patch, and a peer whose patch never ran to completion (it timed out or lost
  its connection, so the rollback may be unable to reach it or would start a
  second transaction there) no longer have their operation lock taken, test
  update repositories removed, packages downgraded with `--oldpackage`, a
  `downgrade` row appended to `/var/log/mtui.log`, or, if transactional, a
  reboot. Another tester's lock on such a host, the unreadable lock of a lost
  one, or a transactional one whose products could not be read, no longer
  stops the rollback of the peer that needs it, and a version probe that fails
  there no longer reports the rollback as failed. Such a peer keeps its test
  update repositories, and the degradation names it with its reason:
  `update did not complete on h1, h2, h3; rolling it back on h1; not on h2,
  which could not work out what to patch; not on h3, whose patch result is
  unknown; the test update repositories are left in place on h2, h3 for
  retry/diagnosis (…)`. A failed rollback names the hosts it did not restore:
  `the update failed and the automatic rollback also failed (…); <hosts> may
  be left partly updated` (#815).
- `checkers` fails, naming the cause, when its TeReGen lookup fails: TeReGen
  unreachable, a body that is not JSON or carries no `checkers` array, or an
  error status, which it now reports with TeReGen's own reason, for example
  `Checker lookup for <id>: TeReGen answered 502 Bad Gateway: SMELT checker
  lookup failed: SMELT is unreachable`. It printed `No checker results for
  <id>` and succeeded, the same answer as an update with none. A 404 is such a failure: TeReGen answers it, with
  its reason, when it has no runs to give, and a 502 or 504 means SMELT
  failed or timed out, so the results are unknown. TeReGen's text is
  stripped of terminal control sequences and cut to 500 characters. TeReGen
  serves checker results for SLFO ids only, so for any other id `checkers` no
  longer asks it and answers `No checker results for <id> (TeReGen serves
  checker results for SLFO ids only)`, as the command help now says (#794).
  `checkers` and `updates` wait up to 60 seconds, not 30, so TeReGen's own 504
  for a slow SMELT arrives instead of a client timeout, and Ctrl-C (or an MCP
  cancel) stops the wait.
  **MCP schema note:** only the `checkers` tool description changes.
- `updates` names the status and reason TeReGen gives when its queue query
  fails, for example `Update queue query failed: TeReGen answered 502 Bad
  Gateway: SMELT update queue lookup failed`. TeReGen answers 502 or 504 when
  SMELT failed or timed out, and `updates` called every failure `(TeReGen
  unreachable)`.
- `prepare --update` names a host it refused because the update's
  repositories do not reach it even when a peer stops the prepare first: a
  peer's missing preparer, another tester's lock on a peer, or a peer's failed
  repository add. The refusal was dropped then, and surfaced only on the next
  run, after the peer's problem was fixed. It now shares one `prepare failed on
  <hosts> (…)` summary with the error that stopped the prepare, whose header
  names the peers as well as the refused hosts, for example `prepare failed on
  h1, h2 (h1: operation lock not taken: held by alice since …; h2: no
  repository of this update matches the host's products (…); nothing was
  installed)` (#818, #827).
- `export -t <host>` rewrites the install checks of the selected hosts only
  and keeps every other row of `testing.install.checks`, the row of a host no
  longer connected included. It used to replace them all with the selected
  hosts' rows, so exporting a host alone dropped the rows of every host
  exported before it. Without `-t`, or with the deprecated `-t all`, the
  checks are still rewritten from the connected hosts. The rows are ordered by
  host, and `export` names the rows it did not rewrite:
  `testing.install.checks: kept the rows of the hosts not selected: <hosts>`
  after a selection, `testing.install.checks: dropped the rows of the hosts
  not connected: <hosts>` after an export of every connected host (#793).
- A cancelled `reload_products` (MCP `job_cancel`, or Ctrl-C in the REPL)
  stops at the next host instead of reloading every remaining host first, also
  on hosts added with no template loaded; a host whose reload is in flight
  still finishes or times out. The command fails as cancelled, naming the hosts
  it reloaded and those it did not reach, unless a host had already failed,
  which it still reports first (#816).
- `reload_products` re-seeds the tracked packages of a host whose products
  changed, the way connecting does, so registering or removing a product
  during validation no longer needs the host removed and added again. A
  package the host still tracks keeps the versions already recorded for it.
  The packages of a product it no longer carries are dropped, except one with
  a recorded before or after version, which is kept as it was so its result
  still reaches the report. Its output names, per re-seeded host, the packages
  gained (`+name`), lost (`-name`) or now required at another version
  (`~name (required <old> -> <new>)`) and those kept for their recorded checks,
  says when the host now tracks no package of the update, and counts the newly
  tracked packages `update` has yet to check. A host whose products did not
  change keeps its packages as they were, as does any host when the report
  carries no package metadata (#802).
- `prepare --update` no longer reports a host as prepared when the update's
  repositories do not reach it: a host whose products match none of them, a
  host whose products could not be read, or every host of an update that has
  none. Nothing was added to such a host, so its install drew only on the
  repositories it already had. It is now left out before anything runs on it
  (no preparer lookup, lock, repository change or install), so it can no
  longer fail its peers' prepare with a missing preparer or another tester's
  lock either. The other hosts are prepared as before, and the prepare fails
  naming it: `<host>: no repository of this update matches the host's products
  (…); nothing was installed`, `<host>: its products could not be read;
  nothing was installed`, or `<host>: this update has no repository to add;
  nothing was installed` (#808).
- `update` no longer reports success on a host the update's repositories do
  not reach, where nothing was installed: a host whose products match none of
  them, a host whose products could not be read, or every host of an update
  that has none. Such a host is left out before anything runs on it (no
  prepare, lock, package check, repository change or patch), and the update
  fails naming it: `<host>: no repository of this update matches the host's
  products (…); it was excluded from the update`, `<host>: its products could
  not be read; it was excluded from the update`, or `<host>: this update has
  no repository to add; it was excluded from the update`. `set_repo --add`
  names an unread host the same way (`<host>: its products could not be
  read`). The other hosts are updated as before; if one of them then fails its
  check, the automatic rollback still runs on every host, the excluded ones
  included (#800).
- An `update` whose peer's patch never ran or could not work out what to patch
  now reboots the transactional hosts whose patch passed, instead of leaving
  their new snapshot staged to activate at the next reboot, and names them in
  `update completed on`; beside a peer that could not work out what to patch,
  such a reboot that does not take rolls the group back, as it does when every
  patch passed. On those failures, and when a peer did not come back from its
  reboot, the hosts it completed on now get the `--newpackage` step, their
  post-update package versions recorded for `export`, and their test update
  repositories removed. The degradation names the hosts it did not complete
  on, which keep theirs, instead of saying the update did not complete at all,
  and a rolled-back update no longer says its test repositories are left in
  place (#809).
- `set_repo --add` no longer answers `<host>: ok` where it added nothing. For a
  host whose products match none of the update's repositories it prints
  `<host>: no repository of this update matches the host's products (…)`
  naming the host's products, and for an update that has no repository at all
  `<host>: this update has no repository to add`. The command fails when no
  selected host got a repository (#789).
- A connected host tracks the update's packages when every target version
  carries a suffix (`15-SP4-TERADATA` for a 15-SP4 TERADATA host, `15-SP6-LTSS`
  for an LTSS one). It tracked none, so `export` refused the host although
  `update` had installed the update. `export` now tells a host that tracks no
  package of the update (`no package of this update is tracked for <host>`)
  apart from one whose tracked packages were never checked, and sends only the
  latter back to `update` (#788).
- `update` no longer attempts an automatic rollback when it cannot take the
  operation lock on every host (another tester holds it, or its state cannot be
  read) — the common case with `--noprepare`, and possible when another session
  claims a host during the pre-update prepare. Nothing had been installed, yet
  it reported `the automatic rollback also failed (…); one or more hosts are
  left partly updated`, and had the lock come free in between it would have run
  the rollback downgrade on hosts the update never patched (#813).
- `list_packages` with `package` naming a package the report already lists, or
  naming the same package more than once, no longer prints its row twice per
  host (#791).
- Bare `add_host` names each arch of a testplatform that no reference host
  covers when the testplatform's other arches matched
  (`testplatform "<testplatform>": no refhost for arch s390x`); such an arch was
  left out of the reply without a line (#787).
- Audit records of a call made with no template loaded (`run`, `lock`, `get`,
  `put`, …) name the hosts added with `add_host`; they had `hosts: []`, so a
  fleet pass's `put source=` recorded its fingerprint against no host. A call
  that addresses no template still names none. A call or background job that
  waited for a `load_template` records the template it then ran on. A `get`,
  `put` or report-document call refused before it resolves a template (several
  loaded and none named, or the named one not loaded) and a background start
  refused at the job cap record no template.
  **MCP schema note:** values only — no new field, no version bump (#783).
- A forced cancel (`job_cancel`, or a client cancelling a running tool call)
  releases the operation locks of the templates its dispatch ran on. A job
  started without a scope that ran on one template no longer releases locks
  on the other templates or on the hosts added with `add_host`, and a cancelled
  call made with nothing loaded releases the `add_host` hosts' lock, and only
  that one, even when a template is loaded before the release runs (#783).
- `report_section_write` and `report_issue_write` declare a type for `value`
  and accept a JSON-encoded string for an object or array target, which some
  clients send for nested values (it was refused with `invalid type: string`).
  `verdict` and `comment` strings are never decoded. **MCP schema note:** the
  `value` property gains a type (`anyOf` object/array/string for sections; `null` is still accepted,
  `object` for issues); every value accepted before is still accepted.
- `openqa_jobs` skips openQA jobs without an id (they had no usable link),
  treats a response without a `jobs` list after the first page as an
  incomplete read, and words the incomplete-read note so it fits every cause
  ("not every job of this build could be read; older jobs may be missing")
  (#714 review follow-up).
- The exported `people.testers` entry reports the real OS and kernel on macOS
  (`macOS-27.2 (26B123)`, `27.2.0`). If the OS or kernel cannot be detected, mtui
  leaves out those fields instead of sending `Unknown-None` / `Unknown`.
- `openqa_overview`: a job-group lookup or openQA query failure shows as
  `ERROR` with its cause, a version without a job group shows as missing, and
  the list is fetched once for both sections (#762).
- Report document writes (`commit`, `approve`, `report_section_write`, ...) are no
  longer refused against a TeReGen that serves `new_issues`: the vendored
  report schema now includes it, so loading no longer flags schema drift.
- A released pool claim (`unlock --pool`) is no longer written back by a
  later `reboot`.
- A TeReGen error body over 2 KiB can no longer crash mtui on a multi-byte
  character.
- Audit records now carry the client's W3C `traceparent` when it arrives on
  the wire (`params._meta`): the server read the typed params `meta`, which
  stays empty on receive, so a wire `traceparent` never reached the record.
  The record's `trace` field is now populated from the canonical
  `context.meta` (#413).
- A teregen `401` names the principal, the `SHA256:…` fingerprint of the key
  that actually signed, and the server that refused, and says which request
  was refused: `/auth/ssh/verify` keeps the five-cause hint, while a write
  refused after a fresh mint says the cache was already refreshed (#730).
- A reboot re-applies the operation lock and pool claim the session held,
  in `reboot` and in the transactional reboot inside
  `update`/`downgrade`/`prepare`/`install`/`uninstall`: `/var/lock` lives on
  tmpfs, so a reservation or pool claim previously ended with the reboot
  while the host stayed attached. A hold taken by someone else in the gap is
  reported instead of failing the run — a display line from `reboot`, a
  degradation diagnostic from
  `update`/`prepare`/`downgrade`/`install`/`uninstall` — and its in-memory
  record is dropped, so a later plain `unlock` skips it instead of trying to
  release it. A re-take that fails with a transport error, or finds a corrupt
  line, is reported the same way, keeping its record: the hold may still be
  ours, and dropping a corrupt line would strand it under a later plain
  `unlock`'s skip while the kept record surfaces it on release (#677).
- `add_host -t` takes the pool claim for the hosts it names and refuses a
  host claimed by another template, naming the holder, instead of attaching
  it silently; pool selection no longer hands out hosts attached by name
  (#679).

- In-band `get`/`put` take the shared gate plus their own template's lock and
  dispatch on a per-call fork instead of holding the exclusive gate and the
  canonical session mutex across the SFTP fan-out, so a transfer on one
  template no longer queues behind the slowest operation anywhere else (#667).
- `openqa_jobs` reads every page of a build's jobs (keyset paging with
  `before=`, until an empty page) instead of only openQA's first 1000, and no
  longer fails on very large builds because one response exceeded the body
  size limit. Past 10000 jobs, or when paging cannot continue, the newest jobs
  read are listed and a note says older ones may be missing (#643).
- A Manual `export` with no connected host (the template dropped to Manual on
  failing install jobs and autoconnect attached nothing) now writes what needs
  no host: `testing.openqa` from the cached install results and the
  `openqa_overview` rows. `testing.install` and the install logs are left for
  an export after `add_host` and `update`, and the output says so. It still
  skips, with a clearer message, when there is no openQA data either (#644).
- The MCP `list_refhosts` tool now accepts `version`. It was missing from the
  tool's input schema and refused as an unknown argument, because the MCP layer
  dropped every argument named `version` as if it were clap's own `--version`
  flag (#681).
- A malformed report document from TeReGen no longer panics the load or the
  `checkout` refresh. Anything but whitespace after the JSON is refused as
  invalid ("trailing characters"). An unknown key whose value only a generic
  JSON parse rejects (an out-of-range number such as `1e400`, a lone surrogate)
  is dropped like any other unknown key, but without the dropped-key warnings.
- `put` (REPL and MCP) no longer opens the destination for truncation, which
  followed a symlink planted at the upload name and wrote through a hardlink to
  another file. The file is staged in a private directory next to the
  destination, set to mode `0770` before it appears, and swapped in atomically
  with `posix-rename@openssh.com`, so readers never see a partial file and a
  symlink or hardlink at the name is replaced, leaving its target untouched. The
  destination path and the `put` schema are unchanged. A host is now refused,
  by name and before anything is written, when its SFTP server lacks that
  extension, when a parent directory is a symlink, is owned by someone other
  than root or the login, or is group/world-writable without the sticky bit, or
  when the path contains `..`; a failed `chmod` now fails the upload instead of
  being ignored. A lost reply to the final rename is reported as "may or may not
  have been published" and is not retried. A cancelled upload can leave a
  private `.mtui-upload-*` directory behind.
- An empty `/var/lock/mtui.lock` or `/var/lock/mtui-pool.lock` may be another
  tester's claim between its create and its write, so mtui re-reads one it
  cannot prove is older than five seconds for up to five seconds before calling
  it invalid, and the error says how long ago the file was modified.
- An SFTP request that fails with an ordinary status (file not found,
  permission denied, an exclusive create that lost the race) no longer makes
  mtui drop its cached SFTP session and replay the request. An exclusive create
  whose reply is lost is returned as a timeout instead of being replayed, so
  the lock layer can inspect the host instead of mistaking its own file for
  another tester's. Reads, appends, truncating writes and requests that never
  reached the server still retry once on a new session after the cached one
  fails.
- Kernel `export` no longer lets one job's install log or LTP result overwrite
  another's when both map to the same file name: every such job now keeps its
  own file, with `-job-<id>` inserted before the extension (for example
  `h-zypper-x86_64-job-41.log`). File names no job collides on are unchanged,
  and files from earlier exports are not deleted.
- `report_file_read` now honours `[mcp] max_input_bytes` mid-line: a file with a
  line longer than the cap used to be read whole before the cap applied, so it
  could return far more than the budget. The read now stops at the cap, cutting
  that line, and `total_lines` counts the lines read so far; the notice says the
  remaining size is unknown.
- `approve -r` and `reject --reviewer` no longer publish the report when the
  action is then refused: the reviewer and document checks, the Slack gate, the
  backend client, the PR-hash gate and the Gitea and OBS assignment checks now
  run before the reviewer is recorded and uploaded (#685). Only the OBS verdict
  check still follows the upload, as it reads the uploaded document.
- `approve` on Gitea now refuses the LGTM if the PR head moved after the hash
  check, instead of approving a head nobody looked at (#685).
- `reject --reviewer` and `request_review` now refuse a report that loaded with
  a stale Gitea hash (`load_template --force-continue`), as `commit` and
  `export` already did, instead of publishing it; `request_review` refuses
  before it posts to Slack (#685).
- `-T/--template`, `unload`, `switch`, `regenerate <RRID>` and the MCP
  `template=` argument accept the short RRID spelling (`S:M:…`, `S:S:…`,
  `S:P:…`). mtui reports and records the canonical id. A short id passed to
  `regenerate` can no longer skip the uncommitted-edits guard (#680).
- Templates loaded in one `mtui`/`mtui-mcp` process, and the sessions of one
  `mtui-mcp` server, no longer share the operation lock on a common refhost: a
  second template's `run`/`update`/`install`/`prepare` now waits for (or, at the
  default `lock_wait = 0`, refuses on) the first one's hold instead of
  re-stamping it, and its abort no longer deletes that lockfile, so their
  `zypper` transactions are serialised (#670).
- `export` writes one install log per openQA flavor and rewrites it in place, so
  repeated exports no longer add timestamped copies that `commit` uploads. The
  document's `testing.openqa.install` scenarios now name the flavor too.
- `export` now writes the `openqa_overview` results (single incidents,
  aggregated updates, build checks) into `testing.openqa`, fetching them when
  `openqa_overview` has not run in this session; previously only
  `openqa_overview --export` did. A failed fetch prints a warning and the export
  continues without those rows.

### Security

- The SSH client stack is updated to `russh` 0.65.4, fixing three client
  advisories: `GHSA-ppq4-8rhp-9xrq` (a malicious server could grow the
  client's memory without bound before authentication), `GHSA-66vf-xq4p-pg7q`
  (a host key and signature that do not match the negotiated host-key
  algorithm were accepted) and `GHSA-7qgr-cjxw-6vjf` (channel-open replies
  were accepted for channels that were not being opened). `ssh-key` moves to
  0.7.0-rc.12 with it, and `rsa` and `pkcs1` to their stable releases; `rsa`
  0.10.0 fixes `RUSTSEC-2023-0071` (CVE-2023-49092, the Marvin timing side
  channel), whose advisory ignore is dropped.

## [26.3.6] - 2026-11-09

### Added

- Published on crates.io as `suse-mtui` (`cargo install suse-mtui`); the
  binaries are still `mtui`/`mtui-mcp`.

### Fixed

- A command that prints nothing for about 60 seconds no longer loses its SSH
  session and returns `exit -1`: the link now carries keepalives, so only
  `connection_timeout` decides when a quiet command is aborted (#683).
- A command whose SSH session is lost before it reports an exit status or
  signal now says so in its stderr (`mtui: SSH session to <host> lost after
  <N.N>s; …`) instead of returning a bare `exit -1` (#683).
- `mtui-mcp`'s `initialize` and `server/discover` replies now report
  `serverInfo` as `mtui-mcp` with its own version instead of rmcp's name and
  version (#657).
- `load_template` given a short RRID (`S:M:…`) now reports the template under
  its canonical id, in both the success and the failure line (#680).
- A repeated `add_host` no longer replaces a host a test-target slot already
  has (losing its command log and `update` record) or re-takes its pool claim,
  and `add_host -t` no longer attaches reference hosts nobody named (#678).
- Automatic `export` now refuses install-log filenames derived from dashboard
  metadata that contain a path separator or control character (or are an
  absolute path), before fetching or writing anything, so a hostile dashboard
  entry can no longer overwrite files outside the install-logs directory. The
  remaining logs are still exported.
- The Slack review gate on `approve` now requires the recorded message to name
  this exact request: a message for `SUSE:Maintenance:1:10` no longer counts as
  a review request for `SUSE:Maintenance:1:1`.
- The Slack review gate on `approve` now refuses when Slack cannot say who the
  bot is (`auth.test` failed, or returned no or a blank user ID), instead of
  carrying on without excluding the bot's own `+1`; `request_review` likewise
  rejects a blank bot user ID.
- `testreport_read` now honours `[mcp] max_input_bytes` mid-line: a file with a
  line longer than the cap used to be read whole before the cap applied, so it
  could return far more than the budget. The read now stops at the cap, cutting
  that line, and `line_count` counts the lines read so far; the notice says the
  remaining size is unknown.
- A template can reattach to its own pool claim on a host after mtui restarts:
  a claim recording the same user and request is adopted whatever PID it
  records, instead of the host being skipped as busy. The existing claim is
  left as it is, so its timestamp is not refreshed.
- A repository URL that embeds credentials (`https://user:token@host/…`) is
  still sent to `zypper` exactly as given, but its userinfo no longer reaches
  logs, prompts, errors or the per-host command log: the `Adding repo` /
  `Removing repo` lines, the failed-removal message, a rejected-URL error, the
  command-timeout prompt and error, and the command and output stored for
  `showlog`, `export` and the report all show `https://***@host/…` instead.
  Output that merely echoes such a URL (a zypper error line) is masked the same
  way. Only a `scheme://…@` authority is recognised: a password printed on its
  own, or carried in a URL path or query, is not.
- The MCP `get` tool now applies `[mcp] max_input_bytes` while reading each
  remote file, instead of downloading the whole file per host and clipping it
  afterwards, so a large file can no longer exhaust memory before the cap
  applies. With a cap set, `size` is the file size the server reports when the
  file is opened (it can differ from the returned bytes if the file changes
  during the read), and a server that reports none now fails the call naming the
  host rather than being read without a bound. `max_input_bytes = 0` still reads
  everything.
- An SFTP request that fails with an ordinary status (file not found,
  permission denied, an exclusive create that lost the race) no longer makes
  mtui drop its cached SFTP session and replay the request. A create, truncate
  or append whose reply is lost is likewise no longer replayed on a fresh
  session: the timeout is returned as it happened, so the lock layer can
  inspect the host instead of mistaking its own file for another tester's.
  Read-only requests still retry once on a new session after a session failure.
  mtui drop its cached SFTP session and replay the request. An exclusive create
  whose reply is lost is returned as a timeout instead of being replayed, so
  the lock layer can inspect the host instead of mistaking its own file for
  another tester's. Reads, appends, truncating writes and requests that never
  reached the server still retry once on a new session after the cached one
  fails.
- An empty or unparseable `/var/lock/mtui.lock` or `/var/lock/mtui-pool.lock`
  (left by a claim that died between creating the file and writing its line)
  no longer reads as a free host, which wedged it: every claim retried against
  it and reported the host as claimed by an unknown owner, `unlock --force`
  did nothing, and a stale reap never fired. It is now an invalid lock file:
  `list_locks` reports it as such, `lock` and pool claims refuse with an error
  naming the host and the file and how to clear it, `unlock --force` (`--pool`
  for the pool claim) removes it, and a plain `unlock` leaves it alone. The
  `[lock] stale_age` / `pool_stale_age` reap applies too, measured from the
  file's modification time because it has no timestamp of its own; a missing or
  future modification time never reaps. A lock line holding non-UTF-8 bytes or
  an empty user is invalid the same way, instead of being read leniently.
- `--version` (`mtui` and `mtui-mcp`) no longer names an unrelated tag
  (`archive/python-main-…`) as the build ref on `main`; it shows the nearest
  release tag of the same `MAJOR.MINOR` series, or the 12-character commit SHA
  when there is none.
- A host is detected as transactional only when it has a
  `transactional-update.conf` and `/` is mounted read-only (from
  `/proc/self/mounts`). A read-write SLES 16 host carrying the config file was
  marked transactional, so `prepare`, `update` and `downgrade` refused it and
  `set_repo` refreshed inside a new default snapshot. When the mount table is
  missing or has no `/` entry, the config file decides as before, since taking
  a transactional host for a standard one would run zypper on a read-only
  root; any other error reading it fails the probe (#686).
- Standalone `set_repo` takes the operation lock before changing repos and
  releases it afterwards, like `prepare`/`update` do — while another owner
  holds a host it now refuses (`Hosts locked: …`) instead of adding or
  removing that host's test repo under them (#665).
- `set_timeout` pushes the new window to already-connected hosts instead of
  only storing it for the next connect, so a timeout raised before a long
  quiet step (or lowered to fail fast) takes effect immediately. `set_timeout
  0` is refused: a zero window would give a headless run a deadline of now.
  Commands aborted by the timeout are now also recorded as timed out,
  instead of looking like any other failed command (#687).
- `prepare` and `downgrade` abort before locking with the names of every
  transactional host they cannot resolve a command for — `host (Product
  version, transactional|non-transactional)` — instead of refusing the whole
  group with a bare `missing preparer` / `missing downgrader`. The
  `install`/`uninstall` message spells the key out the same way. `update`
  resolves every eligible host's updater before its own lock and repo steps,
  so a missing updater aborts with no lock taken and no repo added or removed —
  even a host whose repo add would have failed aborts here first. With prepare
  enabled the prepare step still runs first, so this gate is the first check
  only under `--noprepare` (#682).
- Session-level `list_refhosts`/`updates` (and the other template-free
  commands) no longer hold the active template's entry for the call, so a
  concurrent call on that template no longer fails `template busy` (#666).
- `export` on a kernel update downloads the openQA install and LTP logs again:
  every one was refused as an "unsafe export path component" because the
  openQA base URL ends in `/`.
- Unlocking a lock that someone else removed in the meantime reports it
  released instead of failing with an SFTP "No such file" error.
- `get`/`put` no longer report the previous transfer's `ok` or `FAILED` for a
  host disabled since then.
- `put` of an unreadable local file fails on every host instead of printing
  nothing and succeeding.
- `get <dir>/` creates its local `downloads/<dir>/` directory, so a folder
  download no longer fails on every host; the result line names
  `downloads/<dir>/*.<host>`.
- `reload_products` fails, naming the host, when the products cannot be
  re-read, instead of printing the previously recorded product as reloaded.
- The openQA overview no longer reports a build whose package name contains
  `+` (e.g. `libsigc++2`) as passed: the build was sent unencoded, so openQA
  matched no jobs.
- `regenerate` no longer waits for, and may report success on, a regeneration
  TeReGen refused with a JSON error body lacking an `error` key.
- Gitea review comments reach the PR when the owner or repository name
  contains `pulls`.
- An update whose rpm output lacks its end marker can no longer crash mtui on a
  multi-byte character.
- An invalid endpoint URL in the config file, and a failed `refhosts.yml`
  download, no longer write the URL's `user:password@` to the log.
- `openqa_overview` no longer reports every version as FAILED "Not a valid
  version" when the openQA job-group list is large (#762): the openQA response
  cap is now 64 MiB (openqa.suse.de answers about 19 MB).

## [26.3.5] - 2026-10-27

### Fixed

- `load_template`, `reload_openqa`, `export`, `openqa_overview` and
  `openqa_jobs` send the incident's `project` and `type` to the QEM Dashboard,
  which now requires them; the dashboard openQA data stopped loading with
  HTTP 400 (#717).

## [26.3.4] - 2026-10-10

### Fixed

- A `lock -c <text>` reservation now survives `run`, `update`, `install` and
  `prepare` on the host: they no longer rewrite it without its comment or
  release it when they finish, so only `unlock` (or `unlock --force`) removes it
  (#651).
- The install logs `export` downloads from openQA no longer have every line
  break doubled.
- A failed OBS/IBS `assign`/`unassign`/`approve`/`reject`/`comment` reports
  `obs <verb> failed: …` instead of `osc <verb> failed: …`, matching the
  `gitea <verb> failed` form; the calls never ran `osc`.

## [26.3.3] - 2026-09-15

### Fixed

- Transport failures from every datasource on the shared HTTP client (OBS/IBS,
  Gitea, Slack, TeReGen, QEM Dashboard, oqa-search, refhosts) now name their
  cause —
  `error sending request: Connection reset by peer (os error 104)`,
  `… operation timed out (read timeout)` — instead of the bare
  `error sending request` that hid whether a failed `assign`/`approve` died
  on DNS, connect, reset, TLS or the 5 s/30 s timeouts (#594). The native OBS
  review path (`assign`, `unassign`, `approve`, `reject`, `comment`) also
  reuses the session's shared HTTP client, so concurrent `mtui-mcp` calls
  share one connection pool instead of each operation building one or two
  clients of its own; a CA-bundle failure there now reads `could not build
  OBS client: …`, as it already does for Gitea.
- `approve` and `unassign` now recognise a tester who was assigned with
  `assign -g <group>` after a previous tester had already been assigned to
  the same request (and, typically, had approved it). OBS records that
  re-assignment as a reopen of the group review, which was read as an
  un-assignment, so `approve` refused with `<user> is not assigned to
  request …` and `unassign` with `holds no review assignment` (#596).
- `unassign` without `-g` no longer reverts a group review its caller had
  already approved before being assigned to another group on the same
  request; `approve` and `unassign` now see such a tester as assigned to the
  new group alone.
- `assign -g <group>` on a classic (OBS/IBS) request now refuses when the
  group's review is already approved (`<group> review on request <id> was
  already accepted by <who> on <when>`), is held by another tester (unless
  `--force`), or is already held by the caller. OBS's `assignreview` accepts
  unconditionally, so a mistaken re-assign used to open a fresh review on an
  approved request and block its release until that review was accepted too
  (#599). Every refusal names its way out: re-request the group's review
  (`osc review add -G <group> <id>`) after an approval, `unassign` for a hold
  of your own. `--force`, silently ignored on OBS until now, takes over a
  review another tester holds there — never an approved one and, unlike
  Gitea, never your own: that re-assign changes no OBS state and only logs a
  reopen, which `approve` and `unassign` read as an un-assignment when OBS
  served no placeable assign event for your own review. On Gitea `--force`
  keeps its wider meaning (your own hold too, and without an open group).
- Synthesised MCP array properties (`command`, `hosts`, `package`, …) now
  mirror their help text onto the array object as well as `items`, so clients
  rendering per-property descriptions show one. **MCP schema note:** each
  array property gains a `description` equal to its `items.description`;
  `items` keeps its copy (#545).
- `commit` (and the `approve`/`request_review` paths that commit the
  testreport) now reports what failed and why — `svn <subcommand> failed:
  <svn stderr>` (stderr capped at 1 KB, cut marked `…[truncated]`) —
  instead of the empty `Test report for  does not exist`
  that hid every `svn` failure behind the checkout-missing text (#607).
- `updates -F` now serves `Products`, `SRCRPMs`, `Bugs` and `Creator` from the
  TeReGen queue listing; only `Package-Streams`, `Issues` and `Comments` remain
  unavailable (#415).
- `job_cancel`'s post-abort unlock verdict and the
  `install`/`uninstall`/`update` unlock-failure warning no longer steer a
  failed (transport) release at `unlock --force` — which only bypasses the
  ownership check — pointing at `list_locks` and a plain `unlock` retry once
  the host is reachable instead. The contended arm names the lock's owner,
  marks the caller's own user, and states that `unlock --force` releases the
  whole group of every loaded template (#544).
- `config show` over MCP prints less than at the REPL (#410): the no-argument
  bulk dump is refused (name attributes explicitly), the operator-local values
  (`session_user`, `template_dir`, `refhosts_path`, a `ssl_verify` CA-bundle
  path) are refused, and endpoint URLs print userinfo-stripped. The REPL prints
  everything verbatim as before. No tool schema changed. `config set` of an
  endpoint URL acknowledges with the userinfo-stripped value.
- `config show` and `config set` gained help text; the `config_show`/`config_set`
  MCP tool descriptions are no longer the bare tool name, and `set`'s
  `attribute`/`value` are described.
- `whoami` and `set_log_level` no longer take the active template's per-RRID
  lock over MCP, and slow session-level I/O (`updates`, `list_refhosts`,
  `list_templates`, `config show`) no longer holds the canonical session mutex
  across the dispatch: they run on a per-call fork like a scoped one-template
  call, so they neither serialise against commands acting on the active
  template nor head-of-line-block a scoped resolve behind their own network
  I/O. `set_log_level` mutates the session's log sink, which a fork discards,
  so it still dispatches on the canonical session. Tool names, arguments and
  schemas are unchanged.

## [26.3.2] - 2026-09-04

### Fixed

- `mtui-mcp` over stdio now advertises the `2026-07-28` protocol revision, so
  an MCP client that opens with `server/discover` at that revision connects
  instead of being refused with `-32022` (#591). HTTP still declines it, since
  rmcp serves that revision statelessly and would tear down mtui's per-client
  session on every request.

## [26.3.1] - 2026-09-02

### Changed

- `run` now prints its verdict above the per-host output, so it survives the
  MCP `mcp_max_output_bytes` cap even when the body is truncated: a `run
  completed on h1 (exit 0), h2 (exit 1)` roll-call naming every host it ran on
  with its exit code, followed by `FAILED on …` when any host exited non-zero.
  In the REPL only, the `FAILED on …` line is also repeated after the paged
  output, so a terminal user reading the bottom of the screen still sees it.
- The MCP truncation notice no longer advertises the `show_log`/testreport
  offset/limit paging as if it applied to every tool; it now frames that
  recourse as tool-conditional and also names narrowing the call and raising
  `[mcp] max_output_bytes` as universally-available alternatives.
- Destructive and remote-write commands (`update`, `prepare`, `downgrade`,
  `install`, `uninstall`, `set_repo`, `run`, `reboot`, `lock`, `unlock`,
  `add_host`, `remove_host`, `get`, `put`, `approve`, `reject`, `assign`,
  `unassign`, `request_review`, `commit`) no longer fan out over every loaded
  template by default (#575). Bare, each now acts on exactly one template —
  the active one in the REPL, or the sole loaded one — and, over MCP with
  several loaded and none named, refuses with an error naming the loaded RRIDs
  instead of silently acting on all of them. Pass `-T`/`template=` to target
  one explicitly, or `--all-templates`/`all_templates=true` to fan out as
  before. `get`/`put` are REPL-only here: the MCP `get`/`put` tools are the
  hand-written in-band transfer tools (#434), untouched by this change and
  already refusing the same way.
- `--all-templates` is now tri-state (`--all-templates=false` suppresses
  fan-out) instead of a plain flag; it was previously inert on every
  fan-out-by-default command (`list_*`/`show_*`/`openqa_*`/etc.), which always
  fanned out regardless of the flag's value. The MCP `all_templates` tool
  parameter follows: it is now a plain `boolean` with no default (was
  `{"type":"boolean","default":false}`), and its description states each
  command's actual default rather than a generic one.
- `get` in a session with no template loaded (`add_host` without a
  `load_template`) now refuses with `no report working directory` instead of
  downloading into `<cwd>/downloads/` — the download target is the report
  working directory, and there is none. Load a template first. REPL-only: the
  MCP `get` tool is the hand-written in-band transfer tool, which already
  required a loaded template.
- The MCP server is now built by default. `cargo build`/`cargo build
  --release` at the repo root now produces both the `mtui` REPL and the
  `mtui-mcp` server binaries with no `--features` flag; a build that only
  wants one uses `--no-default-features --features cli` (or `mcp`).
- `run`, `lock` and `unlock` now name the owner of a contended host lock
  (`held by alice since <time>`) instead of the anonymous `locked by another
  owner (skipped)`, `already locked (skipped)` and `locked by another (use
  --force)`; `unlock --pool` likewise names the claim's owner rather than
  reporting `pool claim held by another (use --force)`. A lock stamped by your
  own user is flagged as possibly a second mtui of yours — ownership matches on
  the client PID too, so your own lock read as a colleague's — and every one of
  these lines now points at `list_locks` first and spells out that `unlock
  --force` releases the whole group, not only the contended host.
- `unlock --pool` is now bounded by the same 45 s budget as `unlock --force`,
  so a dead reference host can no longer hold the command open for the full
  SSH timeout, and it reports an error instead of printing `pool claim removed
  on` for hosts it never reached.
- `unlock --force` now reports a host whose lock release genuinely failed
  alongside the hosts that timed out, instead of dropping it from the error.
- `remove_host` now names only the host whose teardown the 45 s budget
  actually cut short (`still disconnecting from <host> after <secs> seconds;
  abandoning`, printed to the display), instead of warning for every host in
  the call.
- `mtui-mcp` teardown (idle-session sweep, graceful shutdown, and stdio exit on
  SIGTERM/EOF) is now bounded end to end: the wait for a busy session is
  charged against the same 45 s budget as the host disconnects, so a
  long-running command can no longer keep a shutting-down server alive
  indefinitely.
- Product Increment (PI) reference-host locking (`[lock] pi_autolock`) now
  brackets the loaded report instead of the review workflow: each host is
  locked as it connects (including a pool-selected host with no `-t`, which
  was never locked before) and released on `unload`/`quit`, matching how every
  non-PI report's pool claims already behave. `approve`/`reject`/`unassign` no
  longer release reference hosts — a tester who approves or rejects and leaves
  the REPL open now holds the PI's refhosts until `unload` or `quit`.
- Backup-refhost retries across a report's pool slots (when a chosen host
  fails to connect and a sibling is tried) now share one time budget (`4 *
  connect_timeout`) and stop once it is spent, instead of walking every
  sibling of every slot to exhaustion. This bounds the whole retry phase at
  around four minutes regardless of report size, instead of scaling with
  `slots x siblings x connect_timeout`.
- The SSH connect handshake (TCP connect, banner, and now auth, which was
  previously unbounded) is capped at 60s by the new `connect_timeout` key
  instead of inheriting the 300s `connection_timeout` (which now bounds only
  the per-command no-output window). A dead reference host is dropped from a
  batch in about a minute rather than five, so a single black-hole host no
  longer stalls a fan-out for the full `connection_timeout` window. If a host
  legitimately needs longer to present its banner (e.g. a loaded s390x LPAR
  or a jump-path host), raise `connect_timeout`.
- MCP SDK moved to rmcp 3.x. `mtui-mcp` now advertises protocol revisions
  `2024-11-05` through `2025-11-25` and declines `2026-07-28`, which removes
  protocol-level sessions and would break per-client HTTP session isolation.
  `[mcp] max_request_bytes` now also sets rmcp's own request-body ceiling
  (previously a fixed 4 MB), so `0` disables both gates.
- `update`/`prepare`/`downgrade` aborting because one or more hosts could not
  be locked now reports `Hosts locked: <host>: <reason>` for every skipped
  host (e.g. `Hosts locked: h2: held by alice since 2026-...; h3: sftp error
  on h3: ...`) instead of the bare literal `Hosts locked`, which gave no clue
  which host or why.
- Every SFTP request's per-op timeout (lock/history file operations) now
  follows `[connection] connect_timeout` (default 60s) instead of a fixed
  10s. A high-latency link that was tripping spurious SFTP timeouts can raise
  the same `connect_timeout` key already used for the SSH handshake; a
  genuinely dead SFTP subsystem now takes up to `connect_timeout` (60s by
  default) to give up rather than 10s.
- `TargetLock::lock` (and the pool claim, which shares it) now reconciles a
  lock create whose reply timed out by re-reading the lockfile: if it landed
  with our own user+PID it is adopted as ours instead of the operation
  failing and stranding an orphan lock reported elsewhere as `Hosts locked`;
  if it landed with someone else's identity it is correctly refused. Only one
  such reconciliation pass is made per `lock()` call — a second timeout
  propagates as a real error.
- A connection now opens one SFTP subsystem and reuses it across every
  `sftp_*` call instead of a fresh channel+handshake per operation — a
  `lock`/`update` on a high-latency host now costs one SFTP handshake per
  host instead of one per operation. The shared subsystem is invalidated and
  transparently re-handshaked (with the failed request retried once) if a
  request against it times out or hits a transport error, so a session the
  peer silently dropped is recovered on the next call rather than surfacing
  as a hard failure.
- `sysinfo`'s `/etc/products.d/*.prod` parser now decodes non-UTF-8 bytes
  lossily (replacement characters) instead of failing outright, matching how
  `/etc/os-release` parsing already handles the same host-supplied-text
  problem. A host with a mojibake product file now degrades rather than
  failing `sysinfo` outright.
- The MCP over-budget truncation notice now also points at `show_log`'s
  `--offset`/`--limit` paging.

### Fixed

- `list_refhosts --testplatform` no longer declares `-T`, which collided with
  the shared `-T/--template` flag every command carries — the short bound to
  `--template` instead, so `list_refhosts -T <query>` reported the query as an
  unloaded template, and building the parser panicked outright in a debug
  build (#562). `--testplatform` is long-form only now; `-T` on `list_refhosts`
  unambiguously selects a loaded template, as on every other command.
- `list_refhosts --free` no longer force-removes stale operation locks on the
  hosts it lists (#573).
- `list_refhosts --free` now also reports the pool claim, not just the
  operation lock (#574). The table's `lock` column gains `pool` and
  `locked+pool` values; `--json` keeps `lock`'s existing vocabulary and adds a
  `pool` key (the claiming RRID, or `null`).
- `list_refhosts --free` no longer reports a reachable host as `unreachable`
  just because its pool-claim lock is garbled or unreadable; it keeps the
  operation-lock verdict and reports the pool claim as unset instead.
- An unqualified `update`/`downgrade`/`set_repo`/… over MCP with several
  templates loaded used to run on **every** loaded template — a request about
  one RRID could patch, downgrade, or re-point the repos of every other
  loaded update in the session (#575). It now refuses instead, per the
  `Changed` entry above.
- `lock`/`unlock` now honour `-t`/`--target`: a bare call used to fan out over
  the whole active template regardless of `-t`, so `unlock -t <host>` released
  every host's lock, not just the named one (#571). A bare `lock`/`unlock`
  also now excludes disabled hosts, matching `list_locks`.
- `lock`/`unlock`/`unlock --force`/`unlock --pool` no longer report `locked`/
  `unlocked` for a host they never actually reached (#571): an unconnected
  host now reports `skipped, not connected` instead of a false success.
- A plain `unlock` (no `--force`) now releases only the operation lock **this
  session's own group took** (#571): on a refhost shared by two loaded
  templates or two MCP sessions, it used to release the other one's lock too,
  since ownership on the wire is per-process, not per-template. A lock this
  session never took — a stranger's, or a sibling template's — is now skipped
  with a `list_locks`/`--force` pointer instead.
- `lock` no longer overwrites another loaded template's deliberate,
  comment-marked reservation (the PI assignment lock, an operator's
  `lock -c <text>`) when the wire's PID-based ownership check cannot tell the
  two `TargetLock` instances apart (#571); it now refuses instead.
- `--all-templates -t <host>` now skips a loaded template that does not own
  `<host>`, instead of dispatching into it and failing with `HostNotConnected`
  — the same host-less skip a `-t`-less fan-out already applies, extended to a
  named host that simply belongs to a different template (#575).
- A failed `update` now reports, in its tool result and on the display, that
  the test update repositories are left configured on the hosts for
  retry/diagnosis and that `set_repo --remove` clears them. The fact was
  `tracing::warn!`-only, so an MCP client — whose result never carries the
  server's stderr — was told nothing, even though the same fact was already
  reported when the post-update cleanup failed.
- `switch <RRID>` now actually moves the active template. It reported success
  and left the pointer untouched: `Command::run` snapshots the active RRID
  before dispatch and restored it afterwards, undoing the whole point of the
  command. REPL-only; `switch` is on the MCP deny-list.
- `load_template` now makes the newly loaded template active even when
  another was already active, as `list_templates`, the REPL prompt and the
  docs already described — the same restore-after-dispatch defect as
  `switch`. Under `mtui-mcp`, the active pointer is the resolution target of
  every `Scope::Single` tool that falls back to it when given no RRID, so an
  unscoped call to one of those (e.g. `regenerate`) now resolves against the
  newest load instead of a stale one.
- `regenerate <RRID>` now leaves the regenerated template active after the
  reload unconditionally — even one already loaded but inactive, or with a
  different template active — instead of reverting to whatever was active
  before; announced in the command's output when it moves the pointer.
- `run`'s `command` argument now states its contract in the help text: argv
  tokens, no shell, and a pipeline needs three tokens (`sh`, `-c`, the line).
  It previously read only "Command to run on refhost", so `["cat /etc/os-release"]`
  looked correct and reached the remote shell as one shlex-quoted word. Behaviour
  is unchanged; the string propagates to `mtui-mcp`'s `command` property
  description, `run --help` and `docs/src/cli.md`.
- `export` in the `Manual` workflow now fails instead of writing a verdictless
  testreport when *no* selected host has recorded package versions — the signal
  that this session never ran `update` (the before/after versions are
  process-local, so a second session holding the same hosts had them empty). It
  used to print a `WARNING:` and exit 0, which an MCP client read as success.
  The template is left untouched; a partially verified fleet still exports with
  the per-host warning. New `export --allow-unverified` writes the unverified
  scaffold anyway.
- A command dispatched with nothing loaded — or, under concurrent MCP tool
  calls, one that lost the race for its template's entry — no longer acts on
  the process working directory. The no-report sentinel carried a
  `<cwd>/None` placeholder path, so `analyze_diff`/`show_diff` read
  `<cwd>/source.diff` (surfacing as `No such file or directory`), `checkout`
  ran `svn up` in the cwd, and `commit` ran a real `svn add --force
  install_logs` + `svn ci` there — committing the user's own files to whatever
  repository the cwd belonged to, if it was an SVN working copy holding an
  `install_logs/` directory (`[mtui] install_logs` is a relative name by
  definition, resolved against the checkout dir). They now refuse with `no
  report working directory`.
- A dispatch that lost the race for its template's entry now refuses with
  `template busy: <rrid>` instead of running against the no-report sentinel.
  Unsetting the sentinel's path (above) only covered commands that touch a
  path; one reading just hosts or metadata answered *about nothing* and exited
  0 — `list_hosts -T <rrid>` reported `No hosts connected.` for a template that
  had them. Under fan-out only the contended template fails, the rest still
  run — and a contended template is no longer reported as `skipped: no
  connected hosts`, which had let a fan-out (`update`, `run`, `reboot`, …) exit
  0 having quietly not run on it. Nine commands that name no template and
  ignore whatever was active (`unload`, `switch`, `load_template`, `config`,
  `help`, `list_refhosts`, `list_templates`, `updates`, `quit`) are unaffected:
  a hold on a template they never read is not their problem. `regenerate` is
  not among them — equally self-targeting, but it *does* read what it was
  handed, so a bare `regenerate` against a held entry now says `template busy`
  instead of the misleading `Metadata not loaded`.
- `list_templates` now shows a template held by another dispatch as `busy (in
  use by another command)` instead of dropping the row, which read as "not
  loaded" — the same collapse-into-absent as above, in the listing.
- MCP: `config set` no longer runs on a per-call fork whose `Config` is a value
  copy. `config` is `Scope::Single`, so with a template loaded it resolved to
  one RRID, took the dispatch gate's scoped arm, and the write was discarded
  when the call returned; it now dispatches against the canonical session.
  `config_show` stays on the shared path and keeps running concurrently. The
  REPL was never affected.
- MCP: `config_set` now reaches the engine. Every call failed with `error: the
  following required arguments were not provided: <ATTR> <VALUE>` (exit 2):
  the tool's arguments live on the `set` subcommand, but argv was rebuilt from
  the parent `config` parser, which does not declare them, so both were
  dropped after validation had already accepted them. The same defect made
  `config_show`'s `attributes` filter a no-op — it always printed all 41
  attributes.
- `prepare` now installs only the packages a host's own products actually
  compose, when the loaded report's metadata says which those are (the
  `binaries` block). Previously every enabled host was sent the update's whole
  package list, and a host whose products ship only part of it failed the
  install with zypper's "capability not found" (104). A host whose products
  compose none of the list is now failed by name — naming the host, its
  products and the packages — rather than sent a list zypper will refuse, and
  a report whose metadata carries no `binaries` block is unaffected.
- `update` now excludes such a host — its prepare established no package
  baseline there — *before* taking the group operation lock, adding the test
  repo, resolving each host's updater and running its pre/post package version
  check; the `--newpackage` prepare that follows the update is scoped the same
  way. One refused host can no longer abort the update for the peers that do
  compose it, whether by a contended lock or an unsupported updater, nor have
  its own repositories reconfigured, nor draw an update-sanity warning for a
  patch it never received — nor be named in a log line — after being reported
  as excluded.
- An architecture the metadata's `products` declares but its `binaries` ship
  nothing for now composes nothing, so a host on it is refused by name instead
  of falling through to the whole package list. An architecture the metadata
  never mentions, and a product listing no architecture at all, still fall open.
- `update` now surfaces its non-fatal degradations — a composition refusal, a
  prepare host failure it warns past, a failed `--newpackage` step, and the
  three ways the post-update test-repo cleanup can go wrong (a lock failure, a
  stale repo, a stranded operation lock) — in the command's returned
  diagnostics, not only `tracing::warn!`. An MCP caller previously saw a bare
  success with no sign the run was partial; a REPL operator already saw these
  on the terminal, since `mtui`'s own subscriber writes there.
- `update` now prints `update completed on <hosts>` on success, like every
  other fan-out. Its only output was the update check's non-fatal diagnostics,
  which a clean transaction never emits, so a successful `update` wrote nothing
  and the MCP tool returned an empty result. The confirmation is printed above
  those diagnostics (the head of an MCP result is what survives
  `max_output_bytes`), so a run that recorded a degradation is qualified —
  `update completed on h1: the patch passed its checks, with 2 degradations
  reported below` — rather than claiming the whole run succeeded. Only
  degradations are counted: a check's own recognised sections (the
  vendor-support notice, extra rpm output) are routine on a healthy update and
  leave the confirmation bare.
- `checkers` no longer prints a red `?          ?` row per run. An element
  of the served `checkers` array is a *run* whose verdicts live in its
  `results[]`, not a flat `{name, status}`, and the success vocabulary
  (`passed`/`success`/`ok`/`done`) never matched the served `PASS`/`WARN`, so a
  shape fix alone would still have painted green checks red. Output is now a
  per-run header (`checker_type` plus the non-zero counts) and one
  `<status> <check_type>` row per result — pass/skip green, warn yellow,
  fail/error/recerror red, running/wait/unknown dim, anything else verbatim —
  with the first line of a non-passing check's output. The payload schema is
  **inferred from a single observed SLFO response**, so it is parsed
  defensively: a run — or one verdict inside it — that does not match is
  skipped with a warning naming its *key set* only, never the body, which
  carries customer-visible check output, and a missing or non-array `checkers`
  container warns rather than silently reporting no results. Every field the
  payload contributes to a row — output, `checker_type`, `check_type`, `status`
  — is bounded to 200 characters, cut on a character boundary and marked
  `…[truncated]`, so a newline-free output cannot put a whole 16 MiB response on
  one row; `--full-output` waives the bound for the check output only.
- Text mtui did not author is filtered of terminal control sequences before it
  is printed: `ESC`-introduced sequences, the 8-bit C1 introducers (U+009B CSI,
  U+009D OSC — invisible to the previous `ESC`-only filter, so an OSC 52
  clipboard write got through), stray control characters including `\r`, and the
  bidi overrides. `\n` and `\t` are kept. This covers `checkers` on both the
  summary and `--full-output` paths, and the interactive pager, which
  `run`/`show_log`/`show_diff` feed with host and diff output.
- `prepare --installed` (`-i`) now probes each host once and installs the
  packages that host already carries in a single transaction, instead of
  running one conditional install per package. On transactional (SL-Micro)
  hosts the previous per-package loop opened a fresh `transactional-update`
  snapshot for every package, so every package but the last was left inactive
  after the reboot while the run reported success. The flag is now a filter on
  the package list rather than a different install shape, so `-i` and plain
  `prepare` install the same way. A host whose probe fails is reported by name
  and is not prepared; a host carrying none of the requested packages is
  skipped without a failure.

- MCP: a client that sends `notifications/cancelled` for an in-flight
  foreground tool call now actually drops the dispatch and releases the
  `CommandLock` it held, instead of the notification being silently ignored.
  For a testreport/transfer tool this is a plain drop (neither can hold a host
  operation lock); for a synthesised command tool (`run`/`update`/…) it is the
  same two-stage sequence `job_cancel` uses — a cooperative signal, a short
  grace period for the dispatch to unwind at its own checkpoint, and only then
  a forced abort that best-effort releases `/var/lock/mtui.lock` on the hosts
  the call actually locked, naming the outcome in the error text. This only
  fires for a client that sends the notification explicitly — on stdio (the
  default transport) there is no per-request connection to drop, so a client
  that just stops waiting is not covered; use `background=true` + `job_cancel`
  for that case.
- `job_cancel` on a force-aborted job now also releases the operation lock of a
  host that was attached with no test report loaded (`add_host` before any
  `load_template`). The post-abort unlock walked only the loaded-template
  registry, so a lock stranded on such a host was left held until the session
  ended — and the reply's "a host lock may have been left behind" was then
  literally true. A host whose release outruns the budget is now reported with
  the bare `list_locks`/`unlock` remedy (the no-report group has no RRID, so
  `list_locks -T <rrid>` does not apply to it). (#485)
- `quit` (including `exit` and `Ctrl-D`), MCP session close, and the MCP
  idle-eviction sweep now disconnect hosts that were attached while no test
  report was loaded (`add_host` before any `load_template`), releasing their
  remote `/var/lock/mtui.lock`. Previously teardown only reached hosts owned by
  a loaded template, so such a host kept its SSH connection for the life of the
  process and an operation lock taken on it was never released — not even by
  process exit. `quit reboot` / `quit poweroff` now apply the boot action to
  these hosts too. (#478)
- An `update` whose automatic rollback also fails now reports that in its
  result instead of only in the server's tracing, so an MCP client is told the
  hosts are left partly updated (#558).
- `update` no longer patches a host whose test update repository failed to
  register: it excludes the host, undoes the partial add, releases its lock,
  and reports a failure naming it, instead of running the patch script
  against a repo that was never added and silently reporting success on a
  host it never touched (#551). A repo that was already registered (the
  documented `update --noprepare` retry after a failed run) is no longer
  mistaken for a failed add. A failed repository *refresh* alone leaves the
  host in the update as a degradation, not an exclusion — an unrelated broken
  third-party repo must not cost a good host its patch.
- `set_repo --remove` and the post-`update` cleanup now report a failed
  `zypper rr`, instead of silently treating it as success: zypper's `rr` exits
  non-zero on a genuine failure, but a bare `--remove` previously trusted the
  fan-out's own exit code, which only ever reflected the trailing `zypper ref`.
- `prepare` now aborts when its repo add/remove failed but the trailing
  `zypper ref` still succeeded — previously that masked failure went
  unnoticed and prepare proceeded to install packages against a repo that was
  never actually (un)registered.
- An exported `install_logs/<host>.log` for a host where no
  `zypper`/`transactional-update` command ever ran (lock contention, a dropped
  link, or `export` run without `update`) now says so outright instead of
  being header-only or, for a host `export` never collected data for,
  zero-byte (#487).

### Added

- The first prebuilt packages: x86_64 `.deb` and `.rpm` on the release page,
  next to the tarballs, split into an `mtui` and an `mtui-mcp` package. Static,
  so no libc floor. On openSUSE prefer the OBS build — these are x86_64 only and
  carry the same `Name:`, so the two compete by version alone.
- `export --allow-unverified` (MCP `allow_unverified`) writes the unverified
  scaffold when no selected host has recorded package versions. Additive,
  optional schema change.
- `[connection] connect_timeout` (default 60s): the SSH connect handshake
  (TCP connect, banner, and auth) now has its own budget, separate from
  `connection_timeout`.
- MCP: `add_host` and `load_template` gained the `background=true` parameter
  already available on `run`/`update`/`reboot`/etc., so a fleet-wide connect
  fanning out to several reference hosts stays cancellable via `job_cancel`
  instead of holding the request open for however long a black-hole candidate
  host takes to fail. Additive, optional schema change.
- `load_template` gained `--force-continue` (MCP: `force_continue`), the
  non-interactive equivalent of the REPL's "Force continue loading template
  ?" fallback prompt: it loads a checked-out template as-is when its hash
  still differs from the Gitea PR and TeReGen has already refused to
  regenerate it (already hand-edited). Previously this prompt's
  non-interactive default was unconditionally "no", so such a template was
  permanently unloadable under `mtui-mcp` — reachable only from the REPL
  (#517). A load that force-continues past a stale hash now also prints a
  `warning:` line naming the mismatch, so the fact is visible in the tool
  result and not just `mtui`'s own log output. Additive, optional schema
  change; no behaviour change for existing callers that omit it.
- `remove_host`, `unlock --force` and `reload_products` no longer hang for
  minutes per host on a peer that vanished without closing its SSH link
  (#477). Each now runs under the same 45-second teardown budget that already
  bounds `quit`, template removal and the MCP idle sweep: `remove_host` and
  `unlock --force` tear their hosts down concurrently under one budget for the
  whole call, while `reload_products` applies it per host, so a wedged host is
  abandoned and the pass continues. `unlock --force` now reports each host's
  real outcome instead of printing `unlocked` unconditionally, and therefore
  fails — rather than reporting success — when a host's release itself fails.
  Both `unlock --force` and `reload_products` fail naming only the hosts the
  budget cut short. A teardown abandoned at the budget can leave the remote
  lock file behind; the fleet's stale-lock reaping covers it, as for any
  crashed session.
- `checkers` gained `--full-output`, printing every line of a non-passing
  check's output untruncated instead of a bounded first-line summary, since some
  checks emit long diffs. Available on both the REPL and MCP surfaces; additive,
  optional schema change.
- `show_log` gained `--offset`/`--limit` entry paging (per host, 1-based;
  windowed output labels each host header with the shown range and total, and
  `--limit 0` prints only the per-host headers with entry totals) on both the
  REPL and MCP surfaces. Additive, optional schema change.
- The MCP `testreport_patch` and `testreport_write` tools gained `relpath`,
  the same traversal-guarded parameter `testreport_read` already has, so any
  file in the checkout — an `install_logs/<host>.log` in particular — can be
  corrected without shelling out around mtui (#487). `testreport_patch`
  refuses a `relpath` that does not already exist; `testreport_write` may
  create one, but refuses when its parent directory does not exist. Additive,
  optional schema change.

### Security

- The lockfile refresh brings `h2` to 0.4.19, fixing `RUSTSEC-2026-0258`
  (unbounded empty DATA frames can be used to exhaust memory/CPU on an HTTP/2
  connection).

### Removed

- The `terms` command has been removed, along with the `term.*.sh` launcher
  scripts in `dist/terms/` and the `MTUI_TERMS_DIR` override. It duplicated
  `shell` and was effectively unused, and it was dead on any packaged install
  anyway: nothing set `MTUI_TERMS_DIR` and there was no system-datadir fallback,
  so the installed scripts were unreachable (#566). Use `shell` for an
  interactive session on a host, or `run` for one command across all of them.
- The dead `chdir_to_template_dir` config key has been dropped. It was fully
  plumbed but never read anywhere, so it never had an effect. `config set
  chdir_to_template_dir <value>` now answers `unknown or read-only attribute`,
  and `config show chdir_to_template_dir` now fails with `unknown attribute`
  instead of printing a no-op value. An existing `mtui.toml` still carrying
  the key keeps loading without error — no config edit is required.
- The dead `[mtui] tempdir` (`local_tempdir`) config key has been dropped. It
  was fully plumbed but never read anywhere, so it never had an effect;
  `config set local_tempdir <value>` already answered `unknown or read-only
  attribute` before this change. `config show local_tempdir` now fails with
  `unknown attribute: local_tempdir` instead of printing a no-op value, and
  `config show` with no argument now lists 39 attributes instead of 40. An
  existing `mtui.toml` still carrying `[mtui] tempdir` keeps loading without
  error — no config edit is required. The unrelated `[target] tempdir`
  (`target_tempdir`, the remote scratch directory on target hosts) is
  unaffected and stays.

## [26.2.1] - 2026-08-21

### Added

- `updates` gained osc-qam-style field selection and a scripting output
  (#415): `-F/--field` (repeatable) selects output fields by the names
  `osc qam list -F` uses (`Rating`, `Assigned Roles`, `Unassigned Roles`,
  `Incident Priority`, … — case-insensitive, with spaces/hyphens/underscores
  equivalent), and `--json` (not combinable with `-F`) prints the raw TeReGen
  rows as a JSON array. Fields the TeReGen queue listing does not carry
  (`Products`, `SRCRPMs`, `Bugs`, `Package-Streams`, `Creator`, `Issues`,
  `Comments`) are named in an error instead of rendering empty, and
  `Assignee`/`Assigned Roles` are refused under `--status all`, where TeReGen
  omits the assignment data they would render; `Unassigned Roles` degrades to
  `n/a` on any row carrying no assignment data rather than listing every
  group as open.
- `updates --review-group` gained the short form `-G` and is now repeatable;
  multiple groups are OR-ed via one TeReGen query per group, merged
  priority-descending with duplicates collapsed. **MCP schema note:** the
  `review_group` property of the `updates` tool changed from a string to an
  array of strings.

### Changed

- The zypper `install`/`uninstall` check now shares the `update` check's exit
  code/marker classifier instead of restating it inline, so the two cannot
  drift apart. Reason-string changes on `install`/`uninstall` for the
  `("11"|"12"|"15"|"16", false)` keys: exit `4`/`5`/`8` now let a locked
  update stack, dependency prompt or RPM error name the failure instead of
  always answering "package not found" (only `104` still short-circuits to
  it); a transcript carrying both a dependency prompt and an `Error:` line now
  answers "Dependency Error" instead of "RPM Error"; and a command that never
  produced an exit status now answers "command timed out or failed to run"
  (previously "Unknown Error").
- The REPL line editor moved to reedline 0.50. User-facing deltas: the
  terminal painter no longer misplaces the cursor once a line fills the full
  terminal width, a bottom-flush prompt no longer reuses a stale anchor after
  scrolling, and a multi-line prompt no longer loses its trailing newline. The
  Tab-completion menu is now decided only once the completer has actually
  answered, rather than racing its own redraw.
- The openQA REST client is now built on the `ruoqa` crate instead of mtui's
  own hand-rolled signed-request implementation. User-visible effects:
  `client.conf` discovery is now **tiered and non-merging** —
  `$OPENQA_CONFIG` (when set), else the user config directory
  (`$XDG_CONFIG_HOME/openqa`, or `~/.config/openqa`), else `/etc/openqa` and
  `/usr/etc/openqa`, with the **first tier that yields any file winning
  outright**; a `~/.config/openqa/client.conf` override no longer combines
  with host sections that exist only in `/etc/openqa/client.conf`, it
  replaces them entirely. `$OPENQA_API_KEY`/`$OPENQA_API_SECRET` are now
  honoured as a credential pair, taken ahead of `client.conf`. An openQA
  instance served under a path prefix (`https://host/openqa`) is now
  addressed and signed correctly — previously the prefix was silently
  dropped, yielding 403/404. A bare-authority `--url-openqa localhost:9526`
  now infers `http`, not `https`. A credentialed `openqa_instance` URL
  (`https://user:pass@host`) now has the userinfo dropped when resolving the
  request target, rather than merely redacted for display; and the
  unauthenticated `Accept` header sent with every request changed from `json`
  to `application/json` (both are accepted by openQA).
- `openqa_jobs` and `openqa_overview` now authenticate against openQA when
  `client.conf` has credentials for the target instance (`-u/--url-openqa`'s
  host). Both previously queried openQA unauthenticated even when credentials
  were configured.
- The headless `shell` error message no longer carries a roadmap reference:
  `"interactive shell attach is not available in this mode (Phase 6 REPL
  only)"` is now `"... (REPL only)"`.
- `refhosts.yml` rows now resolve YAML merge keys (`<<: *anchor`) instead of
  ignoring them. This is a side effect of retiring the archived `serde_yaml`
  crate in favour of `serde-saphyr`, which expands merge keys by default;
  refusing them was an artefact of the previous parser, not a deliberate
  schema rule, and merge keys are valid YAML. A `refhosts.yml` document that
  relies on `<<` for shared fields across hosts now loads every host the
  merge expands to, where it previously loaded only the literal rows.
- The git-vs-OBS decision for `assign`/`unassign`/`reject`/`comment`/`approve`
  now comes from the loaded update's own `metadata.json`
  (`gitea_commit_hash`), not from the RRID's `maintenance_id` (#433). During
  the SL-Micro 6.0/6.1 cutover both workflows share the `SLFO:1.1` id space,
  so no rule over the RRID could be correct; an update can also briefly be
  served both ways at once, in which case mtui now drives the Gitea workflow
  and leaves that update's OBS review request untouched. This also fixes the
  update-repository URL layout for a git-served `SLFO:1.1` update (previously
  always treated as OBS-served) and restores the approve-time Gitea
  checkout-hash comparison for it (previously always skipped).
- `list_metadata` now reports `ReviewRequestID`, `Rating` and the Gitea PR
  where the template carries one, and no longer emits the always-empty
  `Hosts` row.

### Fixed

- The MCP `get` tool now returns the downloaded file's content in-band — per
  host, UTF-8 as `content` or binary as `content_b64`, with the full remote
  `size`, an explicit `truncated` flag, and per-host byte caps — instead of
  writing to the server-local `{report_wd}/downloads/` and handing back a path
  a `--transport http` client cannot read (#434). Any host failure fails the
  call with the host named; the REPL `get` command is unchanged.
- The MCP `put` tool now accepts its payload in the call (`content` or
  `content_b64`, placed at the report's remote working directory under the
  given bare `filename`) instead of naming a file on the server's filesystem
  that a remote client cannot create (#434). Oversize payloads are refused
  rather than truncated; the REPL `put` command is unchanged.
- `prepare` no longer reports success while doing nothing (#396): a loaded
  report whose metadata names no package versions now fails the command (REPL
  and MCP) with a diagnosis instead of printing `prepare completed on ...`; a
  host the prepare fan-out could not build a command for now fails the flow by
  name; and an empty package list inside the flow logs a warning (parity with
  `downgrade`). Metadata package entries that do not parse as
  `<name> <op> <version>`, and products left with no parsable entries, are
  logged and dropped instead of silently vanishing, and connecting a host
  whose base product matches no metadata packages now warns that before/after
  version checks cannot run.
- Exported testreports no longer claim a package "is not installed" when its
  version was never checked (#396): a never-observed before/after version
  renders as `package <name>: not checked (no version data recorded)`; a host
  block with no recorded version data keeps its `=> PASSED/FAILED` placeholder
  — and `export` prints `WARNING: no package version data recorded for
  <host>...` on the display — instead of flipping to PASSED; a genuine version
  regression still flips FAILED even when other packages are unverified. A
  version query that never answered for a package is no longer recorded as
  "not installed" either — it renders as not-checked, and the update
  workflow's package check now warns about it separately from a
  confirmed-missing package.
- The QEM dashboard incident lookup for an OBS-served `SUSE:SLFO:1.1` update
  used to key on the maintenance id (`1.1`), so mtui queried
  `/api/incidents/1.1` instead of an actual incident number — a request that
  could never succeed (#433). It now keys on the RRID's review id for every
  SLFO update, matching how qem-bot itself writes the dashboard record.
- The openQA job query for an SLFO update used the RRID's maintenance id as
  the job's `BUILD` middle component, where qem-bot writes the dashboard's own
  incident number there — for SLFO those differ (a dashboard number like
  `4413` versus a maintenance id like `1.2`), so the query has never matched
  a real SLFO job (#433). It also now matches qem-bot's own package-name
  ordering (`sort_packages`): arch-suffixed and `-livepatch-` package names
  are demoted before choosing the shortest, where mtui previously took the
  plain shortest name regardless, which disagreed on a livepatch or
  arch-split submission.
- A Product Increment request no longer issues a QEM dashboard request that
  could never succeed: PI is connected to neither qem-dashboard nor openQA,
  so the fetch is now skipped outright (#433).
- An unreachable openQA instance now reports the actual transport failure
  (e.g. `"...: Connection refused (os error 61)"`) instead of restating the
  request URL (`"...: error sending request for url (http://.../api/v1/jobs)"`).
- `approve` no longer approves a Gitea update whose PR head differs from the
  checked-out testreport without saying so. Interactively it now logs the
  expected/actual hash pair and asks for confirmation (default no); a missing
  Gitea token or a failed Gitea call refuses on both surfaces instead of
  rendering an empty `( -> )` pair headlessly.
- `update` now reaches a verdict on SL Micro and RHEL/YUM hosts. Both have had
  an update command since the port but no post-update *check*, so the flow
  skipped them silently and reported success however the patch went — a locked
  update stack, an unresolved dependency or an RPM error on those hosts was
  simply not looked at, and on SL Micro the host was then rebooted into the
  failed transaction. As on every other host, a failed update check on these
  also drives the group-wide rollback downgrade, which they could not reach
  before.
  SL Micro is judged on the command's output markers and on the patch's exit
  code — and because `transactional-update` absorbs zypper's status and reports
  a flat `1`, that key now fails on any non-zero exit, including failures that
  are not the patch's own (an already-open transaction, a snapshot that could
  not be created). RHEL/YUM is judged only on whether the command ran: that key
  covers every RHEL version, `yum` is `dnf` on RHEL 8/9, and mtui passes the
  whole package list to hosts that carry only a subset — so neither a non-zero
  exit nor an `Error:` line (the template also runs `yum repolist` in the same
  shell) reliably means the update failed.
- An `update` whose patch command fails now fails the update, on both zypper
  and SL Micro hosts, even when the patch's output is clean. The two update
  templates are multi-line scripts run as a single remote command, and their
  last line was the repo-cleanup loop — whose status is `0` whenever it finds
  nothing to remove — so the shell reported that and discarded the
  `zypper -n in -t patch` / `transactional-update -n pkg in -t patch` status
  before anything could read it. Each template now captures the patch's own
  status and exits with it — unless it never got as far as the patch, which is
  the entry below — and the remote command text visible in `show_log`
  transcripts changes accordingly.
  The exit code is classified rather than compared against zero. `100`-`103`,
  `106` and `107` are zypper's *informational* results and still pass — `102`
  is "reboot needed", the routine outcome of patching a kernel, and `107` means
  a package's `%post` script failed although the package itself is installed
  and registered. (`103`, "restart needed", also passes: zypper installed the
  patch that updates the package manager itself, and any *remaining* patches
  need a second run — the post-patch `zypper patches` line in the transcript is
  what shows those.) `104` reports "package not found" ahead of the output
  markers. Every other failing code — `4`, `5`, `8` and anything else non-zero
  — lets the markers speak first, so a locked stack, a dependency problem or an
  RPM error keeps its own, more precise reason; with nothing recognised in the
  output, `4`/`5`/`8` report "package not found" and the rest "Unknown Error".
  Without the informational carve-out a host that patched perfectly would fail
  its check and fire the group-wide rollback downgrade, reverting every healthy
  host in the group. A host carrying none of the update's products still
  passes: the patch command is skipped rather than run with no operands.
  On SL Micro the classification is in practice just "`0` passes": upstream
  `transactional-update` absorbs zypper's status and returns only `0` or `1`,
  so neither the informational codes nor the package-not-found ones can reach
  the check on that key.
- An `update` on a host that could not work out **what** to patch is no longer
  reported as a successful update (#447). Both zypper templates decide whether
  to patch from `zypper -n patches` and the `awk` that filters its output, and a
  failure of either — exit `6` on a host with no repositories, `7` on a locked
  ZYpp stack, an unreadable rpmdb, an `awk` that is broken or missing — produced
  an *empty* patch list, which is indistinguishable from the legitimate "this
  host carries none of the update's products". The patch was then skipped and
  the script exited `0`, so mtui reported an update it had never installed.
  Both are now captured with their own status read before anything can
  overwrite it; the script prints
  `mtui: could not determine what to patch: <command> exited <status>` and exits
  with that command's own status. The check reads that line ahead of the
  exit-code rules — the two statuses share one numeric space, so nothing else
  could tell them apart — and reports the new reason **"could not determine
  what to patch"**, which an operator (or an MCP client) sees instead of
  "Unknown Error" or "package not found".
  **Exit `0` counts as an answer here, and `106` only while the update's own
  repository is still listed** — deliberately narrower than the rule the
  patch's own status is read against. `106` ("some repository had to be
  disabled temporarily") is routine for a *patch*, but on the listing step it
  may mean the disabled repository was the update's own, in which case the
  missing patch would go unnoticed. zypper raises it for any skipped
  repository without saying which, so instead of judging the status the script
  asks `zypper -n lr` whether the update's repository is there: if it is, the
  skipped one was somebody else's and the update proceeds with a note in the
  transcript; if it is not, the listing cannot be trusted and the update fails.
  A refhost carrying an unrelated stale or unreachable repository therefore
  keeps patching, as it does today. A host carrying none of the update's
  products still passes — an empty list reached with a `0` status is an answer,
  not a failure — and so does an update repo that was simply never added, which
  zypper reports as a perfectly good list without the update's rows.
  `zypper -n refresh` is **not** judged: it returns the same status whether one
  repository failed to refresh or all of them did, so on a refhost with an
  unrelated broken repo it cannot distinguish a fatal problem from a routine
  one. A refresh failure that really does hide the update surfaces on the
  listing step instead.
  Such a host fails the update but does **not** trigger the group-wide rollback
  downgrade: it never ran a patch, so there is nothing half-applied to repair,
  and rolling back would revert every healthy host in the group. A run mixing
  one such host with a genuine check failure still rolls back, on behalf of the
  host the rollback can actually repair; a run mixing one with a host the flow
  lost (a timeout, a dropped connection) does not roll back at all, where it
  previously did — neither host is one a downgrade could repair.
  The remote command text changes again, so `show_log` transcripts change with
  it.
- `downgrade` — and the automatic rollback `update` runs after a failed check —
  could report success while running zero downgrade commands (#451). The
  package version probe was a shell pipeline, and a pipeline reports its last
  stage's status: `awk`'s, which succeeds on empty input. So a failed
  `zypper -n se` (a ZYpp lock, broken repo metadata, an unreadable rpmdb,
  zypper missing) recorded exit `0` with an empty package list, the host was
  taken for healthy, every package was skipped for want of a version to roll
  back to, and the run finished with `done`. The probe now guards the commands
  that produce the list, the same way the update templates do (#447): a failed
  probe prints
  `mtui: could not determine what to downgrade: <command> exited <status>` to
  the transcript and exits with that command's own status, the host's downgrade
  is abandoned, and the command fails (REPL and MCP) naming it. The healthy
  hosts still roll back and still reboot — this run is usually the repair for
  an update that already failed on the group — and the flow no longer logs
  `done` while any host's state is unverified.
  A host carrying none of the packages is still a no-op: `zypper search`
  answers `104` for an empty result table, which stays an accepted, noted
  answer. A skipped **unrelated** repository (`106`) is noted in the transcript
  rather than failing the recovery — zypper raises it for any skipped
  repository without saying which, and a refhost routinely carries one stale
  one. The residual that leaves is named rather than papered over: if the
  skipped repository was the one carrying the released versions, the list is
  short and those packages stay at the update version — which the verdict
  catches whenever the loaded update names required versions.
  The remote command text changes, so `show_log` transcripts change with it.
- `install` no longer fails when a package's `%post` script did. zypper exits
  `107` (`ZYPPER_EXIT_INF_RPM_SCRIPT_FAILED`) in that case — an *informational*
  code meaning the packages "were successfully unpacked to disk and are
  registered in the rpm database" — but the install check's success set stopped
  at `106`, so a routine kernel or dracut scriptlet hiccup was reported as
  "Unknown Error".
- An `update` that timed out, or whose connection dropped part-way, is no
  longer reported as successful on **any** host. The update check had no
  equivalent of the downgrade check's "timed out or failed to run" gate, so a
  patch that never completed left an empty transcript that matched none of the
  failure markers and passed. Such a host fails the command but does **not**
  trigger the rollback downgrade: the flow could not talk to it, so a
  group-wide downgrade could not repair it and would only revert the hosts that
  patched cleanly. A run mixing one lost host with a genuine check failure
  still rolls back, on behalf of the host the rollback can actually repair.
- A transactional host is no longer rebooted by `prepare` or `downgrade` when
  nothing was staged on it — no package resolved to a version to downgrade, or
  no prepare command was dispatched. The reboot was gratuitous on its own, and
  when the downgrade is the `update` rollback it activated whatever the failed
  update had staged, undoing the update flow's own decision not to reboot.
- `prepare --installed-only` reports a package that failed anywhere in its
  per-package run, not only in the last one. It installs one package per
  round-trip but read a single post-run snapshot, and its template exits 0 when
  a package is absent — so a later no-op masked an earlier failure, and the
  host was rebooted into it.
- A transactional host lost to its post-operation reboot keeps its
  `/var/log/mtui.log` row. The row was written after the reboot, so on the one
  host an operator most needs to reconstruct — the one that never came back —
  the append failed and was swallowed at WARN, leaving no record that
  `install`, `uninstall`, `update` or `downgrade` had run there at all. It is
  now written between the command dispatch and the reboot: still never for a
  run that did not start, and still exactly one row per operation.
- `prepare` and `downgrade` no longer reboot a transactional host whose
  package transaction failed. Both flows collected the failure and then
  rebooted every transactional host anyway, activating the very snapshot the
  failure came from. The gate is per-host, matching `install`/`uninstall`: a
  healthy host in the same group still reboots so its staged snapshot
  activates, and every skipped host is named in the log. A failed combined
  transactional downgrade is now also reported as a per-host failure rather
  than relying solely on the post-rollback version verdict.
- `update` now aborts when the pre-update `prepare` step could not run — no
  preparer for a host, a contended operation lock, or the issue repo could not
  be set — rather than adding the issue repo and dispatching the patch to
  hosts on a broken premise. No update patch was dispatched at that point, so
  there is no update for a downgrade to undo; use `--noprepare` to skip
  prepare and patch anyway. A prepare that ran but only reported a per-host
  package-manager failure now warns and lets the update proceed instead of
  aborting it: a healthy SL Micro prepare routinely writes progress to
  stderr, and hard-aborting on that would have blocked patching hosts that
  were never actually broken.
- `update`'s post-success repo cleanup now says why it could not run. When the
  hosts could not be locked to remove the test update repositories, mtui
  silently skipped the cleanup; it now warns with the lock error and that the
  repos are left configured on every host, pointing at `set_repo --remove` as
  the manual remedy. The update itself still reports success either way.
- `update`'s post-success repo cleanup now also warns when the repo-removal
  command itself fails on a host, naming the host and pointing at
  `set_repo --remove`. Previously only a failure to lock the hosts was
  reported, so a removal command that failed after a successful lock left the
  test update repos configured with no warning at all.
- `install`/`uninstall` now name a host whose operation lock did not release,
  instead of dropping the verdict. A stranded `/var/lock/mtui.lock` blocks
  every other tester on that host; mtui now warns with the host and the lock
  error, pointing at `unlock --force` as the manual remedy. A benign
  foreign-owned lock is still not reported, and the operation's own verdict is
  unaffected either way.
- `prepare`, `downgrade`, and `update` now name a host whose operation lock did
  not release, matching the `install`/`uninstall` warning above. Previously
  only `install`/`uninstall` reported a stranded `/var/lock/mtui.lock`; the
  other flows silently dropped the same outcome.
- A forced MCP `job_cancel` no longer strands `/var/lock/mtui.lock` on every
  host of the cancelled job's templates (#405). A job blocked mid host-operation
  cannot stop at a checkpoint, so cancelling it aborts the dispatch — which
  skipped the operation's own `unlock()`, leaving the lock held until the
  session was evicted or someone ran `unlock` by hand, and blocking every other
  tester on those hosts. The cancel now releases it on the job's behalf and its
  reply reports the outcome. The release is scoped to the locks the cancelled
  job's **own host group actually took**, and skips comment-marked (exclusive)
  holds such as a Product Increment assignment lock or an operator's
  `lock -c <text>` reservation: locks are owned per user and PID on the wire, so
  a broader sweep would remove a sibling template's — or another MCP session's —
  live hold on a shared refhost. It is bounded, so `job_cancel` stays
  responsive. The reply names which hosts are now unlocked, which are held by
  another owner, which release failed — with `unlock --force` as the remedy —
  and which *templates* could not be reached inside the budget and whose lock
  state is therefore unknown; a cancel with no held lock to act on says nothing
  extra. A job started without a resolvable template scope falls back to every
  loaded template. A *cooperative* cancel is unchanged: a body that unwound
  through its own flow ran its own unlock discipline. Nothing else is done at
  the hosts; as before, the remote command may still be running there.
- Ctrl-C during a running command no longer kills the REPL outright (#441).
  Killing it skipped every teardown, so each locked host was left with a
  dead-pid `/var/lock/mtui.lock` that blocked the next tester. The first press
  now cancels the command cooperatively — `update`, `prepare`, `downgrade`, and
  fan-outs stop at their next checkpoint with their locks released, while
  `install`/`uninstall`/`run` finish the host operation already under way — and
  the session stays usable afterwards. A second press still force-quits (exit
  130), now naming `unlock --force` as the remedy for whatever locks it strands
  — and without discarding the session's command history, as the old kill did.
  During the session teardown (Ctrl-D or a typed `quit`/`exit`) a press cannot
  cancel anything, because the teardown is what releases the pool claims; two
  presses still force-quit, so a blackholed refhost can no longer wedge the
  exit, and that message names `unlock --pool` as well.
  Ctrl-C at the prompt is unchanged (it clears the line), and Ctrl-C during the
  initial `-a`/`-k`/`--sut` load still exits immediately without teardown.
  Two existing waits are folded onto the same seam: `request_review --watch`
  stops on a cancel (and now also on an MCP `job_cancel`, which could never
  interrupt it before), and `regenerate`'s wait for TeReGen finally honours the
  cooperative-stop hook it always advertised. This also removes a
  non-determinism: `request_review --watch` used to arm the process-wide SIGINT
  handler as a side effect, after which Ctrl-C was silently swallowed for the
  rest of the session.
- A cancel (MCP `job_cancel`, REPL Ctrl-C) that lands inside a command body
  during a multi-template fan-out is again reported as `cancelled: stopped
  after N of M templates` — carrying the interrupted flow's own detail of what
  it had applied — instead of `fan-out failed on ...` with the cancel listed as
  a template failure (#404). A real template failure collected before the
  cancel still outranks it and is still reported as the fan-out aggregate, now
  without the cancel entry padding the failure list — but the stop is no longer
  dropped from that aggregate either: it is appended to the message
  (`fan-out failed on A (A: boom); stopped after 0 of 3 templates; B: <what the
  interrupted flow had done>`), so a caller is no longer left believing the
  templates the stop never reached ran clean. The `stopped after N of M
  templates` count now reports templates actually completed instead of counting
  never-attempted ones as done — as does the `succeeded` log line, which no
  longer names templates the stop never reached.
- `prepare`, `install` and `uninstall` now judge SL Micro (`transactional-
  update`) and RHEL (`yum`/`dnf`) hosts (#406). Both keys had commands for all
  three roles but no post-run check: `prepare` skipped such a host silently, so
  only the coarse "non-zero exit or any stderr" scan spoke for it, and
  `install`/`uninstall` fell back to the exit code alone, reporting every
  failure as "install command failed" with no further attribution. On SL Micro
  the checks now read the same output markers the `update` check uses, so a
  locked update stack, an unresolved dependency prompt or an RPM error is named
  — and, the headline case, a `prepare` that reported a locked stack **and
  still exited `0`** no longer reboots the host into the failed transaction. On
  RHEL the verdict stays deliberately narrow: `install`/`uninstall` judge the
  exit code (zypper's informational `100`-`107` are *not* transferred to
  `yum`/`dnf`), while `prepare` judges only whether the command ran, because
  `prepare --installed-only` renders `rpm -q <pkg> && yum … install <pkg>`,
  which exits `1` on the routine "this host does not carry the package" skip.
  A command that never ran to completion (a timeout, a dropped connection, an
  unconnected host) now gets its own verdict on every one of these keys instead
  of passing on an empty transcript. Neither check treats stderr as a failure:
  both package managers write progress there on a successful run. The verdict
  is taken after **every** fan-out, so `prepare --installed-only` — which runs
  one command per package — is judged on each package rather than only the
  last, whose clean no-op used to mask an earlier one.
  **Reason strings an operator or MCP client sees change accordingly** — the
  typed failure a check routes to, which is what decides whether a group is
  rolled back, is unchanged, and so is the failing host's name: where a check
  and the coarse scan both speak for one host, `prepare` now reports the
  check's sharper reason alone rather than summarising two, which would have
  dropped the host field the summary form cannot carry. A summary over
  genuinely distinct causes on one host also names it once now, instead of
  reading "downgrade failed on h1, h1".
- A `downgrade` on a RHEL host is no longer reported as completed when its
  `yum -y downgrade` never ran (#406) — the last `(release, transactional)`
  key with a downgrade command and no check. As on SL Micro, the check judges
  only that: a rollback that timed out, lost its connection, or never reached
  the host leaves the packages at the update version while the flow ends
  looking done.
- Aborts that had already changed a host no longer leave `/var/log/mtui.log`
  silent (#407). `prepare` now records its own history row once it has
  dispatched an install command — standalone, and for both prepares that run
  inside `update` (the initial one and `--newpackage`'s after the update) — so
  an `update` cancelled at its pre-dispatch gate, or aborted for a missing
  updater, no longer leaves the packages its prepare installed unrecorded on
  every host. The row goes only to the hosts a prepare command actually
  reached, and names only the packages that were actually dispatched: a host
  the flow could build no command for keeps its "nothing was installed"
  failure with no row to contradict it, and a prepare cancelled at package 3
  of 10 records those three, not all ten. A prepare that dispatched nothing
  (cancelled before its first package, an empty package list, no command built
  for any host) still writes no row. On a transactional host the row records
  what was *staged*: it is written before the reboot that activates the
  snapshot, deliberately, because a host that never comes back would otherwise
  leave those packages unrecorded entirely. A full `update` run therefore now
  leaves one row per operation that dispatched: `prepare` and `update`.
  `list_history` gained `prepare` as an `-e/--event` filter value
  (**MCP schema note:** the `list_history` tool's
  `event` enum gained `"prepare"`). A `downgrade` aborted because every version
  probe died now writes its row before aborting: its issue-repo removal had
  already run on every host, and that abort fires precisely on the rollback
  path, where reconstructing what was done to a refhost matters most. The
  cancel message on the update's pre-dispatch gate now says that a completed
  prepare's packages are left in place, instead of only that the update
  command never dispatched.

### Security

- Turning on debug logging no longer hands DEBUG to the third-party HTTP
  transport stack (#439). `hyper_util` logs its connection-pool key — the scheme
  plus the authority, userinfo included — at DEBUG, and a hostile redirect
  (`Location: https://user:pass@host/…`) is never re-stripped, so debug logging
  could print credential-shaped authorities from transport internals. This now
  holds for **every** knob: `-d/--debug`, a runtime `set_log_level debug`,
  `mtui-mcp -d`, and `RUST_LOG` — including a bare `RUST_LOG=debug` or
  `RUST_LOG=trace`, which previously replaced the defaults wholesale and put the
  leak back. mtui's own targets still log at DEBUG; `hyper_util`, `hyper` and
  `reqwest` are capped at INFO, so their warnings and errors still reach the
  operator. Precisely:
  - A `RUST_LOG` carrying a global `debug`/`trace` gets the cap layered on top,
    for each of the three targets its own directives do not already govern.
  - Naming a transport target at `debug`/`trace` (`RUST_LOG=hyper_util=debug`,
    `RUST_LOG=hyper=trace`, …) remains an informed opt-in, and mtui never
    overrides it: the cap is added only where the operator's own directive still
    wins. That is the way to get the transport's own view, and it is now the
    only setting that can print a credential-shaped authority — so mtui prints a
    one-line warning to stderr at startup when one is in force.
  - Nothing else changes: `RUST_LOG=error`, `RUST_LOG=off` and a `RUST_LOG` that
    only names unrelated targets are left exactly as written — the cap is only
    ever added where it *lowers* a target, never where it would raise one.
- Datasource errors and log lines no longer append the unredacted request URL
  (#431). `reqwest`'s own error rendering ends in ` for url (<url>)`, and mtui
  wrapped it in transparent error types, so the URL rode along wherever such an
  error was rendered. It is now dropped where a `reqwest` error enters mtui's
  error hierarchy, and log lines carry a sanitized URL (`https://***@host/…`) as
  their context instead. What was affected:
  - **Returned errors**: the OBS (`ObsError::Http`) and QEM-dashboard
    (`QemDashboardError::Fetch`) types, plus TeReGen's `Fetch`, rendered the URL
    to the user. Gitea's and Slack's `FailedCall` never embedded the transport
    error, so their *errors* were already clean; openQA's path goes through
    `ruoqa`, which already redacts URLs itself, and was never affected.
  - **Log lines**: the OBS send failure (ERROR), the Gitea and Slack API-call
    failures (WARN), TeReGen's GET and POST-regenerate failures (DEBUG), and the
    testreport-log fetch failure (ERROR).
  - **Credentials, not just URLs**: `reqwest` moves userinfo out of the first
    request URL into an auth header, but `error_for_status` reports the
    *redirect-followed* URL — so a `Location: https://user:pass@host/…` answered
    with a non-2xx put the password into the error text verbatim.
- Two mtui-formatted messages that interpolated a raw URL are now sanitized: the
  OBS between-calls timeout (exhausting `[obs] request_timeout` against a
  credentialed API URL printed that URL, password included) and the
  `build_check log … unavailable` warning, which is emitted at the default log
  level and builds its URL from the `[url] testreports` setting.
- The OBS TLS-failure hint no longer names the username as the host it failed
  to verify when the API URL carries credentials.
- TLS-failure detail logs (OBS, Gitea, Slack, at DEBUG) now carry the
  underlying certificate/IO cause instead of `reqwest`'s error kind plus URL,
  which is both more actionable and URL-free by construction.

## [26.1.2] - 2026-08-04

### Fixed

- MCP tool calls passing an array with more than one element (e.g. `add_host`
  `target`, `openqa_overview` `aggregated_groups`, `list_refhosts` `arch`) no
  longer fail with `unexpected argument '<second element>' found`: the
  reconstructed argv now repeats the flag before every element instead of
  emitting it once for the whole list.

## [26.1.1] - 2026-07-27

### Added

- Fuzzing: a `cargo-fuzz` harness (`fuzz/`, detached from the workspace) over
  the untrusted-input parsers — OBS API XML responses, host-fetched
  `*.prod`/`os-release` bytes, remote lockfile lines, the RRID/UpdateID/RPM
  version/package-spec/repo-URL grammars, and template repository metadata.
  CI runs the targets under the address sanitizer on every PR and main push
  via ClusterFuzzLite; a crash fails the job.


### Changed

- Cooperative cancellation now reaches the long-running work itself. The
  serial per-package `prepare --installed-only` and `downgrade` loops stop at
  the next package, and `update` stops at a step boundary — but never once the
  patch command has been dispatched, and the post-failure rollback runs with
  cancellation suspended, so a cancel cannot strand a half-applied update. A
  parallel host fan-out is deliberately never interrupted
  part-way: a host silently dropped mid-batch would be indistinguishable from
  one that ran and succeeded. A cancelled `update` no longer triggers the
  rollback downgrade (the update never ran, and the rollback is itself
  multi-minute work the caller asked to stop); anything an earlier `prepare`
  step installed is deliberately left in place. A cancelled flow is reported
  as cancelled rather than as a generic failure, and carries what it managed
  to do — a cancelled package loop names which packages were applied and which
  were not attempted. A genuine host failure always outranks the cancellation,
  so a broken host is never buried behind a bare "cancelled".
- `install` and `uninstall` now observe cancellation too: MCP `job_cancel`
  stops either one cleanly if it lands before the shared install/uninstall
  template dispatches any command, reporting a cancellation rather than
  running to completion. Previously they had no checkpoint of their own.

- MCP `job_cancel` is now truthful and two-stage. Cancelling a running job
  first signals the new cooperative cancellation seam — today the dispatch
  driver observes it at its pre-dispatch and between-template checkpoints
  (so a multi-template job stops at the next template boundary), and command
  bodies can opt in to stop at their own host/step boundaries — then
  force-aborts the worker after a 1-second grace. The reply says which
  happened, and a forced abort warns that a host operation already in flight
  may still finish on the host. Cancelling an already-finished job now
  replies `job <id> already done/failed/cancelled; nothing to cancel`
  instead of falsely claiming `cancelled job <id>`.
- mtui is now licensed GPL-3.0-or-later (previously GPL-2.0-only, matching
  upstream); see `LICENSE`.
- Internal only, no behaviour change: the OBS/QAM precondition guard is now
  named `skips_maintenance_testreport` rather than `is_slfo`, which claimed
  less than it does — it is true for PI requests as well as SLFO ones.
- The `update`/`downgrade` commands sent to reference hosts no longer carry
  doubled awk braces (`'{{ print $2; }}'` → `'{ print $2; }'`), a leftover of
  an older templating scheme. The two forms are equivalent to awk, so the
  update itself behaves identically; what changes is the command text shown by
  `show_log` and written into the exported `install_logs/<host>.log`, which is
  now what a person would type when reproducing the run by hand.

### Fixed

- A post-operation reboot whose SSH link had gone idle during the (multi-
  minute) package transaction now reconnects before dispatching, as ordinary
  commands already did. Without it the reboot failed to dispatch against a
  perfectly healthy host — and since a failed dispatch followed by a
  *successful* reconnect is exactly the signature of "the host is up but never
  got the command", `update` routed its group-wide rollback on it: an idle TCP
  session could downgrade every host in the group.
- A **disabled** host is no longer rebooted by the post-operation reboot, nor
  probed by it, nor reported by it. It is excluded from the command fan-out,
  so it stages no snapshot and has nothing to activate; rebooting it restarted
  a machine the operator had deliberately taken out of the run. Left
  unreported it also read as "never rebooted" — which `update` treats as
  still-reachable, rolling the whole group back on behalf of a host that was
  never in it. The `reboot` command and `quit --reboot`/`--poweroff` are
  unchanged: they reboot whichever hosts the operator named.
- `install`/`uninstall` now check whether a host's install/uninstall command
  actually succeeded *before* rebooting its transactional (read-only-root)
  snapshot into it. The install/uninstall template used to reboot first and
  run its real verdict afterward, so a failed install on a transactional host
  was rebooted into anyway; the check now runs first and a failed host is
  named at WARN and excluded from the reboot — healthy transactional hosts in
  the same run still reboot.
- `install`/`uninstall`/`prepare`/`downgrade`/`update` now fail, naming the
  host, when a transactional (read-only-root) host reboots and does not
  reconnect. The reboot outcome used to be logged at ERROR and discarded, so
  every one of these commands reported success on a host it had just lost;
  `update` specifically reports the new `UpdateFailure::Reboot` and — since
  the host is unreachable — skips the rollback downgrade it runs for a check
  failure.
- A transactional host that *never rebooted at all* is no longer reported as
  updated. The reboot outcome above records only whether the host reconnected,
  which left two failures reading as success: a reboot that was never
  dispatched — the failed dispatch leaves the SSH session live, so the
  reconnect that follows returns immediately — and a reboot the host accepted
  and silently ignored (a masked `rebootmgr`, a systemd inhibitor, a polkit
  denial), which leaves it up on the old snapshot. The post-operation reboot
  now takes the same boot-id snapshot and verification the explicit `reboot`
  command already performed, and records a failed dispatch; the explicit
  `reboot` command gains the dispatch check it was also missing.
- `update` now decides on the rollback downgrade from *why* a reboot failed,
  not merely that one did — refining the `UpdateFailure::Reboot` behaviour
  described above. The rollback is group-wide, so it runs only when it can
  actually repair every host that failed: when all of them are still reachable
  but running an un-activated snapshot (the new `UpdateFailure::RebootNotTaken`)
  — the split-brain a rollback exists to undo. If any failed host is
  unreachable the rollback is skipped (`UpdateFailure::Reboot`), because
  reverting the healthy hosts cannot repair a machine nothing can reach. Every
  failed host is named either way.
- `install`/`uninstall`/`downgrade`/`update` now write their
  `/var/log/mtui.log` history row *after* dispatching a command on the host,
  not before. A run that never starts (no doer resolves, the host is held by
  another tester, or it is cancelled at the entry gate) leaves no row at all,
  where it previously left one recording work that never happened; a run
  that dispatched a command and then failed still leaves exactly one row, now
  timestamped at the end of the operation rather than the start. A run hard-
  aborted mid-flight (MCP `job_cancel`'s post-grace abort) now leaves no row
  where it previously left one recorded before the work started.
- A `-t <host>` subset operation no longer silently resets the `[connection]
  max_parallel` fan-out bound to its built-in default: splitting the host group
  for a subset op carried only the workflow provider, dropping the configured
  bound (and, before this, any session state pushed down beside it).
- `analyze_diff` now reports plain `Version:` bumps in a spec file. A misplaced
  word boundary meant the pattern demanded a word character straight after
  `Version:`, so the conventional form (`Version:` then whitespace, then the
  value) was skipped while the unusual `Version:1.2.3` was matched — whether a
  bump appeared in the report depended on the packager's whitespace style. Both
  added and removed `Version:` lines are now listed under "Version / macro
  changes:"; `%define`/`%global …ver…` macro bumps match exactly as before.
- Corrected a user-facing typo: `list_products` labelled each host's product
  list "Referenece host:" — inherited verbatim from the Python implementation,
  where it was the string's only occurrence and had no consumer — and now
  prints "Reference host:". Affects the REPL and the `list_products` MCP tool.

### Removed

- The `dryrun` per-host state has been dropped from `set_host_state` (and the
  MCP tool it synthesises). This is an intentional deviation from upstream
  mtui: hosts now support only `enabled`/`disabled`. A `dryrun` value is
  rejected as an invalid state, not silently remapped.
- The `serial`/`parallel` execution modes have been dropped from
  `set_host_state` (and the MCP tool it synthesises). This is an intentional
  deviation from upstream mtui: every host now runs in the parallel batch, and
  the serial-barrier "press Enter key to proceed with `<host>`" prompt no
  longer occurs. `list_hosts` no longer prints a `(parallel)`/`(serial)`
  suffix. A `serial` or `parallel` value is rejected as an invalid state, not
  silently remapped.

### Fixed

- Gitea assign/unassign/approve/reject markers now record the login of the
  Gitea account that owns the configured token (resolved once via
  `GET /api/v1/user`) instead of the local session user. When the two names
  differed, the marker disagreed with the account Gitea attributes the comment
  to. If the lookup fails, it falls back to the session user so the action still
  completes. Passing an explicit user still overrides both.
- `docs/src/configuration.md` documented the default `[mcp]
  session_idle_timeout` as `1800` (upstream Python mtui's value); the actual
  default is `14400`, chosen so an idle HTTP MCP session outlasts rmcp's own
  streamable-HTTP keep-alive floor. The runtime behaviour was never wrong —
  only the documented value was.
- `install` and `uninstall` ran no command on any host while reporting
  `install completed on <hosts>`. Both drive a shared operation template that
  resolves each host's package-manager command through an injected provider;
  nothing ever injected one, so the template failed to resolve a plan, logged to
  the tracing subscriber, and returned as if it had succeeded. The per-host
  verdict then read exit codes from hosts nothing had run on and found no
  failures. Over MCP the diagnostic went to the server's stderr, so a client saw
  only success. Both commands now execute, and a run that cannot start (no
  package-manager command for a host's product release, or a host locked by
  another tester) is reported instead of being logged and swallowed.
  `prepare`, `update`, and `downgrade` were never affected — they resolve their
  commands directly and bypass that seam.
- `uninstall` would have run the *install* command had the provider been wired:
  the only test covering it used a stub that returned the same command for every
  role, so the assertion pinned `zypper -n in -y -l` for an uninstall. It now
  runs `zypper -n rm` from the uninstaller table.
- An `install` that finishes with one of zypper's informational exit codes
  (100-103, 106 — "update needed", "reboot needed", "restart needed", "repo
  skipped") is no longer reported as a failure. The verdict now consults the
  install check table, which also names the failure it finds ("package not
  found", "update stack locked", "RPM Error", "Dependency Error") instead of a
  flat "install command failed". Output on stderr no longer fails an install
  that exited cleanly — zypper, `transactional-update` and `yum` all write
  warnings there on success. Product keys with no check table (`slmicro`, `YUM`)
  are judged on the exit code alone.
- An `install` or `uninstall` that cannot start because a host's product has no
  package-manager command now names that host and its product. The underlying
  error reports only the role and release, and a host whose product never parsed
  has no release, so the message read `Missing Installer for ` — while aborting
  the operation for every host in the group.

## [26.0.3] - 2026-07-23

### Added

- New `[connection]` config keys `reboot_timeout` (default `10` seconds) and
  `reboot_retries` (default `10`) control the reconnect budget `prepare`,
  `reboot`, and `update` use after rebooting a host: `reboot_timeout` is the
  backoff base and `reboot_retries` the number of attempts beyond the first,
  giving a slow/high-latency host (e.g. aarch64, cross-site refhosts) up to
  ~12.7 minutes by default to come back before it is marked failed. Both are
  visible in `config show`, settable with `config set`, and overridable with
  the new `--reboot-timeout`/`--reboot-retries` CLI flags.

### Fixed

- `prepare`/`reboot`/`update` no longer falsely mark a slow-to-reboot host as
  "reconnect after reboot failed" when it is still mid-boot: reconnect after a
  reboot now retries with a growing backoff (`reboot_timeout`/`reboot_retries`,
  ~12.7 minutes by default) instead of a fixed ~1.2s burst of 6 attempts.
  Because fan-out aggregates per-host failures, one slow host previously failed
  the whole batch. Non-reboot paths (a dead SSH link mid-`run`/`shell`, or the
  `sftp` pre-op check) are unaffected: they still fail fast on the first probe.

## [26.0.2] - 2026-07-22

### Fixed

- The `https` refhosts resolver no longer aborts when it cannot write its
  on-disk mirror to a read-only `refhosts.path` (e.g. a package-managed
  `/usr/share/qam-metadata/refhosts.yml`): the freshly downloaded database is
  now used in-memory and a warning is logged instead. A separate warning fires
  when the configured `refhosts.path` directory is missing or not writable.
  The `refhosts.yml` I/O error message no longer misreports a write failure as
  a read. `docs/src/configuration.md` now documents the real default
  (`~/.local/share/refdb/refhosts.yml`) instead of a stale path.

## [26.0.1] - 2026-07-22

### Changed

- **MTUI has been rewritten in Rust.** This release replaces the Python
  implementation with an idiomatic Rust successor: two static binaries (`mtui`,
  the interactive REPL, and `mtui-mcp`, the MCP server), no Python runtime or
  virtualenv, async-native parallel host fan-out, and generated shell completions
  and man pages. The command surface, RRID grammar, refhosts/testreport formats,
  and MCP tool surface are preserved so the tool keeps interoperating with the
  SUSE maintenance ecosystem. Configuration moves from INI (`~/.mtuirc`) to
  sectioned TOML with XDG paths.

  The version jumps to 26.0.0 to align with the maintenance-tooling release
  calendar. The previous Python releases remain available on the `16.0.x`
  through `19.0.x` maintenance branches.

### Added

- New `request_review` command: posts a review request for the loaded update to
  a Slack channel and records the resulting message in the testreport template,
  committing it so the request is visible from any checkout. With `--watch` it
  then polls the message for reviewer reactions (👍 approves, 👎 rejects, skin
  tone ignored) until a verdict or timeout, and Ctrl-C stops watching without
  killing mtui. The integration is **off by default** and configured under
  `[slack]`: set `enabled = true` plus a `token` and `channel` to opt in. The
  token is masked as `<set>` in `config` output and never logged. Over
  `mtui-mcp` the command is exposed with `background=true`, which is how a
  `--watch` run should be started there.
- Enabling the Slack integration also gates `approve`: an update can only be
  approved once its review request has been acknowledged in Slack by someone
  other than the bot, and only if the recorded message still names that RRID
  (so a marker copied between templates cannot launder an approval). If Slack
  cannot be read, `approve` fails closed. There is no per-command bypass — the
  gate is turned off by configuration (`slack_enabled = false`), which is
  explicit and auditable. `reject` is never gated. With Slack disabled (the
  default) `approve` behaves exactly as before.
- New `[lock]` config keys `pool_reap_stale` (default `true`) and
  `pool_stale_age` (default `86400` seconds) give the host-arbitration pool claim
  the same stale-lock reaping the operation lock already had. A pool claim orphaned
  by an uncatchable exit (`SIGKILL`, panic, power loss) is force-removed on the
  next claim attempt once it is older than `pool_stale_age`, so pool arbitration
  self-heals instead of blocking until a human runs `unlock -f -p`. Set
  `pool_reap_stale = false` or `pool_stale_age = 0` to disable it. Both keys are
  visible in `config show` and settable with `config set`.

### Security

- Release binaries are now built with `cargo build --locked`, so a published
  release is compiled from exactly the dependency versions recorded in
  `Cargo.lock` rather than whatever resolved at tag time.
- Pull requests are now gated by `dependency-review`, which blocks a change that
  introduces a dependency with a known high-severity advisory. The code and the
  workflows are additionally scanned by CodeQL and OpenSSF Scorecard, and
  Dependabot now opens security updates for known-vulnerable crates.
- `SECURITY.md` has been rewritten for the Rust tool; it previously asked
  reporters for their Python and paramiko versions and scoped out dependencies
  the project no longer has.

### Fixed

- `mtui-mcp` now releases remote pool claims and disconnects hosts when it shuts
  down, on both transports. Over **stdio** the parent exiting (stdin EOF, e.g.
  `/exit`) or a `SIGTERM` now runs the same teardown the REPL's `quit` does;
  previously the process fell off the end of its serve loop and left the loaded
  template's `/var/lock/mtui-pool.lock` claims held on the reference hosts. Over
  **http** a clean Ctrl-C or `SIGTERM` now tears down **every** live client
  session, not just idle ones; the idle sweeper only ever reclaimed quiet
  sessions, so a busy server leaked active sessions' pool claims and SSH
  connections on shutdown. (An uncatchable exit — `SIGKILL`, panic, power loss —
  still cannot run teardown; the new pool-claim stale reaping below is the
  recovery for those.)
- Concurrent `refhosts.yml` HTTPS refreshes no longer stampede the server.
  When several sessions or commands hit a stale cache at once, one of them
  downloads while the rest wait and then read the freshly written cache —
  a single download at a time instead of one per caller. If that download
  fails, the callers that waited on it fail over to the next resolver
  immediately instead of each repeating the doomed download, so a down
  server costs one transport timeout, not one per caller.
- The `-t`/`--target` argument description is now correctly shortened on the
  `mtui-mcp` wire. Its terse-rewrite rule had drifted from the actual help text
  and silently stopped matching, so every host-targeting tool advertised the
  long form; the manifest each client re-reads is now a little leaner again.
- `config set` now rejects `0` for the positive-only integer keys
  (`connection_timeout`, `max_parallel`, `refhosts_https_expiration`,
  `slack_poll_interval`, `slack_watch_timeout`, `lock_wait_poll`), matching the
  config-file loader's `validated_positive!` guard. Previously a runtime `set`
  could store a `0` the file would reject, contradicting the command's own
  promise that it cannot store what the file refuses. `lock_stale_age` and
  `lock_wait` still accept `0`, as the file format does.
- The `--connection-timeout` flag (on both `mtui` and `mtui-mcp`) now rejects
  `0` at parse time, for the same reason: the config-file loader refuses a
  non-positive `connection_timeout`, so the CLI must not be able to express one.

### Removed

- The `lrun` command (run a command in the local shell) has been removed from
  both the REPL and the MCP server. It never made sense over MCP — the client
  already has its own local execution, which is why it was permanently
  deny-listed there — and in the REPL a tester is already at a shell. Use the
  shell directly, or `run` for commands on the reference hosts.

---

_The entries below document the final Python releases, retained for history._

## [19.1.0]

### Changed

- `mtui-mcp` starts faster and ships a leaner tool manifest. The headless
  server no longer imports `prompt_toolkit` (~115 modules, ~170ms) at startup —
  it is loaded lazily only when the interactive REPL actually reads a line — and
  the text-returning tools no longer advertise a redundant `{"result": string}`
  `outputSchema` nor echo their output back as `structuredContent`. That trims
  ~9KB (~2.4k tokens) from the `list_tools` manifest the client re-reads each
  session; MCP clients should read tool output from the text content block (as
  before) rather than `structuredContent`. Large single-command `run` output is
  also accumulated without the previous quadratic buffer growth.
- `openqa_overview` is substantially faster. Its independent openQA/OBS HTTP
  round-trips -- the per-version single-incident queries, the per-group and
  per-version aggregated day-walks, and the per-log `build_checks` downloads --
  now run concurrently instead of one after another, while results are read back
  in the original order so the rendered overview is unchanged. The openQA
  job-group list is fetched once up front and shared across the fan-out.
- Loading a template / connecting reference hosts is faster for multi-target
  updates. `refhosts.yml` is now parsed once per report and shared across every
  testplatform (and with the product-drift check) instead of being re-parsed
  (~1s each) for every testplatform during autoconnect / `add_host`.
- Rebooting a host group is faster. After the reboot is dispatched, the hosts
  are now reconnected concurrently instead of one at a time, so the fixed
  per-host reconnect wait (~10s) overlaps across hosts rather than stacking.
  The wait itself is kept (it guards against reconnecting to a
  still-shutting-down sshd); only the serialization is removed. Most visible on
  transactional (SL Micro) updates, which reboot every host.

## 19.0.1 - 2026-07-17

### Added

- The QAM review actions (approve/assign/unassign/reject/comment) now call the
  OBS/IBS API directly instead of shelling out to the external `osc qam`
  plugin — no `osc` library and no subprocess. Credentials are read from the
  user's existing oscrc (SSH-signature auth, reproduced in-process with
  paramiko), so the `osc-plugin-qam` dependency is no longer required. The
  oscrc is located exactly like `osc` itself — `$OSC_CONFIG`, then
  `$XDG_CONFIG_HOME/osc/oscrc`, then `~/.oscrc` — so set `$OSC_CONFIG` to
  point mtui at a non-default oscrc. Two
  behaviour notes: OBS TLS is now governed by `[mtui] ssl_verify` rather than
  oscrc's own TLS knobs (`sslcertck`/`cafile`/`capath`/`no_verify`); and the
  new `[obs] request_timeout` (default 180s) is a coarse between-call budget
  layered over the per-call HTTP timeout, not a hard mid-call kill. All OpenSSH
  key types are supported — Ed25519, ECDSA and RSA (signed with `rsa-sha2-512`)
  private-key files, as well as keys held by a running ssh-agent (selected by
  the oscrc `sshkey` fingerprint, or as the passphrase-protected counterpart of
  a key file). Under headless `mtui-mcp` the backend never prompts for a
  passphrase: an encrypted key is used only via the agent, and anything
  unresolvable fails closed. A new `[obs]` config section (`api_url`,
  `request_timeout`) is introduced.
- `mtui-mcp` is now much more token-efficient. Tool schemas are automatically
  slimmed of redundant pydantic boilerplate (the per-field `title` keys and the
  `anyOf: [T, null]` optional-field unions), shrinking the tool-list payload
  sent on every request by roughly a quarter with no change to what the model
  can call. A new `[mcp] tool_profile` setting selects the exposed tool surface:
  `full` (default, every tool — unchanged behaviour) or `core` (a curated
  everyday subset that roughly halves the payload), fine-tunable with the
  `[mcp] tools_allow` / `tools_deny` lists. A new `[mcp] max_output_bytes`
  setting (default `100000`, `0` to disable) caps a single tool result, with
  oversized output truncated and a notice pointing at the testreport read
  paging.
- `unload` is now exposed as an `mtui-mcp` tool. It takes an RRID and drops
  exactly that loaded template (closing only its host connections), leaving the
  others loaded — the addressable counterpart to `load_template` for MCP
  clients. It is single-target by design and never fans out, even with several
  templates loaded. (`switch` stays REPL-only; select a template per call with
  the `template` parameter.)
- New `regenerate` command — regenerates the loaded update's test-report
  template via the TeReGen API (`POST /reports/{id}/regenerate`), waits for the
  generation job to finish, and reloads the fresh template. Supports `--force`
  (overwrite an existing unedited template), `--ignore-inconsistent`
  (regenerate despite inconsistent metadata, e.g. an arch mismatch), and
  `--no-wait`. The wait shows a TTY spinner interactively and can be
  interrupted with Ctrl-C, and over `mtui-mcp`
  it is a slow command that can be backgrounded (`background=true`). The
  stale-template loader (when a checked-out template's hash no longer matches its
  Gitea PR) now offers to regenerate via TeReGen, delete the local checkout, and
  wait for the rebuild in place of the old static hint.
- New `updates` command — lists the update queue, fetched live from the TeReGen
  API (`GET /api/v1/updates`, fed from SMELT) and sorted by priority. Each row
  shows priority, status, kind (SLFO / Maintenance / ...), deadline and the
  RRID; the queue merges gitea-sourced updates (SLFO/SL-Micro) with the classic
  Maintenance updates in QAM testing. By default it shows the actionable pickup
  queue — **unassigned** updates that are **in testing** — so bare `updates`
  is usable without wading through released entries; pass `--status all` for the
  full queue (every status and assignee). Optional `--review-group`/`--status`/
  `--limit` filters. This is the TeReGen-backed replacement for the removed
  `smelt_updates`/`smelt_requests` commands.
- `updates` gained assignment exposure (restoring functionality dropped with
  SMELT): `--assignee <user>` and `--mine` (the current session user) filter the
  queue to updates assigned to that user, while `--all-assignees` shows every
  update regardless of assignee (overriding the unassigned default) and
  annotates each row with its assignee. Requires the matching TeReGen
  `/updates` assignment support.
- New `checkers` command — lists the build-check (checker) result runs for the
  loaded update, fetched live from the TeReGen report API
  (`GET /reports/{id}/checkers`). This is the TeReGen-backed replacement for the
  removed `smelt_checkers` command (same data, now via TeReGen instead of SMELT).
  Report-bound and fans out across loaded templates like the other inspection
  commands.
- Multiple templates can now be loaded at once. `load_template` adds a template
  to the session instead of overwriting the currently loaded one (loading an
  already-loaded RRID reloads and replaces it). New commands manage the loaded
  set: `list_templates` shows every loaded template (RRID, host count, workflow
  mode, and which one is active), `switch <RRID>` changes the active template,
  and `unload <RRID>` drops one template, closing only its host connections.
  `quit` now disconnects every loaded template's hosts. The bottom toolbar shows
  the loaded-template count and the active RRID.
- Action commands now fan out across every loaded template by default. `run`,
  `update`, `prepare`, `install`, `uninstall`, `downgrade`, `export`, `set_repo`,
  `reboot`, `put`, `get`, `commit`, `checkout`, `approve`, `assign`, `unassign`,
  `reject`, `comment`, `show_diff`, `analyze_diff`, `reload_openqa`,
  `openqa_overview`, `openqa_jobs`, `smelt_update`, and `smelt_checkers` run once
  per loaded template, each against its own hosts/report, with the output of each
  template prefixed by an `=== <RRID> ===` banner. A new `-T/--template
  RRID` flag scopes such a command to a single loaded template, and
  `--all-templates` forces fan-out explicitly. When a fanned-out command fails on
  one template it keeps running on the others and reports an aggregate failure at
  the end.
- Report-bound inspection commands `list_metadata`, `list_bugs`,
  `list_update_commands`, `list_versions`, `list_packages`, and
  `show_update_repos` now fan out across every loaded template too (previously
  they only reported the active one), and accept the same `-T/--template` and
  `--all-templates` flags.
- Host-locking commands `lock` and `unlock` and host-listing commands
  `list_hosts`, `list_locks`, `list_timeout`, `list_sessions`, `show_log`, and
  `list_history` now fan out across every loaded template by default (previously
  they acted on the active template only), each acting on that template's own
  hosts with the output prefixed by an `=== <RRID> ===` banner. They accept the
  same `-T/--template` and `--all-templates` flags to scope a single template or
  force fan-out explicitly.
- Tab completion for the `-T/--template` and `--all-templates` flags on every
  fan-out command, completing the loaded template RRIDs as values (like `switch`
  and `unload`).
- Host arbitration for multi-template fan-out. Each loaded template draws a
  *distinct* free reference host per test-target slot (product + version + arch
  + addons) from the shared pool, arbitrated in-process so two templates never
  collide on the same host; claimed hosts carry an identifying `mtui pool <RRID>
  [<owner>]` remote-lock comment and are released on `unload`/`quit` and when an
  mtui-mcp session closes. New `lock.wait` / `lock.wait_poll` options make a busy
  host *queue* (polling) instead of failing immediately, so several fanned-out
  templates wait politely on an exhausted pool. This arbitration is always on;
  scope a command with `-T` to act on a single template.
- mtui-mcp gained multi-template parity. Fan-out action tools expose optional
  `template` (scope the call to one loaded RRID) and `all_templates` parameters;
  a call without them fans out across the session's loaded templates. A
  backgrounded fanned-out slow command now mints one job per template (visible in
  `job_list`, individually pollable and cancellable) instead of a single job for
  the whole fan-out.
- `list_locks` and `unlock` gained a `-p`/`--pool` flag to act on host pool
  claims instead of the zypper/operation lock. By default both commands operate
  on the zypper/operation lock only (pool claims are no longer shown by
  `list_locks`). `unlock --pool --force` removes a pool claim held by another
  user or template.

### Changed

- `analyze_diff` was reworked to handle complex OBS `source.diff` files. It now
  parses the diff section by section (coping with multiple spec files and
  repeating `other changes:` blocks) and produces a review-friendly summary:
  changed source archives, patches added to / removed from the spec (flagging
  any added patch missing from the changelog), version/`%global` bumps, and
  `bsc#`/`CVE-` references. The define-vs-apply cross-check now warns only on a
  genuine mismatch and is skipped for `%autosetup`/`%autopatch` packages, and
  changelog matching is literal (a `.` in a patch name is no longer a wildcard).
- `set_workflow`, `add_host`, and `remove_host` now fan out across all loaded
  templates by default (each acting on that template's own report and host
  list), matching the other action commands. Use `-T RRID`/`--template RRID` to
  scope a single command to one loaded template, or `--all-templates` to request
  fan-out explicitly.
- Over `mtui-mcp`, tools that previously acted on the "active" template now fan
  out across every loaded template when more than one is loaded and no
  `template`/`-T` is given, since MCP has no client-addressable active pointer
  (`switch` is REPL-only). Pass `template=RRID` to scope a call to a single
  template. `list_templates` no longer shows the `*` active marker over MCP
  (the marker remains in the interactive REPL).
- Over `mtui-mcp`, the testreport file tools (`testreport_read`,
  `testreport_logs`, `testreport_patch`, `testreport_write`, `testreport_fill`)
  gained an optional `template=RRID` parameter selecting which loaded template's
  checkout to act on. With more than one template loaded they now refuse an
  unscoped call (naming the loaded RRIDs) instead of silently editing the
  last-loaded one; single-template sessions are unchanged.
- Over `mtui-mcp`, `testreport_read` now accepts an optional `relpath` to read
  any file under the loaded template's checkout (traversal-guarded), defaulting
  to the report's `log` file when omitted. This absorbs the former
  `testreport_read_file` tool (see Removed); `testreport_logs` still lists the
  auxiliary `build_checks/` and `install_logs/` files, now fetched via
  `testreport_read`.
- Over `mtui-mcp`, loading a template (`load_template`, `regenerate`) no longer
  moves the session's active-template pointer. The active template is REPL-only
  navigation state; setting it on every load made it hidden, unaddressable
  state that let unscoped tools silently act on the last-loaded template.
  Clients now address a template explicitly per call (`template=`/`-T`), and an
  unscoped action fans out across all loaded templates. A single-template
  session is unchanged (the registry's active fallback is the only loaded
  report).
- Over `mtui-mcp`, tool calls now run **concurrently across different
  templates** within one session: a command (or testreport tool) scoped to one
  loaded template holds only that template's lock, so work on other templates
  (and backgrounded per-template jobs) proceeds in parallel instead of queuing
  behind a single session-wide lock. Two calls on the *same* template still
  serialise, and registry-mutating commands (`load_template`, `unload`) take an
  exclusive gate that briefly drains in-flight per-template work. Per-call
  stdout/display capture is now isolated per call so concurrent commands never
  cross-contaminate each other's output.

### Removed

- The `mtui-mcp` `testreport_read_file` tool has been removed; its function is
  now served by `testreport_read` with the new optional `relpath` parameter
  (which defaults to the report's `log` file). Replace
  `testreport_read_file(relpath=…)` calls with `testreport_read(relpath=…)`.
- The initrd / pre-post custom-check framework has been removed. The
  `PreScript`/`PostScript`/`CompareScript` hook engine that copied probe
  scripts onto reference hosts and ran them before/after an `update` (diffing
  the pre/post output to flag regressions), the shipped probes
  (`check_initrd_state`, `check_vendor_and_disturl` and their `compare_*`
  scripts, plus the standalone `doit.sh` harness), the `update --noscript`
  flag (and its `mtui-mcp` tool parameter), and the per-host `scripts:` section
  in the manual test-report export no longer exist. The `=> PASSED/FAILED`
  install verdict is unchanged — it still derives from the package-version
  check. The zypper exit-code validators that confirm an `update`/`prepare`/
  `downgrade` actually succeeded are unaffected.
- SMELT support has been removed; report data is now sourced from the TeReGen
  report API (`[teregen] api`, default `https://qam.suse.de/api/v1`). The
  `Smelt` data-source client, the `smelt_update`, `smelt_updates`,
  `smelt_requests` and `smelt_checkers` commands, and the `[smelt] url`
  configuration option no longer exist. Picking up an update now surfaces its
  priority/deadline from TeReGen (`metadata.json` priority/deadline fields)
  instead of SMELT. `smelt_checkers` is replaced by the new TeReGen-backed
  `checkers` command and `smelt_updates`/`smelt_requests` by the new `updates`
  command (see Added) — all SMELT-sourced data now flows through TeReGen.
- Location support has been removed. The `set_location` command, the
  `-l`/`--location` command-line option (both `mtui` and `mtui-mcp`), and the
  `mtui.location` configuration option no longer exist. Legacy `refhosts.yml`
  files that group hosts under top-level location keys are still read: every
  group is now merged into a single host pool. A stray `location =` line in an
  existing config is harmless and simply ignored.
- The `set_session_name` command and the `session` field in the bottom toolbar
  (and the `:name` suffix it added to the prompt string) have been removed. They
  are redundant now that multiple templates can be loaded at once and the toolbar
  shows the active template's RRID alongside the loaded-template count.
- The `-c`/`--clean-hosts` flag on `load_template` has been removed. Host
  carry-over between templates no longer happens (each template owns its own
  hosts), so the flag that toggled it is obsolete.
- The SSH password fallback has been removed. When public-key authentication to
  a host fails, mtui no longer prompts for a root password; the connection is
  reported as failed instead. This removes a rarely-used fallback whose prompt
  got overwritten by sibling hosts' output when connecting a group of hosts in
  parallel, leaving an unclear UI. Set up working SSH key authentication to the
  target (verify with `ssh root@<host>`).

### Fixed

- Colorized log formatting no longer corrupts the record for other handlers
  on the same logger: the formatter used to overwrite each record's
  `levelname` in place, so any second handler (a file handler, a test log
  capture) saw the ANSI-wrapped name instead of `WARNING`/`ERROR`. The
  substitution is now scoped to the colorized handler's own formatting.
  Debug-level caller attribution is also resolved from the calling frame's
  own globals rather than `inspect.getmodule`, which returned "unknown"
  under import hooks that report a different file path than the code object
  records.
- A zypper exit code 104 during `update` is now reported as "package not
  found" instead of the misleading "update stack locked". Zypper's 104 is
  `ZYPPER_EXIT_INF_CAP_NOT_FOUND` (the requested package/capability does not
  exist), not a ZYpp-lock condition, so the old message sent testers chasing
  a lock that was never there; the `update` check now matches the `install`
  check's mapping. Additionally, the failure logs of the update, install,
  prepare and downgrade checks now label the captured command output
  correctly as "stdout:" (it was mislabeled "stdin:"), and an "errocode"
  typo in the downgrade check's exit-106 warning is fixed.
- MANUAL `export` now writes the per-host package-version lines into templates
  that use the indented `      before:` / `      after:` state headers, and
  bounds that lookup to the current host's own block so it can no longer
  wander into a neighbouring host's section. The indented-header lookup could
  never match (a formatting bug hidden by an unindented fallback), so on such
  templates the version lines were omitted (with only a misleading
  "before/after packages section not found" error) and the PASSED/FAILED
  verdict was never filled in. Additionally, when a version line cannot be
  written because the template is malformed (a state header as the very last
  line), the export now logs a warning naming the host and package instead of
  silently skipping the line.
- The lock time shown in "locked by" messages (e.g. by `list_locks` and
  `update`) is now actually UTC, as its label has always claimed. The shared
  lock timestamp was converted to the tester's local timezone before being
  formatted with the "UTC" suffix, so anyone outside UTC saw a time wrong by
  their UTC offset.
- Tab completion of file paths now works for partial paths under `~`: typing
  e.g. `put ~/Doc<TAB>` offers `~`-expanded matches such as
  `/home/user/Documents/`. Previously the completer appended a `/` to the
  expanded text unconditionally, so a partial basename like `~/Doc` was
  treated as the non-existent directory `$HOME/Doc/` and no completions were
  offered at all; typing the exact directory name (`~/Documents`, no
  trailing slash) already worked, but input that already ended in `/` (bare
  `~/`, or `~/Documents/`) got a second slash appended on top of the one
  already typed, e.g. `$HOME//Documents`. Directory candidates (including
  bare `~`'s home-directory entries) are now suffixed with `/`, matching
  shell convention, so a following `TAB` descends into them.
- `quit` (and `exit`/Ctrl-D) no longer hides host-teardown problems: a
  disconnect that crashes, including one that only crashes after running
  past the 45-second teardown window, is now reported as a warning naming
  the affected host. The exit status is still unaffected, but quitting
  already blocked until every disconnect finished before this fix and
  still does — only the visibility of the outcome changed, not the wait.
- SLE 15 LTSS-ERICSSON products are now normalized to a dedicated
  `SLES-LTSS-ERICSSON` product with the whole `-LTSS-ERICSSON` suffix
  stripped from the version. Previously the generic LTSS check ran first, so
  a version such as `15-SP4-LTSS-ERICSSON` was misfiled as `SLES-LTSS` with
  `-ERICSSON` left dangling in the version string, breaking product matching
  for those updates. A compound `LTSS-ERICSSON` branch now runs before the
  generic ERICSSON and LTSS checks, matching the SLE 12 convention where
  every compound LTSS flavor (e.g. `SLES-LTSS-ERICSSON`) is normalized to its
  own product name with a clean version, instead of leaving any flavor
  suffix dangling.
- The local system detection now parses `/etc/os-release` files with
  unquoted values, which the os-release spec allows for values without
  spaces (e.g. `NAME=Fedora` or `VERSION_ID=15.6`). Such values
  previously never matched, so the export footer and the `commit` line
  silently reported an empty distro/version on those systems.
- Corrected user-facing typos: `uninstall --help` described its positional as
  "package to install" (copy-paste from `install`) and now says "package to
  uninstall"; `terms` printed "available terminals scripts:" / logged "Aviable
  term scripts" and now says "available terminal scripts:" / "Available term
  scripts"; a failed openQA connection logged "Cannont connect to openQA" and
  now logs "Cannot connect to openQA".
- `export` in the AUTO and KERNEL workflows no longer fails with
  "No refhosts defined" when no reference hosts are connected. These
  workflows build the template from openQA/dashboard data and never touch a
  connected host, so fanning `export` out across loaded templates now runs
  each one instead of skipping host-less templates and erroring when every
  template was skipped. MANUAL export, which reports per-host results, keeps
  requiring a connected host.
- Under the acceptance-test harness (`ACCTEST_ROWS`/`ACCTEST_COLS`, no
  controlling TTY) the terminal geometry is no longer transposed: the
  fallback returned (rows, cols) while the normal path returns
  (width, height), so the pager wrapped at the row count and printed a
  column-count of lines per page.
- `put` of a directory now preserves the directory tree on the remote
  hosts. Every nested file used to be uploaded flat under its basename, so
  two files with the same name in different subdirectories silently
  overwrote each other (only the last survived, while the per-file success
  log suggested both were transferred).
- Removing a remote directory (e.g. via `FileDelete`/host cleanup) works
  again, and a failed file removal is no longer reported as success. The
  connection layer swallowed the SFTP error internally, so the target
  layer's ENOENT tolerance and its directory `rmdir` fallback were dead
  code; the error now propagates to the layer that handles it.
- The `mtui-mcp` tool-schema slimming no longer deletes a tool parameter
  (or nested object property) literally named `title` or `description`.
  The pydantic-boilerplate strip treated every dict key as a schema
  keyword — including the keys of a `properties` map, which are parameter
  *names* — so such a parameter vanished from the schema while staying
  listed in `required`, making the tool impossible to call correctly.
- Connecting reference hosts in several rounds (e.g. template autoconnect,
  which resolves recorded hosts and testplatform hosts separately) no longer
  drops the earlier rounds from the "Hosts" metadata line: the connected-
  systems map is now merged across rounds instead of rebuilt from the latest
  one, and pruned together with inactive hosts.
- A host-setup failure right after a successful SSH connect (e.g. the
  connection dropping while the remote lock file is written) no longer leaks
  the open SSH session; the half-set-up connection is closed before the host
  is reported as failed — on Ctrl-C too, and equally for `add_host -t`,
  which had the same leak.
- `openqa_jobs --failed` no longer lists still-running or scheduled jobs as
  failures. openQA reports an unfinished job's result as `none`, which the
  filter treated as "not passing" — during active testing an in-progress
  build looked like it had a dozen failures (all red, counted as `none=12`
  in the summary), risking a wrong verdict. Unfinished jobs are now
  excluded from `--failed`, and the listing shows their actual state
  (`running`, `scheduled`, ...) in yellow instead of a red `none`. When the
  filter leaves nothing, the message now distinguishes an in-progress build
  ("No failed openQA jobs ...; 12 of 12 still pending") from a build with no
  jobs at all.
- A command whose output contains non-UTF-8 bytes (a Latin-1 locale, `rpm`
  metadata with odd bytes, `cat` of a binary) is no longer recorded as
  failed. The final decode of the captured stdout/stderr was strict, so a
  single invalid byte raised `UnicodeDecodeError` out of the SSH run; the
  command — which may have exited 0 — was then logged as "failed to run"
  with exit code -1 and its whole output lost. Undecodable bytes are now
  replaced (U+FFFD) and the rest of the output is preserved, matching the
  tolerant per-line debug logging that already existed. The interactive
  `shell` mirror had the same defect, plus a sharper edge: it decoded each
  1024-byte chunk separately, so even a valid multibyte character straddling
  a chunk boundary killed the shell; it now uses an incremental decoder.
- Loading a report whose `metadata.json` omits (or nulls) the `testplatform`
  or `products` key no longer breaks later commands. The parser stored the
  raw `None` over the report's list defaults, so a PI/SL report load died in
  repository parsing with a `TypeError`, and on other report kinds
  `list_metadata` and refhost autoconnect crashed the same way. Both keys now
  fall back to an empty list, like the sibling `jira`/`bugs`/`packages` keys
  already did. An explicitly null `repositories` key — which crashed the
  parse itself (`frozenset(None)`) — is guarded the same way.
- Re-exporting a kernel-workflow testreport no longer silently deletes the
  injected `openqa_overview` block. From the second export on, the kernel
  results stage clears the regression-section body to drop the previous
  run's results — and the overview block, injected just before it, sat
  exactly in that range: it survived the first export and vanished on every
  one after. The overview is now injected after the results stage, so both
  the refreshed kernel results and the overview block survive re-exports.
- The `mtui-mcp` http idle sweeper no longer tears down a session that a
  client re-activated while the same sweep round was running. The sweep
  snapshotted the stale keys and then evicted them one by one; while one
  eviction waited on a slow host disconnect, a client could be handed a
  later stale-listed session (its idle clock freshly reset) — and the sweep
  still closed it, cutting SSH host connections out from under the active
  client's command. Staleness is now re-checked immediately before each
  eviction, so a just-re-activated session is spared.
- Concurrent `mtui-mcp` commands no longer race on the shared `mtui` logger
  level, which could silently drop captured `INFO` log lines from a reply.
  Two overlapping calls (different templates or different client sessions)
  each lowered/restored the process-global level around their log capture;
  the first call to finish restored the stricter level while the other was
  still running, filtering its remaining INFO records before the capture
  handler saw them. The lowering is now reference-counted, so the level is
  restored only when the last concurrent capture ends.
- A blank `[mtui] ssl_verify` value (`ssl_verify =`, usually an unfinished
  edit) no longer turns TLS certificate verification off. The empty string
  used to reach `requests` as a falsy `verify` — silently disabling
  certificate checks for every HTTPS call (openQA, dashboard, TeReGen,
  Gitea). A blank value is now treated exactly like an unset option: the
  verifying default applies and a warning explains how to disable
  verification explicitly (`ssl_verify = false`) if that was really meant.
- `list_history` no longer aborts the whole listing when `/var/log/mtui.log`
  contains a malformed line. The log is appended to over sftp by independent
  mtui sessions, so concurrent writes can tear a line (and the file may be
  hand-edited or rotated); a line whose first field is not a parseable
  timestamp used to raise out of the command, dropping every remaining
  host's history. Such lines are now skipped like the too-few-fields case.
- `list_packages -p <pkg>` no longer prints the literal word `None` for a
  queried package that is not part of the loaded update. The state column
  now behaves exactly like the no-update case: blank when the package is
  installed, `not installed` when it is not — and a not-installed package's
  empty version no longer renders as a literal `None` either.
- `install` and `uninstall` events are recorded in the per-host history
  again (`/var/log/mtui.log`, shown by `list_history`). The history writer
  was handed a nested package list, the resulting `TypeError` was silently
  swallowed, and no install/uninstall entry was ever written — unlike
  `update`/`downgrade`, which recorded fine. The callers now pass flat
  strings, and a failed history write logs a warning instead of hiding
  the error (the write stays best-effort and never breaks the operation).
- Writing a testreport (and every other atomic file write, e.g. the
  refhosts.yml cache) now always encodes UTF-8 on disk, matching the UTF-8
  read path. The write previously used the process locale codec, so under a
  non-UTF-8 locale a template containing non-ASCII content (bug summaries,
  maintainer names) either failed with `UnicodeEncodeError` — losing the
  edits — or silently wrote mojibake that the next load misread. The
  refhosts.yml store now reads with explicit UTF-8 to match (it read with
  the locale codec, which would have mis-decoded the now-UTF-8 cache).
- `commit -m <message>` no longer stores literal double quotes around the
  message in the SVN log. The message was manually wrapped in `"` for a
  shell that is never involved — svn receives the argv list directly — so
  `commit -m fix the thing` recorded `"fix the thing"` verbatim.
- A command that hits the inactivity timeout no longer leaks its SSH channel.
  Both timeout paths (the non-interactive abort used under `mtui-mcp` and an
  interactive "don't wait" answer) raised without closing the channel, so it
  stayed registered on the paramiko transport and the remote command kept
  running — repeated timeouts accumulated orphaned channels and remote
  processes. The channel is now closed before the timeout error propagates,
  and likewise when the wait-prompt is abandoned with Ctrl-D or Ctrl-C.
- Connecting a reference host no longer fails outright when one of its addon
  product files under `/etc/products.d/` is a dangling symlink or otherwise
  unreadable. The base-product path already tolerated exactly this; the addon
  loop did not, so a single stale `.prod` entry made the whole host
  impossible to add. The offending addon is now skipped with a warning.
- The testreport export/commit footer no longer loses the distro and version
  on hosts whose `/etc/os-release` single-quotes its values (permitted by the
  os-release spec). The parser's character classes matched a double quote or
  a literal pipe — `["|]` — instead of double-or-single quote.
- Re-exporting a testreport no longer degrades the template. Manual and
  kernel re-exports used to stack an empty duplicate `Links for update
  logs:` header per run (the links were de-duplicated, the header was not) —
  new links now go under the existing section, and empty duplicate headers
  stacked by earlier exports are cleaned up so damaged templates converge.
  The kernel re-export also duplicated the "All installation tests done in
  openQA" notice on every run; it is now inserted only once and stacked
  copies are reduced back to one.
- An auto-workflow `export` on a template without a `Links for update logs:`
  section no longer deletes everything from the install-tests section to the
  end of the file (export footer and any appended notes included). The
  fallback boundary looked for a line exactly equal to `## export MTUI:`,
  which never matches the real footer; it now scans for the footer as a
  substring.
- Re-exporting a manual testreport now actually refreshes stale per-command
  result lines (`… : SUCCEEDED`/`FAILED`/`INTERNAL ERROR`) for hosts in the
  current session. The host-tracking pattern required two spaces after
  `reference host:` (the template emits one) and compared the whole match
  instead of the hostname, so the cleanup never removed anything; other
  hosts' sections remain untouched.
- `mtui-mcp` no longer corrupts a `commit`/`lock` call that also carries a
  `template` argument, nor a backgrounded `run` that fans out across several
  loaded templates. A `-m`/`-c` message or a `run` command line no longer
  swallows the template-scoping flag, so the message stays intact, the call
  is scoped to the intended template (instead of silently fanning out to
  every one), and no stray `-T <RRID>` leaks into the remote command.
- `qam reject` messages and `qam comment` text are no longer corrupted with
  literal quote characters. They were being run through `shlex.quote` before
  being placed into the `osc` argv list, but that list is executed without a
  shell, so the escaping was delivered verbatim — a message like
  `does not build` reached osc as `'does not build'` and `won't build` became
  garbled. The message and comment are now passed through unmodified.
- Answering a yes/no confirmation prompt (e.g. `approve`, `remove_host`,
  `regenerate` overwrite, or `q` at the pager) no longer erases the last
  command from your REPL history. The prompt used to scrub the newest
  entry from `~/.mtui_history`, which — since the answer itself is never
  written there — silently deleted the real command you had just run,
  from both the up-arrow stack and the persisted file.
- Replacing an already-loaded template in the registry (e.g. `regenerate`
  rebuilding a report without a prior `unload`) now tears the previous report
  down — releasing its host-arbitration pool claims and closing its refhost SSH
  connections — instead of silently overwriting it. Repeated `regenerate`
  cycles no longer leak file descriptors or leave stale arbiter claims that
  could block later slot re-acquisition on the same refhost pool.
- `mtui-mcp` session teardown (idle-TTL sweep or explicit eviction) is now
  genuinely time-bounded. A wedged refhost close (a dead peer that never sends
  an RST can hang paramiko's disconnect forever) no longer blocks the whole
  disconnect: the stuck close is waited on only up to a fixed budget, then
  logged and abandoned so `close()` — and the http registry's idle-sweep behind
  it — always returns. Previously the bound was defeated by the thread pool's
  context-manager exit, which re-joined every worker regardless of the timeout.
- The dashboard-backed auto-workflow openQA report no longer counts superseded
  (obsoleted) jobs. When a job is retriggered the dashboard keeps the older run;
  its stale result was still folded into the install verdict and listed as a
  phantom failure. Obsoleted runs (marked by the dashboard's `obsolete` flag or
  an `obsoleted` result) are now dropped, matching the openQA-search connector,
  so a retriggered-and-now-passing install is reported as passed and only the
  current run per scenario is shown.
- The dashboard-backed auto-workflow openQA section no longer prints
  "All jobs passed." while its own Summary lists a problem group. A group whose
  only problem is a still-running, `parallel_failed`, or otherwise non-failed
  job (i.e. it has no failed/incomplete/timeout job) is now reported with a
  "some groups need review" note instead of a contradictory all-passed verdict.
- An unscoped multi-template fan-out of a host-phase command (e.g. `lock`,
  `run`) no longer fails the whole fan-out — or, for `lock`, pretends to
  succeed — when a loaded template has no connected host. A host-less template
  is now skipped with a warning when no `-t` host was named, the command still
  runs on every template that does have hosts, and it fails with "No refhosts
  defined" if every template was skipped. Naming a disconnected host with `-t`
  is still a per-template failure, and explicitly `-T`/`--template`-scoped
  calls are unchanged and still raise.
- `Ctrl-C` during a multi-template fan-out now aborts the remaining templates
  instead of being recorded as a per-template failure while the loop keeps
  going.
- An invalid `[mtui] ssl_verify` value (e.g. the typo `false1`, a CA-bundle
  path that does not exist, or a certificate directory without `c_rehash`-ed
  entries) is now rejected when the config is read — one clear error naming
  the accepted forms, falling back to the verifying default — instead of
  flowing verbatim into `requests` and crashing the first HTTPS call (e.g.
  loading an SLFO template) with an opaque `OSError: Could not find a
  suitable TLS CA certificate bundle`. A `~` in a bundle path is expanded, a
  relative path is pinned absolute at startup (so `chdir_to_template_dir`
  cannot invalidate it), and a blank value keeps meaning "verification off"
  but warns. Validation rejections across all config options now log a single
  actionable line; unexpected parser errors keep their full traceback.
- When `ssl_verify` is unset — or set to `true`, which now behaves
  identically — TLS verification prefers the system's CA bundle (the
  interpreter's OpenSSL default cafile, honouring `SSL_CERT_FILE`; e.g.
  `/etc/ssl/ca-bundle.pem`) over `requests`' bundled `certifi` CAs, so
  system-installed CAs like the SUSE root work when running mtui from a git
  checkout — previously internal hosts failed certificate verification there
  even with `ca-certificates-suse` correctly installed, because PyPI
  `certifi` never consults the system trust store.
- Fetching openQA data from the QEM Dashboard no longer floods the log with
  "Connection pool is full, discarding connection" warnings. The shared HTTP
  session's connection pool is now sized to match mtui's default worker-thread
  count (`min(32, cpu + 4)`), so the concurrent per-setting requests reuse
  connections instead of repeatedly opening and tearing them down.
- `load_template` no longer fans out across already-loaded templates. Over
  `mtui-mcp`, where an unscoped command fans out by default, loading a new RRID
  while several templates were already loaded re-ran the load — and its host
  autoconnect — once per loaded template, needlessly grabbing reference hosts
  from the pool. `load_template` now runs exactly once (`scope = "single"`, like
  `unload`), connecting only the newly loaded template's own hosts.
- Over `mtui-mcp`, a command with a `nargs=REMAINDER` *optional* flag declared
  before another flag (the shape used by `reject --message`) could have the
  later flag swallowed into the message when re-encoding a tool call to argv.
  The REMAINDER optional is now always emitted after every other flag, so the
  trailing flag is parsed correctly regardless of argument declaration order.
- The remote refhost pool lock is now claimed with an atomic exclusive create
  (`O_EXCL`) instead of a separate "read the lock state, then write it" pair.
  This closes a TOCTOU window where two separate mtui processes/users running
  pool selection at the same time could both believe a host was free and clobber
  each other's claim; exactly one now wins the create and the other backs off to
  the next candidate.
- Transactional (read-only-root, SL Micro) hosts now install and downgrade every
  package in a SINGLE `transactional-update` snapshot. The previous per-package
  loop ran one `transactional-update pkg in` per package, each opening its own
  snapshot, so the packages never landed together in the booted snapshot — the
  prepare/downgrade reported success yet the packages were missing (or stayed at
  the test version) after reboot. `prepare` and `downgrade` now pass the whole
  package set to a single fresh-snapshot invocation, dropping the obsolete
  `--continue`/`-C` chain and the separate init-snapshot/start-command canaries.
- SLFO updates now run in AUTOMATIC mode. Their openQA install jobs
  (`qam-incidentinstall-SLFO`) were previously excluded from the auto workflow,
  forcing every SLFO update to fall back to manual; they are now recognised and
  their install logs fetched from the correct artifact
  (`SLFO_update_install-zypper.log`, distinct from the classic
  `update_install-zypper.log`) via a job-name to log-filename mapping shared by
  both auto connectors (poo#200832).
- `mtui-mcp` now disconnects every loaded template's hosts when a session is
  closed (idle-TTL eviction or shutdown), not just the active template's. A
  session can hold several templates at once, each owning its own host group;
  the teardown previously reaped only the active template's connections,
  leaking the others' SSH sessions. This now mirrors the REPL `quit` command,
  which already closed every template's hosts.
- `approve`, `reject`, and `assign` no longer refuse a Gitea PR whose review was
  re-requested after an earlier decision (e.g. the package was rebuilt following
  a `REQUEST_CHANGES`). The "already approved/rejected" guard scanned the
  append-only comment history and so honoured a stale decision forever; it now
  treats a pending review request for the group as superseding the old decision,
  letting the group review the rebuilt PR again.
- Host *pool* claims and the zypper/operation lock are now fully independent.
  Previously both shared a single lock file (`/var/lock/mtui.lock`), so a pool
  claim taken during host selection blocked subsequent zypper operations
  (`install`, `uninstall`, `update`, `prepare`, `downgrade`) with "Hosts
  locked", and `list_locks` showed pool claims mixed in with operation locks.
  Pool claims now live in their own file (`/var/lock/mtui-pool.lock`) and never
  interfere with operation locks.
- A host pool-claimed by the current template no longer prevents that template
  from (re)connecting to it, even across `mtui` restarts (pool-claim ownership
  is now identified by template RRID + user instead of process PID). A host
  claimed by a different user or template still correctly blocks connection.
- Pool claims are now reliably removed on disconnect (`remove_host`, `quit`,
  `unload`, and MCP session teardown), so hosts are not left claimed after a
  session releases them.
- Authentication failures (failed key auth, generic SSH errors) now print a
  single clear error line instead of dumping a raw paramiko traceback and a
  duplicate message. The full traceback is still available with `--debug`.
- Loading a template no longer connects to *every* matching reference host when a
  testplatform resolves to several candidates on the same architecture. The
  autoconnect that runs during `load_template` was happening before the host
  arbiter was wired, so it fell back to the legacy "connect all candidates" path;
  it now draws exactly one host per test-target slot (product + version + arch +
  addons). If that host fails to connect, mtui automatically falls back to a
  backup candidate from the same slot, and only warns once when every candidate
  for a slot is unreachable.
- `add_host` without `--target` (selecting hosts from the testplatform) now
  connects exactly one host per test-target slot. Two problems caused several
  machines on the same architecture/product to be connected: (1) in automatic
  mode the reference hosts pre-loaded from the template were still connected
  alongside the pool-selected host, and (2) the per-slot grouping keyed on every
  module a host happened to have installed, so two otherwise-interchangeable
  hosts that differed by a single installed module were treated as separate
  slots and both connected. Selection now groups by what the testplatform
  actually requests (base product + version + arch + the requested addons) and
  connects only the arbiter-chosen host per slot. The host drawn for each slot
  (and the backup-on-failure order) is chosen at random among the free
  candidates so load is spread across interchangeable refhosts.
- `load_template` no longer reconnects the previously active template's hosts
  onto the newly loaded one. Each loaded template now owns its own reference
  hosts: loading a second template (e.g. after `add_host` had switched the
  first to the manual workflow and connected its testplatform hosts) connects
  only the new template's own hosts and leaves the first template's hosts and
  pool claims untouched. This carry-over was a leftover from the pre-1.0,
  single-template world where loading *replaced* the session.
- `assign`/`approve`/`reject`/`comment` no longer hang the mtui-mcp server. The
  `osc qam` subprocess inherited the server's stdin (under mtui-mcp that is the
  MCP stdio JSON-RPC pipe), so an interactive `osc` prompt (e.g. an approve
  confirmation) blocked reading it forever and, because the server serialises
  calls through one lock, every subsequent tool call wedged behind it. `osc` now
  runs with stdin detached (`DEVNULL`) and a 180s timeout, so it either completes
  or fails cleanly instead of deadlocking the session.
- A failed `assign`/`approve`/`reject`/`comment` now reports *why*. `osc qam` is
  run with its output captured, so a non-zero exit logs osc's actual stderr
  (e.g. "request already accepted", "user not assigned") instead of a bare "the
  command returned a non-zero exit code", and the `OSC` methods now return a
  success/failure boolean to the caller. When the failure followed a
  `-G/--group` call, the error adds an actionable hint: that path triggers an
  interactive osc confirmation which cannot be answered headless (e.g. under
  mtui-mcp), so the operation should be re-run without `-G/--group` to act on the
  review assigned to you.
- Desktop notifications (the `notify` extra) work again. They imported the
  long-dead `pynotify` PyGTK binding, which is unavailable on Python 3.13+, so
  the REPL's update-finished/update-failed toasts were a silent no-op; the
  extra also pinned an unrelated, Python 2-only package literally named
  `notify`. Notifications are now backed by
  [notify-py](https://pypi.org/project/notify-py/) (pure-Python DBus on Linux,
  no system GTK/libnotify needed), fire only in an interactive desktop REPL
  session (piped/cron/CI/MCP runs are skipped), and the notification class is
  no longer mistakenly passed as the icon name.
- `reject -m <message>` no longer aborts with `TypeError: expected string or
  bytes-like object, got 'list'` before the rejection is sent. `--message` uses
  `nargs=REMAINDER`, so it arrives as a list of words; `reject` passed it
  unjoined to `osc.reject`/`gitea.reject`, which hand it to `shlex.quote` (a
  list crashes it). The message is now joined to a single string first (matching
  `commit`), so a reject reason actually reaches the maintainer. Rejecting with a
  bare reason and no message was unaffected.
- The SMELT deadline shown for a **classic Maintenance** incident (on `assign`
  pickup and in `smelt_update`) no longer prints `?` when a real deadline
  exists. mtui read the incident's `crd` (customer-required date), which is
  `null` for most incidents, instead of `prd` (the planned release date SMELT
  displays as the deadline). It now uses `crd` when set and falls back to
  `prd`, and `smelt_update` shows both raw dates. SLFO updates were already
  correct; the REST v2 API exposes a dedicated `deadline` field.
- A testplatform `base=<extension>` (e.g. `base=SLES-LTSS`, `base=sle-ha`,
  `base=SLES_SAP`, `base=SLE_RT`) now resolves to refhosts that carry that
  product as an **addon** on a SLES/SLED base, not only to hosts whose base
  product is literally that name. In the refhosts-ng schema a single host has
  one base (`SLES`) with LTSS/HA/SAP recorded as addons, so the previous
  base-only match found nothing; `add_host` reported "No refhosts to add" for
  every LTSS/HA/SAP incident even though matching hosts existed.
- The product/refhost check no longer misreports a healthy host as having a
  dangling `/etc/products.d/baseproduct` symlink when that symlink uses an
  **absolute** target (`/etc/products.d/SLES.prod`) rather than a bare
  `SLES.prod`. The target was concatenated onto `/etc/products.d/`, producing
  `/etc/products.d//etc/products.d/SLES.prod`, which failed to open and was
  reported as dangling (also mis-classifying the real base product as an
  unexpected addon). The symlink target is now reduced to its basename, so
  both relative and absolute forms resolve.
- `openqa_overview` build-checks now match `python3-<pkg>` binary packages
  against their `python-<pkg>`-named source log. The normalization regex
  previously required at least two digits after `python` (`python38-`,
  `python313-`), so single-digit flavors like `python3-tornado` were missed
  and their build-check log was silently skipped.
- The kernel-export log downloader no longer swallows download failures. It
  fanned the per-log downloads out to a thread pool without ever collecting
  the futures, so any error raised in a worker (an unexpected one such as a
  bad TLS CA path — or even the downloader's own `ResultsMissingError` under
  `errormode="full"`) was stored on a discarded future and vanished: the
  kernel export finished "successfully" with zero downloaded logs and no
  error output. Failures are now collected from every future: unexpected
  errors are logged with the affected test and host, a summary warning
  reports how many downloads failed, and under `errormode="full"` the failure
  propagates to the caller once the whole batch has finished.
- `config set` now parses values through the option's declared getter and
  fixup — the same pipeline used for the config file — instead of coercing via
  the current attribute's type. Boolean options accept the INI spellings
  (`config set use_keyring true` previously set **False**, because only the
  literal `True` compared as true), integer options reject non-numbers
  (`config set connection_timeout abc` used to store the string `abc`), and
  `ssl_verify` only accepts booleans or an existing CA bundle path (a typo like
  `false1` used to be stored verbatim and made every later HTTP call fail with
  an `OSError` about an invalid CA path — such a value is now also rejected at
  config-file parse time, falling back to the verifying default). An invalid
  value is rejected with a single actionable error and the option is left
  unchanged.
- More config options are validated when the configuration is read, each
  invalid value producing one actionable error and falling back to its default
  instead of a delayed crash: the endpoint URLs (`[openqa] openqa`/`baremetal`,
  `[qem_dashboard] api`, `[teregen] api`, `[refhosts] https_uri`) must be
  http(s) URLs with a host and a numeric port (a typo like
  `https://openqa.suse.de:44e3` used to surface as a raw `InvalidURL`
  traceback at the first query), the duration/count options
  (`connection_timeout`, `[lock] wait_poll`, `[mcp] session_cap` /
  `session_idle_timeout`, `[refhosts] https_expiration`) must be positive
  integers (a negative `connection_timeout` reached paramiko and failed every
  host with a bogus "Error reading SSH protocol banner"), and
  `[mtui] install_logs` must be a single relative directory name (a nested
  value crashed after a successful template checkout; an absolute one silently
  replaced the whole log path). A `[mtui] template_dir` that cannot be created
  (e.g. a plain file in the way) is now reported as one clear error naming the
  option instead of an `OSError` traceback, and openQA queries catch any
  remaining URL/transport error shape instead of crashing the command.
- Log lines emitted while the TTY spinner is painting (e.g. the per-host
  `Removing repo … on <host>` lines under the `set_repo remove` spinner during
  `update`/`prepare`) no longer render with phantom leading padding — or, with
  colours off, glued to the leftover frame text. The spinner and the logging
  handler now coordinate through a shared paint lock: each record first erases
  the live frame and homes the cursor to column 0, then prints, and the spinner
  repaints on its next tick. Interactive prompts raised under a live spinner
  (e.g. the SSH command-timeout question) also pause the spinner for the whole
  read instead of repainting over the prompt. Off a TTY nothing changes.

## 18.2.0 - 2026-06-23

### Added

- Under `mtui-mcp`, the slow host commands (`run`, `update`, `downgrade`,
  `prepare`, `install`, `uninstall`, `set_repo`, `reboot`) accept a
  `background=true` flag: instead of holding the request open for the minutes
  the operation takes, the call returns a job id immediately and runs the
  command in the background under the session lock. Four new tools drive the
  job: `job_list` (every job in the session and its state), `job_status`
  (one job's state and elapsed time), `job_result` (a finished job's output,
  erroring while it still runs and surfacing the command's failure envelope if
  it failed), and `job_cancel`. Jobs are scoped to the session (one process
  under stdio; the caller's isolated session under http), so a client can fire
  off a slow host op and keep issuing other calls while it runs. A cancelled
  job already executing on a host may keep running there to completion; the
  same caveat as interrupting a foreground `run`.
- New `list_refhosts` command (and `mcp__mtui__list_refhosts` tool) to query and
  search the reference-host inventory **without connecting**: no SSH, no lock,
  no loaded template. Reads the same source `add_host` resolves through
  (`RefhostsFactory`) and filters by hostname glob (`--name`), arch (`--arch`),
  base product (`--product`), version (`--version`, `15-SP6`/`15.6`/`15`), addon
  (`--addon`), or a full `--testplatform` query; `--pool` groups by test-target
  slot, `--json` emits structured output, and `--free` additionally probes each
  matched host's live mtui-lock state (the only part that goes on the wire).
  **Location is not used to scope the search** (it is being retired): every
  location is searched and results are de-duplicated by host name, with
  `--location` to restrict to one. Lets fleet maintenance and manual users find
  refhosts through mtui instead of parsing `refhosts.yml` by hand.
- The `testreport_read` MCP tool accepts optional `offset` (1-based first line)
  and `limit` (max lines) to return a line window instead of the whole file.
  Without them the behaviour is unchanged (full file). This lets a caller page a
  large report (a Product Increment `log` runs to thousands of lines after
  `export` and otherwise overflowed the reply) using the same 1-indexed line
  numbers `testreport_patch` consumes; the reply still reports the file's total
  `line_count` (plus `offset`/`returned_lines` when a window is requested).
- Connecting a reference host now verifies that its installed products match
  what `refhosts.yml` records for that host. On any drift (wrong or
  wrong-version base product, wrong architecture, addons that are missing,
  unexpected, or at a different version, or a dangling
  `/etc/products.d/baseproduct` symlink), mtui logs a `WARNING` per drift class
  and keeps the host (the check never aborts a connect). `qa` is ignored on both
  sides to match the products mtui already skips. This catches validating an
  update on a host that is not the system its metadata claims; hosts absent from
  `refhosts.yml` are skipped silently.
- Under `mtui-mcp`, a command's own `mtui` log records (`INFO` and above) emitted
  while it runs are now included in the tool reply, not just what it prints to
  stdout. The capture follows the command into the worker threads it fans out to
  (MTUI's thread pools now propagate context), so warnings logged off the main
  thread (such as the per-host product-drift report above, emitted on
  `add_host`'s connect pool) reach MCP clients directly; `add_host` no longer
  re-echoes them to stdout.

### Removed

- The `-p`/`--prerun` option and the `-n`/`--noninteractive` option are gone,
  along with the prerun command-queue machinery they drove. A prerun script was
  the only thing `--noninteractive` supported (mtui refused `-n` without `-p`),
  so both flags are retired together. Drive mtui through its interactive prompt
  (or the `mtui-mcp` server) instead; existing invocations that passed `-p` or
  `-n` must drop those flags.

### Fixed

- A failed `update` now reports the outcome of **every** host instead of only the
  first failure. The post-update check aborted on the first host that failed, so a
  parallel update that broke on several hosts surfaced just one `UpdateError` and
  the rest went unreported. mtui now checks all hosts, logs a per-host
  success/failure summary, and raises an error naming **all** failed hosts (a
  single-host failure still re-raises that host's original error unchanged). No
  reboot is attempted when any host failed.
- `prepare --installed` (`-i`) now actually installs/updates the already-installed
  packages. The `installed_only` zypper and yum command templates were missing
  the install verb (`zypper -n -y -l $pkg` / `yum -y $pkg`), so the gated command
  ran an invalid no-op and prepared nothing. They now run `zypper -n in …` /
  `yum -y install …`, matching the non-`--installed` path (just limited to
  packages already present). The slmicro template was already correct.
- `downgrade` (the rollback after a failed `update`, and the standalone command)
  no longer crashes with `KeyError(<hostname>)` when one host in a multi-host
  group reports no downgradable versions (package not installed, or the list
  command produced no output): that host is now simply skipped for the package
  instead of aborting the whole downgrade.
- `downgrade` no longer leaves every host locked when a host has no downgrader
  for its product. The `MissingDowngraderError` early-return happened after the
  group was locked but outside the `try/finally` that unlocks it; the doer lookup
  now runs before locking (matching `prepare`), so the early return cannot strand
  the locks.
- The post-`prepare` and post-`downgrade` zypper checks now report a detected
  package-manager lock correctly. The `UpdateError` raised on "ZYpp transaction
  already in progress" had its `(reason, host)` arguments swapped (so `.host`
  became the literal reason and the message read backwards), and the matching
  `downgrade` log calls were malformed: one passed **no** arguments for its four
  `%s` placeholders, the other passed one too many. The exception arguments and
  the log-call arities are now correct (matching the `update` check), so a lock is
  attributed to the right host and the diagnostic prints real values.
- `mtui-mcp` no longer corrupts the message for `commit` and the comment for
  `lock` when given more than one word. Both options are `append` + `REMAINDER`,
  and the kwargs→argv encoder emitted the flag once per token (`-m a -m b`); with
  `REMAINDER` the second flag is swallowed as a value, so the committed message
  became e.g. `"a -m b"`. The encoder now emits an `append`+remainder/multi-`nargs`
  flag once followed by all its tokens, so the message/comment round-trips intact.
- `RPMVersion` no longer raises `ValueError: too many values to unpack` when a
  version string contains more than one dash. The version/release split now uses
  the last dash (`rsplit("-", 1)`); the release field never contains a dash, but
  the version field can (e.g. a Debian-style `upstream-debrev` arriving through
  the dpkg querier).
- Hashing a `UserMessage`/`UserError` (e.g. putting one in a `set` or using it
  as a dict key) no longer raises `RecursionError`. `__hash__` returned
  `hash(self)`, which called itself forever; it now hashes `str(self)`, matching
  the existing `__eq__`.
- `HostLog.append`/`insert` now raise the intended `ValueError` ("it need 5
  args, got N") when given the wrong number of positional arguments, instead of
  a confusing `TypeError` from `len(*args)` (which unpacked the args into
  `len()`).
- `export` now deduplicates install-log links against the correct part of the
  template. The loop meant to find the `HAS_UNTRACKED` marker had its `o += 1`
  outside the loop body, so the index was always `1` and the marker search was
  dead; a URL appearing anywhere earlier in the template could wrongly suppress
  adding the real link. The dedup is now scoped to the lines after the marker.
- The kernel openQA result matrix now annotates a failed `ltp_` test's
  `result: failed` line as intended. The annotation used `text.replace(...)`
  without assigning the result back (strings are immutable), so it was a no-op.
- Acquiring an update lock no longer crashes with `ValueError` when another
  session's lockfile has a malformed or empty timestamp. `update_lock` reports a
  foreign lock via `TargetLock.time()`, which did `float(timestamp)` unguarded; a
  bad value aborted the whole lock-acquisition walk (blocking `update`/`prepare`/
  `downgrade`). `time()` now returns `"unknown"` on a bad timestamp, mirroring the
  already-hardened `age_seconds`.
- The QEM-dashboard openQA accounting no longer crashes with `TypeError` when a
  dashboard job has no `test`/`name`. `_has_passed_install_jobs` and
  `_get_logs_url` tested `"qam-incidentinstall" in job.get("test")`, which raised
  on a `None` value (a normalized job whose `name` was absent); they now use
  `job.get("test", "")`, matching the defensive pattern already used elsewhere
  in the connector, so one odd job no longer aborts the whole install-result
  summary during `export`.
- `get` now downloads only from **enabled** hosts, matching `put` and its own
  docstring. It previously contacted every connected host, including ones the
  tester had deliberately disabled (e.g. a refhost parked during a batch).
- Connecting to an unreachable host now reports the clean "connecting to <host>
  failed: <reason>" message instead of a confusing downstream crash. A network
  `OSError` on the initial connect was logged but swallowed, so `Connection`
  returned a dead transport and `Target.connect` then blew up in
  `is_locked()`/`parse_system()` with an opaque error. The initial connect now
  re-raises the `OSError` so the `ConnectingTargetFailedMessage` handler runs; the
  reconnect path (host rebooting) still swallows it and relies on its own
  `is_active()` give-up check.
- Parsing a testreport's JSON metadata no longer raises `TypeError` when the
  `jira`, `bugs`, or `packages` keys are absent or null. `JSONParser.parse`
  iterated `data.get("jira")` / `get("bugs")` / `get("packages").items()` with no
  default, so a partial/malformed metadata blob crashed the parse; these now fall
  back to empty, matching the existing handling of `repositories`.
- `atomic_write_file` no longer leaves its temporary file behind in the
  destination directory when the write or the final `move` fails. The `mkstemp`
  temp file is now unlinked on any error before the exception propagates.
- `mtui-mcp` now advertises `readOnlyHint=True` for the `openqa_jobs` tool (it
  only queries openQA) and drops a stale `"products"` entry from the read-only
  allow-list (no such command exists; it is `list_products`, already covered by
  the `list_` prefix). Corrects the advisory hint shown to MCP clients; no
  behavioural change to the commands themselves.
- A failed `update` no longer strips the test update repositories from the
  affected hosts. The repo cleanup used to run unconditionally (in a `finally`),
  so a host whose update failed was left with no issue repo; retrying or
  diagnosing it (`zypper patches`) then saw nothing and the repo had to be
  re-added by hand. The repos are now removed only on a successful update; on
  failure they are kept (with a WARNING) for retry/diagnosis and removed by the
  next successful update or an explicit `set_repo --remove`. The hosts are still
  unlocked on failure as before.
- `mtui-mcp` no longer floods its log with a repeated
  `Warning: InsecureRequestWarning: Unverified HTTPS request ...` line (one per
  openQA (or other internal-host) request) when TLS verification is disabled
  via `ssl_verify = false`. The MCP SDK records and re-emits warnings raised
  while handling each request, which defeated the per-request suppression; the
  warning is now silenced once at server start-up (only when verification is
  off), so a genuine certificate problem is still reported when verification is
  on.
- `run` now closes the write half of the SSH channel after dispatching the
  command, sending EOF to the remote command's stdin. A command that reads input
  (an interactive prompt, `read`, `cat` with no redirect) previously blocked
  forever waiting for input that never came; it now receives EOF and
  proceeds/aborts instead of hanging the session.
- A command run over a non-interactive session (`mtui-mcp`) that produces no
  output for the whole `connection_timeout` window (default 300s) now aborts
  with a command-timeout instead of looping forever. There is no human to ask
  "keep waiting?" in that context, so a silent/stuck command previously wedged
  the call until the session was killed. Interactive sessions are unchanged
  (they still prompt, or silently wait when no prompter is wired); raise
  `connection_timeout` for legitimately long, fully silent commands.
- `set_repo` no longer returns silent success when it does nothing. If none of
  the update's products match a host's installed products (e.g. the host's parsed
  products drifted from what the update targets), no repo was ever registered;
  this now logs a `WARNING` naming the host and the mismatched product sets
  instead of appearing to succeed. A failed `zypper ar` (non-zero exit) is also
  surfaced as a `WARNING` rather than ignored.

## 18.1.0 - 2026-06-19

### Added

- `smelt_updates` gains `--unassigned` and `--show-assignment` (with `--group`,
  default `qam-sle`) to surface each SLFO update's current assignee, read from the
  PR's mtui assign/unassign comments via Gitea. The lookup is lazy and
  highest-priority-first, so `smelt_updates --pending qam-sle-review --unassigned
  --limit 1` returns the top unassigned update in a few calls; without the flags
  the listing stays a single SMELT call.

### Fixed

- Running under MCP (`mtui-mcp`) no longer hangs when a refhost's SSH key
  authentication fails. Previously the connect path fell back to an interactive
  root-password prompt, which has no TTY in MCP mode (stdin is the JSON-RPC pipe)
  and blocked the session indefinitely. The connect path now fails fast with a
  single actionable WARNING naming the fix (set up working SSH key auth, verify
  with `ssh root@<host>`); the affected host is reported as unreachable instead
  of stalling the whole client.
- A failed Gitea API call caused by TLS certificate verification (common when
  the SUSE root CA is not in the system trust store) now logs a single,
  actionable message naming the two remedies (install the SUSE CA or set
  `ssl_verify = false`, or a CA-bundle path, under `[mtui]`) instead of dumping
  a multi-frame `SSLCertVerificationError` traceback. The full traceback is
  still available at debug level.
- The HTTPS refhosts resolver no longer fails silently when its on-disk cache
  directory (e.g. `~/.cache/mtui`) does not exist: the cache write now creates
  the destination directory. Previously the download succeeded but persisting it
  raised a `FileNotFoundError` that the resolver chain swallowed, making the
  fetch appear to fail regardless of the `ssl_verify` setting.
- A failing refhosts resolver now logs the real reason for the failure (e.g. the
  underlying connection, file, or TLS error) at WARNING instead of only a
  generic "resolver X failed" line, so refhosts download problems are
  diagnosable without enabling debug logging.
- A `~`-prefixed `[refhosts] path` (and `[mtui] install_logs`, `[target]
  tempdir`) is now expanded to the user's home directory instead of being used
  as a literal relative path, so a home-relative `refhosts.yml` location loads
  correctly.
- Setting `[mtui] location` no longer breaks refhosts resolution during config
  parsing with `'Config' object has no attribute 'ssl_verify'`. The `location`
  option is now parsed after the `ssl_verify` and `refhosts_*` options it
  depends on, so the validation resolve triggered by setting a location reads a
  fully-populated config.
- A failed `update` no longer crashes with `KeyError(<hostname>)` during its
  automatic rollback. The downgrade builds a command only for hosts with a
  recorded previous version, but `RunCommand` ran it against the whole group;
  it now acts only on the hosts a per-host command dict actually covers.
- A failed `update` now surfaces the original `UpdateError` (e.g. a dependency
  error) to the caller even when the rollback itself raises; previously a
  rollback error masked the real reason the update failed, and a clean rollback
  silently swallowed it.
- The SSH connection setup now honours `connection_timeout` for the TCP
  connect, SSH banner, and authentication (previously only remote command
  execution was bounded, so a dead/firewalled refhost stalled on the OS TCP
  timeout, making a bulk `add_host` appear to hang for minutes).
- `connection_timeout` is now read from the `[connection]` section (falling
  back to the legacy `[mtui]` section), matching where it is documented to live.

### Removed

- Removed the `template.smelt_threshold` config option. It was parsed and
  documented but never consumed by any command (intended to limit smelt-checkers
  output in the template, never wired up).

## [18.0.1] - 2026-06-18

### Added

- New SMELT query commands (auto-exposed over MCP as `mcp__mtui__smelt_*`):
  `smelt_update` (the loaded update's priority/deadline/status/…; SLFO via REST,
  Maintenance via GraphQL), `smelt_checkers` (checker/build-check result runs for
  the loaded SLFO update), and `smelt_updates` (enumerate the SLFO update queue
  with `--status` / `--review-group` / `--pending` filters, e.g. the testing
  updates still pending `qam-sle-review`), and `smelt_requests` (the classic
  Maintenance review-request queue, e.g. pending `qam-sle`). Require `[smelt] url`.
- `assign` now prints the update's **priority and deadline** from SMELT when
  picking it up, so the tester sees the urgency. Read-only and best-effort: it is
  silent unless the SMELT base URL is configured via `[smelt] url` and SMELT has
  data for the request. Backed by the new `mtui.data_sources.Smelt` connector
  (SMELT REST v2 for SLFO updates, GraphQL for classic Maintenance incidents).
- New `openqa_jobs` command (auto-exposed over MCP as `mcp__mtui__openqa_jobs`)
  lists the **individual** openQA jobs for the loaded update's incident build
  (scenario, arch, result and job URL), so testers can see *which* jobs failed and
  judge whether a failure relates to the package under test, rather than only the
  per-version summary `openqa_overview` gives. `obsoleted` (superseded) jobs are
  dropped by default; `--all` keeps them, `--failed` shows only non-passing jobs,
  `--arch` filters by architecture.
- `list_bugs` now resolves the bug and Jira *titles* from the checkout's
  `patchinfo.xml` instead of showing "Description not available" for
  updates whose JSON metadata carries only ids (the git/SLFO and PI
  workflows). A missing or malformed `patchinfo.xml` is ignored.
- New `mtui-mcp` console script (optional `mcp` extra) ships a
  Model Context Protocol server, built on the official `mcp` Python
  SDK, that exposes every non-interactive mtui command as an MCP
  tool, plus dedicated testreport tools: `testreport_read` /
  `testreport_patch` / `testreport_write` to edit the report, and
  `testreport_logs` / `testreport_read_file` to inspect the rest of the
  checkout (the `build_checks/` and `install_logs/` files, `source.diff`,
  `patchinfo.xml`) that the `log` file does not cover, so LLM clients
  can drive a headless mtui session over `stdio` or `http`. The `mcp` extra installs
  `mcp[cli]>=1.2`; on openSUSE the SDK is packaged as
  `python3-mcp`. See `Documentation/mcp.rst` for the deny-list,
  per-client isolation model, and a `read → patch → read` worked
  example.
- `mtui-mcp`'s `http` transport now isolates session state **per
  client**: each connected client gets its own loaded test report and
  set of SSH hosts, keyed on the MCP session, so concurrent clients no
  longer share (or clobber) one another's `load_template` / `add_host`
  state and run without cross-session serialisation. The number of
  concurrent sessions is bounded by `[mcp] session_cap` (default 32)
  and idle sessions are reaped after `[mcp] session_idle_timeout`
  seconds (default 1800), disconnecting their hosts. `stdio` is
  unchanged (one process, one session).

### Changed

- Outbound HTTP calls (Gitea PR client, QEM Dashboard client, openQA /
  QAM Dashboard search, and the openQA job client) now share a single
  source of truth for the `(connect, read)` timeout and
  TLS-certificate-verification policy in `mtui.support.http`, replacing
  several independent, inconsistent copies. A new `[mtui] ssl_verify`
  option controls verification globally and **defaults to `true`**, so
  MTUI now verifies TLS certificates on every outbound connection out
  of the box. Reaching internal hosts that present an internal-CA
  certificate therefore requires the SUSE CA in the system trust store;
  set `ssl_verify = false` to disable verification everywhere, or point
  at a CA bundle with `ssl_verify = /path/to/ca.pem`. The Gitea client
  now also applies the shared request timeout (it previously had none).
- **Security:** previously the Gitea client and the openQA / QAM
  Dashboard search disabled certificate verification unconditionally,
  the QEM Dashboard client used the bare `requests` default, and the
  install-log export silently retried unverified after a TLS error.
  Every one of these now honors `[mtui] ssl_verify` and verifies by
  default; the install-log export no longer falls back to an unverified
  connection.
- The remaining raw-`urllib` download paths now route through
  `mtui.support.http` too: the openQA install-log export, the
  result/install-log downloader, and the `refhosts.yml` fetch all use
  the shared `(connect, read)` timeout and honor `[mtui] ssl_verify`
  (verify-on by default).
- MTUI now requires Python 3.13 or newer (previously 3.11). The
  minimum supported interpreter, the packaging classifiers, and the
  `ruff`/`ty` configuration were all raised to 3.13, and the
  `typing-extensions` backport dependency was dropped now that
  `typing.override` is available in the standard library.
- `mtui-mcp` no longer accepts boot-time test-report or host flags
  (`-a`/`--auto-review-id`, `-k`/`--kernel-review-id`, `-s`/`--sut`);
  passing them now errors as unknown arguments. A single boot-time
  seed cannot belong to any one client under the new per-client
  isolation, so each client loads its own state at runtime via the
  `load_template` and `add_host` tools instead. (The REPL `mtui`
  keeps these flags.)

### Removed

- Removed the interactive `report-bug` command, which opened a
  pre-populated bugzilla form via `xdg-open`, along with its
  `[mtui] report_bug_url` configuration option. Report bugs on
  MTUI's GitHub (https://github.com/openSUSE/mtui) or via the
  project tracker at https://progress.opensuse.org. Any
  `report_bug_url` key left in a config file is now ignored.

### Fixed

- `openqa_overview` now matches flavored Python binary packages to their
  source-named `build_checks` logs. The package list carries names like
  `python313-ecdsa`, but the build_checks index names logs after the
  source package (`python-ecdsa`), so a plain substring match dropped
  them; the `pythonNNN-` flavor prefix is now normalized before matching.
- `openqa_overview` now builds the correct QAM `build_checks` URL for
  SLFO updates. It previously used the openQA Dashboard
  `effective_incident_id` (the request id) when constructing the
  `qam.suse.de/testreports/...` URL, yielding e.g.
  `SUSE:SLFO:5348:5348` and a 404 instead of `SUSE:SLFO:1.2:5348`.
  The actual `maintenance_id` is now passed to `build_checks()`.
- `mtui-mcp` no longer paints the interactive `|/-\` spinner to
  stderr during long-running parallel actions (`run`, `set_repo`,
  `sftp_*`). The spinner is a REPL-only progress channel; over MCP
  the proper signal is `notifications/progress`. The REPL keeps its
  spinner unchanged.
- `mtui-mcp` now emits MCP `notifications/progress` every 10 seconds
  while a tool call is running, so spec-compliant MCP clients
  (Inspector, Claude Desktop, opencode, …) no longer time out on
  long-running commands such as `run`, `update`, `set_repo`, `commit`,
  slow `add_host`, or `load_template`. The heartbeat is automatic and
  applies to every auto-generated tool plus the three testreport
  tools; clients that ignore progress notifications can raise their
  own per-server timeout (see `Documentation/mcp.rst`).
- `run`, `show_log`, and `show_diff` now return their output when
  invoked through `mtui-mcp`. The three commands routed results through
  the interactive pager (`page()`), which early-returned in
  non-interactive mode and left the captured stdout buffer empty;
  MCP clients received an empty response instead of the per-host
  command output, log lines, or source diff. The pager now forwards
  each line to the caller's display sink in non-interactive mode while
  the REPL pager behaviour is unchanged. A latent
  `UnboundLocalError` in `run` when target locking failed is also
  fixed.
- `lrun` now captures child stdout/stderr and propagates the real exit
  code when invoked through `mtui-mcp` (or any non-interactive prompt).
  Previously a failing local command surfaced to the MCP client as
  `exit_code=1` with no output; the child's streams went to the server's
  TTY and `CalledProcessError.returncode` was discarded. The interactive
  REPL path is unchanged; output still streams live to the terminal.
- `openqa_overview` now shows build check logs for all packages in a
  multi-package update, not just one. Previously only logs matching a
  single package name extracted from the build string were displayed,
  causing build check results for other packages in the update to be
  silently omitted.
- `mtui-mcp` now exposes the full surface of `set_repo` and
  `load_template`. The previous schema-synthesis collapsed each
  command's mutually exclusive flag pair onto a single MCP parameter,
  silently hiding the `--remove` operation of `set_repo` and the
  `--kernel-review-id` path of `load_template` from clients (visible at
  boot as `duplicate dest` warnings). `set_repo` now takes a required
  `operation` enum (`add`/`remove`); `load_template` now takes two
  optional strings `auto_review_id` / `kernel_review_id` with an
  "exactly one required" runtime check.
- `mtui-mcp` now preserves real argparse defaults for optional
  list-shaped arguments. Previously the schema layer replaced every
  optional list default with `[]`, so invoking `openqa_overview`
  without `aggregated_groups` emitted a bare `--aggregated-groups`
  flag and crashed with *"expected at least one argument"*. Non-empty
  argparse defaults (like `["core"]`) now flow through to the MCP
  schema and match the REPL behaviour.
- `mtui-mcp` single-token positional commands now accept a scalar
  argument instead of a 1-element array. Affected tools: `set_location`,
  `set_log_level`, `set_timeout`, `set_host_state`, `put`, `get`.
  Previously the schema demanded e.g. `{"site": ["prague"]}` because
  the synthesis layer treated argparse `nargs=1` like `nargs="+"`,
  causing clients that sent `{"site": "prague"}` to fail with
  `Input should be a valid list`. The MCP schema now exposes these
  arguments as plain scalars while the underlying argparse layer is
  unchanged.
- `config show` with no attributes no longer crashes with
  `TypeError: 'ConfigOption' object is not subscriptable`. The handler
  was still indexing config entries as tuples after they were
  refactored into a `ConfigOption` dataclass, so any caller (REPL or
  `mtui-mcp`'s `config_show` tool) that omitted attribute names hit
  the error instead of getting the sorted option list.
- `mtui-mcp` now shuts down cleanly on Ctrl-C. The previous handler
  caught a bare `KeyboardInterrupt`, but the MCP server runs under
  `anyio.run`, which on Python 3.11+ wraps a Ctrl-C delivered
  to an active task group inside a `BaseExceptionGroup`. The group
  slipped past the handler and the user saw a multi-frame traceback
  instead of a graceful exit. The server now also catches
  `BaseExceptionGroup` instances whose leaves are all shutdown
  sentinels (`KeyboardInterrupt`, `SystemExit`,
  `asyncio.CancelledError`), logs a single `mtui-mcp: shutting down`
  line, and exits 0. Ctrl-C pressed during pre-server preload
  (`-a` / `-k` testreport load) or autoconnect (`-s` SUT loop)
  is handled the same way. Groups containing a real error still hit
  the existing crash path (`mtui-mcp crashed`, exit 1).

### Changed

- Non-interactive calls to `prompt_user` now return the ``default``
  argument instead of always returning ``False``. Callers that pass
  ``default=True`` (``load_template``, which overwrites an already-loaded
  session; ``updateid.py``, which deletes a checked-out template) now
  auto-confirm in non-interactive mode (MCP, scripts). All other
  callers pass no ``default`` and are unaffected. The docstring for
  ``prompt_user`` was updated to document this contract.
