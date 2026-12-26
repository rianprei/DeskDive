use tokio::time::Instant;

use super::{Action, ControlError, Duration, Reason, Target, Update, Work, gate, work};
use crate::control::ExecutionMode;
use crate::models::{
    ModelError, RiskEscalation, RiskInput,
    motor::{is_explicit, is_explicit_query},
};
use crate::review_policy::{ActionKind, ActionRequest, AppIdentity, Verdict};

/// Points and pixel bounds refer to the frame the model saw. Descriptive
/// queries can be resolved against a fresh capture on the first turn.
pub(super) fn uses_frame_coordinates(update: &Update) -> bool {
    match update {
        Update::SceneDelta { changes, .. } => !changes.is_empty(),
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("click") || gate::destructive(intent) =>
        {
            let query = if target.trim().is_empty() {
                intent
            } else {
                target
            };
            is_explicit_query(query)
        }
        Update::Ready(action) => match action {
            Action::Click { target, .. }
            | Action::Move { target }
            | Action::Scroll { target, .. }
            | Action::Inspect {
                target: Some(target),
                ..
            } => is_explicit(target),
            Action::Drag { from, to } => is_explicit(from) || is_explicit(to),
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. } => true,
            Action::Inspect { target: None, .. }
            | Action::Clear
            | Action::Stop
            | Action::Wait(_)
            | Action::Key { .. }
            | Action::Hold { .. }
            | Action::Look { .. }
            | Action::Text(_) => false,
        },
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| uses_frame_coordinates(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Final disposition of one step, including the repeat guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    Plan(crate::control::ResolvedAction),
    Review { review_id: u64, deadline: Instant },
    Block(Reason),
    RepeatBlocked,
}

pub(super) struct SafetyAdmission {
    pub review_id: u64,
    pub timeout: Duration,
    pub repeated: bool,
    /// A Return over the tracked typed line reads as a command or overflowed.
    pub typed_floor: bool,
    pub visual_context: bool,
}

/// How a `[review]` verdict composes with the mandatory floor
/// (StepConfirm, destructive/shell detection, typed line, backspace).
/// The policy is user configuration, so `Allow` waives the HUD and
/// the risk decider — but never the mandatory floor, which no
/// configuration short of changing the execution mode may waive.
/// `Confirm` goes straight to the HUD. No policy (`None`, section
/// absent) is exactly the pre-policy behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compose {
    Review,
    Allow,
    Decider,
}

fn compose(policy: Option<Verdict>, mandatory_floor: bool) -> Compose {
    if mandatory_floor || policy == Some(Verdict::Confirm) {
        Compose::Review
    } else if policy == Some(Verdict::Allow) {
        Compose::Allow
    } else {
        Compose::Decider
    }
}

/// Map a proposed update onto the policy's action kinds. Kinds with
/// no DeskDive action (file_write/file_delete) never occur; typed
/// shell commands classify as `Shell` so `shell = "deny"` bites.
fn policy_kind(update: &Update, typed_floor: bool) -> ActionKind {
    match update {
        Update::Ready(Action::Click { count, .. }) => {
            if *count >= 2 {
                ActionKind::DoubleClick
            } else {
                ActionKind::Click
            }
        }
        Update::Ready(Action::Drag { .. }) => ActionKind::Drag,
        Update::Ready(Action::Scroll { .. }) => ActionKind::Scroll,
        Update::Ready(Action::Key { chord }) => {
            if typed_floor && gate::is_return_chord(chord) {
                ActionKind::Shell
            } else {
                ActionKind::KeyPress
            }
        }
        Update::Ready(Action::Hold { .. }) => ActionKind::KeyPress,
        Update::Ready(Action::Text(_)) => {
            if gate::shell_like_text(update) {
                ActionKind::Shell
            } else {
                ActionKind::TypeText
            }
        }
        Update::Ready(Action::Inspect { .. }) => ActionKind::ReadContext,
        Update::SemanticAction { intent, target, .. } => match intent.to_ascii_lowercase().as_str()
        {
            "launch_app" | "open_url" | "open_folder" | "open_spotify" => ActionKind::LaunchApp,
            "clipboard_paste" => {
                if target.is_empty() {
                    ActionKind::KeyPress
                } else {
                    ActionKind::TypeText
                }
            }
            "close_tab" | "close_window" => ActionKind::CloseApp,
            name if name == "click" || gate::destructive(name) => ActionKind::Click,
            // focus_window and anything unrecognised floor to Confirm
            // under the policy's unknown-action rule.
            _ => ActionKind::Unknown,
        },
        // Move/Look/Wait/annotations/blocks (decomposed before
        // admission) and stream fragments have no policy kind.
        _ => ActionKind::Unknown,
    }
}

/// Identity named by the action itself (the app being launched or
/// focused), as opposed to the foreground app it acts on. A
/// focus_window target may be a title; matching it against the
/// user's own denied/excluded patterns can only fail closed.
fn target_identity(update: &Update) -> Option<AppIdentity> {
    let Update::SemanticAction { intent, target, .. } = update else {
        return None;
    };
    match intent.to_ascii_lowercase().as_str() {
        "launch_app" | "open_folder" | "open_spotify" | "focus_window" | "close_window"
            if !target.trim().is_empty() =>
        {
            Some(AppIdentity::new(target.trim()))
        }
        _ => None,
    }
}

impl SafetyAdmission {
    pub async fn decide(
        &self,
        update: &Update,
        work: &mut Work,
    ) -> Result<AdmissionDecision, ControlError> {
        super::ControlValidation::update(update)?;
        let mode = work.ctx.execution_mode;
        if mode == ExecutionMode::Guide {
            return Ok(AdmissionDecision::Block(
                "Desktop input is disabled in Guide mode".into(),
            ));
        }
        // `[review]` policy overlay. Absent section (`None`) skips this
        // entirely: the floor + decider below decide as before.
        let mut policy_verdict = None;
        if let Some(policy) = work.review_policy.clone() {
            let identity = match target_identity(update) {
                Some(id) => Some(id),
                None => match work.last.as_ref().and_then(work::app_identity) {
                    Some(id) => Some(id),
                    // No known foreground app and an app-scoped rule
                    // exists: capture once to identify it. An excluded
                    // foreground app is denied here, and its frame was
                    // already dropped at the capture boundary.
                    None if policy.needs_app_identity() => {
                        match work.capture(work.capture_request.clone()).await {
                            Ok(frame) => work::app_identity(&frame),
                            Err(error) if work::is_excluded_capture_error(&error) => {
                                return Ok(AdmissionDecision::Block(
                                    "review_policy denied (excluded_app)".into(),
                                ));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    None => None,
                },
            };
            let request = ActionRequest::new(policy_kind(update, self.typed_floor), identity);
            let (decision, audit) = policy.evaluate_audited(&request);
            tracing::info!("{audit}");
            if decision.verdict == Verdict::Deny {
                return Ok(AdmissionDecision::Block(format!(
                    "review_policy denied ({})",
                    decision.reason.as_str()
                )));
            }
            policy_verdict = Some(decision.verdict);
        }
        if mode == ExecutionMode::DryRun {
            let frame = work.before().await?;
            let action = match update {
                Update::Ready(Action::Wait(delay)) => super::ResolvedAction::wait(&frame, *delay),
                _ => work.resolve(update, &frame, frame.bounds).await?,
            };
            return Ok(AdmissionDecision::Plan(action));
        }
        if self.repeated {
            return Ok(AdmissionDecision::RepeatBlocked);
        }
        let floor = if mode == ExecutionMode::StepConfirm {
            true
        } else if gate::single_backspace(update) {
            !gate::editable(&work.capture(work.capture_request.clone()).await?)
        } else {
            gate::requires_review(update) || self.typed_floor
        };
        // A decider never receives an opportunity to waive the mandatory floor.
        match compose(policy_verdict, floor) {
            Compose::Allow => return Ok(AdmissionDecision::Allow),
            Compose::Review => {
                work.decider_calls_saved += 1;
            }
            Compose::Decider => {
                // A coordinate proposal can need visual context. Never give the
                // decider the client's or conversation's cached pixels. A separate
                // risk capture must not replace the caller's geometry binding.
                let frame = if self.visual_context
                    && matches!(
                        update,
                        Update::Ready(Action::Click {
                            target: Target::Point(_),
                            ..
                        })
                    ) {
                    let request = work.capture_request.clone();
                    Some(if work.last.is_some() {
                        work.capture_raw(request, None).await?.frame
                    } else {
                        work.capture(request).await?.frame
                    })
                } else {
                    None
                };
                let input = RiskInput {
                    update: update.clone(),
                    frame,
                };
                match work
                    .decide(|decider, ctx| decider.risk_escalation(ctx, input))
                    .await
                {
                    Ok(RiskEscalation::Allow) => return Ok(AdmissionDecision::Allow),
                    Ok(RiskEscalation::Review) | Err(ModelError::DeadlineExceeded) => {}
                    Err(ModelError::Transport(reason)) => {
                        tracing::warn!(%reason, "Risk advice unavailable, requesting review");
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(AdmissionDecision::Review {
            review_id: self.review_id,
            deadline: Instant::now() + self.timeout,
        })
    }
}

impl super::ResolvedAction {
    pub(super) fn wait(frame: &super::Observation, delay: Duration) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step: super::ResolvedStep::Wait(delay),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::MouseButton;
    use crate::models::Target;

    fn click(count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(crate::desktop::NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count,
        })
    }

    fn semantic(intent: &str, target: &str) -> Update {
        Update::SemanticAction {
            intent: intent.into(),
            target: target.into(),
            expected_effect: String::new(),
        }
    }

    #[test]
    fn compose_without_policy_is_the_old_gate() {
        // No [review] section: floor -> HUD, otherwise the decider.
        assert_eq!(compose(None, true), Compose::Review);
        assert_eq!(compose(None, false), Compose::Decider);
    }

    #[test]
    fn compose_policy_allow_skips_hud_but_not_the_mandatory_floor() {
        assert_eq!(compose(Some(Verdict::Allow), false), Compose::Allow);
        assert_eq!(compose(Some(Verdict::Allow), true), Compose::Review);
        assert_eq!(compose(Some(Verdict::Confirm), false), Compose::Review);
        assert_eq!(compose(Some(Verdict::Confirm), true), Compose::Review);
    }

    #[test]
    fn policy_kind_maps_desktop_actions() {
        assert_eq!(policy_kind(&click(1), false), ActionKind::Click);
        assert_eq!(policy_kind(&click(2), false), ActionKind::DoubleClick);
        assert_eq!(
            policy_kind(&Update::Ready(Action::Text("hello".into())), false),
            ActionKind::TypeText
        );
        assert_eq!(
            policy_kind(&Update::Ready(Action::Text("rm -rf /tmp/x".into())), false),
            ActionKind::Shell
        );
        let enter = Update::Ready(Action::Key {
            chord: vec!["Enter".into()],
        });
        assert_eq!(policy_kind(&enter, false), ActionKind::KeyPress);
        assert_eq!(policy_kind(&enter, true), ActionKind::Shell);
        assert_eq!(
            policy_kind(&semantic("launch_app", "firefox"), false),
            ActionKind::LaunchApp
        );
        assert_eq!(
            policy_kind(&semantic("close_window", ""), false),
            ActionKind::CloseApp
        );
        assert_eq!(
            policy_kind(&semantic("focus_window", "firefox"), false),
            ActionKind::Unknown
        );
        assert_eq!(
            policy_kind(&semantic("click", "Delete"), false),
            ActionKind::Click
        );
    }

    #[test]
    fn target_identity_names_the_launched_app_not_the_foreground() {
        let id = target_identity(&semantic("launch_app", "keepassxc")).unwrap();
        assert_eq!(id.app_id.as_deref(), Some("keepassxc"));
        assert!(target_identity(&semantic("open_url", "https://example.org")).is_none());
        assert!(target_identity(&click(1)).is_none());
        assert!(target_identity(&semantic("launch_app", "  ")).is_none());
    }
}
