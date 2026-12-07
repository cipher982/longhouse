import { useState, type FormEvent } from "react";
import { Link } from "react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Badge, Button, Input, PageShell, SectionHeader } from "@/shared/ui";
import { buildUrl } from "@/shared/api/base";
import { useReadinessFlag } from "@/shared/lib/readiness-contract";
import { isReauthRequired, reauthReturnTo } from "@/features/machines/reauth";
import {
  TIER_LABELS,
  deleteAccount,
  deleteExport,
  listExports,
  startExport,
  type AccountDeletionResult,
  type DataExport,
} from "@/shared/api/userData";
import { useAuth } from "./auth";
import "./data-settings.css";

const ACTIVE = new Set(["queued", "running"]);

function formatBytes(bytes: number | null): string {
  if (bytes === null) return "";
  if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatWhen(value: string | null): string {
  return value ? new Date(value).toLocaleString() : "";
}

export default function DataSettingsPage() {
  const auth = useAuth();
  const queryClient = useQueryClient();
  const [confirmation, setConfirmation] = useState("");
  const [showDelete, setShowDelete] = useState(false);
  const [result, setResult] = useState<AccountDeletionResult | null>(null);

  const exportsQuery = useQuery<DataExport[], Error>({
    queryKey: ["user-data", "exports"],
    queryFn: listExports,
    // Poll only while a build is running.
    refetchInterval: (query) => (query.state.data?.some((item) => ACTIVE.has(item.state)) ? 2000 : false),
  });
  useReadinessFlag({ ready: !exportsQuery.isLoading });

  const create = useMutation({
    mutationFn: startExport,
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ["user-data", "exports"] }),
  });
  const remove = useMutation({
    mutationFn: deleteExport,
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ["user-data", "exports"] }),
  });
  const erase = useMutation({ mutationFn: deleteAccount, onSuccess: setResult });

  // A fresh sign-in proves the owner is here. Sign out, then return to this page.
  const signInAgain = async () => {
    const returnTo = reauthReturnTo(window.location);
    if (!(await auth.logout())) return;
    window.location.assign(`/login?return_to=${encodeURIComponent(returnTo)}`);
  };

  const email = auth.user?.email ?? "";
  const emailMatches = email !== "" && confirmation.trim().toLowerCase() === email.toLowerCase();
  const exports = exportsQuery.data ?? [];

  const onDelete = (event: FormEvent) => {
    event.preventDefault();
    if (emailMatches) erase.mutate(confirmation.trim());
  };

  if (result) {
    return (
      <PageShell size="narrow" className="data-settings">
        <SectionHeader
          title={result.complete ? "Your data was deleted" : "Some data is still in place"}
          description={
            result.complete
              ? "Every store below was emptied and checked."
              : "Nothing was hidden: the stores marked Not finished still hold data. Run the deletion again."
          }
        />
        <table className="data-settings-tiers" aria-label="Deletion result by store">
          <tbody>
            {result.tiers.map((tier) => (
              <tr key={tier.name}>
                <th scope="row">{TIER_LABELS[tier.name] ?? tier.name}</th>
                <td>
                  <Badge variant={tier.state === "incomplete" ? "error" : tier.state === "ages_out" ? "warning" : "success"}>
                    {tier.state === "deleted" && "Deleted"}
                    {tier.state === "nothing_there" && "Nothing there"}
                    {tier.state === "incomplete" && "Not finished"}
                    {tier.state === "ages_out" && "Ages out"}
                  </Badge>
                  {tier.detail && <p className="data-settings-note">{tier.detail}</p>}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
        <p>{result.device_tokens_revoked} device connection(s) were cut off, so no machine can send your sessions back.</p>
        {result.workspace_removal === "requested" && (
          <p>Your hosted workspace is being removed, along with its data folder. This page will stop working shortly.</p>
        )}
        {result.workspace_removal === "not_applicable" && (
          <p>This is your own server. Your sign-in stays so you can use it again; it holds no sessions now.</p>
        )}
        {result.workspace_removal === "failed" && (
          <p role="alert">
            The hosted workspace was not removed: {result.workspace_removal_detail} Run the deletion again, or email{" "}
            <a href="mailto:support@longhouse.ai">support@longhouse.ai</a>.
          </p>
        )}
        <div className="data-settings-actions">
          {!result.complete && <Button onClick={() => setResult(null)}>Back</Button>}
          <Button variant="primary" onClick={() => void auth.logout()}>
            Sign out
          </Button>
        </div>
      </PageShell>
    );
  }

  return (
    <PageShell size="narrow" className="data-settings">
      <SectionHeader title="Your data" description="Download everything Longhouse holds for you, or delete it." />
      <p className="data-settings-nav">
        <Link to="/settings/devices">Device tokens</Link>
      </p>

      <section className="data-settings-section" aria-labelledby="export-title">
        <h3 id="export-title">Export my data</h3>
        <p>
          Builds one zip with your session transcripts, images and session details. It is a full copy of everything you
          have here, so keep it somewhere you trust. The download is only for you and is deleted 24 hours after it is
          ready.
        </p>
        <Button variant="primary" onClick={() => create.mutate()} disabled={create.isPending || exports.some((item) => ACTIVE.has(item.state))}>
          {exports.some((item) => ACTIVE.has(item.state)) ? "Building export…" : "Create export"}
        </Button>
        {create.isError && isReauthRequired(create.error) && (
          <div role="alert">
            <p>Sign in again to export your data. This keeps a stolen browser session from copying your transcripts.</p>
            <Button onClick={signInAgain}>Sign in again</Button>
          </div>
        )}
        {create.isError && !isReauthRequired(create.error) && <p role="alert">Could not start the export: {create.error.message}</p>}
        <ul className="data-settings-exports">
          {exports.map((item) => (
            <li key={item.export_id} data-state={item.state}>
              <div>
                <strong>{formatWhen(item.created_at)}</strong>{" "}
                {ACTIVE.has(item.state) && (
                  <span role="status">
                    {item.state === "queued" ? "Waiting to start" : `${item.sessions_done} of ${item.sessions_total} sessions`}
                  </span>
                )}
                {item.state === "ready" && (
                  <span>
                    Ready, {formatBytes(item.zip_bytes)}. Link expires {formatWhen(item.expires_at)}.
                  </span>
                )}
                {item.state === "failed" && <span role="alert">Failed: {item.error ?? "unknown error"}</span>}
                {item.state === "expired" && <span>Expired and deleted.</span>}
              </div>
              <div className="data-settings-row-actions">
                {item.state === "ready" && item.download_url && (
                  <a className="ui-button ui-button--primary ui-button--sm" href={buildUrl(item.download_url)} download>
                    Download
                  </a>
                )}
                {!ACTIVE.has(item.state) && (
                  <Button size="sm" variant="ghost" onClick={() => remove.mutate(item.export_id)}>
                    Delete
                  </Button>
                )}
              </div>
            </li>
          ))}
        </ul>
      </section>

      <section className="data-settings-section data-settings-danger" aria-labelledby="delete-title">
        <h3 id="delete-title">Delete my account</h3>
        <p>This cannot be undone. When you confirm:</p>
        <ul>
          <li>Every session, transcript, image and search entry is deleted now, store by store, and each store is checked empty.</li>
          <li>Every connected machine is cut off, so none can send sessions back.</li>
          <li>Any export you built is deleted.</li>
          <li>On hosted Longhouse your subscription is cancelled right away, you are not charged again, and the current month is not refunded. Your workspace and its data folder are removed.</li>
          <li>
            Encrypted off-site backups are the exception. They are not edited. We keep 14 daily, 8 weekly, 12 monthly and
            2 annual snapshots, so a copy can stay in a backup for up to about two years. We never restore deleted data
            into the service.
          </li>
          <li>Billing and tax records are kept as long as the law requires.</li>
        </ul>
        <p>Want a copy first? Create an export above before you delete.</p>
        {!showDelete ? (
          <Button variant="danger" onClick={() => setShowDelete(true)}>
            Delete my account…
          </Button>
        ) : (
          <form onSubmit={onDelete} className="data-settings-confirm">
            <label htmlFor="confirm-email">
              Type your account email <strong>{email}</strong> to confirm
            </label>
            <Input id="confirm-email" value={confirmation} onChange={(e) => setConfirmation(e.target.value)} autoComplete="off" spellCheck={false} />
            <div className="data-settings-actions">
              <Button variant="ghost" onClick={() => setShowDelete(false)}>
                Cancel
              </Button>
              <Button type="submit" variant="danger" disabled={!emailMatches || erase.isPending}>
                {erase.isPending ? "Deleting…" : "Delete everything"}
              </Button>
            </div>
            {erase.isError && isReauthRequired(erase.error) && (
              <div role="alert">
                <p>Sign in again to delete your account. Nothing was deleted.</p>
                <Button onClick={signInAgain}>Sign in again</Button>
              </div>
            )}
            {erase.isError && !isReauthRequired(erase.error) && <p role="alert">Nothing was confirmed: {erase.error.message}</p>}
          </form>
        )}
      </section>
    </PageShell>
  );
}
