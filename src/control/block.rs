//! Bounded proposals. Each elementary step still needs its own admission decision.

use std::{
    ops::ControlFlow,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use super::{Action, ControlError, ControlValidation, Reason, ResultMsg, SessionState};
use crate::{desktop::MouseButton, models::Target, overlay::PreviewGeometry};

/// A bounded batch of elementary steps. The legacy form (a bare step array,
/// at most [`ActionBlock::MAX_STEPS`]) is what the brain proposes behind
/// `action_block_enabled`. The workflow form (`workflow_v1`, adapted from
/// upstream) is an explicit MCP client request: up to
/// [`ActionBlock::WORKFLOW_MAX_STEPS`] steps under tighter per-step limits
/// and a hard deadline, executed by the same owner cursor so every step
/// still gets its own admission, review and pin checks.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionBlock {
    steps: Vec<ActionBlockStep>,
    workflow: bool,
    /// False only for a checkpoint segment of a workflow whose effect was
    /// already validated on the whole step list; a segment may be wait-only.
    require_effect: bool,
    /// Remaining workflow budget; segments inherit what is left of the
    /// whole workflow deadline instead of restarting it.
    deadline: Duration,
}

impl ActionBlock {
    pub const MAX_STEPS: usize = 3;
    pub const WORKFLOW_MAX_STEPS: usize = 12;
    pub const WORKFLOW_DEADLINE: Duration = Duration::from_secs(12);
    pub const WORKFLOW_MAX_TEXT_SCALARS: usize = 256;
    pub const WORKFLOW_MAX_WAIT_MS: u64 = 1_000;
    pub const WORKFLOW_MAX_TOTAL_WAIT_MS: u64 = 2_000;
    pub const WORKFLOW_MAX_CLICK_COUNT: u8 = 3;
    pub const WORKFLOW_MAX_CHORD_KEYS: usize = 8;

    pub fn new(steps: Vec<ActionBlockStep>) -> Result<Self, ControlError> {
        let block = Self {
            steps,
            workflow: false,
            require_effect: true,
            deadline: Self::WORKFLOW_DEADLINE,
        };
        ControlValidation::action_block(&block)?;
        Ok(block)
    }

    pub fn workflow(steps: Vec<ActionBlockStep>) -> Result<Self, ControlError> {
        let block = Self {
            steps,
            workflow: true,
            require_effect: true,
            deadline: Self::WORKFLOW_DEADLINE,
        };
        ControlValidation::action_block(&block)?;
        Ok(block)
    }

    /// One checkpoint-delimited segment of an already validated workflow.
    pub(crate) fn workflow_segment(
        steps: Vec<ActionBlockStep>,
        deadline: Duration,
    ) -> Result<Self, ControlError> {
        let block = Self {
            steps,
            workflow: true,
            require_effect: false,
            deadline: deadline.min(Self::WORKFLOW_DEADLINE),
        };
        ControlValidation::action_block(&block)?;
        Ok(block)
    }

    pub fn is_workflow(&self) -> bool {
        self.workflow
    }

    pub(crate) fn deadline(&self) -> Duration {
        self.deadline
    }

    pub(crate) fn require_effect(&self) -> bool {
        self.require_effect
    }

    pub fn steps(&self) -> &[ActionBlockStep] {
        &self.steps
    }

    pub fn into_steps(self) -> Vec<ActionBlockStep> {
        self.steps
    }
}

impl Serialize for ActionBlock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !self.workflow {
            return self.steps.serialize(serializer);
        }
        #[derive(Serialize)]
        struct Workflow<'a> {
            steps: &'a [ActionBlockStep],
            workflow: bool,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            segment: bool,
            #[serde(skip_serializing_if = "is_default_deadline")]
            deadline_ms: u64,
        }
        fn is_default_deadline(ms: &u64) -> bool {
            *ms == ActionBlock::WORKFLOW_DEADLINE.as_millis() as u64
        }
        Workflow {
            steps: &self.steps,
            workflow: true,
            segment: !self.require_effect,
            deadline_ms: self.deadline.as_millis() as u64,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ActionBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Legacy(Vec<ActionBlockStep>),
            Workflow {
                steps: Vec<ActionBlockStep>,
                workflow: bool,
                #[serde(default)]
                segment: bool,
                #[serde(default)]
                deadline_ms: Option<u64>,
            },
        }
        let block = match Wire::deserialize(deserializer)? {
            Wire::Legacy(steps) => Self::new(steps),
            Wire::Workflow {
                steps,
                workflow: true,
                segment: false,
                ..
            } => Self::workflow(steps),
            Wire::Workflow {
                steps,
                workflow: true,
                segment: true,
                deadline_ms,
            } => Self::workflow_segment(
                steps,
                Duration::from_millis(
                    deadline_ms.unwrap_or(ActionBlock::WORKFLOW_DEADLINE.as_millis() as u64),
                ),
            ),
            Wire::Workflow {
                workflow: false, ..
            } => {
                return Err(serde::de::Error::custom(
                    "workflow must be true in the object form",
                ));
            }
        };
        block.map_err(serde::de::Error::custom)
    }
}

impl TryFrom<Vec<ActionBlockStep>> for ActionBlock {
    type Error = ControlError;

    fn try_from(steps: Vec<ActionBlockStep>) -> Result<Self, Self::Error> {
        Self::new(steps)
    }
}

fn default_mouse_button() -> MouseButton {
    MouseButton::Left
}

fn default_click_count() -> u8 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionBlockStep {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    TypeText {
        text: String,
    },
    PressKey {
        chord: Vec<String>,
    },
    Scroll {
        target: Target,
        delta: i32,
    },
    Wait {
        ms: u64,
    },
}

impl From<ActionBlockStep> for Action {
    fn from(step: ActionBlockStep) -> Self {
        match step {
            ActionBlockStep::Move { target } => Self::Move { target },
            ActionBlockStep::Click {
                target,
                button,
                count,
            } => Self::Click {
                target,
                button,
                count,
            },
            ActionBlockStep::TypeText { text } => Self::Text(text),
            ActionBlockStep::PressKey { chord } => Self::Key { chord },
            ActionBlockStep::Scroll { target, delta } => Self::Scroll { target, delta },
            ActionBlockStep::Wait { ms } => Self::Wait(Duration::from_millis(ms)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockOutcome {
    Planned {
        planned_steps: usize,
    },
    Completed {
        completed_steps: usize,
    },
    Aborted {
        completed_steps: usize,
        planned_steps: usize,
        state: SessionState,
        reason: Reason,
    },
}

/// The owner holds exactly one cursor while an elementary job is in flight.
/// Removing it discards the tail, including when a step enters review.
pub(super) struct BlockRun {
    remaining: std::vec::IntoIter<ActionBlockStep>,
    observation_id: Option<u64>,
    total: usize,
    completed: usize,
    previews: Vec<super::ConfirmPreview>,
    /// Workflow runs stop between steps once this passes; legacy blocks
    /// keep their unbounded (review-paced) behaviour.
    deadline: Option<Instant>,
    workflow: bool,
}

impl BlockRun {
    pub fn start(block: ActionBlock, observation_id: Option<u64>) -> (Self, super::Update) {
        let workflow = block.is_workflow();
        let deadline = workflow.then(|| Instant::now() + block.deadline());
        let mut remaining = block.into_steps().into_iter();
        let total = remaining.len();
        let first = remaining.next().expect("validated nonempty block");
        (
            Self {
                remaining,
                observation_id,
                total,
                completed: 0,
                previews: Vec::new(),
                deadline,
                workflow,
            },
            super::Update::Ready(first.into()),
        )
    }

    pub fn is_workflow(&self) -> bool {
        self.workflow
    }

    pub fn observation_id(&self) -> Option<u64> {
        self.observation_id
    }

    pub fn next(&mut self) -> Option<super::Update> {
        self.remaining
            .next()
            .map(|step| super::Update::Ready(step.into()))
    }

    pub fn preview(
        &mut self,
        preview: Option<super::ConfirmPreview>,
        monitors: &[crate::desktop::MonitorInfo],
    ) {
        if let Some(mut preview) = preview {
            // Draw a path between successive spatial steps without adding a
            // badge for the connector or renumbering intervening waits/keys.
            if let Some(last) = self.previews.last()
                && let PreviewGeometry::Target(target) = preview.geometry
            {
                let from = match last.geometry {
                    PreviewGeometry::Target(previous) => previous.point,
                    PreviewGeometry::Drag { to, .. } => to,
                };
                let to = target.point;
                if from != to
                    && (monitors.is_empty()
                        || monitors.iter().any(|m| {
                            m.bounds.contains(from.0, from.1) && m.bounds.contains(to.0, to.1)
                        }))
                {
                    preview.geometry = PreviewGeometry::Drag { from, to };
                }
            }
            preview.step_index = std::num::NonZeroUsize::new(self.total - self.remaining.len());
            self.previews.push(preview);
        }
    }

    pub fn take_previews(&mut self) -> Vec<super::ConfirmPreview> {
        std::mem::take(&mut self.previews)
    }

    pub fn discard_tail(&mut self) {
        self.remaining = Default::default();
    }

    fn abort(&self, state: SessionState, reason: Reason) -> ResultMsg {
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: self.completed,
            planned_steps: self.total - self.completed,
            state,
            reason,
        })
    }

    pub fn advance(
        &mut self,
        result: Result<ResultMsg, ControlError>,
        state: SessionState,
    ) -> ControlFlow<ResultMsg, super::Update> {
        match result {
            Ok(ResultMsg::Planned { .. }) => {
                return ControlFlow::Break(ResultMsg::Block(BlockOutcome::Planned {
                    planned_steps: self.total,
                }));
            }
            Ok(ResultMsg::Executed { .. }) => self.completed += 1,
            Ok(ResultMsg::Verified(evidence)) => {
                self.completed += 1;
                match evidence.verdict {
                    crate::models::Verdict::Confirmed { .. } => {}
                    crate::models::Verdict::Contradicted { reason }
                    | crate::models::Verdict::Uncertain { reason } => {
                        return ControlFlow::Break(self.abort(state, reason));
                    }
                }
            }
            Ok(ResultMsg::AppliedUnverified { reason, .. }) => {
                self.completed += 1;
                return ControlFlow::Break(self.abort(state, reason));
            }
            Ok(ResultMsg::Failed(reason) | ResultMsg::Nack { reason, .. }) => {
                return ControlFlow::Break(self.abort(state, reason));
            }
            Err(error) => return ControlFlow::Break(self.abort(state, error.to_string())),
            Ok(ResultMsg::Block(_)) => unreachable!("elementary step cannot return a block"),
        }
        if state == SessionState::Paused {
            return ControlFlow::Break(self.abort(state, super::gate::INEFFECTIVE_REASON.into()));
        }
        if self.completed == self.total {
            return ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed {
                completed_steps: self.completed,
            }));
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return ControlFlow::Break(self.abort(
                state,
                "Workflow deadline exceeded; remaining steps discarded".into(),
            ));
        }
        match self.next() {
            Some(next) => ControlFlow::Continue(next),
            None => {
                ControlFlow::Break(self.abort(state, "Remaining steps cancelled for review".into()))
            }
        }
    }
}
