------------------------ MODULE MCHelperTokensEvictionUids ------------------------
(***************************************************************************)
(* The root module of MCHelperTokensEvictionUids.cfg (#1226): scripts/tlc.sh *)
(* checks each MC<Name>.cfg against MC<Name>.tla, so the eviction bounds   *)
(* need a module of their own. The properties are MCHelperTokens'. Frozen  *)
(* (verification/frozen.txt).                                              *)
(***************************************************************************)
EXTENDS MCHelperTokens
=============================================================================
