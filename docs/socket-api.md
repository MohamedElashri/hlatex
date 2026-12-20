# hlatex local socket API

`hlatex serve --state-dir DIR` listens for HTTP/1.1 at `DIR/service.sock`.
The socket accepts connections from the daemon owner. Keep its state directory
private. Project names scope revisions and artifacts for that owner.

```sh
curl --unix-socket "$DIR/service.sock" http://localhost/v1/info
```

`GET /v1/info` returns the protocol number, engine version, and active profile.
The calls below form the supported `/v1` contract. Clients should allow added
response fields and event kinds. Requests with unknown fields may be rejected.

Send `X-Hlatex-Project` with every call except `/v1/info`. A project name is
1–64 ASCII letters, digits, periods, underscores, or hyphens and starts with
a letter or digit. Digests are lowercase hexadecimal SHA-256 values.

| Method and path | Request and result |
| --- | --- |
| `GET /v1/projects/head` | Read `revision`, `snapshot`, `manifest`, and `profile_sha256`. An empty project has a null revision and manifest. |
| `PUT /v1/blobs/{digest}` | Upload raw file bytes before committing a snapshot. Returns HTTP 201 if the bytes match the digest. |
| `HEAD /v1/blobs/{digest}?bytes=N` | Check an earlier upload in this project. HTTP 204 confirms the file length and digest. Upload with PUT on HTTP 404 or if the daemon returns HTTP 405. |
| `POST /v1/snapshots` | Send JSON with `parent` (current revision or null), `root` (relative main TeX path), `changes` (entries below), and `deletions` (relative paths, defaults to empty). Returns `revision` and `snapshot`. A stale parent returns HTTP 409. |
| `POST /v1/builds` | Send `revision`, `snapshot`, a unique `request_id`, and `intent` (`interactive` or `export`). An optional `focus` contains `path`, one-based `line`, and one-based `column`. HTTP 202 returns the numeric `build` ID. Resubmitting the same request ID and payload returns the same ID. |
| `POST /v1/projects/edit` | Atomically store small changed blobs, advance an existing snapshot, and queue focused verification. HTTP 202 returns `revision` (the snapshot response object) and `build`. |
| `GET /v1/builds/{id}/events` | Receive server-sent events. Resume after an event ID using `Last-Event-ID` or `?after=ID`. |
| `DELETE /v1/builds/{id}` | Request cancellation. Returns HTTP 204. |
| `GET /v1/artifacts/{digest}` | Read a published artifact in the project. Its media type identifies PDF or PNG. |
| `GET /v1/projects/page` | Pass `revision`, `snapshot`, and one-based `page`. Returns a PNG from the current verified interactive build. |
| `POST /v1/projects/search` | Send JSON with `revision`, `snapshot`, and `query` (up to 256 UTF-8 bytes). Returns up to 100 text matches with excerpts, one-based pages, and 96 DPI coordinates. Each match includes rectangles for its text. The `more` flag indicates additional matches. |
| `GET /v1/projects/verified` | Pass `revision` and `snapshot`. Returns the verified PDF digest and the final pass warnings. |
| `GET /v1/projects/source` | Pass `revision`, `snapshot`, `page`, `x`, and `y`. Coordinates are pixels at 96 DPI from the top left. Returns a source location or JSON null. |

A snapshot entry has `path`, numeric `mode`, numeric `mtime`, and `content`.
Use the normalized mtime `1735689600` for every entry. For a regular source
file, use mode `292` (0444) and a content object with `kind: "file"`, `bytes`
(file length), and `sha256`. For a directory, use mode `493` (0755) and
`{"kind":"directory"}`.

An edit request contains `update` (the snapshot request with a current numeric
parent), the expected `tree` digest, a unique `request_id`, `focus`, and `blobs`
(objects with `digest` and `hex` fields). Set `verify_only` when a provisional
page is already displayed. Include data only for changed digests
that have yet to be uploaded. Inline source is limited to 128 KiB and the JSON
body to 512 KiB. HTTP 409 means the edit did not advance the head. On HTTP 404,
405, or 413, use the separate upload, snapshot, and build calls. Keep the
revision database when backing up a state directory. It holds small source and
verification objects as well as the revision history. Reopen that state with
a daemon that supports inline objects.

Each event carries an SSE `id` and a JSON object with `kind` and `data`.
`page_ready` can publish provisional pixels. Export only after `verified`,
whose `data.artifact` identifies the PDF. `verified`, `failed`, and
`cancelled` are terminal. Check event revision and snapshot against the
editor's current source before displaying a result. Page and source requests
return HTTP 409 if that revision is no longer the verified head.
PDF search uses the same revision check and extracts text inside the sandbox.

The [Rust service client](../src/service/client.rs) handles snapshot updates,
event streaming, and artifact validation for callers using Rust.
