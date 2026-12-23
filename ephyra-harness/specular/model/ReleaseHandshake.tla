--------------------------- MODULE ReleaseHandshake ---------------------------
(* A merge pins an old snapshot while collectors of other processes release and sweep it.
   Source: omnigraph 5b7ab1c2.
     merge:   omnigraph/src/exec/merge.rs:5290-5320 (check, tag, check with the tag)
     fork:    omnigraph-catalog/src/lib.rs:1480 row_for (the check runs in the row's own CAS)
     cleanup: omnigraph/src/db/omnigraph/collector.rs:2053 authorize_collection, 1688
              plan_collection (main first, tags after it, main again at the end)
     release: omnigraph-catalog/src/cleanup_release.rs (check_snapshot, permits_pin, complete)
   One old snapshot, "old". Every collector's policy drops it unless a fork or a pin holds it. *)
EXTENDS Naturals, FiniteSets
CONSTANTS Merges, Forks, Collectors, MaxCrash, MaxLoops
VARIABLES mainV, rel, base, tags, file, m, f, c, crashes
\* rel: [done, prep]. done: "none" (no release yet) or [base, pins]; prep: "none" or [base].
vars == <<mainV, rel, base, tags, file, m, f, c, crashes>>
None == [is |-> FALSE, base |-> FALSE, pins |-> {}]
Some(b, p) == [is |-> TRUE, base |-> b, pins |-> p]
Init == /\ mainV = 1 /\ rel = [done |-> None, prep |-> None]
        /\ base = FALSE      \* a live branch row forks from "old"
        /\ tags = {} /\ file = TRUE
        /\ m = [x \in Merges |-> "start"] /\ f = [x \in Forks |-> [pc |-> "start", v |-> 0]]
        /\ c = [x \in Collectors |-> [pc |-> "main", v |-> 0, prev |-> [done |-> None, prep |-> None],
                                      base |-> FALSE, pins |-> {}, loops |-> 0]]
        /\ crashes = 0

DoneRetains == ~rel.done.is \/ rel.done.base
PermitsNoTag == DoneRetains /\ (rel.prep.is => rel.prep.base)
\* permits_pin: during a preparation only the independent roots count; else the pins too.
PermitsTag(x) == IF rel.prep.is THEN PermitsNoTag ELSE DoneRetains \/ x \in rel.done.pins

MCheck(x) == /\ m[x] = "start" /\ m' = [m EXCEPT ![x] = IF PermitsNoTag THEN "tag" ELSE "refused"]
             /\ UNCHANGED <<mainV, rel, base, tags, file, f, c, crashes>>
MTag(x) == /\ m[x] = "tag"                      \* tags().create opens the version first
           /\ IF file THEN tags' = tags \cup {x} /\ m' = [m EXCEPT ![x] = "recheck"]
              ELSE m' = [m EXCEPT ![x] = "refused"] /\ UNCHANGED tags
           /\ UNCHANGED <<mainV, rel, base, file, f, c, crashes>>
MRecheck(x) == /\ m[x] = "recheck"
               /\ IF PermitsTag(x) THEN m' = [m EXCEPT ![x] = "admitted"] /\ UNCHANGED tags
                  ELSE m' = [m EXCEPT ![x] = "refused"] /\ tags' = tags \ {x}
               /\ UNCHANGED <<mainV, rel, base, file, f, c, crashes>>
MFinish(x) == /\ m[x] = "admitted" /\ m' = [m EXCEPT ![x] = "done"] /\ tags' = tags \ {x}
              /\ UNCHANGED <<mainV, rel, base, file, f, c, crashes>>

FLoad(x) == /\ f[x].pc = "start"
            /\ f' = [f EXCEPT ![x] = [pc |-> IF PermitsNoTag /\ ~rel.prep.is THEN "put" ELSE "refused",
                                      v |-> mainV]]
            /\ UNCHANGED <<mainV, rel, base, tags, file, m, c, crashes>>
FPut(x) == /\ f[x].pc = "put"
           /\ IF mainV = f[x].v THEN /\ mainV' = mainV + 1 /\ base' = TRUE
                                     /\ f' = [f EXCEPT ![x].pc = "forked"]
              ELSE f' = [f EXCEPT ![x].pc = "start"] /\ UNCHANGED <<mainV, base>>
           /\ UNCHANGED <<rel, tags, file, m, c, crashes>>

CMain(x) == \* plan_collection: main, its release and its rows
    /\ c[x].pc = "main" /\ c[x].loops < MaxLoops
    /\ c' = [c EXCEPT ![x] = [@ EXCEPT !.pc = "tags", !.v = mainV, !.prev = rel, !.base = base,
                                       !.loops = @ + 1]]
    /\ UNCHANGED <<mainV, rel, base, tags, file, m, f, crashes>>
CTags(x) == \* ManifestTagInventory::capture; a pin the completed release excludes is expired
    /\ c[x].pc = "tags"
    /\ LET d == c[x].prev.done
           kept == {t \in tags : ~d.is \/ d.base \/ t \in d.pins}
       IN c' = [c EXCEPT ![x] = [@ EXCEPT !.pc = "recheck", !.pins = kept]]
    /\ UNCHANGED <<mainV, rel, base, tags, file, m, f, crashes>>
CRecheck(x) == \* the views and tags are compared again before the plan is used
    /\ c[x].pc = "recheck"
    /\ c' = [c EXCEPT ![x].pc = IF mainV = c[x].v THEN "publish" ELSE "main"]
    /\ UNCHANGED <<mainV, rel, base, tags, file, m, f, crashes>>
CPublish(x) ==
    /\ c[x].pc = "publish"
    /\ LET p == c[x].prev
           b == c[x].base
           finishing == p.prep.is /\ p.prep.base = b
           pinx == IF b THEN {} ELSE c[x].pins
           unchanged == p.done.is /\ ~p.prep.is /\ p.done.base = b /\ p.done.pins = pinx
       IN IF unchanged THEN c' = [c EXCEPT ![x].pc = "sweep"] /\ UNCHANGED <<mainV, rel>>
          ELSE IF mainV # c[x].v THEN c' = [c EXCEPT ![x].pc = "main"] /\ UNCHANGED <<mainV, rel>>
          ELSE /\ mainV' = mainV + 1
               /\ rel' = IF finishing THEN [done |-> Some(b, pinx), prep |-> None]
                         ELSE [done |-> p.done, prep |-> Some(b, {})]
               /\ c' = [c EXCEPT ![x].pc = IF finishing THEN "sweep" ELSE "main"]
    /\ UNCHANGED <<base, tags, file, m, f, crashes>>
CSweep(x) == \* no assertion of any kind at the delete
    /\ c[x].pc = "sweep"
    /\ file' = (file /\ (c[x].base \/ c[x].pins # {}))
    /\ c' = [c EXCEPT ![x].pc = "main"]
    /\ UNCHANGED <<mainV, rel, base, tags, m, f, crashes>>
CCrash(x) == /\ crashes < MaxCrash /\ c[x].pc # "main" /\ crashes' = crashes + 1
             /\ c' = [c EXCEPT ![x].pc = "main"]
             /\ UNCHANGED <<mainV, rel, base, tags, file, m, f>>
Next == \/ \E x \in Merges : MCheck(x) \/ MTag(x) \/ MRecheck(x) \/ MFinish(x)
        \/ \E x \in Forks : FLoad(x) \/ FPut(x)
        \/ \E x \in Collectors : CMain(x) \/ CTags(x) \/ CRecheck(x) \/ CPublish(x) \/ CSweep(x) \/ CCrash(x)
Spec == Init /\ [][Next]_vars
\* invariants.md 5, safety: what an admitted reader was promised still opens.
AdmittedInputExists == \A x \in Merges : m[x] = "admitted" => file
ForkPointExists == (\E x \in Forks : f[x].pc = "forked") => file
\* Reachability probes: each must be VIOLATED, or the checks above are vacuous.
NeverSwept == file
NeverPinned == ~(rel.done.is /\ rel.done.pins # {})
=============================================================================
