//go:build unix

package evals

// Shared by the darwin Octet evals and the unix fixture and serve evals, so Linux compiles them too.

// voiceReminder is Go's memory.go voiceReminder. Go adds it to each model request through
// WithFresh and never stores it; Rust sends it as the worker's per-request fresh text and
// never stores it either. The Go fixture runtime ignores WithFresh, so the comparison drops
// the part from Rust's request, and the stored transcript must never hold it.
const voiceReminder = "Reminder: the user sees only what you send with send_to_user, never plain text. Call it now for your reply, once per short message. End the turn with NO_RESPONSE only once the work is done."

const scriptedCall = "scripted-call"
