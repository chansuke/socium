----------------------- MODULE AttachedOwnership -----------------------
EXTENDS FiniteSets, TLC

CONSTANTS Own, Users, Legacy
ASSUME /\ Users # {}
       /\ Own \notin Users
       /\ Legacy \in BOOLEAN

Targets == {Own} \cup Users
VARIABLES phase, seen, deferred, configured, released, gone, expects, confirmed
vars == <<phase, seen, deferred, configured, released, gone, expects, confirmed>>

Init ==
    /\ phase = "idle"
    /\ seen = {}
    /\ deferred = {}
    /\ configured = {}
    /\ released = {}
    /\ gone = {}
    /\ expects = FALSE
    /\ confirmed = FALSE

Begin ==
    /\ phase = "idle"
    /\ phase' = "waiting"
    /\ expects' = Legacy
    /\ UNCHANGED <<seen, deferred, configured, released, gone, confirmed>>

\* All root attachments have no opener; even if their URLs are identical,
\* only the successful createTarget response authenticates Own.
\* The model abstracts one command and one session per fresh target.
Attach(t) ==
    /\ t \in Targets \ seen
    /\ t # Own \/ phase # "idle"
    /\ seen' = seen \cup {t}
    /\ IF Legacy /\ expects
       THEN /\ configured' = configured \cup {t}
            /\ expects' = FALSE
            /\ UNCHANGED <<deferred, released>>
       ELSE IF ~Legacy /\ phase = "waiting"
            THEN /\ deferred' = deferred \cup {t}
                 /\ UNCHANGED <<configured, released, expects>>
            ELSE IF ~Legacy /\ phase = "confirmed" /\ t = Own
                 THEN /\ configured' = configured \cup {t}
                      /\ UNCHANGED <<deferred, released, expects>>
                 ELSE /\ released' = released \cup {t}
                      /\ UNCHANGED <<deferred, configured, expects>>
    /\ UNCHANGED <<phase, gone, confirmed>>

Reply ==
    /\ phase = "waiting"
    /\ phase' = "confirmed"
    /\ confirmed' = TRUE
    /\ IF Legacy
       THEN UNCHANGED <<deferred, configured, released>>
       ELSE /\ configured' = configured \cup (deferred \cap {Own})
            /\ released' = released \cup (deferred \ {Own})
            /\ deferred' = {}
    /\ UNCHANGED <<seen, gone, expects>>

\* Detach before correlation must remove the deferred session.
Detach(t) ==
    /\ t \in seen \ gone
    /\ gone' = gone \cup {t}
    /\ deferred' = deferred \ {t}
    /\ UNCHANGED <<phase, seen, configured, released, expects, confirmed>>

\* Error, cancellation, deadline or a missing/malformed targetId.
\* A late response is ignored once the operation is done.
Abort ==
    /\ phase \in {"waiting", "confirmed"}
    /\ phase' = "done"
    /\ released' = released \cup deferred
    /\ deferred' = {}
    /\ UNCHANGED <<seen, configured, gone, expects, confirmed>>

Finish ==
    /\ phase = "confirmed"
    /\ Own \in configured \ gone
    /\ phase' = "done"
    /\ UNCHANGED <<seen, deferred, configured, released, gone, expects, confirmed>>

Next == Begin \/ (\E t \in Targets : Attach(t) \/ Detach(t)) \/ Reply \/ Abort \/ Finish
Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in {"idle","waiting","confirmed","done"}
    /\ seen \subseteq Targets
    /\ deferred \subseteq seen
    /\ configured \subseteq seen
    /\ released \subseteq seen
    /\ gone \subseteq seen
    /\ expects \in BOOLEAN
    /\ confirmed \in BOOLEAN

\* configured is historical, not the current list of live tabs:
\* a transient Fetch.enable on an unowned page is already a violation.
NoUserSetup == configured \subseteq {Own}
NoPrematureSetup == configured # {} => confirmed
DeferredOnlyWhileWaiting == deferred # {} => phase = "waiting"
NoStrandedCandidates == phase = "done" => deferred = {}
Disjoint == deferred \cap (configured \cup released \cup gone) = {}
OwnCorrelates == (phase = "confirmed" /\ Own \in seen \ gone) => Own \in configured
=============================================================================
