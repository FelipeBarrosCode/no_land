import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { prepareStorageDeletion, type StorageDeletionPreview } from "../../lib/backend";
import { useAppStore } from "../../store/appStore";
import { translate } from "../../lib/i18n";
import { deletionErrorMessage } from "../../lib/storageDeletionProgress";

interface Props {
  instanceId: number | null;
  target: StorageDeletionPreview["target"];
  selectedPaths: string[];
  disabled: boolean;
  onBusyChange: (busy: boolean) => void;
  onStarted: () => void;
}

export function StorageDeleteAction({ instanceId, target, selectedPaths, disabled, onBusyChange, onStarted }: Props) {
  const startDeletion = useAppStore(state => state.startStorageDeletion);
  const storageAction = useAppStore(state => state.backgroundStorageAction);
  const [dialogOpen, setDialogOpen] = useState(false);
  const [preview, setPreview] = useState<(StorageDeletionPreview & { instanceId: number }) | null>(null);
  const [working, setWorking] = useState(false);
  const [elapsed, setElapsed] = useState(0);
  useEffect(() => {
    if (!working || preview) return;
    const start = performance.now();
    const timer = window.setInterval(() => setElapsed(Math.floor((performance.now() - start) / 1000)), 1000);
    return () => window.clearInterval(timer);
  }, [working, preview]);
  const [error, setError] = useState<string | null>(null);
  const [acknowledgedDependents, setAcknowledgedDependents] = useState(false);
  const [page, setPage] = useState(0);
  const pageSize = 100;
  const pages = Math.ceil((preview?.names.length ?? 0) / pageSize);
  const label = translate(target === "cloud" ? "storage.delete.cloud" : "storage.delete.pc");
  const appSelection = selectedPaths.length > 0 && selectedPaths.every(path => /^\/catalog\/[^/]+$/.test(path));
  const help = translate(target === "cloud"
    ? appSelection ? "storage.delete.appCloudHelp" : "storage.delete.cloudHelp"
    : "storage.delete.pcHelp");
  const run = async (action: () => Promise<void>) => {
    setWorking(true);
    onBusyChange(true);
    setError(null);
    try { await action(); }
    catch (reason) { setError(deletionErrorMessage(reason)); }
    finally { setWorking(false); onBusyChange(false); }
  };
  const explicit = selectedPaths.length > 0 && (target === "cloud"
    ? appSelection || selectedPaths.every(path => /^\/(catalog|retained-backups)\/[^/]+\/[^/]+$/.test(path))
      || (selectedPaths.length === 1 && /^\/pending-deletions\/[^/]+$/.test(selectedPaths[0]))
    : selectedPaths.every(path => /^\/apps\/[^/*]+$/.test(path)));

  const cannotPrepare = disabled || working || !!storageAction || instanceId === null || !explicit;
  const prepare = () => {
    if (cannotPrepare || instanceId === null) return;
    void run(async () => {
      setDialogOpen(true);
      setPreview(null);
      setElapsed(0);
      setAcknowledgedDependents(false);
      setPage(0);
      setPreview({ ...await prepareStorageDeletion(instanceId, target, selectedPaths), instanceId });
    });
  };

  return <>
    <Button variant="danger" disabled={cannotPrepare} onClick={prepare}>{label}</Button>
    {(dialogOpen || preview || error) && createPortal(
      <ModalFrame nonBlocking panelClassName="glass-panel pixel-frame max-w-2xl" zIndexClassName="z-[125]" labelledBy="storage-delete-title">
        <h2 id="storage-delete-title" className="border-b border-[#3e4270] p-5 font-display text-white">{label} · {preview?.instanceId ?? instanceId}</h2>
        <ModalBody className="space-y-3 p-5 text-[#d7e8ff]">
          {error && <p role="alert" className="text-red-300">{error}</p>}
          {working && !preview && <>
            <p role="status">{translate("storage.delete.preparing")}</p>
            <div role="timer">{Math.floor(elapsed / 60)}:{String(elapsed % 60).padStart(2, "0")}</div>
            <progress className="w-full" aria-label={translate("storage.delete.preparing")} />
          </>}
          {preview && <>
            <p>{help}</p>
            <ul key={page} className="max-h-64 list-inside list-disc overflow-auto break-words">
              {preview.names.slice(page * pageSize, (page + 1) * pageSize).map((name, index) => <li key={index}>{name}</li>)}
            </ul>
            {pages > 1 && <div className="flex items-center justify-center gap-3">
              <Button variant="ghost" disabled={!page} onClick={() => setPage(page - 1)}>{translate("storage.games.previousPage")}</Button>
              <span aria-live="polite">{page + 1} / {pages}</span>
              <Button variant="ghost" disabled={page + 1 >= pages} onClick={() => setPage(page + 1)}>{translate("storage.games.nextPage")}</Button>
            </div>}
            <p>{translate("storage.delete.items", { count: preview.items, bytes: preview.bytes.toLocaleString() })}</p>
            {target === "cloud" && <>
              <p>{translate("storage.delete.physical", { count: preview.packCount ?? 0, bytes: (preview.physicalBytes ?? 0).toLocaleString() })}</p>
              {preview.retainsSharedPacks && <p>{translate("storage.delete.sharedPacksKept")}</p>}
              {(preview.dependentBundles ?? 0) > 0 && <>
                <p role="alert" className="text-red-300">{translate("storage.delete.dependents", { count: preview.dependentBundles ?? 0 })}</p>
                <label className="flex items-start gap-2"><input type="checkbox" checked={acknowledgedDependents}
                  onChange={event => setAcknowledgedDependents(event.target.checked)} disabled={working} />
                  {translate("storage.delete.ackDependents")}</label>
              </>}
            </>}
            {preview.skipped > 0 && <p>{translate("storage.delete.skipped", { count: preview.skipped })}</p>}
            {preview.samplePaths.length > 0 && <ul className="max-h-40 overflow-auto break-all font-mono text-sm">{preview.samplePaths.map(path => <li key={path}>{path}</li>)}</ul>}
          </>}
        </ModalBody>
        <footer className="storage-actions">
          <div className="storage-confirm">
          <Button variant="ghost" disabled={working} onClick={() => { setDialogOpen(false); setPreview(null); setError(null); }}>{translate("generated.7d9eb7acb13e2462")}</Button>
          {error && !preview && <Button disabled={cannotPrepare} onClick={prepare}>{translate("common.retry")}</Button>}
          {preview && <Button variant="danger" loading={working} loadingText={translate("storage.delete.working")}
            disabled={target === "cloud" && (preview.fullDeletion !== true || ((preview.dependentBundles ?? 0) > 0 && !acknowledgedDependents))}
            onClick={() => void run(async () => {
              await startDeletion(preview.instanceId, preview);
              setDialogOpen(false);
              setPreview(null);
              onStarted();
            })}>{translate("storage.delete.confirm")}</Button>}
          </div>
        </footer>
      </ModalFrame>, document.body)}
  </>;
}
