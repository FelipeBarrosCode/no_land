import { translate } from "../../lib/i18n";
import { useEffect, useMemo, useState } from "react";
import { BlockingLoaderOverlay, type BlockingActionState } from "../../components/ui/BlockingLoaderOverlay";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { StorageDeleteAction } from "./StorageDeleteAction";
import type { SharedStorageObjectEntry } from "../../lib/types";
import { StorageBrowseStatus } from "./StorageBrowseStatus";
import { useStorageBrowse } from "./useStorageBrowse";
import { StorageTransferProviderSelect } from "./StorageTransferProviderSelect";
import { StorageAnalyticsOption } from "./StorageAnalyticsOption";

interface Props {
  open: boolean;
  busy: boolean;
  instanceId: number | null;
  onClose: () => void;
  onLoadObjects: (instanceId: number) => Promise<SharedStorageObjectEntry[] | null>;
  onConfirmSync: (selectedPaths: string[], persistAnalytics?: boolean) => Promise<void>;
}

export function SharedStorageSyncModal({
  open,
  busy,
  instanceId,
  onClose,
  onConfirmSync,
}: Props) {
  const browse = useStorageBrowse(open, instanceId, "cloud");
  const entries = browse.entries;
  const [loading, setLoading] = useState(false);
  const [selectedPaths, setSelectedPaths] = useState<string[]>([]);
  const selected = useMemo(() => new Set(selectedPaths), [selectedPaths]);
  const [page, setPage] = useState(0);
  const pageSize = 100;
  const [persistAnalytics, setPersistAnalytics] = useState(false);
  const [pendingAction, setPendingAction] = useState<BlockingActionState | null>(null);
  const { games, pending, currentByGame } = useMemo(() => {
    const games = entries.filter(entry => entry.isDir && entry.parentPath === "/catalog")
      .sort((a, b) => a.name.localeCompare(b.name));
    const pending = entries.filter(entry => !entry.isDir && entry.parentPath === "/pending-deletions");
    const currentByGame = new Map<string, string | null>();
    for (const entry of entries) {
      if (!entry.isDir && entry.parentPath.startsWith("/catalog/")) {
        currentByGame.set(entry.parentPath, currentByGame.has(entry.parentPath) ? null : entry.path);
      }
    }
    return { games, pending, currentByGame };
  }, [entries]);

  useEffect(() => {
    setSelectedPaths([]);
    setPage(0);
    setPersistAnalytics(false);
  }, [open, instanceId, browse.snapshot?.scope]);

  useEffect(() => {
    if (browse.snapshot?.freshness === "fresh") {
      const available = new Set([...games, ...pending].map(entry => entry.path));
      setSelectedPaths(paths => paths.filter(path => available.has(path)));
    }
  }, [browse.snapshot, games, pending]);

  if (!open) {
    return null;
  }

  const toggleSelected = (path: string) => {
    setSelectedPaths(current => {
      if (current.includes(path)) return current.filter(item => item !== path);
      if (path.startsWith("/pending-deletions/")) return [path];
      return [...current.filter(item => item.startsWith("/catalog/")), path];
    });
  };

  const renderChoice = (entry: SharedStorageObjectEntry) => (
    <label key={entry.path} className="flex items-center gap-2 rounded border border-[#30365d] bg-[#11162a] px-2 py-1">
      <input
        type="checkbox"
        checked={selected.has(entry.path)}
        onChange={() => toggleSelected(entry.path)}
        className="h-4 w-4"
      />
      <span className="truncate text-[1.15rem] text-[#d7e8ff]">{entry.name}</span>
    </label>
  );
  const downloadPaths = selectedPaths.flatMap(path => currentByGame.get(path) ?? []);
  const pages = Math.max(1, Math.ceil(games.length / pageSize));
  const currentPage = Math.min(page, pages - 1);

  return (
    <ModalFrame panelClassName="glass-panel pixel-frame max-w-3xl">
        <div className="shrink-0 flex items-center justify-between border-b-2 border-[#3e4270] px-5 py-4">
          <div>
            <h2 className="font-display text-base text-white">{translate("storage.games.download")}</h2>
            <p className="text-[1.2rem] text-[#b4c8de]">{translate("storage.games.cloudSelection")}</p>
          </div>
          <Button variant="ghost" onClick={onClose} disabled={busy || loading}>
            {translate("generated.7d9eb7acb13e2462")}
          </Button>
        </div>

        <ModalBody className="px-5 py-4">
          <StorageTransferProviderSelect
            disabled={instanceId === null || busy || loading || browse.preparingHelper}
          />
          <StorageBrowseStatus {...browse} onRefresh={browse.reload} onPrepareHelper={browse.prepareHelper} />
          <StorageAnalyticsOption checked={persistAnalytics} disabled={busy || loading} onChange={setPersistAnalytics} />
          {loading || (!browse.snapshot && browse.refreshing) ? (
            pendingAction ? <BlockingLoaderOverlay action={pendingAction} inline className="max-w-none p-4" /> : <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.e27db4f54bd77cb7")}</p>
          ) : games.length === 0 && pending.length === 0 && browse.snapshot ? (
            <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.3fc7d549afe2d3c0")}</p>
          ) : (
            <div className="space-y-3">
              <div className="space-y-1">{games.slice(currentPage * pageSize, (currentPage + 1) * pageSize).map(renderChoice)}</div>
              {pages > 1 && <div className="flex items-center justify-center gap-3">
                <Button variant="ghost" disabled={!currentPage} onClick={() => setPage(currentPage - 1)}>{translate("storage.games.previousPage")}</Button>
                <span aria-live="polite">{currentPage + 1} / {pages}</span>
                <Button variant="ghost" disabled={currentPage + 1 >= pages} onClick={() => setPage(currentPage + 1)}>{translate("storage.games.nextPage")}</Button>
              </div>}
              {pending.length > 0 && <div className="space-y-1">
                <h3 className="text-sm text-[#b4c8de]">{translate("storage.delete.resume")}</h3>
                {pending.map(renderChoice)}
              </div>}
            </div>
          )}
        </ModalBody>

        <div className="shrink-0 flex items-center justify-between border-t-2 border-[#3e4270] px-5 py-4">
          <p className="text-[1.1rem] text-[#9ec0e4]">{translate("generated.4c74fbd5d0a2bd1b")} {selectedPaths.length}</p>
          <div className="flex items-center gap-2">
            <StorageDeleteAction instanceId={instanceId} target="cloud" selectedPaths={selectedPaths}
              disabled={busy || loading || browse.preparingHelper || browse.refreshing || browse.snapshot?.freshness !== "fresh" || !!browse.error} onBusyChange={setLoading} onStarted={onClose} />
            <Button variant="ghost" onClick={onClose} disabled={busy || loading}>
              {translate("generated.19766ed6ccb2f4a3")}
            </Button>
            <Button
              disabled={busy || loading || browse.preparingHelper || browse.refreshing || browse.snapshot?.freshness !== "fresh" || !!browse.error || downloadPaths.length === 0 || downloadPaths.length !== selectedPaths.length}
              loading={busy}
              loadingText={`${translate("storage.games.download")}…`}
              onClick={async () => {
                setPendingAction({
                  key: "sync-modal.run",
                  label: translate("storage.games.download"),
                  detail: translate("generated.ac11b7ce8b903f45"),
                  mode: "indeterminate",
                  progress: null,
                  startedAt: Date.now()
                });
                await onConfirmSync(downloadPaths, import.meta.env.DEV && persistAnalytics);
                setPendingAction(null);
              }}
            >
              {translate("storage.games.download")}
            </Button>
          </div>
        </div>
    </ModalFrame>
  );
}
