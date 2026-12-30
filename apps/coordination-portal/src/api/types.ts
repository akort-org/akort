// Mirrors /projects/.hz-tmp/akort-coord-wire-contract.md (frozen). All JSON is snake_case.

export const ID_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;
// v2 revocation namespace: lowercase hex(SHA-256(env_pub)).
export const NAMESPACE_PATTERN = /^[0-9a-f]{64}$/;

export type PrivacyMode = "typed" | "generic";
export type WakePolicy = PrivacyMode;
export type SessionPath = "relay" | "direct";

export interface OverviewCounters {
  rendezvous_created: number;
  rendezvous_consumed: number;
  rendezvous_pending: number;
  lockouts: number;
  tunnel_frames: number;
  tunnel_bytes: number;
  wakeups: number;
  revocations: number;
}

export interface AdminOverview {
  version: string;
  uptime_secs: number;
  zero_knowledge: true;
  wake_policy: WakePolicy;
  counters: OverviewCounters;
  connected_nodes: number;
}

export interface TunnelSession {
  session_id: string;
  peer_node_id: string;
  path: SessionPath;
  last_frame_ms: number;
}

export interface TunnelNode {
  node_id: string;
  connected_since_ms: number;
  sessions: TunnelSession[];
}

export interface AdminEnvironment {
  environment_id: string;
  privacy_mode: PrivacyMode | null;
  push_registrations: number;
  revocations: number;
  nodes: TunnelNode[];
}

export interface AdminEnvironments {
  environments: AdminEnvironment[];
}

export interface WakePolicyRequest {
  mode: WakePolicy;
}

export interface WakePolicyResponse {
  wake_policy: WakePolicy;
}

export interface RevocationEnvelope {
  environment_id: string;
  device_id: string;
  operator_pub_b64: string;
  issued_at_ms: number;
  nonce_b64: string;
  signature_b64: string;
}

export interface RevocationAccepted {
  accepted: true;
}

export interface TunnelProbeResult {
  reachable: boolean;
  latency_ms: number | null;
  error: string | null;
}

export interface ErrorBody {
  error: string;
}
