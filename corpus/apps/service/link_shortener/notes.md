# service/link_shortener

A URL-shortening service laid out the way one is deployed: a JSON API in
front of a separate key-value store, both on loopback TCP. The store
(`127.0.0.1:23791`) speaks a line protocol (PING, GET, SET, SETNX, DEL,
INCR, SCAN) with one task per connection over a `Mutex[SortedMap]`. The API
(`127.0.0.1:23790`, `std.net.Server`) reaches it through a `std.pool.Pool`
of at most two connections, health-checked before reuse, and answers:

- `POST /api/links` with `{"url": .., "slug": ..}`: 201, 409 on a taken
  slug, 422 on a bad slug or scheme, 400 on a body that is not the JSON
  shape (serde's messages), 405 for another method.
- `GET /api/links/<code>`: 200 or 404.
- `DELETE /api/links/<code>` behind a bearer token: 204, 401, 404.
- `GET /api/stats`: link and visit counts and the links by hits.
- `GET /<code>`: 302 to the link, counting the visit; `std.net.Client`
  follows it to the API's own `/landing/<page>`.

Codes come from a store counter in base62 (`g9`, `ga`); a slug may be given
instead. The client creates links, follows short links from four tasks at
once, reads the stats, deletes, and finally checks the store never saw more
than two connections. The Python mirror `link_shortener.py` (socketserver,
a two-slot `LifoQueue` pool, `ThreadingHTTPServer`, urllib) wrote
`expected.out`. The token is an obviously fake one.

Written 2026-12-04 by the real-world apps thread, karac at 744feb26a4.

## From link_shortener.orig.kara to link_shortener.kara

`link_shortener.orig.kara` is the Rust-flavoured draft (`&str`, `::`,
`format!`, `parse::<i64>()`, `!`, `&key`). One `karac fix` round turns it
into `link_shortener.kara` exactly, and `karac check` then passes; nothing
in the mended file was edited by hand.

One author edit came before the mend: the draft's
`trim_start_matches('/')` has no Kāra counterpart, and E0236 says so and
points at `strip_prefix`, which the draft now uses.

The fixed ports mean two concurrent corpus runs on one host collide.

PASSES (matches expected.out) on `run --interp`, `run`, `__mir-llvm-asan`
and `build` at `KARAC_THREADS=1` and `4`.
