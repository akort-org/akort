import { useEffect, useId, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { isCoordinationApiError } from "../api/client";
import { useCoordination } from "../api/context";
import { SigningError, importOperatorSeed, resolveNamespace, type NamespaceSource } from "../api/signing";
import { ID_PATTERN } from "../api/types";
import "./views-a.css";

const ERROR_HINTS: Record<string, string> = {
  signer_not_enrolled:
    "Not relayed: the device keeps its access. This operator key is not enrolled in that namespace. Check the environment key, and that akortd is connected to this server and was started with --coord-operator-pub set to this operator's public key.",
  namespace_quota:
    "Not relayed: the address that enrolled this environment already has its maximum number of namespaces with live revocations on this server. A slot frees when one of them expires (30 days).",
  bad_signature: "Not relayed: the server could not verify the signature.",
  replay: "Not relayed: this revocation nonce was already used. Sign again to get a new one.",
  rate_limited: "Not relayed: too many requests. Try again shortly.",
  network_error:
    "No readable answer from the coordination server, so the revocation is not confirmed. Check the connection and that COORD_PORTAL_ORIGINS allows this portal, then try again.",
  invalid_response: "The server did not confirm the revocation with a valid 202 answer. Treat the device as not revoked.",
  invalid_id: "Not relayed: the environment or device id is not valid.",
  invalid_namespace: "Not relayed: the namespace is not valid.",
  capacity: "Not relayed: the server is out of space for revocations. Try again later.",
};

const NAMESPACE_FIELDS: Record<NamespaceSource, { label: string; hint: string }> = {
  env_pub: {
    label: "Environment public key",
    hint: "32 bytes as 64 hex characters or base64url. On the environment's own machine, akortd logs it at startup as ed25519_pub in the line “mesh host identity loaded”.",
  },
  namespace: {
    label: "Namespace",
    hint: "64 hex characters: the SHA-256 of the environment public key.",
  },
};

export interface RevokeDialogProps {
  environmentId: string;
  onClose(): void;
  // Receives the id of the connection the revocation was sent to; the caller decides whether it is still current.
  onRevoked(connectionId: number): void;
}

type Phase = "idle" | "signing" | "sending" | "done";
type Outcome =
  | { kind: "success"; deviceId: string; namespace: string; operatorPubB64: string }
  | { kind: "error"; message: string; code: string | null };

function describeError(error: unknown): Outcome {
  if (isCoordinationApiError(error)) {
    const retry = error.retryAfterSecs === null ? "" : ` Retry after ${error.retryAfterSecs}s.`;
    return { kind: "error", code: error.code, message: `${ERROR_HINTS[error.code] ?? "The server rejected the request."}${retry}` };
  }
  if (error instanceof SigningError) return { kind: "error", code: null, message: error.message };
  return { kind: "error", code: null, message: "Could not sign or send the revocation." };
}

export function RevokeDialog({ environmentId, onClose, onRevoked }: RevokeDialogProps) {
  const { connection } = useCoordination();
  // The dialog is bound to the connection it was opened on; it never posts anywhere else.
  const [opened] = useState(connection);
  const titleId = useId();
  const descriptionId = useId();
  const deviceFieldId = useId();
  const deviceErrorId = useId();
  const sourceFieldId = useId();
  const namespaceFieldId = useId();
  const namespaceHintId = useId();
  const seedFieldId = useId();
  const seedHintId = useId();
  const dialogRef = useRef<HTMLDialogElement>(null);
  const deviceInputRef = useRef<HTMLInputElement>(null);
  const pending = useRef<AbortController | null>(null);
  const [deviceId, setDeviceId] = useState("");
  const [namespaceSource, setNamespaceSource] = useState<NamespaceSource>("env_pub");
  const [namespaceInput, setNamespaceInput] = useState("");
  const [seed, setSeed] = useState("");
  const [phase, setPhase] = useState<Phase>("idle");
  const [outcome, setOutcome] = useState<Outcome | null>(null);

  const stale = connection.id !== opened.id;
  const deviceIdValid = ID_PATTERN.test(deviceId);
  const showDeviceError = deviceId !== "" && !deviceIdValid;
  const busy = phase === "signing" || phase === "sending";
  const canSubmit =
    deviceIdValid && namespaceInput.trim() !== "" && seed.trim() !== "" && !busy && phase !== "done" && !stale;

  // The native modal makes the rest of the page inert; focus handoff is DOM state outside React.
  useEffect(() => {
    const dialog = dialogRef.current;
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    dialog?.showModal();
    deviceInputRef.current?.focus();
    return () => {
      pending.current?.abort();
      pending.current = null;
      if (dialog?.open) dialog.close();
      opener?.focus();
    };
  }, []);

  // A switched connection invalidates anything not yet posted.
  useEffect(() => {
    if (connection.id !== opened.id) {
      pending.current?.abort();
      pending.current = null;
    }
  }, [connection.id, opened.id]);

  // Cancel really cancels only until the POST is issued; after that the request cannot be recalled.
  function dismiss() {
    pending.current?.abort();
    onClose();
  }

  function onKeyDown(event: KeyboardEvent<HTMLDialogElement>) {
    if (event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    dismiss();
  }

  async function onSubmit(event: FormEvent) {
    event.preventDefault();
    if (!canSubmit) return;
    const attempt = new AbortController();
    pending.current = attempt;
    setPhase("signing");
    setOutcome(null);
    try {
      const namespace = await resolveNamespace(namespaceSource, namespaceInput);
      const signer = await importOperatorSeed(seed);
      const envelope = await signer.signRevocation({ namespace, environment_id: environmentId, device_id: deviceId });
      if (attempt.signal.aborted) {
        setPhase("idle");
        return;
      }
      pending.current = null;
      setPhase("sending");
      await opened.api.postRevocation(namespace, envelope);
      setSeed("");
      setPhase("done");
      setOutcome({ kind: "success", deviceId, namespace, operatorPubB64: signer.operatorPubB64 });
      onRevoked(opened.id);
    } catch (error) {
      setPhase("idle");
      if (!attempt.signal.aborted) setOutcome(describeError(error));
    }
  }

  const dismissLabel = phase === "done" ? "Close" : phase === "sending" ? "Close (request already sent)" : "Cancel";

  return (
    <dialog
      ref={dialogRef}
      className="panel panel--raised va-dialog"
      aria-labelledby={titleId}
      aria-describedby={descriptionId}
      onKeyDown={onKeyDown}
      onCancel={(event) => {
        event.preventDefault();
        dismiss();
      }}
    >
      <h2 id={titleId} className="panel__title">
        Revoke device
      </h2>
      <form className="stack" onSubmit={(event) => void onSubmit(event)}>
        <p id={descriptionId} className="muted">
          The coordination server only relays the signed envelope. It cannot create, alter or enforce a revocation: the
          origin daemon verifies the operator key and decides whether to honor it. Your seed is imported into memory in
          this tab only, used to sign once, and never stored or sent.
        </p>
        <dl className="kv">
          <dt>environment_id</dt>
          <dd className="mono">{environmentId}</dd>
        </dl>
        <div className="field">
          <label className="field__label" htmlFor={deviceFieldId}>
            device_id
          </label>
          <input
            id={deviceFieldId}
            ref={deviceInputRef}
            className="input mono"
            value={deviceId}
            maxLength={64}
            autoComplete="off"
            spellCheck={false}
            aria-invalid={showDeviceError}
            aria-describedby={showDeviceError ? deviceErrorId : undefined}
            onChange={(event) => setDeviceId(event.target.value)}
          />
          {showDeviceError ? (
            <span id={deviceErrorId} className="field__hint error-text">
              1–64 characters: letters, digits, underscore or hyphen.
            </span>
          ) : null}
        </div>
        <div className="field">
          <label className="field__label" htmlFor={sourceFieldId}>
            Identify the environment by
          </label>
          <select
            id={sourceFieldId}
            className="input"
            value={namespaceSource}
            onChange={(event) => {
              setNamespaceSource(event.target.value as NamespaceSource);
              setNamespaceInput("");
            }}
          >
            <option value="env_pub">Public key (ed25519_pub)</option>
            <option value="namespace">Namespace (SHA-256 of the public key)</option>
          </select>
        </div>
        <div className="field">
          <label className="field__label" htmlFor={namespaceFieldId}>
            {NAMESPACE_FIELDS[namespaceSource].label}
          </label>
          <input
            id={namespaceFieldId}
            className="input mono"
            value={namespaceInput}
            autoComplete="off"
            spellCheck={false}
            aria-describedby={namespaceHintId}
            onChange={(event) => setNamespaceInput(event.target.value)}
          />
          <span id={namespaceHintId} className="field__hint">
            {NAMESPACE_FIELDS[namespaceSource].hint} Do not copy a node id from this portal: any node can claim an
            environment id, and a revocation sent to the wrong namespace never reaches your daemon.
          </span>
        </div>
        <div className="field">
          <label className="field__label" htmlFor={seedFieldId}>
            Operator seed
          </label>
          <input
            id={seedFieldId}
            className="input mono"
            type="password"
            value={seed}
            autoComplete="off"
            spellCheck={false}
            aria-describedby={seedHintId}
            onChange={(event) => setSeed(event.target.value)}
          />
          <span id={seedHintId} className="field__hint">
            32 bytes as 64 hex characters or base64url. Cleared when this dialog closes.
          </span>
        </div>

        {stale ? (
          <p role="alert" className="error-text">
            The connection changed. Close this dialog and reopen it on the new connection.
          </p>
        ) : null}
        {outcome?.kind === "error" ? (
          <p role="alert" className="error-text">
            {outcome.message}
            {outcome.code === null ? null : (
              <>
                {" "}
                <span className="mono">({outcome.code})</span>
              </>
            )}
          </p>
        ) : null}
        {outcome?.kind === "success" ? (
          <div role="status">
            <p>
              Signed envelope for <span className="mono">{outcome.deviceId}</span> relayed. The origin daemon decides
              whether to honor it.
            </p>
            <p className="field__hint">
              namespace: <span className="mono">{outcome.namespace}</span>
            </p>
            <p className="field__hint">
              operator_pub_b64: <span className="mono">{outcome.operatorPubB64}</span>
            </p>
          </div>
        ) : null}

        <div className="row va-dialog__actions">
          <button type="button" className="btn" onClick={dismiss}>
            {dismissLabel}
          </button>
          {phase === "done" ? null : (
            <button type="submit" className="btn btn--danger" disabled={!canSubmit}>
              {phase === "signing" ? "Signing…" : phase === "sending" ? "Sending…" : "Sign and relay revocation"}
            </button>
          )}
        </div>
      </form>
    </dialog>
  );
}
