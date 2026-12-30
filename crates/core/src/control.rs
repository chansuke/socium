use crate::access::{Grant, grants_cover};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

/// The user's answer to one approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAnswer {
    AllowOnce,
    /// Allow, and allow what the request offered until Socium exits.
    AllowForSession,
    Deny,
}

#[derive(Default)]
struct ControlState {
    cancelled: AtomicBool,
    interactive: AtomicBool,
    /// The user may be away from the screen the model works on.
    remote: AtomicBool,
    next_id: AtomicU64,
    approval: Mutex<Option<(u64, Option<ApprovalAnswer>)>>,
    /// Signalled under `approval` when an answer arrives or the task is
    /// cancelled, which is what a waiting approval watches for.
    approval_changed: Condvar,
    /// Wakes the tasks awaiting [`TaskControl::cancelled`].
    cancel_notify: tokio::sync::Notify,
    /// What the user allowed for the session; kept across turns.
    grants: Mutex<Vec<Grant>>,
    /// What the user typed while a turn ran, oldest first, until the turn
    /// takes it at its next step.
    steering: Mutex<Vec<String>>,
}

/// Per-task cancellation and human approval. Model arguments never grant
/// authority. Headless callers deny what needs approval unless they install
/// a UI.
#[derive(Clone, Default)]
pub struct TaskControl(Arc<ControlState>);
impl TaskControl {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        // Taking the lock orders this wake after a waiter's last check of
        // the flag, so the waiter cannot miss it.
        drop(self.0.approval.lock().unwrap_or_else(|e| e.into_inner()));
        self.0.approval_changed.notify_all();
        self.0.cancel_notify.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }
    /// Hands the running turn something the user added. The main agent
    /// reads it after its current tools finish, before its next request;
    /// what is left when the turn ends stays here for `take_steering`.
    pub fn steer(&self, text: String) {
        self.0
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text);
    }
    /// Everything added and not yet taken, oldest first, emptying the queue.
    pub fn take_steering(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.steering.lock().unwrap_or_else(|e| e.into_inner()))
    }
    pub fn enable_interactive_approval(&self) {
        self.0.interactive.store(true, Ordering::Release);
    }
    /// Sends a picture with a question about the desktop, for users who
    /// answer from another device.
    pub fn enable_approval_images(&self) {
        self.0.remote.store(true, Ordering::Release);
    }
    pub(crate) fn wants_approval_images(&self) -> bool {
        self.0.remote.load(Ordering::Acquire)
    }
    pub(crate) fn is_interactive(&self) -> bool {
        self.0.interactive.load(Ordering::Acquire)
    }
    /// Allow once (`true`) or deny (`false`).
    pub fn answer_approval(&self, id: u64, allow: bool) -> bool {
        self.answer(
            id,
            if allow {
                ApprovalAnswer::AllowOnce
            } else {
                ApprovalAnswer::Deny
            },
        )
    }
    pub fn answer(&self, id: u64, answer: ApprovalAnswer) -> bool {
        let mut pending = self.0.approval.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((current, slot)) = pending.as_mut()
            && *current == id
            && slot.is_none()
        {
            *slot = Some(answer);
            self.0.approval_changed.notify_all();
            return true;
        }
        false
    }
    /// Whether the user is being asked, so their keys are an answer.
    pub(crate) fn is_asking(&self) -> bool {
        self.0
            .approval
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
    /// Whether the user allowed `wanted` for this session.
    pub(crate) fn is_granted(&self, wanted: &Grant) -> bool {
        grants_cover(
            &self.0.grants.lock().unwrap_or_else(|e| e.into_inner()),
            wanted,
        )
    }
    /// Allows `grant` for this session, as part of something else the user
    /// approved.
    pub(crate) fn grant(&self, grant: Grant) {
        if !self.is_granted(&grant) {
            self.0
                .grants
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(grant);
        }
    }
    /// Forgets which applications the user allowed.
    pub(crate) fn revoke_apps(&self) {
        self.0
            .grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|grant| !matches!(grant, Grant::App(_)));
    }
    /// Forgets which sites the user allowed.
    pub(crate) fn revoke_sites(&self) {
        self.0
            .grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|grant| !matches!(grant, Grant::Site(_)));
    }
    /// Asks the user and waits for the answer or a cancellation; there is
    /// no deadline, so a user who stepped away is not taken as a refusal.
    pub(crate) fn approve(
        &self,
        tool: &str,
        input: &serde_json::Value,
        grant: Option<Grant>,
        progress: &mut dyn FnMut(crate::progress::AgentProgress),
    ) -> bool {
        self.approve_with_timeout(tool, input, grant, progress, None)
    }
    fn approve_with_timeout(
        &self,
        tool: &str,
        input: &serde_json::Value,
        grant: Option<Grant>,
        progress: &mut dyn FnMut(crate::progress::AgentProgress),
        timeout: Option<Duration>,
    ) -> bool {
        if !self.is_interactive() || self.is_cancelled() {
            return false;
        }
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        *self.0.approval.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, None));
        progress(crate::progress::AgentProgress::ApprovalRequested {
            request_id: id,
            tool: tool.into(),
            summary: crate::activity::summarize_tool_input(tool, &input["arguments"]),
            input: format!(
                "Why: {}\nWorkspace: {}\nTool call: {}\nPermissions: {}\nArguments:\n{}\n{}",
                input["reason"]
                    .as_str()
                    .unwrap_or("This call needs your approval."),
                input["workspace"],
                input["tool_call_id"],
                input["permissions"]
                    .as_str()
                    .unwrap_or("No execution authority"),
                serde_json::to_string_pretty(&input["arguments"]).unwrap_or_default(),
                input["review"].as_str().unwrap_or("")
            ),
            requested_by: None,
            session_option: grant.as_ref().map(Grant::scope),
            image: None,
        });
        let start = Instant::now();
        let mut pending = self.0.approval.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let answer = pending.as_ref().and_then(|(_, a)| *a);
            let expired = timeout.is_some_and(|limit| start.elapsed() >= limit);
            if self.is_cancelled() || expired || answer.is_some() {
                *pending = None;
                drop(pending);
                let approved = !self.is_cancelled()
                    && !expired
                    && matches!(
                        answer,
                        Some(ApprovalAnswer::AllowOnce | ApprovalAnswer::AllowForSession)
                    );
                if approved
                    && answer == Some(ApprovalAnswer::AllowForSession)
                    && let Some(grant) = grant
                {
                    self.0
                        .grants
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(grant);
                }
                progress(crate::progress::AgentProgress::ApprovalResolved {
                    request_id: id,
                    approved,
                });
                return approved;
            }
            pending = match timeout {
                Some(limit) => {
                    let left = limit.saturating_sub(start.elapsed());
                    self.0
                        .approval_changed
                        .wait_timeout(pending, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self
                    .0
                    .approval_changed
                    .wait(pending)
                    .unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
    pub fn reset_cancellation(&self) {
        self.0.cancelled.store(false, Ordering::Release);
        *self.0.approval.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    /// Waits `delay` on purpose, such as a retry backoff, and ends early when
    /// the task is cancelled. Returns `false` when it was cancelled.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one deliberate delay, and it ends on cancellation"
    )]
    pub(crate) async fn pause(&self, delay: Duration) -> bool {
        tokio::select! {
            biased;
            _ = self.cancelled() => false,
            _ = tokio::time::sleep(delay) => true,
        }
    }
    pub(crate) async fn cancelled(&self) {
        loop {
            let notified = self.0.cancel_notify.notified();
            tokio::pin!(notified);
            // Registered before the check, so a cancel between the check and
            // the await still wakes this task.
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_grant_is_not_usable_even_when_answer_arrives() {
        let c = TaskControl::default();
        c.enable_interactive_approval();
        assert!(!c.approve_with_timeout(
            "run_command",
            &serde_json::json!({}),
            None,
            &mut |e| {
                if let crate::progress::AgentProgress::ApprovalRequested { request_id, .. } = e {
                    c.answer_approval(request_id, true);
                }
            },
            Some(Duration::ZERO)
        ));
        assert!(!c.answer_approval(0, true));
    }
    #[test]
    fn approval_requests_carry_a_one_line_summary_of_the_arguments() {
        let c = TaskControl::default();
        c.enable_interactive_approval();
        let mut summary = None;
        c.approve_with_timeout(
            "run_command",
            &serde_json::json!({"arguments": {"command": ["cargo", "test"]}}),
            None,
            &mut |e| {
                if let crate::progress::AgentProgress::ApprovalRequested { summary: s, .. } = e {
                    summary = Some(s);
                }
            },
            Some(Duration::ZERO),
        );
        assert_eq!(summary.as_deref(), Some("cargo test"));
    }
    #[test]
    fn a_session_answer_grants_what_was_offered_and_nothing_else() {
        let c = TaskControl::default();
        c.enable_interactive_approval();
        let offered = Grant::Command(vec!["cargo".into(), "test".into()]);
        let mut label = None;
        assert!(c.approve(
            "run_command",
            &serde_json::json!({}),
            Some(offered.clone()),
            &mut |e| {
                if let crate::progress::AgentProgress::ApprovalRequested {
                    request_id,
                    session_option,
                    ..
                } = e
                {
                    label = session_option;
                    c.answer(request_id, ApprovalAnswer::AllowForSession);
                }
            },
        ));
        assert!(label.unwrap().contains("cargo test"));
        assert!(c.is_granted(&Grant::Command(vec![
            "cargo".into(),
            "test".into(),
            "-q".into()
        ])));
        assert!(!c.is_granted(&Grant::Command(vec!["cargo".into(), "build".into()])));
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the answer arrives late on purpose"
    )]
    #[test]
    fn a_pending_request_waits_past_the_old_deadline_until_answered() {
        let c = TaskControl::default();
        c.enable_interactive_approval();
        let answering = c.clone();
        let started = Instant::now();
        let approved = c.approve("run_command", &serde_json::json!({}), None, &mut |e| {
            if let crate::progress::AgentProgress::ApprovalRequested { request_id, .. } = e {
                let answering = answering.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    answering.answer(request_id, ApprovalAnswer::Deny);
                });
            }
        });
        assert!(!approved);
        assert!(started.elapsed() >= Duration::from_millis(150));
    }
    #[test]
    fn a_cancel_from_another_thread_ends_a_pending_request_as_denied() {
        let c = TaskControl::default();
        c.enable_interactive_approval();
        let cancelling = c.clone();
        let mut canceller = None;
        let approved = c.approve("run_command", &serde_json::json!({}), None, &mut |e| {
            if let crate::progress::AgentProgress::ApprovalRequested { .. } = e {
                let cancelling = cancelling.clone();
                canceller = Some(std::thread::spawn(move || cancelling.cancel()));
            }
        });
        assert!(!approved);
        canceller.unwrap().join().unwrap();
    }
    #[test]
    fn an_answer_from_another_thread_wakes_a_pending_request() {
        let c = TaskControl::default();
        c.enable_interactive_approval();
        let answering = c.clone();
        let mut answerer = None;
        let approved = c.approve("run_command", &serde_json::json!({}), None, &mut |e| {
            if let crate::progress::AgentProgress::ApprovalRequested { request_id, .. } = e {
                let answering = answering.clone();
                answerer = Some(std::thread::spawn(move || {
                    answering.answer(request_id, ApprovalAnswer::AllowOnce)
                }));
            }
        });
        assert!(approved);
        assert!(answerer.unwrap().join().unwrap());
    }
    #[tokio::test]
    async fn cancelled_returns_once_another_task_cancels() {
        let c = TaskControl::default();
        let waiting = tokio::spawn({
            let c = c.clone();
            async move { c.cancelled().await }
        });
        tokio::task::yield_now().await;
        c.cancel();
        waiting.await.unwrap();
    }
    #[tokio::test(start_paused = true)]
    async fn a_pause_ends_early_and_reports_a_cancel() {
        let c = TaskControl::default();
        let pausing = tokio::spawn({
            let c = c.clone();
            async move { c.pause(Duration::from_secs(3600)).await }
        });
        tokio::task::yield_now().await;
        c.cancel();
        assert!(!pausing.await.unwrap());
        assert!(!c.pause(Duration::ZERO).await);
    }
    #[tokio::test(start_paused = true)]
    async fn a_pause_that_runs_out_reports_no_cancel() {
        assert!(TaskControl::default().pause(Duration::from_secs(60)).await);
    }

    /// `TaskControl` against a model of what it must do: a request asks
    /// only while the task is not cancelled, only an allow approves, only
    /// "allow for the session" keeps the grant it offered, grants outlive
    /// cancellation, and an answer to a settled request changes nothing.
    mod model {
        use super::*;
        use crate::access::grants_cover;
        use crate::progress::AgentProgress;
        use proptest::prelude::*;

        #[derive(Debug, Clone)]
        enum Op {
            /// Ask, offering `grant`; the user gives `answer`, or cancels
            /// the task while it waits when there is none.
            Ask {
                grant: Option<Grant>,
                answer: Option<ApprovalAnswer>,
            },
            Cancel,
            Reset,
            /// Whether `TaskControl` covers this grant now.
            Probe(Grant),
            /// Answers the last request again, after it was settled.
            AnswerAgain(ApprovalAnswer),
        }

        fn words(choices: &'static [&'static str]) -> impl Strategy<Value = Vec<String>> {
            prop::collection::vec(prop::sample::select(choices), 1..3)
                .prop_map(|words| words.into_iter().map(String::from).collect())
        }

        fn grant() -> impl Strategy<Value = Grant> {
            const ARGS: &[&str] = &["cargo", "test", "build", "-q"];
            const PATHS: &[&str] = &["a.rs", "b.rs", ".env"];
            prop_oneof![
                words(ARGS).prop_map(Grant::Command),
                words(PATHS).prop_map(Grant::Edit),
                words(PATHS).prop_map(Grant::Read),
            ]
        }

        fn answer() -> impl Strategy<Value = ApprovalAnswer> {
            prop_oneof![
                Just(ApprovalAnswer::AllowOnce),
                Just(ApprovalAnswer::AllowForSession),
                Just(ApprovalAnswer::Deny),
            ]
        }

        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                4 => (prop::option::of(grant()), prop::option::weighted(0.85, answer()))
                    .prop_map(|(grant, answer)| Op::Ask { grant, answer }),
                1 => Just(Op::Cancel),
                2 => Just(Op::Reset),
                3 => grant().prop_map(Op::Probe),
                1 => answer().prop_map(Op::AnswerAgain),
            ]
        }

        proptest! {
            #[test]
            fn approvals_follow_the_model_of_answers_grants_and_cancellation(
                ops in prop::collection::vec(op(), 1..40)
            ) {
                let control = TaskControl::default();
                control.enable_interactive_approval();
                let mut cancelled = false;
                let mut grants: Vec<Grant> = Vec::new();
                let mut last_request = None;
                for op in ops {
                    match op {
                        Op::Ask { grant, answer } => {
                            let answering = control.clone();
                            let mut asked = None;
                            let approved = control.approve(
                                "run_command",
                                &serde_json::json!({}),
                                grant.clone(),
                                &mut |event| {
                                    if let AgentProgress::ApprovalRequested { request_id, .. } = event {
                                        asked = Some(request_id);
                                        match answer {
                                            Some(answer) => {
                                                answering.answer(request_id, answer);
                                            }
                                            None => answering.cancel(),
                                        }
                                    }
                                },
                            );
                            prop_assert_eq!(asked.is_some(), !cancelled, "asks only while not cancelled");
                            let allowed = matches!(
                                answer,
                                Some(ApprovalAnswer::AllowOnce | ApprovalAnswer::AllowForSession)
                            );
                            prop_assert_eq!(approved, !cancelled && allowed);
                            if approved && answer == Some(ApprovalAnswer::AllowForSession) {
                                grants.extend(grant);
                            }
                            if !cancelled && answer.is_none() {
                                cancelled = true;
                            }
                            last_request = asked.or(last_request);
                        }
                        Op::Cancel => {
                            control.cancel();
                            cancelled = true;
                        }
                        Op::Reset => {
                            control.reset_cancellation();
                            cancelled = false;
                        }
                        Op::Probe(wanted) => {
                            prop_assert_eq!(control.is_granted(&wanted), grants_cover(&grants, &wanted));
                        }
                        Op::AnswerAgain(answer) => {
                            if let Some(id) = last_request {
                                prop_assert!(!control.answer(id, answer), "a settled request takes no answer");
                            }
                        }
                    }
                    prop_assert_eq!(control.is_cancelled(), cancelled);
                }
            }
        }
    }
}
