import { create } from "zustand";
import { getRentedInstances } from "../../lib/backend";
import { invokeSafe } from "../../lib/tauri";
import { useAppStore } from "../../store/appStore";
import { dockerRentalError } from "../servers/useDockerTestOffers";

export type DockerProvisionStage = "verifyRental" | "waitForSsh" | "selectRentalArtifacts" | "prepareContainer" | "installCompatibilityRuntime" | "prepareNvidia" | "uploadSunshine" | "installSunshine" | "uploadRelay" | "installRelay" | "configureDesktop" | "installSharedStorage" | "startSunshine" | "installAppRuntime" | "installDefaultApps" | "startRelay" | "pairMoonlight" | "customSetup" | "complete";
export type DockerJobStatus = "notStarted" | "running" | "stopRequested" | "cancelled" | "failed" | "interrupted" | "succeeded";
export interface DockerProvisioningSnapshot {
  version: number;
  instanceId: string;
  operationId: string;
  revision: number;
  status: DockerJobStatus;
  stage: DockerProvisionStage | null;
  completedStages: DockerProvisionStage[];
  rentalArchitecture?: "x86_64" | "aarch64" | null;
  startedAt: string | null;
  updatedAt: string;
  error: { code: string; message: string; retryable: boolean } | null;
  persistenceError: boolean;
  customSetupWarning?: string;
}

type Allocation = { phase: "allocating" } | { phase: "accepted"; instanceId: string } | { phase: "failed"; error: string };
interface DockerProvisioningStore {
  allocation: Allocation | null;
  jobs: Record<string, DockerProvisioningSnapshot>;
  errors: Record<string, string | undefined>;
  inventoryErrors: Record<string, string | undefined>;
  requesting: Record<string, boolean>;
}

export const useDockerProvisioning = create<DockerProvisioningStore>(() => ({
  allocation: null, jobs: {}, errors: {}, inventoryErrors: {}, requesting: {},
}));

export function dockerJobActive(job: DockerProvisioningSnapshot | undefined): boolean {
  return job?.status === "running" || job?.status === "stopRequested";
}

let generation = 0;
let bound = false;
const polling = new Map<string, { timer?: ReturnType<typeof setTimeout> }>();
const refreshed = new Set<string>();

function bindAccountScope() {
  if (bound) return;
  bound = true;
  useAppStore.subscribe((state, previous) => {
    if (state.appState?.credentials.vastApiKey === previous.appState?.credentials.vastApiKey) return;
    generation += 1;
    for (const poll of polling.values()) clearTimeout(poll.timer);
    polling.clear();
    refreshed.clear();
    useDockerProvisioning.setState({ allocation: null, jobs: {}, errors: {}, inventoryErrors: {}, requesting: {} });
  });
}

function message(error: unknown): string {
  if (error && typeof error === "object") {
    const details = "details" in error ? error.details : undefined;
    const text = "message" in error ? error.message : undefined;
    if (typeof details === "string" && details) return details;
    if (typeof text === "string" && text) return text;
  }
  return "Could not read or update Docker provisioning status.";
}

async function refreshInventory(instanceId: string, epoch: number) {
  try {
    const rentedInstances = await getRentedInstances();
    if (epoch !== generation) return;
    useAppStore.setState({ rentedInstances, instancesStatus: "known" });
    useDockerProvisioning.setState((state) => ({ inventoryErrors: { ...state.inventoryErrors, [instanceId]: undefined } }));
  } catch (error) {
    if (epoch !== generation) return;
    useDockerProvisioning.setState((state) => ({ inventoryErrors: { ...state.inventoryErrors, [instanceId]: message(error) } }));
  }
}

function accept(snapshot: DockerProvisioningSnapshot, epoch: number) {
  if (epoch !== generation) return;
  const previous = useDockerProvisioning.getState().jobs[snapshot.instanceId];
  if (previous && previous.revision > snapshot.revision) return;
  useDockerProvisioning.setState((state) => ({
    jobs: { ...state.jobs, [snapshot.instanceId]: snapshot },
    errors: { ...state.errors, [snapshot.instanceId]: undefined },
  }));
  if (snapshot.status !== "notStarted" && !dockerJobActive(snapshot)) {
    const key = `${snapshot.instanceId}:${snapshot.operationId}:${snapshot.status}`;
    if (!refreshed.has(key)) {
      refreshed.add(key);
      void refreshInventory(snapshot.instanceId, epoch);
    }
  }
}

function request(instanceId: string, action: "status" | "start" | "resume" | "stop", operationId?: string) {
  return invokeSafe<DockerProvisioningSnapshot>("prepare_docker_container", { instanceId, action, operationId });
}

// Observation belongs to the store, not a mounted screen. It never starts remote work.
export function observeDockerProvisioning(instanceId: string) {
  bindAccountScope();
  if (polling.has(instanceId)) return;
  const epoch = generation;
  const poll: { timer?: ReturnType<typeof setTimeout> } = {};
  polling.set(instanceId, poll);
  let failures = 0;
  async function tick() {
    try {
      const snapshot = await request(instanceId, "status");
      if (generation !== epoch || polling.get(instanceId) !== poll) return;
      accept(snapshot, epoch);
      failures = 0;
    } catch (error) {
      if (generation !== epoch || polling.get(instanceId) !== poll) return;
      failures += 1;
      useDockerProvisioning.setState((state) => ({ errors: { ...state.errors, [instanceId]: message(error) } }));
    }
    const current = useDockerProvisioning.getState().jobs[instanceId];
    if ((failures > 0 && failures < 5) || dockerJobActive(current)) {
      poll.timer = setTimeout(() => void tick(), failures ? 4_000 : 1_000);
    } else {
      polling.delete(instanceId);
    }
  }
  void tick();
}

async function act(instanceId: string, action: "start" | "resume" | "stop", operationId?: string): Promise<DockerProvisioningSnapshot | null> {
  bindAccountScope();
  if (useDockerProvisioning.getState().requesting[instanceId]) return null;
  const epoch = generation;
  useDockerProvisioning.setState((state) => ({
    requesting: { ...state.requesting, [instanceId]: true },
    errors: { ...state.errors, [instanceId]: undefined },
  }));
  try {
    const snapshot = await request(instanceId, action, operationId);
    if (epoch !== generation) return null;
    accept(snapshot, epoch);
    observeDockerProvisioning(instanceId);
    return snapshot;
  } catch (error) {
    if (epoch === generation) {
      useDockerProvisioning.setState((state) => ({ errors: { ...state.errors, [instanceId]: message(error) } }));
    }
    return null;
  } finally {
    if (epoch === generation) useDockerProvisioning.setState((state) => ({ requesting: { ...state.requesting, [instanceId]: false } }));
  }
}

// Call from explicit actions, never route mount. Start attaches to an existing job,
// including terminal jobs; only an explicit, operation-scoped Resume can rerun one.
export function startDockerProvisioning(instanceId: string) { return act(instanceId, "start"); }
export function resumeDockerProvisioning(instanceId: string, operationId: string) { return act(instanceId, "resume", operationId); }
export function stopDockerProvisioning(instanceId: string, operationId: string) { return act(instanceId, "stop", operationId); }

// The confirmed rental command now owns backend startup, even if every screen unmounts.
export function trackDockerAllocation(request: Promise<string>) {
  bindAccountScope();
  const epoch = generation;
  const pending: Allocation = { phase: "allocating" };
  useDockerProvisioning.setState({ allocation: pending });
  void request.then(
    (instanceId) => ({ phase: "accepted", instanceId }) satisfies Allocation,
    (error: unknown) => ({ phase: "failed", error: dockerRentalError(error) }) satisfies Allocation,
  ).then((allocation) => {
    if (epoch !== generation || useDockerProvisioning.getState().allocation !== pending) return;
    useDockerProvisioning.setState({ allocation });
    if (allocation.phase === "accepted") observeDockerProvisioning(allocation.instanceId);
  });
}
