//! How new threads start: workflow-first with its stages, or Direct.

use gpui::Context;

use super::DesktopSession;
use crate::v1;

pub const WORKFLOW_FIRST_LABEL: &str = "Workflow-first";
pub const DIRECT_LABEL: &str = "Direct";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkflowStage {
    pub name: &'static str,
    pub icon: &'static str,
    pub description: &'static str,
}

/// Every stage, in the order a workflow runs them.
pub const WORKFLOW_STAGES: [WorkflowStage; 6] = [
    WorkflowStage {
        name: "Research",
        icon: "telescope",
        description: "Explore the codebase and trace callers.",
    },
    WorkflowStage {
        name: "Spec",
        icon: "drafting-compass",
        description: "Lock interfaces and file boundaries first.",
    },
    WorkflowStage {
        name: "Build",
        icon: "code-xml",
        description: "Implement changes in focused lanes.",
    },
    WorkflowStage {
        name: "Review",
        icon: "scan-eye",
        description: "Cross-check diffs against contracts.",
    },
    WorkflowStage {
        name: "Verify",
        icon: "flask-conical",
        description: "Run targeted checks and visual tests.",
    },
    WorkflowStage {
        name: "Ship",
        icon: "git-merge",
        description: "Prepare clean commits and PR summaries.",
    },
];

pub fn default_workflow_stages() -> Vec<String> {
    stages_where(|_| true)
}

fn stages_where(keep: impl Fn(&str) -> bool) -> Vec<String> {
    WORKFLOW_STAGES
        .iter()
        .filter(|stage| keep(stage.name))
        .map(|stage| stage.name.to_owned())
        .collect()
}

fn is_workflow_stage(name: &str) -> bool {
    WORKFLOW_STAGES.iter().any(|stage| stage.name == name)
}

impl DesktopSession {
    pub fn set_default_workflow(
        &mut self,
        mode: v1::InteractionMode,
        stages: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.default_interaction_mode = mode;
        self.default_workflow_stages = stages
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        cx.notify();
    }

    pub fn workflow_stage_enabled(&self, name: &str) -> bool {
        self.default_workflow_stages
            .iter()
            .any(|stage| stage == name)
    }

    /// The stages that are switched off, in workflow order.
    pub fn opted_out_workflow_stages(&self) -> Vec<&'static str> {
        WORKFLOW_STAGES
            .iter()
            .map(|stage| stage.name)
            .filter(|name| !self.workflow_stage_enabled(name))
            .collect()
    }

    /// Switches one stage on or off. The last enabled stage stays on.
    pub fn set_workflow_stage_enabled(&mut self, name: &str, on: bool, cx: &mut Context<Self>) {
        if !is_workflow_stage(name) {
            tracing::warn!(stage = name, "unknown workflow stage ignored");
            return;
        }
        if self.workflow_stage_enabled(name) == on {
            return;
        }
        let stages = stages_where(|stage| {
            if stage == name {
                on
            } else {
                self.workflow_stage_enabled(stage)
            }
        });
        if stages.is_empty() {
            tracing::warn!(stage = name, "the last workflow stage stays on");
            return;
        }
        self.set_default_workflow(self.default_interaction_mode, stages, cx);
    }

    /// Enables every stage but `names`, as a saved preference lists them.
    pub fn opt_out_workflow_stages(&mut self, names: &[String], cx: &mut Context<Self>) {
        for name in names.iter().filter(|name| !is_workflow_stage(name)) {
            tracing::warn!(stage = %name, "unknown opted-out workflow stage skipped");
        }
        let mut stages = stages_where(|stage| !names.iter().any(|name| name == stage));
        if stages.is_empty() {
            tracing::warn!("every workflow stage was opted out; keeping them all");
            stages = default_workflow_stages();
        }
        self.set_default_workflow(self.default_interaction_mode, stages, cx);
    }

    pub fn restore_default_workflow_stages(&mut self, cx: &mut Context<Self>) {
        self.set_default_workflow(self.default_interaction_mode, default_workflow_stages(), cx);
    }

    /// The stages a new thread in `mode` runs; `None` in Direct.
    pub fn workflow_stages_ref(&self, mode: v1::InteractionMode) -> Option<v1::Ref> {
        match mode {
            v1::InteractionMode::Default => None,
            v1::InteractionMode::Plan => (!self.default_workflow_stages.is_empty()).then(|| {
                let joined = self.default_workflow_stages.join(",").to_ascii_lowercase();
                v1::Ref {
                    kind: "stages".to_owned(),
                    id: format!("workflow:{joined}"),
                    revision: 1,
                    environment_id: self.snapshot.environment_id.clone(),
                }
            }),
        }
    }
}
