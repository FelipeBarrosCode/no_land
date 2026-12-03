import { useState } from "react";
import type { BlockingActionState } from "../../components/ui/BlockingLoaderOverlay";
import { useLocalization, translate, translateSource } from "../../lib/i18n";
import { Button } from "../../components/ui/Button";
import { SpriteIcon } from "../../components/ui/SpriteIcon";
import type { RentedInstanceSummary } from "../../lib/types";
import { useAppStore } from "../../store/appStore";
import { DestroyFeedbackConfirmation } from "../feedback/DestroyFeedbackConfirmation";

interface Props {
  instance: RentedInstanceSummary;
  busy: boolean;
  instanceActionRunning: boolean;
  blockingAction: BlockingActionState | null;
  onProvisioning: (instanceId: number) => void;
  onOpenLaunchLibrary: (instanceId: number) => void;
  onDisplay: (instanceId: number) => void;
  onReboot: (instanceId: number) => void;
  onDestroy: (instanceId: number, skipBackup?: boolean) => Promise<void>;
  onSaveStorage: (instanceId: number) => void;
  onSyncStorage: (instanceId: number) => void;
}

export function InstanceCardActions({
  instance,
  busy,
  instanceActionRunning,
  blockingAction,
  onProvisioning,
  onOpenLaunchLibrary,
  onDisplay,
  onReboot,
  onDestroy,
  onSaveStorage,
  onSyncStorage,
}: Props) {
  const { t } = useLocalization();
  const [showDestroyConfirm, setShowDestroyConfirm] = useState(false);
  const [showRestartConfirm, setShowRestartConfirm] = useState(false);
  const status = instance.status.toLowerCase();
  const isOffline = ["inactive", "stopped", "exited", "destroy", "deleted"].some((value) =>
    status.includes(value),
  );
  const isRunning = !isOffline && status.includes("run");
  const destroyingInstanceId = useAppStore((state) => state.destroyingInstanceId);
  const destroyingThisInstance = destroyingInstanceId === instance.instanceId;
  const actionDisabled = busy || instanceActionRunning || destroyingThisInstance || isOffline;
  const isDocker = instance.executionBackend === "docker";
  const desktopControlsDisabled = actionDisabled ||
    (instance.executionBackend !== "kvm" && !isDocker);
  const playDisabled = actionDisabled || (instance.executionBackend === "docker" &&
    (status.trim() !== "running" || instance.embeddedMoonlightPaired !== true));
  const loadingKey = blockingAction?.key ?? null;
  const transferRunning =
    loadingKey === "instance.storage.export" ||
    loadingKey === "instance.storage.sync" ||
    loadingKey === "instance.files.upload";

  const storageUnavailableReason = instance.executionBackend === "docker"
    ? translateSource("Storage save and sync are not supported for Docker rentals yet. Installing the portable runtime does not enable these actions.")
    : instance.executionBackend !== "kvm"
      ? translateSource("Storage save and sync require a confirmed KVM backend. Refresh rental details before retrying.")
      : null;
  const storageDisabled = actionDisabled || transferRunning || !isRunning || storageUnavailableReason !== null;
  const storageReasonId = `storage-unavailable-${instance.instanceId}`;

  const handleDestroy = () => setShowDestroyConfirm(true);

  return (
    <div className="space-y-2">
      <div className="grid grid-cols-2 gap-2">
        <Button
          className="w-full"
          disabled={actionDisabled}
          loading={loadingKey === "provisioning.flow"}
          loadingText={t("instance.launching")}
          onClick={() => onProvisioning(instance.instanceId)}
        >
          <SpriteIcon icon="play" />
          <span className="ml-1">{t("instance.provisioning")}</span>
        </Button>

        <Button
          variant="secondary"
          className="w-full"
          disabled={playDisabled}
          onClick={() => onOpenLaunchLibrary(instance.instanceId)}
        >
          <SpriteIcon icon="play" />
          <span className="ml-1">{t("common.play")}</span>
        </Button>
      </div>

      <div className="grid grid-cols-2 gap-2">
        <Button
          variant="ghost"
          className="w-full text-[14px]"
          disabled={storageDisabled}
          aria-describedby={storageUnavailableReason ? storageReasonId : undefined}
          loading={loadingKey === "instance.storage.export"}
          loadingText={translate("generated.0a6e1f59cb714422")}
          onClick={() => onSaveStorage(instance.instanceId)}
        >
          {translate("generated.1509f561f2416598")}
        </Button>

        <Button
          variant="ghost"
          className="w-full text-[14px]"
          disabled={storageDisabled}
          aria-describedby={storageUnavailableReason ? storageReasonId : undefined}
          loading={loadingKey === "instance.storage.sync"}
          loadingText={translate("generated.61263112babd588c")}
          onClick={() => onSyncStorage(instance.instanceId)}
        >
          {translate("generated.8156b7d5123fb069")}
        </Button>
      </div>

      {storageUnavailableReason && (
        <p id={storageReasonId} className="text-xs text-[#a8bed6]">
          {storageUnavailableReason}
        </p>
      )}

      <div className="grid grid-cols-3 gap-2">
        <Button
          variant="ghost"
          className="w-full text-[14px]"
          disabled={desktopControlsDisabled || !isRunning}
          onClick={() => onDisplay(instance.instanceId)}
        >
          {translate("generated.34e108c0896d0158")}
        </Button>

        <Button
          variant="ghost"
          className="w-full text-[14px]"
          disabled={desktopControlsDisabled || (isDocker && !isRunning)}
          loading={loadingKey === "instance.services.reboot"}
          loadingText={isDocker ? translateSource("Restarting desktop…") : translate("generated.6a5b9e2c84b8ffe6")}
          onClick={() => isDocker ? setShowRestartConfirm(true) : onReboot(instance.instanceId)}
          aria-expanded={isDocker ? showRestartConfirm : undefined}
          aria-controls={showRestartConfirm ? `restart-confirm-${instance.instanceId}` : undefined}
        >
          {isDocker ? translateSource("Restart desktop") : translate("generated.fba023ca78ebb022")}
        </Button>

        <Button
          variant="ghost"
          className={`w-full text-[14px] ${showDestroyConfirm ? "text-red-400 border-red-500/50" : ""}`}
          disabled={destroyingInstanceId !== null}
          loading={destroyingThisInstance}
          loadingText={translate("generated.81718696be2eed63")}
          onClick={handleDestroy}
          aria-expanded={showDestroyConfirm}
          aria-controls={showDestroyConfirm ? `destroy-confirm-${instance.instanceId}` : undefined}
        >
          <SpriteIcon icon="destroy" />
          <span className="ml-1">{t("instance.destroy")}</span>
        </Button>
      </div>

      {isDocker && showRestartConfirm && (
        <div id={`restart-confirm-${instance.instanceId}`} className="space-y-2 rounded border border-amber-400/40 bg-amber-400/10 p-3 text-sm text-amber-100">
          <p>{translateSource("Save your work and stop Play first. This restarts the managed KDE desktop, audio, and Sunshine and closes its applications. It does not reboot the container or provider host.")}</p>
          <div className="flex gap-2">
            <Button disabled={desktopControlsDisabled || !isRunning} onClick={() => {
              setShowRestartConfirm(false);
              onReboot(instance.instanceId);
            }}>
              {translateSource("Restart desktop")}
            </Button>
            <Button variant="ghost" onClick={() => setShowRestartConfirm(false)}>
              {translateSource("Cancel")}
            </Button>
          </div>
        </div>
      )}

      {showDestroyConfirm && (
        <DestroyFeedbackConfirmation instanceId={instance.instanceId} disabled={destroyingInstanceId !== null}
          onDestroy={onDestroy} onCancel={() => setShowDestroyConfirm(false)} />
      )}
    </div>
  );
}
