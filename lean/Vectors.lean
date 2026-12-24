import Lean.Data.Json
import Relaykit

/-! Prints the conformance vectors that `src/conformance.rs` replays against the Rust code. -/

open Lean Relaykit

/-- Enumerates every combination of the listed inputs. -/
local instance : Monad List where
  pure value := [value]
  bind values next := values.flatMap next

def optString (value : Option String) : Json := value.elim Json.null Json.str

def int (value : Int) : Json := Json.num (JsonNumber.fromInt value)

def routing : List Json := do
  let thread ← [none, some "42"]
  let replyChat ← [none, some "-1", some "-2"]
  let replyThread ← [none, some "64"]
  let result := replyDestination "-1" thread replyChat replyThread
  return Json.mkObj [
    ("chat", "-1"), ("thread", optString thread),
    ("reply_chat", optString replyChat), ("reply_thread", optString replyThread),
    ("expected_chat", result.chat), ("expected_thread", optString result.thread)]

def offsets : List Json := do
  let offset ← [none, some (-1), some 0, some 10, some i64Max]
  let id ← [-i64Max - 1, -1, 0, 9, 10, 11, i64Max - 1, i64Max]
  return Json.mkObj [
    ("offset", offset.elim Json.null int), ("update_id", int id),
    ("expected", (claim offset id).elim Json.null int)]

def tokens : List Json := do
  let token ← ["", "123:abc_DEF-9", "123:a/b", "123:a?b", "123:a#b", "123:a%2f", "123:a b", "a.b",
    "é", "123:a\n"]
  return Json.mkObj [("token", token), ("expected", validToken token.toList)]

def ids : List Json := do
  let id ← ["", "+", "0", "-1", "-0", "1", "+7", "007", "1a", " 1", "9223372036854775807",
    "9223372036854775808", "١"]
  return Json.mkObj [
    ("id", id), ("expected", (positiveId id.toList).elim Json.null fun n => int n)]

def tables : List Json := do
  let title : Nat ← [0, 1, 8, 30]
  let key : Nat ← [1, 7]
  let value : Nat ← [1, 4, 40]
  return Json.mkObj [
    ("title", toJson title), ("key", toJson key), ("value", toJson value),
    ("expected", toJson (ruleWidth (layout title key value)))]

def main : IO Unit := do
  let sections := [("routing", routing), ("offsets", offsets), ("tokens", tokens),
    ("ids", ids), ("tables", tables)]
  let render := fun (name, cases) =>
    s!"  {Json.str name |>.compress}: [\n    " ++
      ",\n    ".intercalate (cases.map Json.compress) ++ "\n  ]"
  IO.println ("{\n" ++ ",\n".intercalate (sections.map render) ++ "\n}")
