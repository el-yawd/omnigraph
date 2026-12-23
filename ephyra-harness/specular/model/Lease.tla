-------------------------------- MODULE Lease --------------------------------
(* The S3 cluster lease: one owner, one successor, discrete time.
   Source: omnigraph 5b7ab1c2, crates/omnigraph-cluster/src/lease.rs (Beat::once, Beat::holds,
   LeaseKeeper::start, watch_and_claim) and state_lock.rs (take_over).
   A lease is 6 ticks: beat interval 2, owner deadline 4, successor silence 9 (L/3, 2L/3, 3L/2). *)
EXTENDS Naturals
CONSTANTS Deadline, Silence, Interval, MaxTime,
          MaxPause      \* ticks for which the owner's clock may stop (a suspended VM)
VARIABLES now, paused,  \* real time; ticks the owner's clock lost
          ack,          \* owner's time of the last acknowledged beat's first attempt
          first,        \* owner's time of the current beat's first attempt, or 0
          seq, landed,  \* next beat; beats 1..landed exist in the store
          opc, fenced,
          claim, record,\* superseded.json exists; the owner lock.json names
          spc, newest, since, sent, got
vars == <<now, paused, ack, first, seq, landed, opc, fenced, claim, record, spc, newest, since, sent, got>>
Own == now - paused
Init == /\ now = 1 /\ paused = 0 /\ ack = 1 /\ first = 0 /\ seq = 1 /\ landed = 0
        /\ opc = "idle" /\ fenced = FALSE /\ claim = FALSE /\ record = "A"
        /\ spc = "start" /\ newest = 0 /\ since = 0 /\ sent = 0 /\ got = 0
\* The scope refuses every storage mutation from the deadline on, whichever task runs first.
Active == ~fenced /\ Own < ack + Deadline
S == <<claim, record, spc, newest, since, sent, got>>
O == <<ack, first, seq, landed, opc, fenced>>

Tick == /\ now < MaxTime /\ now' = now + 1
        /\ \/ paused' = paused
           \/ paused < MaxPause /\ paused' = paused + 1
        /\ UNCHANGED <<O, S>>
Expire == /\ ~fenced /\ Own >= ack + Deadline /\ fenced' = TRUE
          /\ UNCHANGED <<now, paused, ack, first, seq, landed, opc, S>>
\* once(): the first attempt starts, then the claim and the record are read (separate reads).
Begin == /\ Active /\ opc = "idle" /\ (seq = 1 \/ first # 0 \/ Own >= ack + Interval)
         /\ first' = IF first = 0 THEN Own ELSE first
         /\ IF claim THEN fenced' = TRUE /\ opc' = "stop" ELSE opc' = "record" /\ UNCHANGED fenced
         /\ UNCHANGED <<now, paused, ack, seq, landed, S>>
Record == /\ Active /\ opc = "record"
          /\ IF record # "A" THEN fenced' = TRUE /\ opc' = "stop" ELSE opc' = "flying" /\ UNCHANGED fenced
          /\ UNCHANGED <<now, paused, ack, first, seq, landed, S>>
Land == /\ opc = "flying" /\ landed < seq /\ landed' = seq      \* at any time, even past the deadline
        /\ UNCHANGED <<now, paused, ack, first, seq, opc, fenced, S>>
Lose == /\ Active /\ opc = "flying" /\ opc' = "idle"            \* no answer: the same beat again
        /\ UNCHANGED <<now, paused, ack, first, seq, landed, fenced, S>>
Acked == /\ Active /\ opc = "flying" /\ landed = seq
         /\ ack' = first /\ first' = 0 /\ seq' = seq + 1 /\ opc' = "idle"
         /\ UNCHANGED <<now, paused, landed, fenced, S>>

Send == /\ spc \in {"start", "watch"} /\ sent' = now
        /\ spc' = IF spc = "start" THEN "base" ELSE "list"
        /\ UNCHANGED <<now, paused, O, claim, record, newest, since, got>>
Look == /\ spc \in {"base", "list"} /\ got' = landed            \* the store reads the listing
        /\ spc' = IF spc = "base" THEN "base2" ELSE "list2"
        /\ UNCHANGED <<now, paused, O, claim, record, newest, since, sent>>
\* `sent` and `got` are cleared once used, so stale values do not multiply states.
Hear == \/ /\ spc = "base2" /\ newest' = got /\ since' = now /\ spc' = "watch"
           /\ sent' = 0 /\ got' = 0 /\ UNCHANGED <<now, paused, O, claim, record>>
        \/ /\ spc = "list2"
           /\ IF got # newest
                THEN IF newest # 0 THEN spc' = "alive" /\ UNCHANGED <<newest, since>>
                     ELSE newest' = got /\ since' = now /\ spc' = "watch"
                ELSE spc' = (IF sent - since >= Silence THEN "claim" ELSE "watch")
                     /\ UNCHANGED <<newest, since>>
           /\ sent' = 0 /\ got' = 0 /\ UNCHANGED <<now, paused, O, claim, record>>
Claim == /\ spc = "claim" /\ claim' = TRUE /\ spc' = "replace"
         /\ UNCHANGED <<now, paused, O, record, newest, since, sent, got>>
Replace == /\ spc = "replace" /\ record = "A" /\ record' = "B" /\ spc' = "owner"
           /\ UNCHANGED <<now, paused, O, claim, newest, since, sent, got>>
Next == Tick \/ Expire \/ Begin \/ Record \/ Land \/ Lose \/ Acked
        \/ Send \/ Look \/ Hear \/ Claim \/ Replace
Spec == Init /\ [][Next]_vars
\* lease.rs: "the holder must send nothing once a successor may claim".
OneOwner == spc \in {"claim", "replace", "owner"} => ~Active
\* Reachability probe: must be VIOLATED.
NoTakeover == spc # "owner"
=============================================================================
