import { Button } from "../../components/ui/Button";
import { translate } from "../../lib/i18n";
import { storageBrowseErrorKey, type StorageBrowseView } from "../../lib/storageBrowse";

interface Props extends StorageBrowseView {
  slow: boolean;
  onRefresh: () => void;
  disabled?: boolean;
  onRescan?: () => Promise<void>;
  preparingHelper: boolean;
  onPrepareHelper: () => void;
}

export function StorageBrowseStatus({ snapshot, refreshing, error, slow, onRefresh, disabled = false, onRescan, preparingHelper, onPrepareHelper }: Props) {
  const time = snapshot?.observedAt && new Date(snapshot.observedAt);
  const blocked = disabled || refreshing || preparingHelper;
  const needsHelper = error === "helper_missing" || error === "helper_install_failed";
  return (
    <div role="status" aria-live="polite" className="mb-3 space-y-1 text-[1.05rem] text-[#b4c8de]">
      <div className="flex min-h-10 flex-wrap items-center justify-between gap-2">
        <span>
          {refreshing ? translate("storage.browse.refreshing")
            : snapshot?.freshness === "fresh" && !error
              ? translate("storage.browse.updated") : translate("storage.browse.unavailable")}
          {time && Number.isFinite(time.getTime()) && ` · ${time.toLocaleTimeString()}`}
        </span>
        {!needsHelper && (error || snapshot?.freshness === "cached") && !refreshing ? (
          <Button variant="ghost" disabled={blocked} onClick={onRefresh}>{translate("common.retry")}</Button>
        ) : onRescan && !needsHelper ? (
          <Button variant="ghost" disabled={blocked} onClick={onRescan}>{translate("generated.f09ae0be0e10c568")}</Button>
        ) : null}
      </div>
      {snapshot?.freshness === "cached" && <p>{translate("storage.browse.cached")}</p>}
      {slow && <p>{translate("storage.browse.slow")}</p>}
      {error && <p className="text-red-300">{translate(storageBrowseErrorKey(error))}</p>}
      {needsHelper && (
        <Button variant="ghost" disabled={blocked}
          loading={preparingHelper} loadingText={translate("storage.browse.preparingHelper")}
          onClick={onPrepareHelper}>
          {translate("storage.browse.prepareHelper")}
        </Button>
      )}
    </div>
  );
}
