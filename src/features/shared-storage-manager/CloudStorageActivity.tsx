import { BlockingLoaderOverlay } from "../../components/ui/BlockingLoaderOverlay";
import { Button } from "../../components/ui/Button";
import { translate } from "../../lib/i18n";
import { useAppStore } from "../../store/appStore";
import type { StorageDeletionProgress } from "../../lib/types";

function DeletionTimings({ progress }: { progress?: StorageDeletionProgress }) {
  if (!progress?.phases?.length) return null;
  return (
    <details className="border-t border-[#3e4270] pt-2 text-sm text-[#c6dbf4]">
      <summary>{translate("storage.delete.timings")}</summary>
      <dl className="space-y-2 pt-2">
        {progress.phases.map(({ phase, elapsed_ms, storage, commands }) => (
          <div key={phase}>
            <dt>{translate(`storage.delete.phase.${phase}`)}</dt>
            <dd>{translate("storage.delete.timingCounts", {
              seconds: (elapsed_ms / 1000).toLocaleString(undefined, { maximumFractionDigits: 1 }),
              commands: storage.rclone_invocations,
              stats: storage.remote_stat_calls,
              lists: storage.remote_list_calls,
              reads: storage.remote_download_calls ?? 0,
              deletes: commands.deletes,
            })}</dd>
            {!!storage.bytes_downloaded && <dd>{translate("storage.delete.timingReadBytes", {
              bytes: storage.bytes_downloaded.toLocaleString(),
            })}</dd>}
            {commands.attempts > 0 && <dd>{translate("storage.delete.timingRetries", {
              latency: Math.round(commands.command_ms / commands.attempts),
              retries: commands.retries,
              wait: (commands.retry_wait_ms / 1000).toLocaleString(undefined, { maximumFractionDigits: 1 }),
            })}</dd>}
          </div>
        ))}
      </dl>
    </details>
  );
}

/** Storage activity has its own lifetime, independent of stream/provisioning UI. */
export function CloudStorageActivity() {
  const action = useAppStore(state => state.backgroundStorageAction);
  const recent = useAppStore(state => state.recentStorageDeletion);
  const cancel = useAppStore(state => state.cancelSharedStorageOperation);
  const clear = useAppStore(state => state.clearBackgroundStorageAction);
  if (!action && !recent) return null;
  return (
    <aside aria-label={translate("settings.storage")}
      className="pointer-events-none fixed bottom-4 right-4 z-[120] max-h-[70dvh] w-[min(24rem,calc(100vw-2rem))] space-y-2 overflow-y-auto">
      {action?.stage === "FAILED" ? (
        <div role="alert" className="pointer-events-auto glass-panel pixel-frame space-y-3 p-4">
          <h2 className="font-display text-red-300">{translate("storage.delete.failed")}</h2>
          <p className="break-words text-[#c6dbf4]">{action.detail}</p>
          <DeletionTimings progress={action.deletionProgress} />
          {action.operationId && <Button variant="ghost" onClick={() => clear(action.operationId!)}>
            {translate("generated.7d9eb7acb13e2462")}
          </Button>}
        </div>
      ) : action ? (
        <div>
          <BlockingLoaderOverlay action={action} inline className="pointer-events-auto p-4"
            onCancel={action.instanceId != null && action.key !== "instance.storage.delete"
              ? () => void cancel(action.instanceId!) : undefined} />
          {action.deletionProgress?.phases?.length ? (
            <div className="pointer-events-auto glass-panel px-4 pb-3">
              <DeletionTimings progress={action.deletionProgress} />
            </div>
          ) : null}
        </div>
      ) : null}
      {recent && <div className="pointer-events-auto glass-panel pixel-frame space-y-2 p-4">
        <h2 className="font-display text-white">{recent.label}</h2>
        <DeletionTimings progress={recent.deletionProgress} />
        {recent.operationId && <Button variant="ghost" onClick={() => clear(recent.operationId!)}>
          {translate("generated.7d9eb7acb13e2462")}
        </Button>}
      </div>}
    </aside>
  );
}
