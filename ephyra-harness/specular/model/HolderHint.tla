----------------------------- MODULE HolderHint -----------------------------
(* One process that holds the writer epoch of `main`, and its no-probe reads.

   Source: omnigraph 5b7ab1c2. Paths are under crates/.
     catalog/src/writer_epoch.rs   WriterEpochHolders: `landed`, settle_claim_version (l. 150-160)
     catalog/src/publisher.rs      HeldVersion, publish_attempts, prepare_row, put_row
     omnigraph/src/db/graph_coordinator.rs:444   head_is_current
     omnigraph/src/db/omnigraph.rs:4239          branch_delete_impl: schema SHARED + the target's
                                                 branch gate, never main's
   The epoch is held throughout, so every settle finds its own claim order. *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Handles,      \* Omnigraph handles of this process on one root
          Writes,       \* mutations of main; main's branch gate serializes them
          Rows,         \* branch deletes; each publishes a retired row on main
          HomeOf,       \* operation -> handle
          MaxFaults,    \* lost answers and failed puts
          Generation,   \* FALSE: the code. TRUE: candidate fix for S1 (see SettleTo)
          WithdrawFirst,\* FALSE: the code. TRUE: candidate fix for S2 (see WPut)
          Foreign       \* whether a reader outside this process runs

VARIABLES log,          \* main's versions: the operation that published each, "init" first
          landed,       \* WriterEpochHolders.landed; 0 is None
          gen,          \* withdrawals so far (used only by the candidate fix)
          view,         \* handle -> installed version
          op,           \* operation -> [pc, base, loaded, put, gen]
          gate,         \* main's branch gate
          acked,        \* newest version whose operation was acknowledged
          seen,         \* newest version any completed read returned
          faults,
          lastRead      \* did the last read reach what was acknowledged, and what was seen, before it
vars == <<log, landed, gen, view, op, gate, acked, seen, faults, lastRead>>

Ops == Writes \cup Rows
Tip == Len(log)
Max(a, b) == IF a > b THEN a ELSE b
Idle == [pc |-> "idle", base |-> 0, loaded |-> 0, put |-> 0, gen |-> 0]
\* The graph head at version v: the newest version a mutation published. A row moves no head.
GraphHead(v) == LET W == {i \in 1..v : log[i] \in Writes \cup {"init"}}
                IN CHOOSE i \in W : \A j \in W : j <= i

Init == /\ log = <<"init">> /\ landed = 1 /\ gen = 0
        /\ view = [h \in Handles |-> 1]
        /\ op = [o \in Ops |-> Idle]
        /\ gate = "free" /\ acked = 1 /\ seen = 1 /\ faults = 0
        /\ lastRead = [acked |-> TRUE, seen |-> TRUE]

\* head_is_current (graph_coordinator.rs:444): no request while a version is on record.
NoProbe(h) == landed # 0 /\ view[h] >= landed

\* settle_claim_version(order, None) and withdraw_version.
Withdraw == landed' = 0 /\ gen' = IF Generation THEN gen + 1 ELSE gen
\* settle_claim_version(order, Some(v)): max of the entry's version, or 0, and v. The candidate
\* fix ignores a settle whose attempt began before the last withdrawal.
SettleTo(o, v) ==
    /\ landed' = IF Generation /\ op[o].gen # gen THEN landed ELSE Max(landed, v)
    /\ UNCHANGED gen

(* ---- Mutations of main: open, gate, publish_attempts ---- *)
WOpen(o) == \* open_write_txn: the installed view, or a probe and a refresh
    /\ op[o].pc = "idle" /\ gate = "free"
    /\ LET v == IF NoProbe(HomeOf[o]) THEN view[HomeOf[o]] ELSE Tip
       IN /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = "load", !.base = GraphHead(v)]]
          /\ view' = [view EXCEPT ![HomeOf[o]] = Max(@, v)]
    /\ gate' = o
    /\ UNCHANGED <<log, landed, gen, acked, seen, faults, lastRead>>
WLoad(o) == \* publisher.rs:2041 load_publish_state, then check_publish_precondition
    /\ o \in Writes /\ op[o].pc = "load"
    /\ IF GraphHead(Tip) = op[o].base
         THEN /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = IF WithdrawFirst THEN "wwithdraw" ELSE "put",
                                                  !.loaded = Tip, !.gen = gen]]
              /\ UNCHANGED <<landed, gen, gate>>
         ELSE \* ReadSetChanged: HeldVersion drops and withdraws
              /\ op' = [op EXCEPT ![o].pc = "refused"] /\ Withdraw /\ gate' = "free"
    /\ UNCHANGED <<log, view, acked, seen, faults, lastRead>>
WWithdraw(o) == \* only with the candidate fix: withdraw before the put, as put_row and put_claim do
    /\ op[o].pc = "wwithdraw" /\ Withdraw
    /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = "put", !.gen = gen']]
    /\ UNCHANGED <<log, view, gate, acked, seen, faults, lastRead>>
WPut(o) == \* the version CAS (commit.rs: put-if-absent of loaded + 1, no Lance retry)
    /\ o \in Writes /\ op[o].pc = "put"
    /\ IF Tip = op[o].loaded
         THEN /\ log' = Append(log, o)
              /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = "landed", !.put = Tip + 1]]
         ELSE /\ op' = [op EXCEPT ![o].pc = "load"] /\ UNCHANGED log
    /\ UNCHANGED <<landed, gen, view, gate, acked, seen, faults, lastRead>>
WFail(o) == \* the put is refused or its request never lands: Drop for HeldVersion
    /\ o \in Writes /\ op[o].pc = "put" /\ faults < MaxFaults
    /\ op' = [op EXCEPT ![o].pc = "failed"] /\ Withdraw /\ gate' = "free" /\ faults' = faults + 1
    /\ UNCHANGED <<log, view, acked, seen, lastRead>>
WDoubt(o) == \* landed, answer lost, read-back unavailable: publish_outcome_in_doubt
    /\ o \in Writes /\ op[o].pc = "landed" /\ faults < MaxFaults
    /\ op' = [op EXCEPT ![o].pc = "doubt"] /\ Withdraw /\ gate' = "free" /\ faults' = faults + 1
    /\ UNCHANGED <<log, view, acked, seen, lastRead>>
WSlow(o) == \* the request is unanswered and still in flight; it can land later (l. 2380)
    /\ o \in Writes /\ op[o].pc = "put" /\ faults < MaxFaults
    /\ op' = [op EXCEPT ![o].pc = "flying"] /\ Withdraw /\ gate' = "free" /\ faults' = faults + 1
    /\ UNCHANGED <<log, view, acked, seen, lastRead>>
Late(o) ==
    /\ op[o].pc = "flying" /\ op' = [op EXCEPT ![o].pc = "doubt"]
    /\ log' = IF Tip = op[o].loaded THEN Append(log, o) ELSE log
    /\ UNCHANGED <<landed, gen, view, gate, acked, seen, faults, lastRead>>

(* ---- The retired row of a branch delete: prepare_row, put_row ---- *)
RLoad(o) ==
    /\ o \in Rows /\ op[o].pc \in {"idle", "load"}
    /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = "withdraw", !.loaded = Tip]]
    /\ UNCHANGED <<log, landed, gen, view, gate, acked, seen, faults, lastRead>>
RWithdraw(o) == \* put_row withdraws before its put, and never again
    /\ op[o].pc = "withdraw" /\ Withdraw
    /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = "rput", !.gen = gen']]
    /\ UNCHANGED <<log, view, gate, acked, seen, faults, lastRead>>
RPut(o) ==
    /\ op[o].pc = "rput"
    /\ IF Tip = op[o].loaded
         THEN /\ log' = Append(log, o)
              /\ op' = [op EXCEPT ![o] = [@ EXCEPT !.pc = "landed", !.put = Tip + 1]]
         ELSE /\ op' = [op EXCEPT ![o].pc = "load"] /\ UNCHANGED log
    /\ UNCHANGED <<landed, gen, view, gate, acked, seen, faults, lastRead>>
RDoubt(o) == \* read_back_row fails: put_row returns with no second withdrawal
    /\ o \in Rows /\ op[o].pc = "landed" /\ faults < MaxFaults
    /\ op' = [op EXCEPT ![o].pc = "doubt"] /\ faults' = faults + 1
    /\ UNCHANGED <<log, landed, gen, view, gate, acked, seen, lastRead>>

(* ---- Both: the answer (or a read-back) arrives; settle, then install and return ---- *)
Settle(o) ==
    /\ op[o].pc = "landed" /\ SettleTo(o, op[o].put)
    /\ op' = [op EXCEPT ![o].pc = "settled"]
    /\ UNCHANGED <<log, view, gate, acked, seen, faults, lastRead>>
Return(o) == \* install_coordinator keeps the newer version; then the caller is answered
    /\ op[o].pc = "settled"
    /\ view' = [view EXCEPT ![HomeOf[o]] = Max(@, op[o].put)]
    /\ acked' = Max(acked, op[o].put)
    /\ gate' = IF gate = o THEN "free" ELSE gate
    /\ op' = [op EXCEPT ![o].pc = "acked"]
    /\ UNCHANGED <<log, landed, gen, seen, faults, lastRead>>

(* ---- Reads ---- *)
Read(h) == \* resolve_target_inner (omnigraph.rs:2535)
    /\ LET got == IF NoProbe(h) THEN view[h] ELSE Tip
       IN /\ lastRead' = [acked |-> got >= acked, seen |-> got >= seen]
          /\ view' = [view EXCEPT ![h] = Max(@, got)]
          /\ seen' = Max(seen, got)
    /\ UNCHANGED <<log, landed, gen, op, gate, acked, faults>>
ForeignRead == \* a reader that does not go through this registry or does not install its view: a
               \* read-only CLI process, or `commit list`, which opens its own coordinator. (A
               \* change-feed poll does install what it refreshed, omnigraph.rs:2740, so it is not one.)
    /\ Foreign /\ seen' = Tip
    /\ UNCHANGED <<log, landed, gen, view, op, gate, acked, faults, lastRead>>

Next == \/ \E o \in Writes : WOpen(o) \/ WLoad(o) \/ WWithdraw(o) \/ WPut(o) \/ WFail(o) \/ WDoubt(o) \/ WSlow(o)
        \/ \E o \in Rows : RLoad(o) \/ RWithdraw(o) \/ RPut(o) \/ RDoubt(o)
        \/ \E o \in Ops : Settle(o) \/ Return(o) \/ Late(o)
        \/ \E h \in Handles : Read(h)
        \/ ForeignRead
Spec == Init /\ [][Next]_vars

TypeOK == /\ landed \in 0..(Cardinality(Ops) + 1) /\ view \in [Handles -> 1..Tip]
          /\ gate \in Writes \cup {"free"} /\ acked <= Tip /\ seen <= Tip
\* A record never runs ahead of the chain, and a published version belongs to one operation.
Structural == landed <= Tip /\ \A o \in Ops : op[o].put # 0 => log[op[o].put] = o
\* contract read:2, "On one branch, a read sees every commit acknowledged before the read began".
AckedVisible == lastRead.acked
\* contract read:2, "a client's requests ... never go back in time", over all processes.
NeverBackInTime == lastRead.seen
\* The same promise for mutations only, as a state predicate: no handle would now answer, with no
\* probe, from a view older than a mutation its caller was told is stored.
AckedWriteVisible == \A h \in Handles : NoProbe(h) =>
    \A o \in Writes : op[o].pc = "acked" => view[h] >= op[o].put
\* docs/dev/writes.md, Writer epoch: after a failed attempt "every handle then probes as before
\* until the process's next publication lands". With nothing running, the record is the head.
Quiet == \A o \in Ops : op[o].pc \in {"idle", "refused", "failed", "doubt", "acked"}
RecordIsHead == (Quiet /\ landed # 0) => landed = Tip
=============================================================================
