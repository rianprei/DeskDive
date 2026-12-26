use tokio::time::Instant;

use super::{
    Action, ControlError, Duration, Reason, Target, Update, Work,
    click_gate::{ClickRequest, Decision as ClickDecision, audit_line},
    click_wiring, gate,
};
use crate::control::ExecutionMode;
use crate::models::{
    ModelError, RiskEscalation, RiskInput,
    motor::{is_explicit, is_explicit_query},
};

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
        // Frente 7 `[click]` gate: only restricts. Deny blocks even a
        // Confirm; RequireConfirm forces the HUD review; AllowAutonomous
        // still faces the floor and the decider below (most restrictive
        // wins, e.g. frente 2 ReviewPolicy in the final integration).
        let click = click_gate_decision(work, update);
        if let Some(ClickDecision::Deny(reason)) = click {
            return Ok(AdmissionDecision::Block(format!(
                "click gate denied: {reason}"
            )));
        }
        let floor = if mode == ExecutionMode::StepConfirm {
            true
        } else if gate::single_backspace(update) {
            !gate::editable(&work.capture(work.capture_request.clone()).await?)
        } else {
            gate::requires_review(update)
                || self.typed_floor
                || matches!(click, Some(ClickDecision::RequireConfirm(_)))
        };
        // A decider never receives an opportunity to waive the mandatory floor.
        if !floor {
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
        } else {
            work.decider_calls_saved += 1;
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

/// Click targets in an update as (label, x, y); coordinates are
/// normalized x1000 for point targets, 0 for query targets (the
/// motor resolves those after admission). Empty = not a click.
fn click_targets(update: &Update) -> Vec<(String, i32, i32)> {
    fn one(target: &Target) -> (String, i32, i32) {
        match target {
            Target::Query(label) => (label.clone(), 0, 0),
            Target::Point(point) => (
                String::new(),
                (point.x * 1000.0) as i32,
                (point.y * 1000.0) as i32,
            ),
        }
    }
    match update {
        Update::Ready(Action::Click { target, .. }) => vec![one(target)],
        Update::SemanticAction { intent, target, .. } if intent.eq_ignore_ascii_case("click") => {
            vec![(target.clone(), 0, 0)]
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .filter_map(|step| match step {
                super::ActionBlockStep::Click { target, .. } => Some(one(target)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Most restrictive gate decision over the update's clicks, or `None`
/// when `[click]` is absent or the update has no click. The app
/// identity is the last observation's active-window app/class, never
/// its title; unknown identity fails closed to Confirm. Every
/// decision is audit-logged (redacted); an audit failure downgrades
/// an autonomous Allow to Confirm.
fn click_gate_decision(work: &Work, update: &Update) -> Option<ClickDecision> {
    let gate = work.click_gate.as_ref()?;
    let targets = click_targets(update);
    if targets.is_empty() {
        return None;
    }
    let app = work
        .last
        .as_ref()
        .and_then(|obs| obs.active_window.as_ref())
        .and_then(|window| window.app.clone())
        .unwrap_or_default();
    let kill = click_wiring::kill_switch_active();
    let now = click_wiring::now_ms();
    let mut gate = match gate.0.lock() {
        Ok(guard) => guard,
        Err(_) => return Some(ClickDecision::RequireConfirm("gate_poisoned")),
    };
    let mut worst: Option<ClickDecision> = None;
    for (label, x, y) in &targets {
        let request = ClickRequest {
            app: &app,
            label,
            x: *x,
            y: *y,
            // Ambiguous titles already stop in the decider (#204);
            // admission has no title signal of its own.
            title_ambiguous: false,
            kill_switch_active: kill,
        };
        let mut decision = if app.trim().is_empty() {
            ClickDecision::RequireConfirm("unknown_app")
        } else {
            gate.decide(&request, now)
        };
        if let Some(path) = &work.click_audit_path {
            let line = audit_line(now / 1000, &request, &decision);
            if let Err(error) = click_wiring::append_audit(path, &line) {
                tracing::warn!(%error, "click audit append failed");
                if decision == ClickDecision::AllowAutonomous {
                    decision = ClickDecision::RequireConfirm("audit_unavailable");
                }
            }
        }
        worst = Some(match (worst, decision) {
            (Some(ClickDecision::Deny(reason)), _) => ClickDecision::Deny(reason),
            (_, ClickDecision::Deny(reason)) => ClickDecision::Deny(reason),
            (Some(ClickDecision::RequireConfirm(reason)), _) => {
                ClickDecision::RequireConfirm(reason)
            }
            (_, decision) => decision,
        });
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{MouseButton, NormPoint};

    #[test]
    fn click_targets_extracts_clicks_only() {
        let query = Update::Ready(Action::Click {
            target: Target::Query("Marcador GIRASSOL".into()),
            button: MouseButton::Left,
            count: 1,
        });
        assert_eq!(
            click_targets(&query),
            vec![("Marcador GIRASSOL".to_string(), 0, 0)]
        );
        let point = Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.25 }),
            button: MouseButton::Left,
            count: 1,
        });
        assert_eq!(click_targets(&point), vec![(String::new(), 500, 250)]);
        assert!(click_targets(&Update::Ready(Action::Text("oi".into()))).is_empty());
    }
}
