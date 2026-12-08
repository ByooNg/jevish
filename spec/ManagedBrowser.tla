------------------------- MODULE ManagedBrowser -------------------------
EXTENDS Naturals, FiniteSets

\* Two servers contend for one profile. `own` is the browser running on that
\* profile; `foreign` is any other browser that can answer on the endpoint the
\* profile recorded, as after a reused port.
CONSTANTS Brokers, None

Browsers == {"own", "foreign"}
Phases == {"idle", "locked", "serving", "released", "refused"}
Policies == {"keep", "quit"}
VARIABLES phase, policy, lock, attached, record, alive, launches, closeSent
vars == <<phase, policy, lock, attached, record, alive, launches, closeSent>>

Init == /\ phase = [b \in Brokers |-> "idle"]
        /\ policy \in [Brokers -> Policies]
        /\ lock = None
        /\ attached = [b \in Brokers |-> None]
        /\ record \in {None, "own", "foreign"}
        /\ alive \in [Browsers -> BOOLEAN]
        /\ launches = [b \in Brokers |-> 0]
        /\ closeSent = {}

\* flock: non-blocking and exclusive. The loser is refused and touches nothing.
TakeLock(b) ==
    /\ phase[b] = "idle"
    /\ IF lock = None
         THEN /\ lock' = b /\ phase' = [phase EXCEPT ![b] = "locked"]
         ELSE /\ lock' = lock /\ phase' = [phase EXCEPT ![b] = "refused"]
    /\ UNCHANGED <<policy, attached, record, alive, launches, closeSent>>

\* Only a live browser that reports this profile is adopted.
Attach(b) ==
    /\ phase[b] = "locked" /\ record = "own" /\ alive["own"]
    /\ attached' = [attached EXCEPT ![b] = "own"]
    /\ phase' = [phase EXCEPT ![b] = "serving"]
    /\ UNCHANGED <<policy, lock, record, alive, launches, closeSent>>

\* Otherwise the record is absent, dead, or answered by another profile's
\* browser: start one browser, once, and wait for its own record.
Start(b) ==
    /\ phase[b] = "locked" /\ ~(record = "own" /\ alive["own"])
    /\ ~alive["own"]
    /\ launches[b] = 0
    /\ launches' = [launches EXCEPT ![b] = 1]
    /\ alive' = [alive EXCEPT !["own"] = TRUE]
    /\ record' = "own"
    /\ attached' = [attached EXCEPT ![b] = "own"]
    /\ phase' = [phase EXCEPT ![b] = "serving"]
    /\ UNCHANGED <<policy, lock, closeSent>>

\* A browser may exit at any time, leaving its record behind.
Exit(x) ==
    /\ alive[x] /\ alive' = [alive EXCEPT ![x] = FALSE]
    /\ UNCHANGED <<phase, policy, lock, attached, record, launches, closeSent>>

\* The exit policy is applied, and settles, before the lock is dropped.
Release(b) ==
    /\ phase[b] = "serving"
    /\ IF policy[b] = "quit" /\ alive[attached[b]]
         THEN /\ closeSent' = closeSent \cup {attached[b]}
              /\ alive' = [alive EXCEPT ![attached[b]] = FALSE]
         ELSE UNCHANGED <<closeSent, alive>>
    /\ phase' = [phase EXCEPT ![b] = "released"]
    /\ lock' = None
    /\ UNCHANGED <<policy, attached, record, launches>>

\* A released or refused server process ends; a later one starts fresh.
Again(b) ==
    /\ phase[b] \in {"released", "refused"}
    /\ phase' = [phase EXCEPT ![b] = "idle"]
    /\ attached' = [attached EXCEPT ![b] = None]
    /\ launches' = [launches EXCEPT ![b] = 0]
    /\ UNCHANGED <<policy, lock, record, alive, closeSent>>

Next == \/ \E b \in Brokers : TakeLock(b) \/ Attach(b) \/ Start(b) \/ Release(b) \/ Again(b)
        \/ \E x \in Browsers : Exit(x)

Holding == {b \in Brokers : phase[b] \in {"locked", "serving"}}
TypeOK == /\ phase \in [Brokers -> Phases]
          /\ lock \in Brokers \cup {None}
          /\ attached \in [Brokers -> Browsers \cup {None}]
          /\ record \in Browsers \cup {None}
          /\ launches \in [Brokers -> 0..1]
OneBrokerPerProfile == Cardinality(Holding) <= 1
LockHeldUntilSettled == \A b \in Brokers :
    (phase[b] \in {"locked", "serving"}) <=> (lock = b)
NoForeignAdoption == \A b \in Brokers : attached[b] # "foreign"
NoForeignClose == "foreign" \notin closeSent
OneLaunchPerServe == \A b \in Brokers : launches[b] <= 1

Spec == Init /\ [][Next]_vars
=============================================================================
