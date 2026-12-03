import { useEffect, useMemo, useState } from "react";
import { useNavigate } from "react-router-dom";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { useLocalization, translate } from "../../lib/i18n";
import type {
  LaunchLibraryResponse,
  LaunchSoftwareJob,
  SoftwareArtworkResult,
} from "../../lib/types";
import {
  isTerminalLaunchJob,
  LaunchPcCard,
  SoftwareLaunchCard,
} from "./LaunchLibraryCard";

const CLOUD_CATALOG_EMPTY = "Connected shared storage contains no software backups.";

interface Props {
  instanceId: number;
  instanceLabel: string;
  launchPcAvailable?: boolean;
  library: LaunchLibraryResponse | null;
  loading: boolean;
  job: LaunchSoftwareJob | null;
  launchingAppId: string | null;
  artwork: Record<string, SoftwareArtworkResult>;
  artworkLoading: Record<string, boolean>;
  onLoadLibrary: (instanceId: number) => Promise<LaunchLibraryResponse | null>;
  onLaunchPc: (instanceId: number) => Promise<void>;
  onLaunchSoftware: (
    instanceId: number,
    appId: string,
  ) => Promise<LaunchSoftwareJob | null>;
  onPollJob: (jobId: string) => Promise<LaunchSoftwareJob | null>;
  onLoadArtwork: (name: string) => Promise<SoftwareArtworkResult | null>;
  onClose: () => void;
  onCancelLibraryRead?: () => void;
}

export function LaunchLibraryModal({
  instanceId,
  instanceLabel,
  launchPcAvailable,
  library,
  loading,
  job,
  launchingAppId,
  artwork,
  artworkLoading,
  onLoadLibrary,
  onLaunchPc,
  onLaunchSoftware,
  onPollJob,
  onLoadArtwork,
  onClose,
  onCancelLibraryRead,
}: Props) {
  const { t } = useLocalization();
  const [loadRequested, setLoadRequested] = useState(false);
  const [search, setSearch] = useState("");
  const navigate = useNavigate();
  const instanceLibrary = library?.instanceId === instanceId ? library : null;
  const catalogNotChecked = instanceLibrary?.cloudCatalogState === "notChecked";
  const catalogReadOnly = instanceLibrary?.catalogReadOnly === true;
  const pcAvailable = (launchPcAvailable ?? true) &&
    (instanceLibrary?.launchPcAvailable ?? true);
  const instanceJob = job?.instanceId === instanceId ? job : null;
  const activeJobId = instanceJob && !isTerminalLaunchJob(instanceJob) ? instanceJob.jobId : null;
  const trackedAppId = instanceJob?.appId ?? launchingAppId;
  const launchInProgress = launchingAppId !== null || activeJobId !== null;

  useEffect(() => {
    setLoadRequested(true);
    void onLoadLibrary(instanceId);
    return () => onCancelLibraryRead?.();
  }, [instanceId, onLoadLibrary, onCancelLibraryRead]);

  useEffect(() => {
    if (!activeJobId) {
      return;
    }

    let polling = false;
    const intervalId = window.setInterval(() => {
      if (polling) {
        return;
      }
      polling = true;
      void onPollJob(activeJobId).finally(() => {
        polling = false;
      });
    }, 1500);

    return () => window.clearInterval(intervalId);
  }, [activeJobId, onPollJob]);

  const filteredItems = useMemo(() => {
    const term = search.trim().toLowerCase();
    const items = catalogNotChecked ? [] : instanceLibrary?.items ?? [];
    if (!term) {
      return items;
    }
    return items.filter((item) =>
      item.appId === trackedAppId ||
      [item.displayName, item.appId, ...item.aliases].some((value) =>
        value.toLowerCase().includes(term),
      ),
    );
  }, [catalogNotChecked, instanceLibrary?.items, search, trackedAppId]);

  async function launchPc() {
    onClose();
    await onLaunchPc(instanceId);
  }

  function openIgdbSettings() {
    onClose();
    navigate("/settings");
  }

  return (
    <ModalFrame
      labelledBy="launch-library-title"
      panelClassName="pixel-frame max-w-5xl bg-[#090d20] text-white"
      overlayClassName="bg-[#02040be8] backdrop-blur-sm"
      zIndexClassName="z-[60]"
    >
      <div className="flex items-start justify-between gap-4 border-b border-[#283252] p-5">
        <div>
          <p className="font-display text-[10px] uppercase tracking-[0.16em] text-neon-cyan">
            {translate("generated.5d43e1bb65ed54c8")} {instanceId}
          </p>
          <h2 id="launch-library-title" className="mt-1 font-display text-xl text-white">
            {translate("generated.558aab1ea62591ac")}
          </h2>
          <p className="mt-2 text-sm text-[#91a9c4]">
            {instanceLabel} {translate("generated.44dbfc9d6214e1f8")}
          </p>
        </div>
        <Button variant="ghost" onClick={onClose}>
          {translate("generated.7d9eb7acb13e2462")}
        </Button>
      </div>

      <ModalBody className="p-5">
        <div className="mb-4 grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
          <LaunchPcCard
            available={pcAvailable}
            disabled={launchInProgress}
            onLaunch={() => void launchPc()}
          />
        </div>

        {!catalogNotChecked && <div className="mb-4 flex flex-wrap items-center justify-between gap-3 border-y border-[#283252] py-3">
          <input
            type="search"
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            placeholder={t("library.search")}
            aria-label={t("library.search")}
            className="min-w-0 flex-1 border border-[#3f476c] bg-[#0b0f23] px-3 py-2 text-sm text-[#dff8ff] outline-none placeholder:text-[#5e7396] focus:border-neon-cyan"
          />
          {!catalogReadOnly && <div className="flex items-center gap-2">
            <p className="text-xs text-[#7890ae]">{t("library.artwork")}</p>
            <Button variant="ghost" className="px-3 py-1 text-[11px]" onClick={openIgdbSettings}>
              {translate("generated.306a2cd87b6e0cdf")}
            </Button>
          </div>}
        </div>}

        {loading || !loadRequested ? (
          <div role="status" className="flex min-h-40 flex-col items-center justify-center gap-4 text-[#a8bed6]">
            <span className="h-8 w-8 animate-spin rounded-full border-2 border-neon-cyan border-t-transparent" />
            <p className="font-display text-xs uppercase tracking-[0.12em]">
              {translate("generated.265bcb09adbb4128")}
            </p>
          </div>
        ) : instanceLibrary ? (
          <>
            {catalogReadOnly ? (
              <p role="status" className="mb-4 border border-[#283252] bg-[#0d132b] p-4 text-sm text-[#a8bed6]">
                {"Metadata-only catalog from Shared Storage. Software has not been checked on this rental; game restore and launch are unavailable here. Use Launch PC to access the desktop. Automatic artwork lookup is disabled for this catalog."}
              </p>
            ) : null}
            {catalogNotChecked ? (
              <p role="status" className="mb-4 border border-amber-400/40 bg-[#0d132b] p-4 text-sm text-amber-200">
                {instanceLibrary.catalogUnavailableReason?.trim() ||
                  "The game catalog and Shared Storage have not been checked. Use Launch PC to inspect the desktop."}
              </p>
            ) : instanceLibrary.cloudCatalogState === "failed" ? (
              <p role="status" className="mb-4 border border-amber-400/40 bg-[#0d132b] p-4 text-sm text-amber-200">
                {instanceLibrary.catalogUnavailableReason?.trim() ||
                  (catalogReadOnly
                    ? "The Shared Storage catalog could not be read. Software has not been checked on this rental. Use Launch PC to inspect the desktop."
                    : "Shared storage could not be checked. Only software detected on this PC can be listed.")}
              </p>
            ) : instanceLibrary.cloudCatalogState === "empty" ? (
              <p role="status" className="mb-4 border border-[#283252] bg-[#0d132b] p-4 text-sm text-[#a8bed6]">
                {catalogReadOnly
                  ? "No software entries were found in the authenticated Shared Storage catalog."
                  : instanceLibrary.items.length === 0
                    ? translate("generated.9592be79a0699345")
                    : CLOUD_CATALOG_EMPTY}
              </p>
            ) : null}
            <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
              {filteredItems.map((item) => {
                const artworkName = item.artworkKey.trim() || item.displayName;
                const itemJob = instanceJob?.appId === item.appId ? instanceJob : null;
                return (
                  <SoftwareLaunchCard
                    key={item.appId}
                    item={item}
                    catalogReadOnly={catalogReadOnly}
                    artwork={artwork[artworkName]}
                    artworkLoading={Boolean(artworkLoading[artworkName])}
                    job={itemJob}
                    launching={launchingAppId === item.appId}
                    disabled={launchInProgress}
                    onLoadArtwork={onLoadArtwork}
                    onLaunch={() => void onLaunchSoftware(instanceId, item.appId)}
                  />
                );
              })}
            </div>

            {!catalogNotChecked && instanceLibrary.items.length > 0 && filteredItems.length === 0 ? (
              <div className="border border-[#283252] bg-[#0d132b] p-4 text-sm text-[#a8bed6]">
                {translate("generated.318dc6997872935f")}{search.trim()}”.
              </div>
            ) : null}
          </>
        ) : (
          <div className="flex min-h-40 flex-col items-center justify-center gap-4 text-center">
            <p className="text-[#a8bed6]">{t("library.load.failed")}</p>
            <Button variant="secondary" onClick={() => void onLoadLibrary(instanceId)}>
              {translate("generated.df0fe9e00d354b01")}
            </Button>
          </div>
        )}
      </ModalBody>
    </ModalFrame>
  );
}
