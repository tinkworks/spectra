----------------------- MODULE MCHelperTokens ---------------------------
(***************************************************************************)
(* What the helper's confirmation tokens guarantee (#1226). Frozen         *)
(* (verification/frozen.txt): changing a property needs the owner's        *)
(* `property-change` label. HelperTokens.tla is the model; checked by TLC  *)
(* through scripts/tlc.sh with MCHelperTokens.cfg and, through             *)
(* MCHelperTokensEviction.tla, MCHelperTokensEviction.cfg.                 *)
(***************************************************************************)
EXTENDS HelperTokens, TLC

\* A token is taken out of a store at most once, so it authorises at most one execution. A
\* busy or rate-limited execution took it too, so it can never be used again.
SingleUse ==
    /\ takes = Cardinality(taken)
    /\ \A m \in Methods : taken \cap Ids(store[m]) = {}
    /\ \A a, b \in acted : a.id = b.id => a = b

\* What prepare was asked for (HelperTokens.tla's `issued`), by the id of an action's token.
IssuedAs(a) == {i \in issued : i.id = a.id}

\* Nothing acts on a target whose facts changed between prepare and execution: the facts the
\* token was prepared for are the facts now.
NoActOnChangedTarget ==
    \A a \in acted : \E i \in IssuedAs(a) : a.pid = i.pid /\ a.gen = i.gen

\* A token is accepted only before it expires, TTL (60 s) after prepare.
NoExpiredToken ==
    \A a \in acted : \E i \in IssuedAs(a) : a.at < i.created + TTL

\* No uid holds more than MaxLive (four) live tokens in a store.
AtMostFourLive ==
    \A m \in Methods, u \in Uids :
        Cardinality({b \in store[m] : b.uid = u /\ now < b.expires}) <= MaxLive

\* A token authorises only the method it was prepared for: a launchd token never terminate,
\* nor a terminate token a launchd change.
NoCrossMethodToken ==
    \A a \in acted : \E i \in IssuedAs(a) : a.method = i.method

\* A token acts only for the uid that asked for it at prepare, whatever prepare stored.
BoundToUid ==
    \A a \in acted : \E i \in IssuedAs(a) : a.uid = i.uid

\* A prepare that makes room drops one token of the preparing uid, and one no newer than any
\* token of that uid it keeps; it never drops another uid's token.
EvictsOldest ==
    /\ Cardinality(evicted.gone) <= 1
    /\ \A g \in evicted.gone :
        /\ g.uid = evicted.uid
        /\ \A k \in evicted.kept : k.uid = evicted.uid => g.created <= k.created

\* One change in flight: at most one execution is past the busy check and not yet done.
OneChangeInFlight ==
    Cardinality({w \in Workers : pc[w] = "Act"}) <= 1

\* TLC symmetry: uids, targets and requests are interchangeable.
Symmetry == Permutations(Uids) \cup Permutations(Workers) \cup Permutations(Pids)
=============================================================================
