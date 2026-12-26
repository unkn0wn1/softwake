//! Thread-safe, fail-closed confirmation hub for Tier 2 (`ConfirmRequired`) tools.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::policy::allow_always_allowed;

/// Poll granularity for checking cancellation and deadlines inside [`ConfirmationHub`].
const CONFIRM_POLL_SLICE: Duration = Duration::from_millis(50);

/// Resolution outcome for a Tier 2 tool confirmation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmOutcome {
    /// User explicitly approved the tool call.
    Approved,
    /// User explicitly denied the tool call.
    Denied,
    /// Deadline expired without approval (fail-closed).
    TimedOut,
    /// Cancelled by barge-in, `Sleep`, `Hibernate`, or shutdown (fail-closed).
    Cancelled,
}

/// Snapshot of an active pending confirmation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingConfirmInfo {
    /// Unique tool call identifier.
    pub call_id: String,
    /// Registered tool name awaiting confirmation.
    pub tool_name: String,
    /// Concise human-readable description of what the tool will do.
    pub summary: String,
    /// Maximum confirmation window in milliseconds.
    pub timeout_ms: u64,
    /// Whether the UI may offer an "Always allow" action for this confirmation
    /// (`false` by default / fail-closed, for `run_shell`, and whenever tainted).
    #[serde(default)]
    pub allow_always_allowed: bool,
    /// Optional banner note when untrusted external tool output tainted the current turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taint_reason: Option<String>,
}

/// Callback interface notified whenever a confirmation is requested or resolved.
///
/// The daemon implements this trait to broadcast `DaemonEvent::ToolConfirmRequested`
/// and `DaemonEvent::ToolConfirmResolved` to connected UI clients.
pub trait ConfirmNotifier: Send + Sync {
    /// Invoked immediately after a pending confirmation is registered.
    fn on_requested(&self, info: &PendingConfirmInfo);

    /// Invoked immediately after a pending confirmation is resolved and cleared.
    fn on_resolved(&self, call_id: &str, tool_name: &str, outcome: ConfirmOutcome);
}

/// Default no-op [`ConfirmNotifier`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopConfirmNotifier;

impl ConfirmNotifier for NoopConfirmNotifier {
    fn on_requested(&self, _info: &PendingConfirmInfo) {}

    fn on_resolved(&self, _call_id: &str, _tool_name: &str, _outcome: ConfirmOutcome) {}
}

#[derive(Debug)]
struct PendingConfirm {
    info: PendingConfirmInfo,
    resolution: Option<ConfirmOutcome>,
}

/// RAII guard ensuring a pending confirmation slot is always cleared and waiters
/// are woken even if a notifier or cancellation callback panics.
struct PendingSlotGuard<'a> {
    hub: &'a ConfirmationHub,
    call_id: &'a str,
    armed: bool,
}

impl Drop for PendingSlotGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard
            .as_ref()
            .is_some_and(|p| p.info.call_id == self.call_id)
        {
            *guard = None;
            self.hub.cvar.notify_all();
        }
    }
}

/// Thread-safe gate coordinating Tier 2 tool confirmations across voice and UI threads.
pub struct ConfirmationHub {
    state: Mutex<Option<PendingConfirm>>,
    cvar: Condvar,
    notifier: Arc<dyn ConfirmNotifier>,
}

impl std::fmt::Debug for ConfirmationHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pending = self.pending_snapshot();
        f.debug_struct("ConfirmationHub")
            .field("pending", &pending)
            .finish_non_exhaustive()
    }
}

impl Default for ConfirmationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfirmationHub {
    /// Create a new [`ConfirmationHub`] with a no-op notifier.
    #[must_use]
    pub fn new() -> Self {
        Self::with_notifier(Arc::new(NoopConfirmNotifier))
    }

    /// Create a new [`ConfirmationHub`] that invokes `notifier` on request and resolution.
    #[must_use]
    pub fn with_notifier(notifier: Arc<dyn ConfirmNotifier>) -> Self {
        Self {
            state: Mutex::new(None),
            cvar: Condvar::new(),
            notifier,
        }
    }

    /// Block waiting for explicit approval of a Tier 2 tool call.
    ///
    /// Delegates to [`Self::request_confirmation_with_policy`] with
    /// `allow_always_allowed = !is_shell_tool(tool_name)` and `taint_reason = None`.
    pub fn request_confirmation(
        &self,
        call_id: &str,
        tool_name: &str,
        summary: &str,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> ConfirmOutcome {
        self.request_confirmation_with_policy(
            call_id,
            tool_name,
            summary,
            timeout,
            allow_always_allowed(tool_name),
            None,
            is_cancelled,
        )
    }

    /// Block waiting for explicit approval of a Tier 2 tool call with explicit
    /// policy metadata (`allow_always_allowed` and optional `taint_reason`).
    ///
    /// Waits in a `50 ms` `Condvar::wait_timeout` poll loop until one of:
    /// 1. [`Self::resolve`] or [`Self::resolve_current`] sets `Approved` or `Denied`.
    /// 2. `is_cancelled()` returns `true` or [`Self::cancel_all`] is called -> [`ConfirmOutcome::Cancelled`].
    /// 3. `timeout` elapses -> [`ConfirmOutcome::TimedOut`].
    ///
    /// Always clears the pending confirmation slot before returning and notifies
    /// the configured [`ConfirmNotifier`].
    #[allow(clippy::too_many_arguments)]
    pub fn request_confirmation_with_policy(
        &self,
        call_id: &str,
        tool_name: &str,
        summary: &str,
        timeout: Duration,
        allow_always_allowed: bool,
        taint_reason: Option<String>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> ConfirmOutcome {
        if is_cancelled() {
            return ConfirmOutcome::Cancelled;
        }

        let deadline = Instant::now() + timeout;
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let info = PendingConfirmInfo {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            summary: summary.to_owned(),
            timeout_ms,
            allow_always_allowed,
            taint_reason,
        };

        // Wait until any previous pending confirmation drains, respecting cancellation and deadline.
        {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            while guard.is_some() {
                if is_cancelled() {
                    return ConfirmOutcome::Cancelled;
                }
                let now = Instant::now();
                if now >= deadline {
                    return ConfirmOutcome::TimedOut;
                }
                let slice = CONFIRM_POLL_SLICE.min(deadline.saturating_duration_since(now));
                let (next_guard, _) = self
                    .cvar
                    .wait_timeout(guard, slice)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next_guard;
            }
            *guard = Some(PendingConfirm {
                info: info.clone(),
                resolution: None,
            });
        }

        let mut slot_guard = PendingSlotGuard {
            hub: self,
            call_id,
            armed: true,
        };

        // Notify outside the lock so callbacks can safely inspect pending_snapshot().
        self.notifier.on_requested(&info);

        let outcome = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(pending) = guard.as_ref() {
                    if pending.info.call_id == call_id {
                        if let Some(resolved) = pending.resolution {
                            *guard = None;
                            slot_guard.armed = false;
                            self.cvar.notify_all();
                            break resolved;
                        }
                    } else {
                        // Defensive fail-closed: slot was unexpectedly replaced.
                        slot_guard.armed = false;
                        break ConfirmOutcome::Cancelled;
                    }
                } else {
                    slot_guard.armed = false;
                    break ConfirmOutcome::Cancelled;
                }

                if is_cancelled() {
                    if guard.as_ref().is_some_and(|p| p.info.call_id == call_id) {
                        *guard = None;
                        self.cvar.notify_all();
                    }
                    slot_guard.armed = false;
                    break ConfirmOutcome::Cancelled;
                }

                let now = Instant::now();
                if now >= deadline {
                    if guard.as_ref().is_some_and(|p| p.info.call_id == call_id) {
                        *guard = None;
                        self.cvar.notify_all();
                    }
                    slot_guard.armed = false;
                    break ConfirmOutcome::TimedOut;
                }

                let slice = CONFIRM_POLL_SLICE.min(deadline.saturating_duration_since(now));
                let (next_guard, _) = self
                    .cvar
                    .wait_timeout(guard, slice)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next_guard;
            }
        };

        drop(slot_guard);
        self.notifier.on_resolved(call_id, tool_name, outcome);
        outcome
    }

    /// Resolve the pending confirmation matching `call_id`.
    ///
    /// Returns `true` if a matching unresolved confirmation was updated.
    pub fn resolve(&self, call_id: &str, approved: bool) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = guard.as_mut() else {
            return false;
        };
        if pending.info.call_id != call_id || pending.resolution.is_some() {
            return false;
        }
        pending.resolution = Some(if approved {
            ConfirmOutcome::Approved
        } else {
            ConfirmOutcome::Denied
        });
        self.cvar.notify_all();
        true
    }

    /// Resolve whichever confirmation is currently pending.
    ///
    /// Returns `true` if an unresolved pending confirmation was updated.
    pub fn resolve_current(&self, approved: bool) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = guard.as_mut() else {
            return false;
        };
        if pending.resolution.is_some() {
            return false;
        }
        pending.resolution = Some(if approved {
            ConfirmOutcome::Approved
        } else {
            ConfirmOutcome::Denied
        });
        self.cvar.notify_all();
        true
    }

    /// Immediately cancel any pending confirmation and wake waiting threads.
    pub fn cancel_all(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = guard.as_mut()
            && pending.resolution.is_none()
        {
            pending.resolution = Some(ConfirmOutcome::Cancelled);
        }
        self.cvar.notify_all();
    }

    /// Return `true` if a confirmation request is currently pending.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().is_some_and(|p| p.resolution.is_none())
    }

    /// Return a cloned snapshot of the currently pending confirmation, if any.
    #[must_use]
    pub fn pending_snapshot(&self) -> Option<PendingConfirmInfo> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .filter(|p| p.resolution.is_none())
            .map(|p| p.info.clone())
    }

    /// Return a cloned snapshot of the pending confirmation matching `call_id`, if any.
    #[must_use]
    pub fn pending_info_for(&self, call_id: &str) -> Option<PendingConfirmInfo> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .filter(|p| p.resolution.is_none() && p.info.call_id == call_id)
            .map(|p| p.info.clone())
    }
}

/// Parse a spoken confirmation utterance into `Some(true)` (approve),
/// `Some(false)` (cancel/deny), or `None` (unrelated speech).
///
/// Unrelated utterances always return `None` so random speech can never
/// accidentally approve a Tier 2 tool call.
#[must_use]
pub fn parse_confirmation_utterance(text: &str) -> Option<bool> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let stripped = trimmed.trim_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ';' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | '-'
        ) || c.is_whitespace()
    });

    if stripped.is_empty() {
        return None;
    }

    let mut normalized = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        let ch = if ch == '\u{2019}' { '\'' } else { ch };
        if ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            for lower in ch.to_lowercase() {
                normalized.push(lower);
            }
            prev_space = false;
        }
    }

    match normalized.as_str() {
        "confirm" | "confirmed" | "yes" | "yes please" | "approve" | "approved" | "allow"
        | "go ahead" | "do it" | "proceed" => Some(true),
        "cancel" | "no" | "nope" | "deny" | "denied" | "stop" | "abort" | "never mind"
        | "nevermind" | "don't" | "do not" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use super::*;

    struct RecordingNotifier {
        requested: Mutex<Vec<PendingConfirmInfo>>,
        resolved: Mutex<Vec<(String, String, ConfirmOutcome)>>,
    }

    impl RecordingNotifier {
        fn new() -> Self {
            Self {
                requested: Mutex::new(Vec::new()),
                resolved: Mutex::new(Vec::new()),
            }
        }
    }

    impl ConfirmNotifier for RecordingNotifier {
        fn on_requested(&self, info: &PendingConfirmInfo) {
            self.requested.lock().expect("lock").push(info.clone());
        }

        fn on_resolved(&self, call_id: &str, tool_name: &str, outcome: ConfirmOutcome) {
            self.resolved.lock().expect("lock").push((
                call_id.to_owned(),
                tool_name.to_owned(),
                outcome,
            ));
        }
    }

    #[test]
    fn parse_confirmation_utterance_approves_cancels_and_ignores_unrelated() {
        for phrase in [
            "confirm",
            "Confirmed!",
            "  YES  ",
            "yes please.",
            "Approve",
            "approved!",
            "allow",
            "go ahead.",
            "Do   it!",
            "proceed?",
        ] {
            assert_eq!(
                parse_confirmation_utterance(phrase),
                Some(true),
                "expected approve for {phrase:?}"
            );
        }

        for phrase in [
            "cancel",
            "No.",
            "nope!",
            "deny",
            "denied",
            "STOP",
            "abort!",
            "never mind.",
            "nevermind",
            "don't",
            "don\u{2019}t!",
            "do not",
        ] {
            assert_eq!(
                parse_confirmation_utterance(phrase),
                Some(false),
                "expected cancel for {phrase:?}"
            );
        }

        for unrelated in [
            "",
            "   ",
            "...",
            "maybe later",
            "what is the weather today",
            "yes I guess not sure",
            "please tell me more about it",
            "confirming something else",
        ] {
            assert_eq!(
                parse_confirmation_utterance(unrelated),
                None,
                "expected None for {unrelated:?}"
            );
        }
    }

    #[test]
    fn confirmation_hub_approve_and_notify() {
        let notifier = Arc::new(RecordingNotifier::new());
        let hub = Arc::new(ConfirmationHub::with_notifier(notifier.clone()));

        let hub_bg = Arc::clone(&hub);
        let handle = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(10));
            }
            let snap = hub_bg.pending_snapshot().expect("snapshot");
            assert_eq!(snap.call_id, "call-1");
            assert_eq!(snap.tool_name, "open_url");
            assert!(snap.allow_always_allowed);
            assert_eq!(snap.taint_reason, None);
            assert_eq!(hub_bg.pending_info_for("call-1"), Some(snap));
            assert_eq!(hub_bg.pending_info_for("other-call"), None);
            assert!(hub_bg.resolve("call-1", true));
        });

        let outcome = hub.request_confirmation(
            "call-1",
            "open_url",
            "Open https://example.com",
            Duration::from_secs(2),
            &|| false,
        );
        handle.join().expect("join");

        assert_eq!(outcome, ConfirmOutcome::Approved);
        assert!(!hub.has_pending());
        assert_eq!(notifier.requested.lock().expect("lock").len(), 1);
        assert_eq!(
            *notifier.resolved.lock().expect("lock"),
            vec![(
                "call-1".to_owned(),
                "open_url".to_owned(),
                ConfirmOutcome::Approved
            )]
        );
    }

    #[test]
    fn confirmation_hub_fails_closed_on_deny_timeout_and_cancel() {
        let hub = Arc::new(ConfirmationHub::new());

        // Timeout
        let outcome = hub.request_confirmation(
            "call-timeout",
            "clipboard_write",
            "Write clipboard",
            Duration::from_millis(80),
            &|| false,
        );
        assert_eq!(outcome, ConfirmOutcome::TimedOut);
        assert!(!hub.has_pending());

        // Explicit deny via resolve_current
        let hub_bg = Arc::clone(&hub);
        let deny_thread = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(hub_bg.resolve_current(false));
        });
        let outcome = hub.request_confirmation(
            "call-deny",
            "clipboard_write",
            "Write clipboard",
            Duration::from_secs(2),
            &|| false,
        );
        deny_thread.join().expect("join");
        assert_eq!(outcome, ConfirmOutcome::Denied);
        assert!(!hub.has_pending());

        // cancel_all()
        let hub_bg = Arc::clone(&hub);
        let cancel_thread = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(10));
            }
            hub_bg.cancel_all();
        });
        let outcome = hub.request_confirmation(
            "call-cancel-all",
            "clipboard_write",
            "Write clipboard",
            Duration::from_secs(2),
            &|| false,
        );
        cancel_thread.join().expect("join");
        assert_eq!(outcome, ConfirmOutcome::Cancelled);
        assert!(!hub.has_pending());

        // External cancel token flag
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag_bg = Arc::clone(&cancelled);
        let token_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            flag_bg.store(true, Ordering::SeqCst);
        });
        let outcome = hub.request_confirmation(
            "call-cancel-fn",
            "clipboard_write",
            "Write clipboard",
            Duration::from_secs(2),
            &|| cancelled.load(Ordering::SeqCst),
        );
        token_thread.join().expect("join");
        assert_eq!(outcome, ConfirmOutcome::Cancelled);
        assert!(!hub.has_pending());
    }

    #[test]
    fn confirmation_hub_clears_slot_on_panic() {
        struct PanickingNotifier;

        impl ConfirmNotifier for PanickingNotifier {
            fn on_requested(&self, _info: &PendingConfirmInfo) {
                panic!("simulated notifier panic");
            }

            fn on_resolved(&self, _call_id: &str, _tool_name: &str, _outcome: ConfirmOutcome) {}
        }

        let hub = ConfirmationHub::with_notifier(Arc::new(PanickingNotifier));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = hub.request_confirmation(
                "call-panic",
                "open_url",
                "Open URL",
                Duration::from_secs(1),
                &|| false,
            );
        }));
        assert!(panicked.is_err());
        assert!(!hub.has_pending());
        assert!(hub.pending_snapshot().is_none());
    }

    #[test]
    fn pending_confirm_info_defaults_allow_always_allowed_to_false() {
        let info: PendingConfirmInfo = serde_json::from_str(
            r#"{"call_id":"c1","tool_name":"open_url","summary":"Open","timeout_ms":5000}"#,
        )
        .expect("deserialize legacy PendingConfirmInfo");
        assert!(!info.allow_always_allowed);
        assert_eq!(info.taint_reason, None);
    }
}
