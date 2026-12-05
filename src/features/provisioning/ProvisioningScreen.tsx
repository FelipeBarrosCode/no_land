import { useMemo } from "react";
import { Link } from "react-router-dom";
import { ArcadeSoundToggle } from "../../components/ui/ArcadeSoundToggle";
import type { BlockingActionState } from "../../components/ui/BlockingLoaderOverlay";
import { Button } from "../../components/ui/Button";
import { Card } from "../../components/ui/Card";
import { PROVISIONING_ORDER } from "../../lib/constants";
import { getProvisioningEstimate } from "../../lib/provisioningEstimates";
import type {
  PersistedAppState,
  ProvisioningEvent,
  SetupStage,
  MoonlightPairingSessionResponse,
} from "../../lib/types";
import { PostWireguardModal } from "./PostWireguardModal";
import { DockerProvisioningStatus } from "./DockerProvisioningStatus";
import { useLocalization, translate } from "../../lib/i18n";

interface Props {
  docker?: { instanceId?: string; checkViaSsh: boolean };
  appState: PersistedAppState;
  logs: ProvisioningEvent[];
  busy: boolean;
  provisioningModalDismissed: boolean;
  onDismissProvisioningModal: () => void;
  onStopProvisioning: () => Promise<void>;
  onReopenProvisioningModal: () => void;
  blockingAction: BlockingActionState | null;
  onSetupWireguardAppHandoff: () => Promise<unknown>;
  onSetupMoonlightSunshine: () => Promise<unknown>;
  activeMoonlightPairing: MoonlightPairingSessionResponse | null;
  onPrepareMoonlightPairingHandoff: () => Promise<MoonlightPairingSessionResponse | null>;
  onCompleteMoonlightPairingHandoff: (sessionId: string) => Promise<unknown>;
  onRetrySetupStage: (stage: SetupStage) => Promise<unknown>;
  sleepPreventionActive: boolean;
  onStartSleepPrevention: () => Promise<string | null>;
  onStopSleepPrevention: () => Promise<string | null>;
}

function formatTime(timestamp: string): string {
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) {
    return "--";
  }

  return date.toLocaleTimeString();
}

export function ProvisioningScreen({
  docker,
  appState,
  logs,
  busy,
  provisioningModalDismissed,
  onDismissProvisioningModal,
  onStopProvisioning,
  onReopenProvisioningModal,
  blockingAction,
  onSetupWireguardAppHandoff,
  onSetupMoonlightSunshine,
  activeMoonlightPairing,
  onPrepareMoonlightPairingHandoff,
  onCompleteMoonlightPairingHandoff,
  onRetrySetupStage,
  sleepPreventionActive,
  onStartSleepPrevention,
  onStopSleepPrevention,
}: Props) {
  const { t } = useLocalization();
  const currentIndex = useMemo(() => {
    const index = PROVISIONING_ORDER.indexOf(
      appState.orchestrationState as (typeof PROVISIONING_ORDER)[number],
    );
    return index === -1 ? 0 : index;
  }, [appState.orchestrationState]);

  const provisioningModalRequested =
    appState.orchestrationState === "WireGuardConfigGenerated" ||
    appState.orchestrationState === "WireGuardAppHandoffStarted" ||
    appState.orchestrationState === "WireGuardWaitingForImport" ||
    appState.orchestrationState === "WireGuardWaitingForActivation" ||
    appState.orchestrationState === "WireGuardVerifying" ||
    appState.orchestrationState === "WireGuardConnected" ||
    appState.orchestrationState === "MoonlightSunshineReadyToSetup" ||
    appState.orchestrationState === "SunshineCredentialsConfiguring" ||
    appState.orchestrationState === "SunshineVerifying" ||
    appState.orchestrationState === "MoonlightDetecting" ||
    appState.orchestrationState === "MoonlightPairingStarted" ||
    appState.orchestrationState === "MoonlightPinReceived" ||
    appState.orchestrationState === "SunshinePinSubmitting" ||
    appState.orchestrationState === "MoonlightSunshinePaired" ||
    appState.orchestrationState === "Ready";
  const provisioningModalOpen =
    !docker && provisioningModalRequested && !provisioningModalDismissed;

  return (
    <main className="crt-surface min-h-dvh bg-hero-glow px-4 pb-8 pt-6 md:px-8">
      <div className="mx-auto flex w-full max-w-6xl flex-col gap-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <p className="font-display text-[16px] uppercase tracking-[0.2em] text-neon-cyan">
              {t("provisioning.title")}
            </p>
            <h1
              className="pixel-heading glitch-title font-display text-lg text-white md:text-xl"
              data-text={t("provisioning.timeline")}
            >
              {t("provisioning.timeline")}
            </h1>
          </div>

          <div className="flex items-center gap-2">
            <ArcadeSoundToggle />
            {!docker && provisioningModalRequested && provisioningModalDismissed ? (
              <Button variant="ghost" onClick={onReopenProvisioningModal}>
                {t("provisioning.reopen")}
              </Button>
            ) : null}
            <Link to="/">
              <Button variant="ghost">{t("common.close")}</Button>
            </Link>
            <Link to="/">
              <Button variant="ghost">{t("settings.back")}</Button>
            </Link>
          </div>
        </div>

        {docker ? <DockerProvisioningStatus ownedInstanceId={docker.instanceId} checkViaSsh={docker.checkViaSsh} /> : (
        <section className="grid gap-4 lg:grid-cols-[1.1fr_1fr]">
          <Card className="pixel-frame">
            {blockingAction?.key === "provisioning.flow" && (
              <div className="mb-4" aria-busy="true" aria-live="polite">
                <div className="mb-2 flex items-start justify-between gap-3">
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center justify-between gap-2 text-[1.05rem] text-[#9ec4df]">
                      <span>{blockingAction.label}</span>
                      <span>
                        {typeof blockingAction.progress === "number"
                          ? `${Math.round(blockingAction.progress)}%`
                          : translate("generated.b93900bded315d04")}
                      </span>
                    </div>
                  </div>
                  <Link to="/">
                    <Button variant="ghost" className="px-3 py-1 text-[16px]">
                      {translate("generated.7d9eb7acb13e2462")}
                    </Button>
                  </Link>
                </div>
                <div className="h-2 overflow-hidden border border-[#3f476c] bg-[#0b0f23] shadow-[inset_0_0_0_1px_#121731]">
                  <div
                    className="h-full bg-gradient-to-r from-[#2d5844] via-[#61f7ff] to-[#7bff48] transition-[width] duration-300"
                    style={{
                      width: `${Math.max(0, Math.min(100, blockingAction.progress ?? 0))}%`,
                    }}
                  />
                </div>
                {blockingAction.detail && (
                  <p className="mt-2 text-[1.05rem] text-[#8fb5d4]">
                    {blockingAction.detail}
                  </p>
                )}
                <p className="mt-2 text-[1.05rem] leading-snug text-[#8fb5d4]">
                  {getProvisioningEstimate(blockingAction.stage)}
                </p>
              </div>
            )}
              <h2 className="font-display text-sm uppercase tracking-[0.12em] text-neon-lime">
                {t("provisioning.pipeline")}
            </h2>
            <ul className="mt-4 space-y-2">
              {PROVISIONING_ORDER.map((step, index) => {
                const complete = index < currentIndex;
                const active = step === appState.orchestrationState;

                return (
                  <li
                    key={step}
                    className={`border px-3 py-2 text-[1.2rem] leading-none transition ${
                      active
                        ? "border-neon-cyan bg-[#182a43]"
                        : complete
                          ? "border-neon-lime bg-[#233720]"
                          : "border-[#3d426f] bg-[#10152f]"
                    }`}
                  >
                    <span className="font-display text-[16px] uppercase tracking-[0.1em] text-slate-100">
                      {step}
                    </span>
                    <p className="mt-2 text-[1.05rem] leading-snug text-[#98adc9]">
                      {getProvisioningEstimate(step)}
                    </p>
                  </li>
                );
              })}
            </ul>

          </Card>

          <Card className="pixel-frame">
            <div className="flex items-center justify-between gap-2">
              <h2 className="font-display text-sm uppercase tracking-[0.12em] text-neon-lime">
                {t("provisioning.logs")}
              </h2>
              <Button
                variant={sleepPreventionActive ? "secondary" : "ghost"}
                disabled={busy}
                loading={busy && blockingAction?.key !== "provisioning.flow"}
                loadingText={
                  sleepPreventionActive ? translate("generated.6f68db105f37fff1") : translate("generated.82b93630a921dddf")
                }
                onClick={() =>
                  sleepPreventionActive
                    ? onStopSleepPrevention()
                    : onStartSleepPrevention()
                }
              >
                {sleepPreventionActive ? translate("generated.ed2392a4425be756") : translate("generated.e87613226c827dd2")}
              </Button>
            </div>
            <details
              className="mt-3 border border-[#3d426f] bg-[#10152f] p-3"
              open
            >
              <summary className="cursor-pointer font-display text-[10px] uppercase text-[#b4c8de]">
                {translate("generated.1af77ee273cbdaae")}
              </summary>
              <div className="mt-3 max-h-[440px] space-y-2 overflow-auto pr-1 text-xs">
                {logs.length === 0 ? (
                  <p className="text-[1.25rem] text-[#98adc9]">
                    {translate("generated.80c652c4eeecf7a1")}
                  </p>
                ) : (
                  logs.map((entry, index) => (
                    <div
                      key={`${entry.timestamp}-${index}`}
                      className={`border p-2 ${
                        entry.isError
                          ? "border-[#ff687d] bg-[#481b2a]"
                          : "border-[#3d426f] bg-[#161b3b]"
                      }`}
                    >
                      <div className="mb-1 flex items-center justify-between gap-2">
                        <span className="font-display text-[16px] uppercase text-slate-100">
                          {entry.state}
                        </span>
                        <span className="text-[1.1rem] text-[#98adc9]">
                          {formatTime(entry.timestamp)}
                        </span>
                      </div>
                      <p className="text-[1.2rem] leading-none text-[#d9efff]">
                        {entry.message}
                      </p>
                      {entry.details && (
                        <p className="mt-1 text-[1.1rem] leading-none text-[#98adc9]">
                          {entry.details}
                        </p>
                      )}
                    </div>
                  ))
                )}
              </div>
            </details>
          </Card>
        </section>)}
      </div>


      <PostWireguardModal
        open={provisioningModalOpen}
        onClose={() => {
          onDismissProvisioningModal();
          void onStopProvisioning();
        }}
        appState={appState}
        busy={busy}
        onSetupWireguardAppHandoff={onSetupWireguardAppHandoff}
        onSetupMoonlightSunshine={onSetupMoonlightSunshine}
        activeMoonlightPairing={activeMoonlightPairing}
        onPrepareMoonlightPairingHandoff={onPrepareMoonlightPairingHandoff}
        onCompleteMoonlightPairingHandoff={onCompleteMoonlightPairingHandoff}
        onRetrySetupStage={onRetrySetupStage}
      />
    </main>
  );
}
