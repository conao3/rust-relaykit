/-! Specification of `serve::reply_destination`. -/

namespace Relaykit

structure Destination where
  chat : String
  thread : Option String
  deriving DecidableEq, Repr

/-- `chat`/`thread` are the source of the event; the `reply` arguments are optional overrides. -/
def replyDestination (chat : String) (thread replyChat replyThread : Option String) :
    Destination :=
  let target := replyChat.getD chat
  { chat := target
    thread := replyThread.or (if target = chat then thread else none) }

theorem defaults_to_source (chat : String) (thread : Option String) :
    replyDestination chat thread none none = ⟨chat, thread⟩ := by
  simp [replyDestination]

theorem explicit_thread_wins (chat : String) (thread replyChat : Option String) (t : String) :
    (replyDestination chat thread replyChat (some t)).thread = some t := by
  simp [replyDestination]

/-- The topic of the source chat never leaks into another chat. -/
theorem other_chat_does_not_inherit_thread (chat other : String) (thread : Option String)
    (h : other ≠ chat) :
    replyDestination chat thread (some other) none = ⟨other, none⟩ := by
  simp [replyDestination, h]

end Relaykit
