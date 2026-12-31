use akort_proto::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadScope {
    OwnerOnly,
    HostAdmin,
    Plan {
        mission_id: Option<String>,
        node_id: Option<String>,
    },
    /// Browser tab/tool state; agents get the `Plan` rule for the same selector, bridges reach nothing else.
    Browser {
        mission_id: Option<String>,
        node_id: Option<String>,
    },
    Contracts {
        mission_id: Option<String>,
    },
    Subtree {
        root_id: String,
    },
    Ancestors {
        agent_id: String,
    },
    Waves {
        parent_id: Option<String>,
        wave_id: Option<String>,
    },
    Thread {
        thread_id: Option<String>,
    },
    AgentScoped {
        target_agent_id: Option<String>,
    },
    Artifacts {
        artifact_id: Option<String>,
        mission_id: Option<String>,
    },
    PullRequests {
        pr_id: Option<String>,
    },
    Leases {
        resource_key: Option<String>,
    },
    Watchers {
        watcher_id: Option<String>,
    },
    Search {
        mission_id: Option<String>,
    },
    Scope {
        mission_id: Option<String>,
        agent_id: Option<String>,
    },
    Docs {
        mission_id: Option<String>,
        project_id: Option<String>,
    },
    ScheduledTasks {
        project_id: Option<String>,
        scheduled_task_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommandAction {
    StageBatch,
    SetPermissions,
    DeclareResource,
    UpdateScope {
        criteria: Vec<v1::ScopeCriterion>,
    },
    DocsWrite,
    UpsertScheduledTask {
        scheduled_task_id: Option<String>,
        project_id: Option<String>,
        bound_mission_id: Option<String>,
        clear_bound_mission: bool,
    },
    DeleteScheduledTask {
        scheduled_task_id: String,
    },
    RunScheduledTaskNow {
        scheduled_task_id: String,
    },
    UpdateStage {
        check_id: String,
        waive: bool,
        evidence_ref: Option<v1::Ref>,
    },
    UpdateTodo {
        todo_id: String,
    },
    AskParent {
        context_ref: Option<v1::Ref>,
    },
    Escalate,
    AnswerRequest {
        request_id: String,
    },
    Spawn {
        parent_id: String,
        child_role_key: String,
        wave_id: Option<String>,
        action: Option<i32>,
        task_ref: Option<v1::Ref>,
    },
    OpenWave {
        parent_id: String,
    },
    SealWave {
        wave_id: String,
    },
    AgentControl {
        queue_item_id: Option<String>,
        allow_thread_fallback: bool,
    },
    StopSubtree {
        scope_ref: Option<v1::Ref>,
    },
    StopAll {
        scope_ref: Option<v1::Ref>,
    },
    RootTreeControl,
    SetWatcher {
        rule_ref: Option<v1::Ref>,
        action: Option<i32>,
    },
    NotifyWatcherParent {
        watcher_id: String,
    },
    PlanEdit {
        patch_ref: Option<v1::Ref>,
    },
    RunReady {
        selection_ref: Option<v1::Ref>,
    },
    ReviewDelta,
    AttachDesign,
    PlanCompact {
        selection: Vec<v1::NodeRevisionPrecondition>,
        selection_ref: Option<v1::Ref>,
    },
    GrantFiles,
    ReleaseFiles {
        grant_id: Option<String>,
    },
    PublishContract {
        signature_ref: Option<v1::Ref>,
    },
    LeaseAcquire {
        holder_id: String,
    },
    LeaseRelease {
        lease_id: String,
    },
    LeaseCancelWait {
        waiter_id: String,
    },
    PlanVerifyLane,
    ReviewSubmit {
        reviewed_sha: String,
        review_slot_id: String,
        review_round: u32,
        verdict: Option<v1::ReviewVerdict>,
    },
    TriageFinding {
        disposition: Option<i32>,
        assignee: Option<String>,
        prerequisite: Option<v1::Ref>,
    },
    UpdateFinding {
        evidence_ref: Option<v1::Ref>,
    },
    LaneComplete,
    RetryLanding {
        stage_receipt: Option<v1::Ref>,
    },
    PrMutate {
        pr_id: Option<String>,
        thread_id: Option<String>,
    },
    OwnerOnly(&'static str),
    OwnerOrDeviceOnly(&'static str),
    BrowserBinding(&'static str),
}
