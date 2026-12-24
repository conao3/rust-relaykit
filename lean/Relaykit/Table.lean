/-! Specification of the column widths computed by `output::table`. -/

namespace Relaykit

structure Layout where
  /-- Width between the outer borders. -/
  inner : Nat
  /-- Width of the value column after it absorbs the space a wide title needs. -/
  value : Nat
  deriving Repr

def layout (title key value : Nat) : Layout :=
  let inner := max (key + value + 5) (title + 2)
  { inner, value := inner - key - 5 }

def ruleWidth (l : Layout) : Nat := l.inner + 2

def titleWidth (title : Nat) (l : Layout) : Nat :=
  let left := (l.inner - title) / 2
  1 + left + title + (l.inner - title - left) + 1

/-- Width of `+--+--+`. -/
def borderWidth (key : Nat) (l : Layout) : Nat := 1 + (key + 2) + 1 + (l.value + 2) + 1

/-- Width of `| key | value |` with both cells padded. -/
def rowWidth (key : Nat) (l : Layout) : Nat := 2 + key + 3 + l.value + 2

/-- Every line of a table has the same width. -/
theorem lines_align (title key value : Nat) :
    let l := layout title key value
    titleWidth title l = ruleWidth l ∧ borderWidth key l = ruleWidth l ∧
      rowWidth key l = ruleWidth l := by
  simp only [layout, titleWidth, borderWidth, rowWidth, ruleWidth]
  omega

/-- Widening for the title never truncates a value. -/
theorem value_fits (title key value : Nat) : value ≤ (layout title key value).value := by
  simp only [layout]
  omega

end Relaykit
