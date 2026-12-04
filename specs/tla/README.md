# TLA+ specs: cache and remote protocols

Check with `justrust verify --tla SPEC.tla -config CFG.cfg` (hosted by default).

| Spec / config | Models | Expected |
|---|---|---|
| `DepcacheRemote.tla` + `DepcacheRemote.cfg` | local store, R2 PUT/HEAD/DELETE, manifest append, TTL expiry, fetch; one corrupt manifest line; client does **not** bind `out` to the line's key (pre-fix client) | `ServedMatchesKey` violated |
| `DepcacheRemote.tla` + `DepcacheRemoteFixed.cfg` | same, with `CheckOut` (fetch recomputes `out` from base, inputs, env) | no error (2.2M distinct states) |
| `DepcacheRemote.tla` + `DepcacheRemoteLostLine.cfg` | old server: manifest append is read then blind write | `NoLostLines` violated (finding 3) |
| `DepcacheRemote.tla` + `DepcacheRemoteServerFixed.cfg` | fixed `cache.js`: create-only PUT, POST rejects `out` != key(inputs), etag CAS append; corrupt lines possible, client without `CheckOut` | no error (6.3M distinct states) |
| `DepcacheRemote.tla` + `DepcacheRemoteDangling.cfg` | diagnostic `NoDanglingLines` | violated, harmless: fetch treats 404 as a miss |
| `AgentsFallback.tla` + `AgentsFallback.cfg` | slot try_lock, cargo build-dir lock, hosted flock, upload try_lock, remote failure then local fallback | no error: slot exclusivity, no deadlock, `<>AllDone` (fail open) |

## Findings

1. **Bug, fixed**: `depcache_remote::fetch` trusted a manifest line's `out`
   after `Plan::matches` checked only its inputs and env. Neither the client
   nor `cache.js validEntry` checked that `out` is the key those inputs hash
   to, so one bad line (writer bug, stale format, compromised publisher)
   restores another unit's artifact. Fix: `entry_key` in
   `src/depcache_remote.rs` recomputes `out` and skips mismatching lines.
2. **Harmless, by design**: manifest lines outlive their objects (TTL
   expiry; and in `cache.js putObject` a concurrent short upload of the same
   key DELETEs the key after another client's full PUT). Fetch sees 404 or a
   failed unpack and compiles locally. Cost: a wasted round trip, and the
   D1 `cache_objects` row of the deleted object lingers until TTL.
3. **Availability only** (`NoLostLines`, fixed server side with an etag CAS): `appendManifest` is a
   read-modify-write with no CAS, so concurrent POSTs to one base can drop a
   line. The object stays; the next upload of that unit re-adds it.
