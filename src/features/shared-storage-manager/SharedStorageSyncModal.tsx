import { translate, translateSource } from "../../lib/i18n";
import { useEffect, useMemo, useState } from "react";
import { BlockingLoaderOverlay, type BlockingActionState } from "../../components/ui/BlockingLoaderOverlay";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import type { SharedStorageObjectEntry } from "../../lib/types";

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
  onLoadObjects,
  onConfirmSync
}: Props) {
  const [entries, setEntries] = useState<SharedStorageObjectEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [selectedPaths, setSelectedPaths] = useState<string[]>([]);
  const [pendingAction, setPendingAction] = useState<BlockingActionState | null>(null);

  useEffect(() => {
    if (!open || instanceId === null) {
      return;
    }

    let active = true;
    setLoading(true);
    setPendingAction({
      key: "sync-modal.load",
      label: "Loading backed-up applications",
      detail: "Reading the application catalog from Shared Storage.",
      mode: "indeterminate",
      progress: null,
      startedAt: Date.now()
    });
    setLoadError(null);
    setSelectedPaths([]);

    const timeoutId = window.setTimeout(() => {
      if (active) {
        setLoadError(translateSource("Loading is taking too long. Please retry."));
        setLoading(false);
      }
    }, 600000);

    void onLoadObjects(instanceId)
      .then((result) => {
        if (!active) {
          return;
        }
        setEntries(result ?? []);
        if (!result) {
          setLoadError(translateSource("Unable to retrieve applications from shared storage."));
        }
      })
      .finally(() => {
        if (active) {
          window.clearTimeout(timeoutId);
          setLoading(false);
          setPendingAction(null);
        }
      });

    return () => {
      active = false;
      window.clearTimeout(timeoutId);
    };
  }, [open, instanceId, onLoadObjects]);

  const applications = useMemo(
    () => entries.filter((entry) => !entry.isDir).sort((a, b) => a.name.localeCompare(b.name)),
    [entries],
  );

  if (!open) {
    return null;
  }

  const toggleSelected = (path: string) => {
    setSelectedPaths((current) =>
      current.includes(path) ? current.filter((item) => item !== path) : [...current, path]
    );
  };

  const renderApplication = (entry: SharedStorageObjectEntry) => {
    const isChecked = selectedPaths.includes(entry.path);

    return (
      <label
        key={entry.path}
        className="flex items-center gap-2 rounded border border-[#30365d] bg-[#11162a] px-2 py-1"
      >
        <input
          type="checkbox"
          checked={isChecked}
          onChange={() => toggleSelected(entry.path)}
          className="h-4 w-4"
          aria-label={translate("storage.select.entry", { name: entry.name })}
        />
        <span className="truncate text-[1.15rem] text-[#d7e8ff]">
          {entry.name}
        </span>
      </label>
    );
  };

  return (
    <ModalFrame panelClassName="glass-panel pixel-frame max-w-3xl">
        <div className="shrink-0 flex items-center justify-between border-b-2 border-[#3e4270] px-5 py-4">
          <div>
            <h2 className="font-display text-base text-white">{translate("generated.1b960ecf6eeca27a")}</h2>
            <p className="text-[1.2rem] text-[#b4c8de]">{translateSource("Select applications to restore. Each application retrieves its entire current backup bundle.")}</p>
          </div>
          <Button variant="ghost" onClick={onClose} disabled={busy || loading}>
            {translate("generated.7d9eb7acb13e2462")}
          </Button>
        </div>

        <ModalBody className="px-5 py-4">
          {loading ? (
            pendingAction ? <BlockingLoaderOverlay action={pendingAction} inline className="max-w-none p-4" /> : <p className="text-[1.2rem] text-[#b4c8de]">{translate("generated.e27db4f54bd77cb7")}</p>
          ) : loadError ? (
            <div className="space-y-2">
              <p className="text-[1.2rem] text-red-300">{translateSource(loadError)}</p>
              <p className="text-[1.05rem] text-[#b4c8de]">{translate("generated.39be046863357c72")}</p>
            </div>
          ) : applications.length === 0 ? (
            <p className="text-[1.2rem] text-[#b4c8de]">{translateSource("No backed-up applications are available.")}</p>
          ) : (
            <div className="space-y-1">{applications.map(renderApplication)}</div>
          )}
        </ModalBody>

        <div className="shrink-0 flex items-center justify-between border-t-2 border-[#3e4270] px-5 py-4">
          <p className="text-[1.1rem] text-[#9ec0e4]">{translateSource("Selected applications:")} {selectedPaths.length}</p>
          <div className="flex items-center gap-2">
            <Button variant="ghost" onClick={onClose} disabled={busy || loading}>
              {translate("generated.19766ed6ccb2f4a3")}
            </Button>
            <Button
              disabled={busy || loading || selectedPaths.length === 0}
              loading={busy}
              loadingText={translate("generated.1567e1dadfa15b87")}
              onClick={async () => {
                setPendingAction({
                  key: "sync-modal.run",
                   label: "Restoring selected applications",
                   detail: "Retrieving each application's entire backup bundle.",
                  mode: "indeterminate",
                  progress: null,
                  startedAt: Date.now()
                });
                await onConfirmSync(selectedPaths);
                setPendingAction(null);
              }}
            >
              {translate("generated.f4de742cf7d701d4")}
            </Button>
          </div>
        </div>
    </ModalFrame>
  );
}
