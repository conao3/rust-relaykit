/-! Specification of bot token and `thread_id`/`reply_to_message_id` validation. -/

namespace Relaykit

def tokenChar (c : Char) : Bool :=
  c.isAlphanum || c == ':' || c == '_' || c == '-'

def validToken (token : List Char) : Bool :=
  !token.isEmpty && token.all tokenChar

/-- A valid token stays inside one URL path segment. -/
theorem valid_token_is_one_segment {token : List Char} (h : validToken token = true) :
    ∀ c ∈ ['/', '?', '#', '%', '\\', '.', ' ', '\n', '\r'], c ∉ token := by
  intro c hc hmem
  simp only [validToken, Bool.and_eq_true, List.all_eq_true] at h
  have ht := h.2 c hmem
  have : ∀ c ∈ ['/', '?', '#', '%', '\\', '.', ' ', '\n', '\r'], tokenChar c = false := by decide
  rw [this c hc] at ht
  contradiction

def digitsValue (digits : List Char) : Nat :=
  digits.foldl (fun value c => value * 10 + (c.toNat - '0'.toNat)) 0

def dropPlus : List Char → List Char
  | '+' :: rest => rest
  | text => text

/-- Parses a positive signed 64-bit integer with an optional leading `+`. -/
def positiveId (text : List Char) : Option Nat :=
  let digits := dropPlus text
  let value := digitsValue digits
  if digits ≠ [] ∧ digits.all Char.isDigit ∧ 0 < value ∧ value < 2 ^ 63 then some value else none

theorem positive_id_in_range {text : List Char} {value : Nat} (h : positiveId text = some value) :
    0 < value ∧ value < 2 ^ 63 := by
  unfold positiveId at h
  simp only [] at h
  split at h
  next hc =>
    injection h with h
    subst h
    exact hc.2.2
  next => contradiction

end Relaykit
