import { useEffect, useRef, useState } from "react";
import { ask } from "@tauri-apps/plugin-dialog";
import clsx from "clsx";
import { ModalFrame } from "./ModalFrame";
import { translateSource, useLocalization, translate } from "../../lib/i18n";
import { getProvisioningModalEstimate } from "../../lib/provisioningEstimates";
import { secondsSinceDeletionProgress } from "../../lib/storageDeletionProgress";
import type { StorageDeletionProgress } from "../../lib/types";

export type BlockingLoaderMode = "indeterminate" | "determinate";

export interface BlockingActionState {
  key: string;
  label: string;
  detail?: string | null;
  progress?: number | null;
  startedAt: number;
  mode: BlockingLoaderMode;
  cancellable?: boolean;
  cancelRequested?: boolean;
  operationId?: string | null;
  instanceId?: number | null;
  requestId?: string;
  pendingStorageRequest?: boolean;
  storageOperationIds?: string[];
  stage?: string | null;
  deletionPlan?: { instanceId: number; planId: string; target: "cloud" | "remote_pc" };
  deletionProgress?: StorageDeletionProgress;
  lastProgressAt?: string | null;
}

interface Props {
  action: BlockingActionState;
  inline?: boolean;
  className?: string;
  onCancel?: () => void;
  onStopProvisioning?: () => void;
  onDestroyWithoutBackup?: (instanceId: number) => Promise<void>;
  stopRequested?: boolean;
}

function formatElapsed(startedAt: number, now: number): string {
  const elapsedMs = Math.max(0, now - startedAt);
  const seconds = Math.floor(elapsedMs / 1000);
  const minutes = Math.floor(seconds / 60);
  const remainingSeconds = seconds % 60;

  if (minutes === 0) {
    return `${remainingSeconds}s elapsed`;
  }

  return `${minutes}m ${remainingSeconds}s elapsed`;
}

export function BlockingLoaderOverlay({
  action,
  inline = false,
  className,
  onCancel,
  onStopProvisioning,
  onDestroyWithoutBackup,
  stopRequested = false,
}: Props) {
  const { t } = useLocalization();
  const [now, setNow] = useState(() => Date.now());
  const paused = action.stage === "MONITORING_PAUSED";
  const lastProgressSeconds = secondsSinceDeletionProgress(action.lastProgressAt ?? null, now);
  const stageRef = useRef<string | null | undefined>(action.stage);
  const destroyPending = useRef(false);
  const [destroying, setDestroying] = useState(false);
  const [destroyError, setDestroyError] = useState<string | null>(null);
  const canDestroy = action.instanceId != null && Number.isSafeInteger(action.instanceId)
    && action.instanceId > 0 && !!onDestroyWithoutBackup;

  async function confirmDestroy() {
    const instanceId = action.instanceId;
    if (!canDestroy || instanceId == null || !onDestroyWithoutBackup || destroyPending.current) return;
    destroyPending.current = true;
    setDestroying(true);
    setDestroyError(null);
    try {
      if (await ask(
        `${translate("feedback.destroy.title", { instanceId })}\n\n${translateSource("Destroy without backup can interrupt active work. Unsaved files on the cloud PC will be lost.")}`,
        { title: translateSource("Destroy without backup"), kind: "warning" },
      )) {
        await onDestroyWithoutBackup(instanceId);
      }
    } catch (error) {
      setDestroyError(error instanceof Error ? error.message : translate("feedback.destroy.error"));
    } finally {
      destroyPending.current = false;
      setDestroying(false);
    }
  }
  const [stageStartedAt, setStageStartedAt] = useState(() => action.startedAt);
  const progress =
    action.mode === "determinate" && typeof action.progress === "number"
      ? Math.max(0, Math.min(100, action.progress))
      : null;

  useEffect(() => {
    const intervalId = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(intervalId);
  }, []);

  useEffect(() => {
    if (stageRef.current !== action.stage) {
      stageRef.current = action.stage;
      setStageStartedAt(Date.now());
    }
  }, [action.stage]);

  const showStopControl = action.key === "provisioning.flow";
  const provisioningEstimate = getProvisioningModalEstimate(action);
  const showInstanceInactiveWarning =
    showStopControl &&
    action.stage === "WaitingForInstance" &&
    now - stageStartedAt >= 10 * 60 * 1000;

  const content = (
    <div
      aria-busy={!paused}
      aria-live="polite"
      className={clsx(
        "relative w-full p-6 text-left",
        inline
          ? "glass-panel pixel-frame max-w-none shadow-[0_0_30px_rgba(68,214,255,0.2)]"
          : "min-h-0 flex-1 overflow-y-auto",
        className
      )}
    >
      {showStopControl && onStopProvisioning && (
        <button
          type="button"
          onClick={onStopProvisioning}
          disabled={stopRequested}
           aria-label={t("loader.stop.provisioning")}
           title={t("loader.stop.provisioning.title")}
          className="absolute right-3 top-3 flex h-8 w-8 items-center justify-center border border-[#3f476c] bg-[#10152f] text-[18px] leading-none text-[#cfe7ff] transition hover:border-[#ff8ca2] hover:text-[#ffc1cf] disabled:cursor-not-allowed disabled:opacity-50"
        >
          {translate("generated.8db71ed28b0f2f14")}
        </button>
      )}

      <div className="flex items-start gap-4">
        <div
          aria-hidden="true"
          className={clsx("mt-1 h-10 w-10 rounded-full border-[3px] border-[#61f7ff] border-t-transparent shadow-[0_0_14px_rgba(97,247,255,0.45)]", !paused && "animate-spin")}
        />

        <div className="min-w-0 flex-1">
          <p className="font-display text-[10px] uppercase tracking-[0.18em] text-neon-lime">
            {translate("generated.1d45424d88d8b8d5")}
          </p>
          <h2 className="mt-1 font-display text-base text-white md:text-lg">{translateSource(action.label)}</h2>
          {provisioningEstimate && (
            <p className="mt-2 text-[1.15rem] leading-snug text-[#91b7d8]">
              {provisioningEstimate}
            </p>
          )}
          {action.detail && <p className="mt-2 text-[1.25rem] leading-[1.08] text-[#c6dbf4]">{translateSource(action.detail)}</p>}
          {action.key === "instance.storage.delete" && lastProgressSeconds !== null && (
            <p className="mt-2 text-sm text-[#91b7d8]">
              {t("storage.delete.lastProgress", { seconds: lastProgressSeconds })}
            </p>
          )}

          {showInstanceInactiveWarning && (
            <div className="mt-4 border border-[#ffd76b] bg-[#4a3c12] p-3 text-[1.05rem] leading-snug text-[#ffe9a8]">
              {translate("generated.a623106d12af4417")}
            </div>
          )}

          {showStopControl && stopRequested && (
            <div className="mt-4 border border-neon-cyan bg-[#0e2840] p-3 text-[1.05rem] leading-snug text-[#cfe7ff]">
              {translate("generated.bf6474e6e3b1f963")}
            </div>
          )}

          <div className="mt-4">
            <div className="h-3 overflow-hidden border border-[#3f476c] bg-[#0b0f23] shadow-[inset_0_0_0_2px_#121731]">
              {progress === null ? (
                <div className={clsx("h-full w-2/5 bg-gradient-to-r from-[#1f3155] via-[#61f7ff] to-[#1f3155]", !paused && "animate-pulse")} />
              ) : (
                <div
                  className="h-full bg-gradient-to-r from-[#2d5844] via-[#61f7ff] to-[#7bff48] transition-[width] duration-300"
                  style={{ width: `${progress}%` }}
                />
              )}
            </div>

            <div className="mt-2 flex items-center justify-between gap-2 text-[1.05rem] text-[#91b7d8]">
              <span>{progress === null ? translate("generated.b93900bded315d04") : `${Math.round(progress)}% complete`}</span>
              <span>{formatElapsed(action.startedAt, now)}</span>
            </div>
          </div>

          {canDestroy && (
            <div className="mt-4 space-y-2">
              <button type="button" className="border border-red-500/60 px-3 py-2 text-sm text-red-200 disabled:opacity-50"
                disabled={destroying} onClick={() => void confirmDestroy()}>
                {destroying ? translate("generated.81718696be2eed63") : translateSource("Destroy without backup")}
              </button>
              {destroyError && <p role="alert" className="text-red-200">{destroyError}</p>}
            </div>
          )}
          {onCancel && action.cancellable && (
            <div className="mt-4">
              <button
                type="button"
                className="border border-[#ff8ca2] bg-[#4b1f2f] px-3 py-2 font-display text-[12px] uppercase tracking-[0.12em] text-[#ffc1cf] hover:bg-[#673149] disabled:opacity-50"
                disabled={action.cancelRequested}
                onClick={onCancel}
              >
                 {action.cancelRequested ? t("loader.cancelling") : t("loader.cancel")}
              </button>
            </div>
          )}
        </div>
      </div>
    </div>
  );

  if (inline) {
    return content;
  }

  return (
    <ModalFrame
      panelClassName="glass-panel pixel-frame max-w-xl shadow-[0_0_30px_rgba(68,214,255,0.2)]"
      overlayClassName="bg-[#02040be8] backdrop-blur-[2px]"
      zIndexClassName="z-[110]"
    >
      {content}
    </ModalFrame>
  );
}
