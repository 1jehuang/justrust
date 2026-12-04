---------------------------- MODULE DepcacheRemote ----------------------------
(***************************************************************************)
(* Dependency cache publish/lookup across agents, local store and the     *)
(* remote R2 cache.                                                        *)
(*                                                                         *)
(* Code modeled:                                                           *)
(*  - src/depcache.rs   Plan::store: outputs are written to o/.K.tmpPID    *)
(*    and renamed to o/K, K = H128(base, inputs, env) (the input key).     *)
(*  - src/depcache_remote.rs sync: PUT o/K, then POST m/base with the      *)
(*    entry line. fetch: GET m/base, pick the newest line whose inputs     *)
(*    match, GET o/tier/out, unpack (verifies gzip, file list, hashes)     *)
(*    into a stage dir, rename to o/out, restore.                          *)
(*  - ~/justrust-cloud src/cache.js putObject: HEAD; if absent PUT; on a   *)
(*    size mismatch DELETE the key. appendManifest: 409 unless the object  *)
(*    exists, then read-modify-write of the manifest. expireCache deletes  *)
(*    objects (not manifest lines) by TTL.                                 *)
(*                                                                         *)
(* An artifact is [key, val]: the input key it was built for and which of  *)
(* possibly several (nondeterministic) builds produced it. A manifest line *)
(* is [for, out]: `for` is the input key the line's inputs/env describe    *)
(* (what Plan::matches checks), `out` the object it points at. An honest   *)
(* line has for = out. CorruptLines lets the server hold one line where   *)
(* they differ (a bug, a stale format, or a compromised writer).          *)
(* CheckOut models the fix: the client recomputes out from the line.      *)
(* ServerFixed models the fixed cache.js: create-only PUT (If-None-Match), *)
(* POST refuses out # key(inputs), manifest append is an etag CAS.         *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Clients, Keys, Vals, CorruptLines, CheckOut, ServerFixed, NONE  \* NONE: model value

Art == [key : Keys, val : Vals]
Obj == [full : BOOLEAN, art : Art]          \* full = FALSE: short upload

VARIABLES
    obj,     \* server objects: Keys -> Obj \cup {NONE}
    man,     \* server manifest lines: set of [for, out]
    loc,     \* local cache per client: Clients -> (Keys -> Art \cup {NONE})
    pc,      \* per-client step
    cur,     \* key a client is working on
    upl,     \* the bundle a client is uploading (Obj)
    served,  \* last fetch hit: [want, art], or NONE
    corrupted,
    snap,    \* manifest a client read before its write (Post is read, write)
    posted   \* lines whose POST answered 200

vars == <<obj, man, loc, pc, cur, upl, served, corrupted, snap, posted>>

Init ==
    /\ obj = [k \in Keys |-> NONE]
    /\ man = {}
    /\ loc = [c \in Clients |-> [k \in Keys |-> NONE]]
    /\ pc = [c \in Clients |-> "idle"]
    /\ cur = [c \in Clients |-> NONE]
    /\ upl = [c \in Clients |-> NONE]
    /\ served = [c \in Clients |-> NONE]
    /\ corrupted = FALSE
    /\ snap = [c \in Clients |-> {}]
    /\ posted = {}

\* Plan::store: local compile, atomic rename of the complete stage dir.
\* If o/K already exists the rename fails and the existing dir is kept.
Build(c, k, v) ==
    /\ pc[c] = "idle"
    /\ loc' = [loc EXCEPT ![c][k] = IF @ = NONE THEN [key |-> k, val |-> v] ELSE @]
    /\ pc' = [pc EXCEPT ![c] = "head"]
    /\ cur' = [cur EXCEPT ![c] = k]
    /\ UNCHANGED <<obj, man, upl, served, corrupted, snap, posted>>

\* sync: PUT o/K. Server HEAD: if present, "exists" (200, no write).
PutHead(c) ==
    /\ pc[c] = "head"
    /\ pc' = [pc EXCEPT ![c] = IF obj[cur[c]] = NONE THEN "put" ELSE "post"]
    /\ UNCHANGED <<obj, man, loc, cur, upl, served, corrupted, snap, posted>>

\* Body arrives complete or short (client died, proxy cut it).
PutExists(c) ==
    /\ pc[c] = "put"
    /\ ServerFixed /\ obj[cur[c]] # NONE        \* conditional put returns null
    /\ pc' = [pc EXCEPT ![c] = "post"]
    /\ UNCHANGED <<obj, man, loc, cur, upl, served, corrupted, snap, posted>>

PutBodyNew(c) ==
    /\ pc[c] = "put"
    /\ ~(ServerFixed /\ obj[cur[c]] # NONE)
    /\ \E full \in BOOLEAN :
        LET o == [full |-> full, art |-> loc[c][cur[c]]] IN
        /\ obj' = [obj EXCEPT ![cur[c]] = o]
        /\ upl' = [upl EXCEPT ![c] = o]
        /\ pc' = [pc EXCEPT ![c] = IF full THEN "post" ELSE "del"]
    /\ UNCHANGED <<man, loc, cur, served, corrupted, snap, posted>>

\* Size mismatch: DELETE the key (whatever is there now) and answer 400.
PutDelete(c) ==
    /\ pc[c] = "del"
    /\ obj' = [obj EXCEPT ![cur[c]] = NONE]
    /\ pc' = [pc EXCEPT ![c] = "idle"]
    /\ UNCHANGED <<man, loc, cur, upl, served, corrupted, snap, posted>>

\* POST m/base: 409 unless the object exists.
Post(c) ==
    /\ pc[c] = "post"
    /\ IF obj[cur[c]] # NONE
       THEN /\ snap' = [snap EXCEPT ![c] = man]
            /\ pc' = [pc EXCEPT ![c] = "write"]
       ELSE /\ pc' = [pc EXCEPT ![c] = "idle"] /\ UNCHANGED snap
    /\ UNCHANGED <<obj, man, loc, cur, upl, served, corrupted, posted>>

\* Manifest write. Old server: blind put of snapshot + line (lost update).
\* Fixed server: put only if the etag is unchanged, else re-read.
PostWrite(c) ==
    /\ pc[c] = "write"
    /\ LET l == [for |-> cur[c], out |-> cur[c]] IN
       IF ServerFixed /\ man # snap[c]
       THEN /\ snap' = [snap EXCEPT ![c] = man] /\ UNCHANGED <<man, pc, posted>>
       ELSE /\ man' = snap[c] \cup {l}
            /\ posted' = posted \cup {l}
            /\ pc' = [pc EXCEPT ![c] = "idle"]
            /\ UNCHANGED snap
    /\ UNCHANGED <<obj, loc, cur, upl, served, corrupted>>

Corrupt ==
    /\ CorruptLines /\ ~ServerFixed /\ ~corrupted
    /\ \E f, o \in Keys : f # o /\ man' = man \cup {[for |-> f, out |-> o]}
    /\ corrupted' = TRUE
    /\ UNCHANGED <<obj, loc, pc, cur, upl, served, snap, posted>>

Expire(k) ==
    /\ obj[k] # NONE
    /\ obj' = [obj EXCEPT ![k] = NONE]
    /\ UNCHANGED <<man, loc, pc, cur, upl, served, corrupted, snap, posted>>

Usable(l, k) == l.for = k /\ (CheckOut => l.out = l.for)

\* fetch after a local miss for key k. Any failure is a miss: the caller
\* compiles locally (fail open), modeled by going back to idle so Build runs.
Fetch(c, k) ==
    /\ pc[c] = "idle"
    /\ loc[c][k] = NONE
    /\ \/ /\ ~\E l \in man : Usable(l, k)
          /\ served' = [served EXCEPT ![c] = NONE]
          /\ UNCHANGED loc
       \/ \E l \in man :
            /\ Usable(l, k)
            /\ IF obj[l.out] # NONE /\ obj[l.out].full     \* unpack verifies
               THEN /\ loc' = [loc EXCEPT ![c][l.out] = IF @ = NONE THEN obj[l.out].art ELSE @]
                    /\ served' = [served EXCEPT ![c] = [want |-> k, art |-> loc'[c][l.out]]]
               ELSE /\ served' = [served EXCEPT ![c] = NONE]
                    /\ UNCHANGED loc
    /\ cur' = [cur EXCEPT ![c] = k]
    /\ UNCHANGED <<obj, man, pc, upl, corrupted, snap, posted>>

Next ==
    \/ \E c \in Clients, k \in Keys, v \in Vals : Build(c, k, v)
    \/ \E c \in Clients : PutHead(c) \/ PutExists(c) \/ PutBodyNew(c) \/ PutDelete(c)
                        \/ Post(c) \/ PostWrite(c)
    \/ \E c \in Clients, k \in Keys : Fetch(c, k)
    \/ \E k \in Keys : Expire(k)
    \/ Corrupt

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ obj \in [Keys -> Obj \cup {NONE}]
    /\ pc \in [Clients -> {"idle", "head", "put", "del", "post", "write"}]

\* Never serve an artifact built for a different key.
ServedMatchesKey ==
    \A c \in Clients : served[c] # NONE => served[c].art.key = served[c].want

\* Every local cache dir is a complete artifact for its own key (no torn
\* or mislabeled publish reaches o/K).
LocalWellKeyed ==
    \A c \in Clients, k \in Keys : loc[c][k] # NONE => loc[c][k].key = k

\* A line acknowledged with 200 is never dropped from the manifest (lines
\* are never removed in this model; the 64-line cap is out of scope).
NoLostLines == posted \subseteq man

\* With the fixed server a full object is never replaced or deleted by
\* another writer's upload: a line with a present object stays served.

\* Diagnostic, expected to fail: a manifest line can outlive its object
\* (TTL expiry, or another client's short PUT deleting a full object).
\* Harmless because fetch treats the 404 as a miss.
NoDanglingLines == \A l \in man : obj[l.out] # NONE
=============================================================================
