import { CoordinationApiError, type CoordinationApi } from "./client";
import {
  ID_PATTERN,
  NAMESPACE_PATTERN,
  type AdminEnvironment,
  type AdminEnvironments,
  type AdminOverview,
  type RevocationAccepted,
  type RevocationEnvelope,
  type TunnelProbeResult,
  type WakePolicy,
  type WakePolicyResponse,
} from "./types";

export const MOCK_NOW_MS = 1_760_000_000_000;

const NODE_A = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const NODE_B = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const NODE_C = "5566778899aabbccddeeff00112233445566778899aabbccddeeff0011223344";

function fixtureEnvironments(): AdminEnvironment[] {
  return [
    {
      environment_id: "env-workstation",
      privacy_mode: "typed",
      push_registrations: 2,
      revocations: 0,
      nodes: [
        {
          node_id: NODE_A,
          connected_since_ms: MOCK_NOW_MS - 3_600_000,
          sessions: [
            { session_id: "sess-relay-01", peer_node_id: NODE_B, path: "relay", last_frame_ms: MOCK_NOW_MS - 2_000 },
            { session_id: "sess-direct-02", peer_node_id: NODE_C, path: "direct", last_frame_ms: MOCK_NOW_MS - 15_000 },
          ],
        },
        { node_id: NODE_B, connected_since_ms: MOCK_NOW_MS - 1_800_000, sessions: [] },
      ],
    },
    {
      environment_id: "env-laptop",
      privacy_mode: "generic",
      push_registrations: 1,
      revocations: 0,
      nodes: [
        {
          node_id: NODE_C,
          connected_since_ms: MOCK_NOW_MS - 420_000,
          sessions: [
            { session_id: "sess-relay-03", peer_node_id: NODE_A, path: "relay", last_frame_ms: MOCK_NOW_MS - 600 },
          ],
        },
      ],
    },
    {
      environment_id: "env-build-box",
      privacy_mode: null,
      push_registrations: 0,
      revocations: 0,
      nodes: [],
    },
  ];
}

export class MockCoordinationApi implements CoordinationApi {
  private wakePolicy: WakePolicy = "typed";
  private readonly environments = fixtureEnvironments();
  private readonly revocationCounts = new Map<string, number>();
  private readonly seenNonces = new Set<string>();

  async getOverview(): Promise<AdminOverview> {
    const totalRevocations = [...this.revocationCounts.values()].reduce((sum, count) => sum + count, 0);
    return {
      version: "0.1.0-mock",
      uptime_secs: 93_784,
      zero_knowledge: true,
      wake_policy: this.wakePolicy,
      counters: {
        rendezvous_created: 18,
        rendezvous_consumed: 15,
        rendezvous_pending: 3,
        lockouts: 1,
        tunnel_frames: 48_213,
        tunnel_bytes: 31_457_280,
        wakeups: 27,
        revocations: totalRevocations,
      },
      connected_nodes: new Set(this.environments.flatMap((env) => env.nodes.map((node) => node.node_id))).size,
    };
  }

  async getEnvironments(): Promise<AdminEnvironments> {
    return {
      environments: this.environments.map((env) => ({
        ...env,
        revocations: this.revocationCounts.get(env.environment_id) ?? 0,
        nodes: env.nodes.map((node) => ({ ...node, sessions: node.sessions.map((s) => ({ ...s })) })),
      })),
    };
  }

  async setWakePolicy(mode: WakePolicy): Promise<WakePolicyResponse> {
    this.wakePolicy = mode;
    return { wake_policy: mode };
  }

  async postRevocation(namespace: string, envelope: RevocationEnvelope): Promise<RevocationAccepted> {
    if (!NAMESPACE_PATTERN.test(namespace)) throw new CoordinationApiError("invalid_namespace", 400);
    if (!ID_PATTERN.test(envelope.environment_id) || !ID_PATTERN.test(envelope.device_id)) {
      throw new CoordinationApiError("invalid_id", 400);
    }
    const replayKey = JSON.stringify([namespace, envelope.operator_pub_b64, envelope.nonce_b64]);
    if (this.seenNonces.has(replayKey)) throw new CoordinationApiError("replay", 409);
    this.seenNonces.add(replayKey);
    this.revocationCounts.set(envelope.environment_id, (this.revocationCounts.get(envelope.environment_id) ?? 0) + 1);
    return { accepted: true };
  }

  async probeTunnel(): Promise<TunnelProbeResult> {
    return { reachable: true, latency_ms: 12, error: null };
  }
}
