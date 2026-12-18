import { useEffect, useState } from "react";
import { Card } from "../../components/ui/Card";
import { Button } from "../../components/ui/Button";
import { BlockingLoaderOverlay } from "../../components/ui/BlockingLoaderOverlay";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { useAppStore } from "../../store/appStore";
import { translate, translateSource } from "../../lib/i18n";
import type { RentedInstanceSummary } from "../../lib/types";
import {
  dockerJobActive, observeDockerProvisioning, resumeDockerProvisioning,
  startDockerProvisioning, stopDockerProvisioning, useDockerProvisioning,
  type DockerProvisionStage,
} from "./dockerProvisioning";

export function dockerStartupState(instance: RentedInstanceSummary | undefined) {
  if (!instance) return "waiting";
  if (instance.executionBackend && instance.executionBackend !== "docker") return "unconfirmed";
  const status = instance.status.trim().toLowerCase();
  if (["inactive", "stopped", "exited", "destroyed", "deleted", "failed", "error"].includes(status)) return "stopped";
  return instance.executionBackend === "docker" && status === "running" && instance.sshHost && instance.sshPort > 0
    ? "available" : "waiting";
}

const stages: DockerProvisionStage[] = [
  "verifyRental", "waitForSsh", "selectRentalArtifacts", "prepareContainer", "installCompatibilityRuntime", "prepareNvidia", "uploadSunshine", "installSunshine", "uploadRelay", "installRelay",
  "configureDesktop", "installSharedStorage", "startSunshine", "installAppRuntime", "installDefaultApps", "startRelay", "pairMoonlight", "customSetup", "complete",
];
const stageLabels: Record<Exclude<DockerProvisionStage, "waitForSsh" | "selectRentalArtifacts" | "uploadSunshine" | "uploadRelay">, string> = {
  verifyRental: "provisioning.docker.probing",
  prepareContainer: "provisioning.docker.preparingTools",
  installCompatibilityRuntime: "provisioning.docker.installCompatibilityRuntime",
  prepareNvidia: "provisioning.docker.prepareNvidia",
  installSunshine: "provisioning.docker.installSunshine",
  installRelay: "provisioning.docker.installRelay",
  configureDesktop: "provisioning.docker.configureDesktop",
  installSharedStorage: "provisioning.docker.installSharedStorage",
  installAppRuntime: "provisioning.docker.installAppRuntime",
  startSunshine: "provisioning.docker.startSunshine",
  installDefaultApps: "provisioning.docker.installDefaultApps",
  startRelay: "provisioning.docker.startRelay",
  pairMoonlight: "provisioning.docker.pairMoonlight",
  customSetup: "settings.customSetup",
  complete: "provisioning.docker.complete",
};
function stageLabel(stage: DockerProvisionStage) {
  if (stage === "selectRentalArtifacts") return translateSource("Select packages for the rental CPU");
  if (stage === "uploadSunshine") return translateSource("Upload and verify the precompiled Sunshine package");
  if (stage === "uploadRelay") return translateSource("Upload and verify the precompiled Linux relay");
  return stage === "waitForSsh" ? translateSource("Waiting for managed SSH access") : translate(stageLabels[stage]);
}
const stageStatusLabels = {
  completed: "provisioning.docker.stageCompleted",
  current: "provisioning.docker.stageCurrent",
  failed: "provisioning.docker.stageFailed",
  pending: "provisioning.docker.stagePending",
};

function provisioningStageStatus(completed: boolean, current: boolean, failed: boolean, stopped: boolean) {
  if (completed) return "completed";
  if (!current) return "pending";
  if (failed) return "failed";
  return stopped ? "stopped" : "current";
}

export function DockerProvisioningStatus({ ownedInstanceId, checkViaSsh }: { ownedInstanceId?: string; checkViaSsh: boolean }) {
  const [dismissed, setDismissed] = useState(false);
  const [startedAt] = useState(() => Date.now());
  const allocation = useDockerProvisioning((state) => state.allocation);
  const instanceId = ownedInstanceId ?? (allocation?.phase === "accepted" ? allocation.instanceId : undefined);
  const job = useDockerProvisioning((state) => instanceId ? state.jobs[instanceId] : undefined);
  const error = useDockerProvisioning((state) => instanceId ? state.errors[instanceId] : undefined);
  const inventoryError = useDockerProvisioning((state) => instanceId ? state.inventoryErrors[instanceId] : undefined);
  const requesting = useDockerProvisioning((state) => instanceId ? state.requesting[instanceId] : false);
  const account = useAppStore((state) => state.appState?.credentials.vastApiKey);
  const startPlayExisting = useAppStore((state) => state.startPlayExisting);
  const busy = useAppStore((state) => state.busy);
  const destroyingInstanceId = useAppStore((state) => state.destroyingInstanceId);
  const rental = useAppStore((state) => state.rentedInstances.find((instance) => {
    const exactId = "providerInstanceId" in instance && typeof instance.providerInstanceId === "string"
      ? instance.providerInstanceId : String(instance.instanceId);
    return exactId === instanceId;
  }));
  const canPlay = job?.status === "succeeded" && rental?.executionBackend === "docker" &&
    rental.status.trim().toLowerCase() === "running" && rental.embeddedMoonlightPaired === true && Number.isSafeInteger(rental.instanceId);
  const allocating = !ownedInstanceId && allocation?.phase === "allocating";
  const allocationFailure = !ownedInstanceId && allocation?.phase === "failed" ? allocation.error : null;
  const active = dockerJobActive(job);
  const stopped = job?.status === "cancelled" || job?.status === "interrupted";
  const isArm = job?.rentalArchitecture === "aarch64";
  const defaultAppsUnverified = job?.status === "succeeded" && !isArm && !job.completedStages.includes("installDefaultApps");
  const compatibilityRuntimeUnverified = job?.status === "succeeded" && !job.completedStages.includes("installCompatibilityRuntime");
  const resuming = stopped || job?.status === "failed" || defaultAppsUnverified || compatibilityRuntimeUnverified;
  const completed = new Set(job?.completedStages ?? []);
  const applicableStages = stages.filter((stage) =>
    (stage !== "customSetup" || job?.stage === stage || completed.has(stage)) &&
    (!isArm || (stage !== "installAppRuntime" && stage !== "installDefaultApps")) &&
    (stage !== "selectRentalArtifacts" || job?.status !== "succeeded" || !!job.rentalArchitecture));
  const progress = Math.round((applicableStages.filter((stage) => completed.has(stage)).length / applicableStages.length) * 100);
  const mutationDisabled = !!requesting || busy || (!!rental && destroyingInstanceId === rental.instanceId);
  const loading = allocating || active || !!requesting || (!!instanceId && !job && !error);
  const loadingLabel = allocating ? translate("provisioning.docker.allocating")
    : job?.stage ? stageLabel(job.stage) : translateSource("Loading saved provisioning status…");

  useEffect(() => { setDismissed(false); }, [instanceId, allocating, active]);

  useEffect(() => {
    if (instanceId && account) observeDockerProvisioning(instanceId);
  }, [instanceId, account]);

  return (
    <>
      {loading && !dismissed && (
        <ModalFrame panelClassName="glass-panel pixel-frame max-w-xl" labelledBy="docker-loading-title">
          <ModalBody>
            <div className="flex items-center justify-between gap-3 px-6 pt-4">
              <h2 id="docker-loading-title" className="font-display text-sm text-neon-cyan">{translate("runtime.docker")}</h2>
              <Button variant="ghost" onClick={() => setDismissed(true)}>{translate("common.close")}</Button>
            </div>
            <BlockingLoaderOverlay inline action={{
              key: "docker.provisioning", label: loadingLabel,
              detail: translateSource("Provisioning runs in the app backend. You can leave this page without stopping it. Keep the app open."),
              startedAt: job?.startedAt ? Date.parse(job.startedAt) : startedAt,
              mode: active ? "determinate" : "indeterminate", progress, stage: job?.stage,
            }} />
            {job?.status === "running" && instanceId && (
              <div className="px-6 pb-4">
                <Button variant="ghost" disabled={!!requesting} onClick={() => void stopDockerProvisioning(instanceId, job.operationId)}>
                  {translateSource("Stop after current stage")}
                </Button>
              </div>
            )}
          </ModalBody>
        </ModalFrame>
      )}
    <section className="grid gap-4 lg:grid-cols-[1.1fr_1fr]">
      <Card className="pixel-frame space-y-3" aria-busy={allocating || active || requesting}>
        <h2 className="font-display text-sm text-neon-cyan">{translate("runtime.docker")}</h2>
        {job?.customSetupWarning && <p role="status" className="text-amber-300">{job.customSetupWarning}</p>}
        {loading && <div className="flex items-center gap-3" role="status">
          <span aria-hidden="true" className="h-5 w-5 shrink-0 animate-spin rounded-full border-2 border-neon-cyan border-t-transparent" />
          <span>{loadingLabel}</span>
          {dismissed && <Button variant="ghost" onClick={() => setDismissed(false)}>{translate("provisioning.reopen")}</Button>}
        </div>}
        {instanceId && <p>{translate("generated.3ea36adcd1e02c94")} {instanceId}</p>}
        {job?.rentalArchitecture && <p>{translateSource("Rental CPU architecture")}: {isArm ? translateSource("ARM64") : translateSource("x86-64")}</p>}
        {allocating && <p role="status">{translate("provisioning.docker.allocating")}</p>}
        {instanceId && !job && !error && <p role="status">{translateSource("Loading saved provisioning status…")}</p>}
        {!instanceId && !allocating && !allocationFailure && <p>{translateSource("Choose an owned Docker rental to view its provisioning status.")}</p>}
        {job && job.status !== "notStarted" && (
          <>
            <div className="flex justify-between text-sm text-[#9ec4df]">
              <span>{job.stage ? stageLabel(job.stage) : translateSource("Starting provisioning")}</span>
              <span>{progress}%</span>
            </div>
            <div role="progressbar" aria-label={translate("provisioning.docker.stages")} aria-valuemin={0} aria-valuemax={100} aria-valuenow={progress}
              className="h-2 overflow-hidden border border-[#3f476c] bg-[#0b0f23]">
              <div className="h-full bg-neon-cyan transition-[width] duration-300" style={{ width: `${progress}%` }} />
            </div>
            <ol aria-label={translate("provisioning.docker.stages")} className="space-y-2" aria-live="polite">
              {applicableStages.map((name) => {
                const status = provisioningStageStatus(completed.has(name), job.stage === name, job.status === "failed", stopped);
                return (
                  <li key={name} aria-current={status === "current" || status === "failed" ? "step" : undefined}
                    data-stage={name} data-status={status}
                    className={`border px-3 py-2 ${status === "completed" ? "border-neon-lime bg-[#233720]" : status === "failed" ? "border-[#ff687d] bg-[#481b2a]" : status === "current" ? "border-neon-cyan bg-[#182a43]" : "border-[#3d426f] bg-[#10152f]"}`}>
                    <span>{stageLabel(name)}</span>{" — "}
                    <span>{status === "stopped" ? translateSource("Stopped") : translate(stageStatusLabels[status])}</span>
                  </li>
                );
              })}
            </ol>
          </>
        )}
      </Card>
      <Card className="pixel-frame space-y-3">
        <h2 className="font-display text-sm text-neon-lime">{translateSource("Provisioning status")}</h2>
        {(allocationFailure || error) && <p role="alert" className="wrap-break-word text-[#ffd78a]">{allocationFailure || error}</p>}
        {job?.error && <p role="alert" className="wrap-break-word text-[#ffd78a]">{job.error.message}</p>}
        {job?.persistenceError && <p role="alert" className="text-[#ffd78a]">{translateSource("The latest status could not be saved to disk. Check local app-data storage; after a restart this job may be shown as interrupted.")}</p>}
        {active && <p role="status">{translateSource("Provisioning runs in the app backend. You can leave this page without stopping it. Keep the app open.")}</p>}
        {job?.status === "running" && (
          <Button variant="ghost" disabled={!!requesting} onClick={() => { if (instanceId) void stopDockerProvisioning(instanceId, job.operationId); }}>
            {translateSource("Stop after current stage")}
          </Button>
        )}
        {job?.status === "stopRequested" && <p role="status">{translateSource("Stop requested. Finishing the current bounded stage before stopping. The rental will not be destroyed.")}</p>}
        <p className="text-sm text-[#ffd78a]">{translate("provisioning.docker.compatibilityDisclosure")}</p>
        {job?.status === "notStarted" && (
          <>
            <p>{translateSource("No provisioning job has started for this rental. Opening this page does not change the container.")}</p>
            {checkViaSsh && <Button disabled={mutationDisabled} onClick={() => { if (instanceId) void startDockerProvisioning(instanceId); }}>
              {translateSource("Provision this Docker rental")}
            </Button>}
          </>
        )}
        {compatibilityRuntimeUnverified && <p role="status">{translate("provisioning.docker.compatibilityRuntimeUnverified")}</p>}
        {defaultAppsUnverified && <p role="status">{translate("provisioning.docker.defaultAppsUnverified")}</p>}
        {isArm && <p>{translateSource("ARM64 rentals skip Steam and the x86-64 portable app runtime.")}</p>}
        {resuming && job && (
          <>
            <p className="text-sm text-[#98adc9]">{translateSource("Resume checks live ownership, SSH, packages, configuration and services. Matching verified installations are reused; missing or changed components are set up again. Saved history alone never skips verification. No new rental is created.")}</p>
            <Button disabled={mutationDisabled} onClick={() => { if (instanceId) void resumeDockerProvisioning(instanceId, job.operationId); }}>
              {translateSource("Resume and revalidate")}
            </Button>
          </>
        )}
        {job?.status === "succeeded" && (
          <>
            <p role="status">{translate("provisioning.docker.installComplete")}</p>
            <p className="text-sm text-[#98adc9]">{translateSource("Setup and authenticated control access were verified. Video and input are verified when you play; Play opens a fresh relay session.")}</p>
            <Button disabled={!canPlay || mutationDisabled} onClick={() => { if (canPlay && rental) void startPlayExisting(rental.instanceId); }}>
              {translate("common.play")}
            </Button>
          </>
        )}
        {inventoryError && <p role="alert" className="text-[#ffd78a]">{translateSource("Provisioning ended, but the rental list could not be refreshed:")} {inventoryError}</p>}
        {job?.startedAt && <p className="text-xs text-[#98adc9]">{translateSource("Started:")} {new Date(job.startedAt).toLocaleString()}</p>}
        {job && job.status !== "notStarted" && <p className="text-xs text-[#98adc9]">{translateSource("Last update:")} {new Date(job.updatedAt).toLocaleString()}</p>}
      </Card>
    </section>
    </>
  );
}
