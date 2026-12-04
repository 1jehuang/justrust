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
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Clients, Keys, Vals, CorruptLines, CheckOut, NONE  \* NONE: model value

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
    corrupted

vars == <<obj, man, loc, pc, cur, upl, served, corrupted>>

Init ==
    /\ obj = [k \in Keys |-> NONE]
    /\ man = {}
    /\ loc = [c \in Clients |-> [k \in Keys |-> NONE]]
    /\ pc = [c \in Clients |-> "idle"]
    /\ cur = [c \in Clients |-> NONE]
    /\ upl = [c \in Clients |-> NONE]
    /\ served = [c \in Clients |-> NONE]
    /\ corrupted = FALSE

\* Plan::store: local compile, atomic rename of the complete stage dir.
\* If o/K already exists the rename fails and the existing dir is kept.
Build(c, k, v) ==
    /\ pc[c] = "idle"
    /\ loc' = [loc EXCEPT ![c][k] = IF @ = NONE THEN [key |-> k, val |-> v] ELSE @]
    /\ pc' = [pc EXCEPT ![c] = "head"]
    /\ cur' = [cur EXCEPT ![c] = k]
    /\ UNCHANGED <<obj, man, upl, served, corrupted>>

\* sync: PUT o/K. Server HEAD: if present, "exists" (200, no write).
PutHead(c) ==
    /\ pc[c] = "head"
    /\ pc' = [pc EXCEPT ![c] = IF obj[cur[c]] = NONE THEN "put" ELSE "post"]
    /\ UNCHANGED <<obj, man, loc, cur, upl, served, corrupted>>

\* Body arrives complete or short (client died, proxy cut it).
PutBody(c) ==
    /\ pc[c] = "put"
    /\ \E full \in BOOLEAN :
        LET o == [full |-> full, art |-> loc[c][cur[c]]] IN
        /\ obj' = [obj EXCEPT ![cur[c]] = o]
        /\ upl' = [upl EXCEPT ![c] = o]
        /\ pc' = [pc EXCEPT ![c] = IF full THEN "post" ELSE "del"]
    /\ UNCHANGED <<man, loc, cur, served, corrupted>>

\* Size mismatch: DELETE the key (whatever is there now) and answer 400.
PutDelete(c) ==
    /\ pc[c] = "del"
    /\ obj' = [obj EXCEPT ![cur[c]] = NONE]
    /\ pc' = [pc EXCEPT ![c] = "idle"]
    /\ UNCHANGED <<man, loc, cur, upl, served, corrupted>>

\* POST m/base: 409 unless the object exists.
Post(c) ==
    /\ pc[c] = "post"
    /\ man' = IF obj[cur[c]] # NONE THEN man \cup {[for |-> cur[c], out |-> cur[c]]} ELSE man
    /\ pc' = [pc EXCEPT ![c] = "idle"]
    /\ UNCHANGED <<obj, loc, cur, upl, served, corrupted>>

Corrupt ==
    /\ CorruptLines /\ ~corrupted
    /\ \E f, o \in Keys : f # o /\ man' = man \cup {[for |-> f, out |-> o]}
    /\ corrupted' = TRUE
    /\ UNCHANGED <<obj, loc, pc, cur, upl, served>>

Expire(k) ==
    /\ obj[k] # NONE
    /\ obj' = [obj EXCEPT ![k] = NONE]
    /\ UNCHANGED <<man, loc, pc, cur, upl, served, corrupted>>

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
    /\ UNCHANGED <<obj, man, pc, upl, corrupted>>

Next ==
    \/ \E c \in Clients, k \in Keys, v \in Vals : Build(c, k, v)
    \/ \E c \in Clients : PutHead(c) \/ PutBody(c) \/ PutDelete(c) \/ Post(c)
    \/ \E c \in Clients, k \in Keys : Fetch(c, k)
    \/ \E k \in Keys : Expire(k)
    \/ Corrupt

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ obj \in [Keys -> Obj \cup {NONE}]
    /\ pc \in [Clients -> {"idle", "head", "put", "del", "post"}]

\* Never serve an artifact built for a different key.
ServedMatchesKey ==
    \A c \in Clients : served[c] # NONE => served[c].art.key = served[c].want

\* Every local cache dir is a complete artifact for its own key (no torn
\* or mislabeled publish reaches o/K).
LocalWellKeyed ==
    \A c \in Clients, k \in Keys : loc[c][k] # NONE => loc[c][k].key = k

\* Diagnostic, expected to fail: a manifest line can outlive its object
\* (TTL expiry, or another client's short PUT deleting a full object).
\* Harmless because fetch treats the 404 as a miss.
NoDanglingLines == \A l \in man : obj[l.out] # NONE
=============================================================================
