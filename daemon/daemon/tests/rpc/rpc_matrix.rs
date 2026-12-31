// SPDX-License-Identifier: AGPL-3.0-only
//! Zero-stub production RPC matrix: every public `akort.v1` RPC over a live tonic server through the
//! generated clients `akort-client` exports, plus scoped-caller and Owner-only denial proofs.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_client::v1;
use akort_client::{GrpcAuth, GrpcTransport};
use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_plan_engine::plan_engine::verify::{MANIFEST_MEDIA_TYPE, VerifyConfig};
use akort_daemon_routing::routing::accounts::{self, LocalLoginConfig};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_rpc::v1::artifact_service_client::ArtifactServiceClient;
use akort_rpc::v1::browser_service_client::BrowserServiceClient;
use akort_rpc::v1::desktop_service_client::DesktopServiceClient;
use akort_rpc::v1::docs_service_client::DocsServiceClient;
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use akort_rpc::v1::mission_service_client::MissionServiceClient;
use akort_rpc::v1::plan_service_client::PlanServiceClient;
use akort_rpc::v1::pr_service_client::PrServiceClient;
use akort_rpc::v1::project_service_client::ProjectServiceClient;
use akort_rpc::v1::routing_service_client::RoutingServiceClient;
use akort_rpc::v1::schedule_service_client::ScheduleServiceClient;
use akort_rpc::v1::search_service_client::SearchServiceClient;
use akort_rpc::v1::tree_service_client::TreeServiceClient;
use akort_rpc::v1::update_service_client::UpdateServiceClient;
use common::*;
use sha2::{Digest, Sha256};
use tokio_stream::StreamExt;
use tonic::Code;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
mod access;
mod account_secret;
mod command_access;
mod design_gates;
mod devices;
mod drivers;
mod live;
mod transcripts;

use access::{assert_code, sha256_hex};
use devices::{
    assert_refused, coordinator_target, fetch_bytes, host_sql, idle_coordinator, query_one,
    stage_body, thread_items, upload, upload_ok,
};
use drivers::{Outcome, continue_login, matrix_violations, observe, thread_window, win};
use live::{
    AI_ROOT, Agent, CALL_DEADLINE, Caller, Live, NOT_SERVED, SR_ROOT, pascal_case,
    public_proto_rpcs,
};
