import { translate } from "../../lib/i18n";
import { useEffect, useMemo, useState } from "react";
import { BlockingLoaderOverlay, type BlockingActionState } from "../../components/ui/BlockingLoaderOverlay";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { StorageDeleteAction } from "./StorageDeleteAction";
import type { SharedStorageObjectEntry } from "../../lib/types";
import { StorageBrowseStatus } from "./StorageBrowseStatus";
import { useStorageBrowse } from "./useStorageBrowse";
import { FastStoreTransferModal, StorageTransferProviderSelect, type StorageTransferProvider } from "./FastStoreTransferModal";

interface Props {
  open: boolean;
  busy: boolean;
  instanceId: number | null;
  onClose: () => void;
  onLoadObjects: (instanceId: number) => Promise<SharedStorageObjectEntry[] | null>;
  onConfirmSync: (selectedPaths: string[]) => Promise<void>;
}

export function SharedStorageSyncModal({
  open,
  busy,
  instanceId,
  onClose,
  onConfirmSync,
}: Props) {
  const [provider, setProvider] = useState<StorageTransferProvider>("shared-storage");
  const browse = useStorageBrowse(open && provider === "shared-storage", instanceId, "cloud");
  const entries = browse.entries;
  const [loading, setLoading] = useState(false);
  const [selectedPaths, setSelectedPaths] = useState<string[]>([]);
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
  }, [open, instanceId, provider, browse.snapshot?.scope]);

  useEffect(() => {
    if (!open) setProvider("shared-storage");
  }, [open]);

  useEffect(() => {
    if (browse.snapshot?.freshness === "fresh") {
      const available = new Set([...games, ...pending].map(entry => entry.path));
      setSelectedPaths(paths => paths.filter(path => available.has(path)));
    }
  }, [browse.snapshot, games, pending]);

  if (!open) {
    return null;
  }
  if (provider === "faststore-test" && instanceId !== null) {
    return <FastStoreTransferModal key={instanceId} instanceId={instanceId} direction="download" onChangeProvider={setProvider} onClose={onClose} />;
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
        checked={selectedPaths.includes(entry.path)}
        onChange={() => toggleSelected(entry.path)}
        className="h-4 w-4"
      />
      <span className="truncate text-[1.15rem] text-[#d7e8ff]">{entry.name}</span>
    </label>
  );
  const downloadPaths = selectedPaths.flatMap(path => currentByGame.get(path) ?? []);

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
            provider={provider} onChange={setProvider} disabled={instanceId === null || busy || loading || browse.preparingHelper}
          />
          <StorageBrowseStatus {...browse} onRefresh={browse.reload} onPrepareHelper={browse.prepareHelper} />
          {loading || (!browse.snapshot && browse.refreshing) ? (
            pendingAction ? <BlockingLoaderOverlay action={pendingAction} inline className="max-w-none p-4" /> : <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.e27db4f54bd77cb7")}</p>
          ) : games.length === 0 && pending.length === 0 && browse.snapshot ? (
            <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.3fc7d549afe2d3c0")}</p>
          ) : (
            <div className="space-y-3">
              <div className="space-y-1">{games.map(renderChoice)}</div>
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
                await onConfirmSync(downloadPaths);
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
