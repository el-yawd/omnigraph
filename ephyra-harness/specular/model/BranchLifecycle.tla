--------------------------- MODULE BranchLifecycle ---------------------------
(* Two processes create, delete, claim and write one logical branch name.
   Source: omnigraph 5b7ab1c2, crates/omnigraph-catalog/src/{lib.rs,publisher.rs}.
   create: lib.rs create_branch_by_row; delete: delete_branch_by_row; write: publish_attempts.
   Every publication is a strict CAS on one chain's version (commit.rs). In one process a create
   holds the exclusive schema gate, and a delete or a write the branch's gate; SameProcess models
   those gates. `n` is a native incarnation, which never recurs. *)
EXTENDS Naturals, Sequences, FiniteSets, TLC
CONSTANTS Native,       \* 1..k, minted in order
          Creates, Deletes, Writes,
          Guarded,      \* the deletes that name the head they may drop (merge --delete-branch)
          SameProcess   \* TRUE: gates exclude; FALSE: two processes (contract gap G2)
VARIABLES row,          \* native -> "none" | "live" | "retired", in main's catalog
          mainV,        \* main's version: the CAS of every row publication
          chain,        \* native -> sequence of commits and at most one "tomb"
          ready,        \* native -> the tree was cloned
          op, clock, minted
vars == <<row, mainV, chain, ready, op, clock, minted>>
Ops == Creates \cup Deletes \cup Writes
Live == {n \in Native : row[n] = "live"}
Tombed(n) == \E i \in DOMAIN chain[n] : chain[n][i] = "tomb"
\* A tombstone moves no graph head.
Commits(n) == Cardinality({i \in DOMAIN chain[n] : chain[n][i] # "tomb"})
Idle == [pc |-> "idle", n |-> 0, v |-> 0, len |-> 0, head |-> 0, start |-> 0, end |-> 0, at |-> 0]
Running == {o \in Ops : op[o].pc \notin {"idle", "ok", "err"}}
Gate == ~SameProcess \/ Running = {}
Init == /\ row = [n \in Native |-> "none"] /\ mainV = 1 /\ chain = [n \in Native |-> <<>>]
        /\ ready = [n \in Native |-> FALSE] /\ op = [o \in Ops |-> Idle] /\ clock = 0 /\ minted = 0
Set(o, r) == op' = [op EXCEPT ![o] = r @@ op[o]]
\* The clock orders only starts and ends of operations and the writes' puts.
Tick == clock' = clock + 1
End(o, res) == Set(o, [pc |-> res, end |-> clock + 1]) /\ Tick

CLoad(o) == /\ o \in Creates /\ op[o].pc = "idle" /\ Gate /\ minted < Cardinality(Native)
            /\ IF Live # {} THEN End(o, "err") /\ UNCHANGED minted
               ELSE /\ minted' = minted + 1 /\ Tick
                    /\ Set(o, [pc |-> "cput", n |-> minted + 1, v |-> mainV, start |-> clock + 1])
            /\ UNCHANGED <<row, mainV, chain, ready>>
CPut(o) == /\ op[o].pc = "cput"
           /\ IF mainV = op[o].v
                THEN /\ row' = [row EXCEPT ![op[o].n] = "live"] /\ mainV' = mainV + 1
                     /\ Set(o, [pc |-> "tree"]) /\ UNCHANGED clock
                ELSE /\ UNCHANGED <<row, mainV>>
                     /\ IF Live # {} THEN End(o, "err") ELSE Set(o, [v |-> mainV]) /\ UNCHANGED clock
           /\ UNCHANGED <<chain, ready, minted>>
CTree(o) == /\ op[o].pc = "tree" /\ ready' = [ready EXCEPT ![op[o].n] = TRUE]
            /\ Set(o, [pc |-> "probe"]) /\ UNCHANGED <<row, mainV, chain, clock, minted>>
CProbe(o) == /\ op[o].pc = "probe" /\ End(o, IF row[op[o].n] = "live" THEN "ok" ELSE "err")
             /\ UNCHANGED <<row, mainV, chain, ready, minted>>

\* A delete resolves the row and judges readiness with separate reads, then publishes.
DResolve(o) == /\ o \in Deletes /\ op[o].pc = "idle" /\ Gate /\ Live # {}
               /\ \E n \in Live : Set(o, [pc |-> "judge", n |-> n, start |-> clock + 1,
                                          head |-> Commits(n)])
               /\ Tick /\ UNCHANGED <<row, mainV, chain, ready, minted>>
DJudge(o) == /\ op[o].pc = "judge"
             /\ IF ready[op[o].n] THEN Set(o, [pc |-> "tload"]) /\ UNCHANGED clock
                ELSE IF o \in Guarded THEN End(o, "err")   \* refuse_moved_head(name, Some, None)
                ELSE Set(o, [pc |-> "rload"]) /\ UNCHANGED clock
             /\ UNCHANGED <<row, mainV, chain, ready, minted>>
DTombLoad(o) == LET n == op[o].n IN
    /\ op[o].pc = "tload"
    /\ IF row[n] # "live" THEN End(o, "err")               \* refuse_replaced_lifetime / not found
       ELSE IF o \in Guarded /\ Commits(n) # op[o].head THEN End(o, "err")   \* refuse_moved_head first
       ELSE IF Tombed(n) THEN Set(o, [pc |-> "rload"]) /\ UNCHANGED clock   \* then settled_by
       ELSE Set(o, [pc |-> "tput", len |-> Len(chain[n])]) /\ UNCHANGED clock
    /\ UNCHANGED <<row, mainV, chain, ready, minted>>
DTombPut(o) == LET n == op[o].n IN
    /\ op[o].pc = "tput"
    /\ IF Len(chain[n]) = op[o].len
         THEN chain' = [chain EXCEPT ![n] = Append(@, "tomb")] /\ Set(o, [pc |-> "rload"])
         ELSE UNCHANGED chain /\ Set(o, [pc |-> "tload"])
    /\ UNCHANGED <<row, mainV, ready, clock, minted>>
DRetLoad(o) == /\ op[o].pc = "rload"
               /\ IF row[op[o].n] = "retired" THEN End(o, "ok")
                  ELSE Set(o, [pc |-> "rput", v |-> mainV]) /\ UNCHANGED clock
               /\ UNCHANGED <<row, mainV, chain, ready, minted>>
DRetPut(o) == /\ op[o].pc = "rput"
              /\ IF mainV = op[o].v
                   THEN /\ row' = [row EXCEPT ![op[o].n] = "retired"] /\ mainV' = mainV + 1
                        /\ End(o, "ok")
                   ELSE UNCHANGED <<row, mainV, clock>> /\ Set(o, [pc |-> "rload"])
              /\ UNCHANGED <<chain, ready, minted>>

\* A write resolves the name through main, loads the chain, then puts on the chain's CAS alone.
WLoad(o) == /\ o \in Writes /\ op[o].pc \in {"idle", "wload"} /\ (op[o].pc = "idle" => Gate)
            /\ \E n \in Live :
                 /\ ready[n]
                 /\ IF Tombed(n) THEN End(o, "err")
                    ELSE /\ Set(o, [pc |-> "wput", n |-> n, len |-> Len(chain[n]),
                              start |-> IF op[o].start = 0 THEN clock + 1 ELSE op[o].start]) /\ Tick
            /\ UNCHANGED <<row, mainV, chain, ready, minted>>
WPut(o) == LET n == op[o].n IN
    /\ op[o].pc = "wput"
    /\ IF Len(chain[n]) = op[o].len
         THEN /\ chain' = [chain EXCEPT ![n] = Append(@, o)]
              /\ Set(o, [pc |-> "ok", at |-> clock + 1, end |-> clock + 1]) /\ Tick
         ELSE UNCHANGED <<chain, clock>> /\ Set(o, [pc |-> "wload"])
    /\ UNCHANGED <<row, mainV, ready, minted>>

Next == \E o \in Ops : \/ CLoad(o) \/ CPut(o) \/ CTree(o) \/ CProbe(o)
                       \/ DResolve(o) \/ DJudge(o) \/ DTombLoad(o) \/ DTombPut(o)
                       \/ DRetLoad(o) \/ DRetPut(o) \/ WLoad(o) \/ WPut(o)
Spec == Init /\ [][Next]_vars

OneLiveName == Cardinality(Live) <= 1
TombstoneIsLast == \A n \in Native : \A i \in DOMAIN chain[n] :
                     chain[n][i] = "tomb" => i = Len(chain[n])
\* merge --delete-branch: a delete that names a head never drops a later commit.
GuardedDropsNothing == \A o \in Guarded : op[o].pc = "ok" =>
    op[o].head = Commits(op[o].n)
\* contract write+branch: "The write lands after its branch was deleted": the write is refused.
NoWriteAfterDelete == \A w \in Writes, d \in Deletes :
    (op[w].pc = "ok" /\ op[d].pc = "ok" /\ op[w].n = op[d].n) => op[w].at < op[d].end
=============================================================================
