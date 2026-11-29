# Gitea pull request listing fixtures — provenance

**Shape from a real capture, values replaced.** On 2026-11-29 a read-only
`GET /api/v1/repos/<owner>/<repo>/pulls?state=open&limit=50&page=N` was
captured from a production Gitea for the first page, the last page and one
page past the end, and once more with `sort=oldest`. These files keep that
shape and nothing else of it:

- The body is a JSON array of pull request objects. Each fixture entry keeps
  only the keys mtui reads: `number` (integer), `state` (`"open"`), `draft`
  (boolean) and `requested_reviewers` (an array of user objects, of which
  only `login` is read). The capture also carries `requested_reviewers_teams`,
  which was `null` on every entry; mtui does not read it.
- A group's review appears in `requested_reviewers` as a user named
  `<group>-review`, and a reviewer stays listed there after reviewing, so the
  list is not "review owed".
- `open_pulls_past_end.json` is the body of the page one past the last: an
  HTTP 200 with `[]`.

The headers the tests serve follow the capture: `X-Total-Count` with the
number of open pull requests on every page, and a `Link` header naming
`rel="next"` and `rel="last"` on the first page but only `rel="first"` and
`rel="prev"` on the last page and past the end. Without `sort` the listing
is newest first (highest number first); `sort=oldest` is honoured, with the
same `X-Total-Count`, and is what mtui asks for.

Every value is replaced: the pull request numbers, the counts and page
numbers in the headers the tests serve, the user login (`reviewer-a`) and the
host are invented, and no title, body, name, e-mail or avatar is kept. The group logins (`qam-sle-review`, `qam-openqa-review`) are
the ones the rest of the repository already uses.
