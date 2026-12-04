---------------------------- MODULE AgentsFallback ----------------------------
(***************************************************************************)
(* Concurrent agents sharing build slots, the hosted connection lock, the  *)
(* remote cache upload lock, and the remote-vs-local fallback.            *)
(*                                                                         *)
(* Code modeled:                                                           *)
(*  - src/slots.rs: an agent try_locks its sticky slot, else any free slot,*)
(*    else uses the shared target dir. It never waits on a slot.           *)
(*  - cargo's build-directory lock on a target dir: blocking.              *)
(*  - src/remote_hosted.rs Lock::take: blocking flock held only while the  *)
(*    connection is checked or refreshed.                                  *)
(*  - remote build: may succeed or fail; on failure (or breaker tripped)   *)
(*    the run falls back to a local cargo build in the same target dir.    *)
(*  - depcache_remote::fetch: any error is a miss, the unit compiles.      *)
(*  - depcache_remote::sync: try_lock on upload.lock, skips if held.       *)
(* Properties: slot exclusivity, no deadlock (TLC), and every request      *)
(* eventually reaches a finished build (fail open), under weak fairness.   *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS Agents, Slots, Remote, NONE  \* NONE: model value

SHARED == "shared"
Dirs == Slots \cup {SHARED}

VARIABLES pc, dir, slotLock, cargoLock, hostedLock, uploadLock, built, tripped

vars == <<pc, dir, slotLock, cargoLock, hostedLock, uploadLock, built, tripped>>

Init ==
    /\ pc = [a \in Agents |-> "start"]
    /\ dir = [a \in Agents |-> SHARED]
    /\ slotLock = [s \in Slots |-> NONE]
    /\ cargoLock = [d \in Dirs |-> NONE]
    /\ hostedLock = NONE
    /\ uploadLock = NONE
    /\ built = [a \in Agents |-> FALSE]
    /\ tripped = FALSE


\* slots::acquire: try_lock a free slot, else shared. Never blocks.
PickSlot(a) ==
    /\ pc[a] = "start"
    /\ IF \E s \in Slots : slotLock[s] = NONE
       THEN \E s \in Slots :
               /\ slotLock[s] = NONE
               /\ slotLock' = [slotLock EXCEPT ![s] = a]
               /\ dir' = [dir EXCEPT ![a] = s]
       ELSE /\ dir' = [dir EXCEPT ![a] = SHARED]
            /\ UNCHANGED slotLock
    /\ pc' = [pc EXCEPT ![a] = IF Remote /\ ~tripped THEN "connect" ELSE "lockdir"]
    /\ UNCHANGED <<cargoLock, hostedLock, uploadLock, built, tripped>>

\* Hosted connection check: blocking flock, short critical section.
Connect(a) ==
    /\ pc[a] = "connect"
    /\ hostedLock = NONE
    /\ hostedLock' = a
    /\ pc' = [pc EXCEPT ![a] = "connected"]
    /\ UNCHANGED <<dir, slotLock, cargoLock, uploadLock, built, tripped>>

\* Release the hosted lock, then build remotely: succeed or fail.
RemoteBuild(a) ==
    /\ pc[a] = "connected"
    /\ hostedLock' = NONE
    /\ \/ /\ built' = [built EXCEPT ![a] = TRUE]
          /\ pc' = [pc EXCEPT ![a] = "upload"]
          /\ UNCHANGED tripped
       \/ /\ tripped' = TRUE                     \* breaker trips, fail open
          /\ pc' = [pc EXCEPT ![a] = "lockdir"]
          /\ UNCHANGED built
    /\ UNCHANGED <<dir, slotLock, cargoLock, uploadLock>>

\* Local cargo: blocking build-directory lock on the chosen target dir.
LockDir(a) ==
    /\ pc[a] = "lockdir"
    /\ cargoLock[dir[a]] = NONE
    /\ cargoLock' = [cargoLock EXCEPT ![dir[a]] = a]
    /\ pc' = [pc EXCEPT ![a] = "local"]
    /\ UNCHANGED <<dir, slotLock, hostedLock, uploadLock, built, tripped>>

\* Local compile; remote cache fetch failures are misses, so it completes.
LocalBuild(a) ==
    /\ pc[a] = "local"
    /\ cargoLock' = [cargoLock EXCEPT ![dir[a]] = NONE]
    /\ built' = [built EXCEPT ![a] = TRUE]
    /\ pc' = [pc EXCEPT ![a] = "upload"]
    /\ UNCHANGED <<dir, slotLock, hostedLock, uploadLock, tripped>>

\* maybe_spawn_sync / sync: try_lock, skip if another sync holds it.
Upload(a) ==
    /\ pc[a] = "upload"
    /\ IF uploadLock = NONE
       THEN /\ uploadLock' = a /\ pc' = [pc EXCEPT ![a] = "uploading"]
       ELSE /\ UNCHANGED uploadLock /\ pc' = [pc EXCEPT ![a] = "release"]
    /\ UNCHANGED <<dir, slotLock, cargoLock, hostedLock, built, tripped>>

UploadDone(a) ==
    /\ pc[a] = "uploading"
    /\ uploadLock' = NONE
    /\ pc' = [pc EXCEPT ![a] = "release"]
    /\ UNCHANGED <<dir, slotLock, cargoLock, hostedLock, built, tripped>>

Release(a) ==
    /\ pc[a] = "release"
    /\ slotLock' = IF dir[a] \in Slots THEN [slotLock EXCEPT ![dir[a]] = NONE] ELSE slotLock
    /\ pc' = [pc EXCEPT ![a] = "done"]
    /\ UNCHANGED <<dir, cargoLock, hostedLock, uploadLock, built, tripped>>

Step(a) == PickSlot(a) \/ Connect(a) \/ RemoteBuild(a) \/ LockDir(a)
           \/ LocalBuild(a) \/ Upload(a) \/ UploadDone(a) \/ Release(a)

AllDone == \A a \in Agents : pc[a] = "done"
Terminated == AllDone /\ UNCHANGED vars

Next == (\E a \in Agents : Step(a)) \/ Terminated

Spec == Init /\ [][Next]_vars /\ \A a \in Agents : WF_vars(Step(a))

SlotExclusive ==
    \A a, b \in Agents : a # b /\ dir[a] \in Slots /\ pc[a] \notin {"start", "done"}
        => ~(dir[b] = dir[a] /\ pc[b] \notin {"start", "done"})

DoneMeansBuilt == \A a \in Agents : pc[a] = "done" => built[a]

FailOpen == <>AllDone
=============================================================================
