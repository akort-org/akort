// SPDX-License-Identifier: AGPL-3.0-only
//! Rows and tree shapes passed between the Umcode reader modules.
#![allow(dead_code)]

use crate::import::umcode::AgentSlot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceStatus {
    Idle,
    Pending,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relation {
    Top,
    Subagent,
    Fork,
    SideChat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawThread {
    pub id: String,
    pub title: String,
    pub parent: Option<String>,
    pub relation: Relation,
    pub deleted: bool,
    pub updated_at: String,
    pub provider_thread: Option<String>,
    pub worktree: Option<String>,
    pub model: Option<String>,
    pub instance: Option<String>,
    pub has_pr_links: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawSub {
    pub id: String,
    pub parent_thread: String,
    pub child_thread: Option<String>,
    pub status: SourceStatus,
    pub started_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct RawGroup {
    pub threads: Vec<RawThread>,
    pub subs: Vec<RawSub>,
    pub unread: bool,
}

/// Where an agent comes from; indices point into the `RawGroup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentSource {
    Thread { thread: usize, sub: Option<usize> },
    SubOnly { sub: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KeptAgent {
    pub source: AgentSource,
    pub parent: AgentSlot,
}

/// Per-child transcript limits, equal for every child of one import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TurnShare {
    pub turns: usize,
    pub bytes: usize,
}
