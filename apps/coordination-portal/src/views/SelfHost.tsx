import { useState, type FormEvent } from "react";
import { checkCoordinationUrl } from "../api/connection";
import { useCoordination } from "../api/context";
import "./views-b.css";

const DOCKER_RUN = `IMAGE=akort-coordination-server:local
docker build -t "$IMAGE" apps/coordination-server

export COORD_ADMIN_TOKEN="$(openssl rand -hex 32)"

docker run -d --name akort-coordination \\
  --user 65532:65532 --read-only \\
  -p 8080:8080 \\
  -e COORD_BIND=0.0.0.0:8080 \\
  -e COORD_ADMIN_TOKEN \\
  -e COORD_PORTAL_ORIGINS=https://portal.example.com \\
  -e COORD_PUSH_SINK=memory \\
  -e COORD_WAKE_POLICY=typed \\
  -e COORD_RENDEZVOUS_MAX=10000 \\
  -e COORD_TRUST_PROXY=0 \\
  "$IMAGE"`;

const KUBERNETES_YAML = `apiVersion: apps/v1
kind: Deployment
metadata:
  name: akort-coordination
spec:
  # State is in process memory: do not scale past one replica.
  replicas: 1
  strategy:
    type: Recreate
  selector:
    matchLabels:
      app: akort-coordination
  template:
    metadata:
      labels:
        app: akort-coordination
    spec:
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
      containers:
        - name: server
          # Build apps/coordination-server, push it to your registry and use that reference here.
          image: akort-coordination-server:local
          ports:
            - containerPort: 8080
          resources:
            requests:
              memory: 256Mi
            limits:
              memory: 512Mi
          env:
            - name: COORD_BIND
              value: "0.0.0.0:8080"
            - name: COORD_PORTAL_ORIGINS
              value: "https://portal.example.com"
            - name: COORD_PUSH_SINK
              value: "memory"
            - name: COORD_WAKE_POLICY
              value: "typed"
            # Enable ("1") only behind an ingress that overwrites X-Forwarded-For.
            - name: COORD_TRUST_PROXY
              value: "0"
            - name: COORD_ADMIN_TOKEN
              valueFrom:
                secretKeyRef:
                  name: akort-coordination-admin
                  key: token
          securityContext:
            readOnlyRootFilesystem: true
            allowPrivilegeEscalation: false
            capabilities:
              drop: ["ALL"]
          livenessProbe:
            httpGet:
              path: /healthz
              port: 8080
          readinessProbe:
            httpGet:
              path: /readyz
              port: 8080
---
apiVersion: v1
kind: Service
metadata:
  name: akort-coordination
spec:
  selector:
    app: akort-coordination
  ports:
    - port: 80
      targetPort: 8080`;

const SECRET_COMMAND = `kubectl create secret generic akort-coordination-admin \\
  --from-literal=token="$(openssl rand -hex 32)"`;

type CopyState = { text: string; status: "copied" | "failed" } | null;

export function CopyButton({ text, label = "Copy" }: { text: string; label?: string }) {
  const [state, setState] = useState<CopyState>(null);
  const status = state !== null && state.text === text ? state.status : null;

  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setState({ text, status: "copied" });
    } catch {
      setState({ text, status: "failed" });
    }
  }

  return (
    <button type="button" className="btn" onClick={() => void copy()}>
      {status === "copied" ? "Copied" : status === "failed" ? "Copy failed" : label}
    </button>
  );
}

export function CodeBlock({ title, text }: { title: string; text: string }) {
  return (
    <div className="vb-code">
      <div className="vb-code__head">
        <span className="vb-code__title">{title}</span>
        <CopyButton text={text} />
      </div>
      <pre className="vb-code__body mono">
        <code>{text}</code>
      </pre>
    </div>
  );
}

type TabId = "docker" | "kubernetes";

const TABS: ReadonlyArray<{ id: TabId; label: string }> = [
  { id: "docker", label: "docker run" },
  { id: "kubernetes", label: "Kubernetes" },
];

function DeployTabs() {
  const [tab, setTab] = useState<TabId>("docker");
  return (
    <div className="panel stack">
      <div className="vb-tabs" role="tablist" aria-label="Deployment method">
        {TABS.map((item) => (
          <button
            key={item.id}
            type="button"
            role="tab"
            id={`selfhost-tab-${item.id}`}
            aria-selected={tab === item.id}
            aria-controls={`selfhost-panel-${item.id}`}
            className="vb-tab"
            onClick={() => setTab(item.id)}
          >
            {item.label}
          </button>
        ))}
      </div>
      {tab === "docker" ? (
        <div role="tabpanel" id="selfhost-panel-docker" aria-labelledby="selfhost-tab-docker" className="stack">
          <p className="muted">
            Listens on port 8080. State is in memory only: a restart drops pending rendezvous offers and queued tunnel
            frames. Terminate TLS in front of the container. Build the image from{" "}
            <span className="mono">apps/coordination-server</span>. Set <span className="mono">COORD_TRUST_PROXY=1</span>{" "}
            only behind a proxy that overwrites <span className="mono">X-Forwarded-For</span>.
          </p>
          <CodeBlock title="docker run" text={DOCKER_RUN} />
        </div>
      ) : (
        <div role="tabpanel" id="selfhost-panel-kubernetes" aria-labelledby="selfhost-tab-kubernetes" className="stack">
          <p className="muted">
            Runs as uid 65532 with a read-only root filesystem. Keep a single replica: rendezvous offers and mailboxes are
            held in process memory. Trust-proxy stays off unless an ingress overwrites{" "}
            <span className="mono">X-Forwarded-For</span>. The admin token comes from a Secret; create it first.
          </p>
          <CodeBlock title="Admin token Secret" text={SECRET_COMMAND} />
          <CodeBlock title="Deployment + Service" text={KUBERNETES_YAML} />
        </div>
      )}
      <p className="field__hint">
        The origin in <span className="mono">COORD_PORTAL_ORIGINS</span> gets CORS on <span className="mono">/v1/admin/*</span>{" "}
        and <span className="mono">{"/v2/ns/{ns}/revocations"}</span>. Admin calls still need the bearer token.
      </p>
    </div>
  );
}

function ConnectForm() {
  const { connection, applyConnection } = useCoordination();
  const [url, setUrl] = useState(connection.coordinationUrl);
  const [token, setToken] = useState("");
  const [error, setError] = useState<string | null>(null);

  function onSubmit(event: FormEvent) {
    event.preventDefault();
    setError(applyConnection(url, token));
  }

  const draftError = url === "" ? null : checkCoordinationUrl(url);
  const shownError = error ?? draftError;

  return (
    <form className="panel stack" onSubmit={onSubmit} autoComplete="off">
      <h2 className="panel__title">Connect this portal</h2>
      <label className="field">
        <span className="field__label">coordination_url</span>
        <input
          className="input mono"
          name="coordination_url"
          value={url}
          placeholder="https://coord.example.com"
          aria-invalid={shownError !== null}
          aria-describedby="coordination-url-hint"
          onChange={(event) => {
            setUrl(event.target.value);
            setError(null);
          }}
        />
        <span
          id="coordination-url-hint"
          className={shownError === null ? "field__hint" : "error-text"}
          role={error === null ? undefined : "alert"}
        >
          {shownError ?? "https required, except localhost. Nothing changes until you press Apply."}
        </span>
      </label>
      <label className="field">
        <span className="field__label">Admin token (COORD_ADMIN_TOKEN)</span>
        <input
          className="input mono"
          name="admin_token"
          type="password"
          autoComplete="off"
          value={token}
          placeholder={connection.adminToken === "" ? "" : "Set · re-enter to keep"}
          onChange={(event) => setToken(event.target.value)}
        />
        <span className="field__hint">Kept in memory only. Applying clears the previous token.</span>
      </label>
      <div className="row">
        <button type="submit" className="btn btn--primary">
          Apply
        </button>
        <span className="muted">
          Status:{" "}
          <span className={connection.mode === "live" ? "badge badge--running" : "badge badge--needs-you"}>
            {connection.mode === "live" ? "live" : "mock data"}
          </span>
        </span>
      </div>
    </form>
  );
}

export function SelfHost() {
  const { connection } = useCoordination();
  return (
    <section className="view" aria-labelledby="view-title">
      <h1 id="view-title" className="view__title">Self-Host</h1>
      <p className="view__subtitle">
        Run your own Akort Coordination Server, then point this portal and your devices at it.
      </p>
      <div className="panel panel--raised stack">
        <h2 className="panel__title">Mode 2 is opt-in</h2>
        <ul className="vb-list">
          <li>It is off by default and sends zero outbound traffic until you enable it and set a coordination_url.</li>
          <li>The server relays only opaque rendezvous handles and end-to-end encrypted ciphertext.</li>
          <li>
            Disabling it closes outbound tunnels and clears relay routes. Mode 1 and local peers keep working.
          </li>
        </ul>
      </div>
      <DeployTabs />
      <ConnectForm key={connection.id} />
    </section>
  );
}
