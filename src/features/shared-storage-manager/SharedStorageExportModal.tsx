import { translate, translateSource } from "../../lib/i18n";
import { useEffect, useMemo, useState } from "react";
import { BlockingLoaderOverlay, type BlockingActionState } from "../../components/ui/BlockingLoaderOverlay";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { StorageDeleteAction } from "./StorageDeleteAction";
import type {
  SharedStorageObjectEntry,
} from "../../lib/types";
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
  onConfirmExport: (
    selectedPaths: string[],
    persistAnalytics?: boolean,
  ) => Promise<void>;
  onRefreshIndexing?: (instanceId: number) => Promise<void>;
  syncBeforeUpload?: boolean;
}

function buildChildrenMap(entries: SharedStorageObjectEntry[]) {
  const map = new Map<string, SharedStorageObjectEntry[]>();
  for (const entry of entries) {
    const key = entry.parentPath || "/";
    const current = map.get(key) ?? [];
    current.push(entry);
    map.set(key, current);
  }
  for (const value of map.values()) {
    value.sort((a, b) => {
      if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
  }
  return map;
}

export function SharedStorageExportModal({
  open,
  busy,
  instanceId,
  onClose,
  onConfirmExport,
  onRefreshIndexing,
  syncBeforeUpload = false,
}: Props) {
  const browse = useStorageBrowse(open, instanceId, "remote_pc");
  const entries = browse.entries;
  const [working, setWorking] = useState(false);
  const [selectedPaths, setSelectedPaths] = useState<string[]>([]);
  const [persistAnalytics, setPersistAnalytics] = useState(false);
  const [expanded, setExpanded] = useState<Record<string, boolean>>({ "/": true });
  const [pendingAction, setPendingAction] = useState<BlockingActionState | null>(null);
  const [rescanFailed, setRescanFailed] = useState(false);
  const loading = working || !!pendingAction;
  const actionDisabled = busy || loading || rescanFailed || browse.preparingHelper ||
    browse.refreshing || browse.snapshot?.freshness !== "fresh" || !!browse.error;

  useEffect(() => {
    setSelectedPaths([]);
    setPersistAnalytics(false);
    setRescanFailed(false);
  }, [open, instanceId, browse.snapshot?.scope]);

  useEffect(() => {
    if (browse.snapshot?.freshness === "fresh") {
      const available = new Set(entries.filter(entry => !entry.uploadUnavailableReason).map(entry => entry.path));
      setSelectedPaths(paths => paths.filter(path => available.has(path)));
    }
  }, [browse.snapshot, entries]);

  const childrenMap = useMemo(() => buildChildrenMap(entries), [entries]);
  if (!open) return null;

  const toggleSelected = (path: string) => {
    setSelectedPaths((current) =>
      current.includes(path) ? current.filter((item) => item !== path) : [...current, path]
    );
  };

  const toggleExpanded = (path: string) => {
    setExpanded((current) => ({ ...current, [path]: !current[path] }));
  };

  const renderNode = (entry: SharedStorageObjectEntry, depth: number) => {
    const isChecked = selectedPaths.includes(entry.path);
    const children = childrenMap.get(entry.path) ?? [];
    const isExpanded = expanded[entry.path] ?? depth < 1;
    return (
      <div key={`${entry.path}-${entry.isDir ? "dir" : "file"}`}>
        <div className="flex items-center gap-2 rounded border border-[#30365d] bg-[#11162a] px-2 py-1" style={{ marginLeft: `${depth * 12}px` }}>
          {entry.isDir ? (
            <button type="button" className="w-5 text-left text-[#7ab6ff]" onClick={() => toggleExpanded(entry.path)}>
              {isExpanded ? "▾" : "▸"}
            </button>
          ) : (
            <span className="w-5 text-[#7ab6ff]">•</span>
          )}
          <input type="checkbox" checked={isChecked} disabled={Boolean(entry.uploadUnavailableReason)}
            aria-label={entry.name} onChange={() => toggleSelected(entry.path)} className="h-4 w-4" />
          <span className="min-w-0 text-[1.15rem] text-[#d7e8ff]">
            <span className="block truncate">{entry.name}{entry.isDir ? "/" : ""}</span>
            {entry.uploadUnavailableReason && <span className="block text-xs text-[#b4c8de]">
              {translateSource("Discovered — not ready to upload")}: {entry.uploadUnavailableReason}
            </span>}
          </span>
        </div>
        {entry.isDir && isExpanded && children.map((child) => renderNode(child, depth + 1))}
      </div>
    );
  };

  const roots = childrenMap.get("/") ?? [];

  return (
    <ModalFrame labelledBy="storage-upload-title" panelClassName="glass-panel pixel-frame max-w-3xl">
        <div className="shrink-0 border-b-2 border-[#3e4270] px-5 py-4">
          <div>
            <h2 id="storage-upload-title" className="font-display text-base text-white">{translate("storage.games.upload")}</h2>
            <p className="text-[1.2rem] text-[#b4c8de]">{translate("storage.backup.select")}</p>
            {syncBeforeUpload && <p className="text-sm text-[#b4c8de]">
              {translateSource("Each selected app is rescanned and synchronized before its encrypted upload.")}
            </p>}
          </div>
        </div>
        <ModalBody className="px-5 py-4">
          <StorageTransferProviderSelect
            disabled={instanceId === null || busy || loading || browse.preparingHelper}
          />
          <StorageBrowseStatus {...browse} disabled={busy || loading} onRefresh={browse.reload} onPrepareHelper={browse.prepareHelper}
            onRescan={!syncBeforeUpload && onRefreshIndexing && instanceId !== null ? async () => {
              setWorking(true);
              setRescanFailed(false);
              try {
                await onRefreshIndexing(instanceId);
                browse.reload();
              } catch {
                setRescanFailed(true);
              } finally {
                setWorking(false);
              }
            } : undefined} />
          {rescanFailed && <p role="alert" className="mb-3 text-red-300">{translate("storage.browse.failed")}</p>}
          <StorageAnalyticsOption checked={persistAnalytics} disabled={busy || loading} onChange={setPersistAnalytics} />
          {loading || (!browse.snapshot && browse.refreshing) ? (
            pendingAction ? <BlockingLoaderOverlay action={pendingAction} inline className="max-w-none p-4" /> : <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.db69feb354d65693")}</p>
          ) : roots.length === 0 && browse.snapshot ? (
            <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.648afc13de8af296")}</p>
          ) : (
            <div className="space-y-1">{roots.map((entry) => renderNode(entry, 0))}</div>
          )}
          <p className="mt-4 text-[1.1rem] text-[#9ec0e4]">{translate("storage.backup.completeHelp")}</p>
        </ModalBody>
        <footer className="storage-actions">
          <div className="storage-selection">
            <p aria-live="polite">
              {translate("generated.bef9d85df8ea13fe")} {selectedPaths.length}
            </p>
            {!syncBeforeUpload && <StorageDeleteAction instanceId={instanceId} target="remote_pc" selectedPaths={selectedPaths}
              disabled={actionDisabled} onBusyChange={setWorking} onStarted={onClose} />}
          </div>
          <div className="storage-confirm">
            <Button variant="ghost" onClick={onClose} disabled={busy || loading}>{translate("generated.19766ed6ccb2f4a3")}</Button>
            <Button
              disabled={actionDisabled || selectedPaths.length === 0}
              loading={!!pendingAction}
              loadingText={`${translate("storage.games.upload")}…`}
              onClick={async () => {
                setPendingAction({
                  key: "export-modal.run",
                  label: translate("storage.games.upload"),
                  detail: translate("storage.backup.completeHelp"),
                  mode: "indeterminate",
                  progress: null,
                  startedAt: Date.now()
                });
                try {
                  await onConfirmExport(selectedPaths, import.meta.env.DEV && persistAnalytics);
                } finally {
                  setPendingAction(null);
                }
              }}
            >
              {translate("storage.games.upload")}
            </Button>
          </div>
        </footer>
    </ModalFrame>
  );
}
