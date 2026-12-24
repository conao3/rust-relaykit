/-! Specification of `serve::claim_next_offset`. -/

namespace Relaykit

def i64Max : Int := 9223372036854775807

/-- Returns the offset after an update is claimed, or `none` when the update is skipped. -/
def claim (offset : Option Int) (id : Int) : Option Int :=
  if (∃ minimum ∈ offset, id < minimum) ∨ i64Max ≤ id then none else some (id + 1)

def step (offset : Option Int) (id : Int) : Option Int :=
  (claim offset id).or offset

theorem claim_no_overflow {offset : Option Int} {id next : Int} (h : claim offset id = some next) :
    next ≤ i64Max := by
  unfold claim at h
  split at h
  next => contradiction
  next hn =>
    have : ¬ i64Max ≤ id := fun hle => hn (Or.inr hle)
    injection h
    omega

theorem claim_advances {offset id next : Int} (h : claim (some offset) id = some next) :
    offset < next := by
  unfold claim at h
  split at h
  next => contradiction
  next hn =>
    have : ¬ id < offset := fun hlt => hn (Or.inl ⟨offset, rfl, hlt⟩)
    injection h
    omega

/-- A claimed update cannot be claimed again. -/
theorem claim_once {offset : Option Int} {id next : Int} (h : claim offset id = some next) :
    claim (some next) id = none := by
  unfold claim at h
  split at h
  next => contradiction
  next =>
    injection h
    unfold claim
    exact ite_eq_left (Or.inl ⟨next, rfl, by omega⟩)

theorem step_monotone (offset id : Int) : ∃ next, step (some offset) id = some next ∧ offset ≤ next := by
  unfold step
  cases h : claim (some offset) id with
  | none => exact ⟨offset, rfl, Int.le_refl _⟩
  | some next => exact ⟨next, rfl, Int.le_of_lt (claim_advances h)⟩

/-- Any sequence of updates only ever moves the offset forward. -/
theorem fold_monotone (ids : List Int) (offset : Int) :
    ∃ last, ids.foldl step (some offset) = some last ∧ offset ≤ last := by
  induction ids generalizing offset with
  | nil => exact ⟨offset, rfl, Int.le_refl _⟩
  | cons id rest ih =>
    obtain ⟨next, hstep, hle⟩ := step_monotone offset id
    obtain ⟨last, hfold, hle'⟩ := ih next
    exact ⟨last, by rw [List.foldl_cons, hstep, hfold], Int.le_trans hle hle'⟩

end Relaykit
