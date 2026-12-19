import { listen } from "@tauri-apps/api/event";
import { invokeSafe } from "./tauri";
import { normalizeFeedbackProgram } from "./feedbackModel";
import { getActiveLocale, translate } from "./i18n";
import type {
  BudgetSettings,
  SpendAlert,
  SpendSummary,
  AutoShutdownSettings,
  AutoShutdownState,
  LifecycleAgentStatus,
  ManualLocationInput,
  MoonlightPreferences,
  OfferSearchPage,
  OnboardingPayload,
  PlatformCredentialsUpdate,
  PersistedAppState,
  ProvisioningEvent,
  RentedInstanceSummary,
  ServerPreferencesUpdate,
  SshCredentialsUpdate,
  SharedStorageSettingsResponse,
  SharedStorageSettingsUpdate,
  SharedStorageProfile,
  SharedStorageTestResult,
  ProviderDefinition,
  ProfileReference,
  BackupStatusResponse,
  SharedStorageInstanceStatus,
  SharedStorageObjectEntry,
  SharedStorageBrowseSnapshot,
  SharedStorageBrowseTarget,
  SharedStorageProgressEvent,
  SharedStorageRestoreCompletedEvent,
  DirectUploadProgressEvent,
  DirectUploadResult,
  SunshineSettingsResponse,

  InstanceMicConfig,
  InstanceMicRuntimeStatus,
  MicSidecarMetrics,
  MicSessionResponse,
  MicSettingsUpdate,
  MicQualityProfile,
  MicrophoneDevice,
  MoonlightPairingSessionResponse,
  MoonlightHostLatencyPreferencesResponse,
  MoonlightDecoderSelectionSupport,
  NolandLatencyConfig,
  EmbeddedMoonlightInstanceStatus,
  PostWireGuardSetupState,
  ReachabilityResult,
  SetupStage,
  SunshineVerificationResult,
  VastWalletSummary,
  DisplayModeSpec,
  InstanceDisplayStatus,
  ApplyDisplayModeResult,
  LaunchLibraryResponse,
  RuntimeStatus,
  LaunchSoftwareJob,
  SoftwareArtworkResult,
  IgdbCredentialsUpdate,
  OfferCountryAvailability,
  SystemHealthReport,
  DiagnosticReportResponse,
  CloudflareTurnSettingsResponse,
  CloudflareTurnSettingsUpdate,
  CloudflareTurnTestResult,
  ConnectionPreference,
  InstanceConnectionStatusResponse,
} from "./types";

export async function confirmAppExit(): Promise<void> {
  return invokeSafe<void>("confirm_app_exit");
}

export async function quitWithoutStoppingRentals(): Promise<void> {
  return invokeSafe<void>("quit_without_stopping_rentals");
}

export async function cancelAppQuit(): Promise<void> {
  return invokeSafe<void>("cancel_app_quit");
}

export async function appQuitDialogReady(): Promise<boolean> {
  return invokeSafe<boolean>("app_quit_dialog_ready");
}

export async function takeAppQuitRequest(): Promise<boolean> {
  return invokeSafe<boolean>("take_app_quit_request");
}

export async function getAppState(): Promise<PersistedAppState> {
  const state = await invokeSafe<PersistedAppState>("get_app_state");
  return { ...state, feedbackProgram: normalizeFeedbackProgram(state.feedbackProgram) };
}

export async function applyInstanceDesktopPassword(instanceId: number): Promise<void> {
  return invokeSafe<void>("apply_instance_desktop_password", { instanceId });
}

export async function getSpendSummary(): Promise<SpendSummary> {
  return invokeSafe<SpendSummary>("get_spend_summary");
}

export async function getPendingSpendAlerts(): Promise<SpendAlert[]> {
  return invokeSafe<SpendAlert[]>("get_pending_spend_alerts");
}

export async function acknowledgeSpendAlert(id: string): Promise<void> {
  return invokeSafe<void>("acknowledge_spend_alert", { id });
}

export async function updateBudgetSettings(settings: BudgetSettings): Promise<SpendSummary> {
  return invokeSafe<SpendSummary>("update_budget_settings", { settings });
}

export async function subscribeSpendUpdates(
  callback: (summary: SpendSummary) => void,
): Promise<() => void> {
  const unlisten = await listen<SpendSummary>("spend:updated", ({ payload }) => callback(payload));
  return () => unlisten();
}

export async function subscribeSpendAlerts(
  callback: (alert: SpendAlert) => void,
): Promise<() => void> {
  const unlisten = await listen<SpendAlert>("spend:alert", ({ payload }) => callback(payload));
  return () => unlisten();
}

export async function getAutoShutdownSettings(): Promise<AutoShutdownState> {
  return invokeSafe<AutoShutdownState>("get_auto_shutdown_settings");
}

export async function saveAutoShutdownSettings(
  settings: AutoShutdownSettings,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("save_auto_shutdown_settings", {
    settings,
  });
}

export async function getInstanceAutoShutdownStatus(
  instanceId: number,
): Promise<LifecycleAgentStatus> {
  return invokeSafe<LifecycleAgentStatus>("get_instance_auto_shutdown_status", {
    instanceId,
  });
}

export async function completeOnboarding(
  payload: OnboardingPayload,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("complete_onboarding", { payload });
}

export async function refreshIpLocation(): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("refresh_ip_location");
}

export async function setManualLocation(
  payload: ManualLocationInput,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("set_manual_location", { payload });
}

export async function setOsLocation(
  payload: ManualLocationInput,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("set_os_location", { payload });
}

export async function searchOffers(
  page = 1,
  pageSize = 24,
): Promise<OfferSearchPage> {
  return invokeSafe<OfferSearchPage>("search_offers", { page, pageSize });
}

export async function listAvailableOfferCountries(): Promise<
  OfferCountryAvailability[]
> {
  return invokeSafe<OfferCountryAvailability[]>("list_available_offer_countries");
}

export async function selectOffer(
  candidateKey: string,
  storageGb: number,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("select_offer", { candidateKey, storageGb });
}

export async function startPlayFlow(): Promise<void> {
  await invokeSafe<void>("start_play_flow");
}

export async function stopProvisioningAfterCurrentStage(): Promise<void> {
  await invokeSafe<void>("stop_provisioning_after_current_stage");
}

export async function resumeProvisioningExistingInstance(
  instanceId: number,
): Promise<string> {
  return invokeSafe<string>("resume_provisioning_existing_instance", {
    instanceId,
  });
}

export async function startPlayExistingInstance(
  instanceId: number,
): Promise<string> {
  return invokeSafe<string>("start_play_existing_instance", { instanceId });
}

export interface RemoteTerminalSession {
  sessionId: string;
  sshUser: string;
  sshHost: string;
  sshPort: number;
}

export async function openRemoteTerminal(
  instanceId: number,
): Promise<RemoteTerminalSession> {
  return invokeSafe<RemoteTerminalSession>("open_remote_terminal", { instanceId });
}

export async function writeRemoteTerminal(sessionId: string, input: string): Promise<void> {
  await invokeSafe("write_remote_terminal", { sessionId, input });
}

export async function resizeRemoteTerminal(
  sessionId: string,
  rows: number,
  cols: number,
): Promise<void> {
  await invokeSafe("resize_remote_terminal", { sessionId, rows, cols });
}

export async function closeRemoteTerminal(sessionId: string): Promise<void> {
  await invokeSafe("close_remote_terminal", { sessionId });
}

export async function uploadPathsToInstance(
  instanceId: number,
  localPaths: string[],
  destination?: string,
): Promise<DirectUploadResult> {
  return invokeSafe<DirectUploadResult>("upload_paths_to_instance", {
    instanceId,
    localPaths,
    destination: destination?.trim() || null,
  });
}

export interface RemoteFolderListing {
  path: string;
  homePath: string;
  folders: string[];
}

export async function listRemoteUploadFolders(
  instanceId: number,
  path?: string,
): Promise<RemoteFolderListing> {
  return invokeSafe<RemoteFolderListing>("list_remote_upload_folders", {
    instanceId,
    path: path || null,
  });
}

export async function subscribeDirectUploadProgress(
  callback: (event: DirectUploadProgressEvent) => void,
): Promise<() => void> {
  return listen<DirectUploadProgressEvent>("direct-upload:progress", ({ payload }) => {
    callback(payload);
  });
}

export async function getInstanceRuntimeStatus(instanceId: number): Promise<RuntimeStatus> {
  return invokeSafe<RuntimeStatus>("get_instance_runtime_status", { instanceId });
}

export async function instanceRuntimeAction(instanceId: number, action: string, file?: string, appId?: string, artifactSha256?: string): Promise<unknown> {
  return invokeSafe<unknown>("instance_runtime_action", { instanceId, action, file, appId, artifactSha256 });
}

const catalogReads = new Map<string, {
  registration: Promise<void>;
  result: Promise<LaunchLibraryResponse>;
  cancel: () => void;
}>();
const MAX_CATALOG_READS = 128;

export async function getInstanceLaunchLibrary(
  instanceId: number,
  requestId?: string,
): Promise<LaunchLibraryResponse> {
  if (!requestId) {
    return invokeSafe<LaunchLibraryResponse>("get_instance_launch_library", { instanceId });
  }
  if (catalogReads.has(requestId) || catalogReads.size >= MAX_CATALOG_READS) {
    throw new Error("Too many or duplicate catalog requests.");
  }
  let cancelled = false;
  const registration = invokeSafe<void>("register_instance_launch_library_read", { requestId });
  const result = registration.then(() => {
    if (cancelled) throw new Error("Catalog request cancelled.");
    return invokeSafe<LaunchLibraryResponse>(
      "get_instance_launch_library_for_request", { instanceId, requestId },
    );
  });
  const request = { registration, result, cancel: () => { cancelled = true; } };
  catalogReads.set(requestId, request);
  try {
    return await result;
  } finally {
    if (catalogReads.get(requestId) === request) {
      catalogReads.delete(requestId);
    }
  }
}

export async function cancelInstanceLaunchLibraryRead(requestId: string): Promise<void> {
  const request = catalogReads.get(requestId);
  if (!request) return;
  request.cancel();
  // Never let cancel overtake registration. An early cancel skips the read;
  // after dispatch, native claim and cancel are serialized against the same ID.
  try {
    await request.registration;
    await invokeSafe<void>("cancel_instance_launch_library_read", { requestId });
  } finally {
    // Even if cancellation IPC fails, wait for the bounded read's cleanup before
    // a superseding read competes for its worker slot.
    await request.result.then(() => undefined, () => undefined);
  }
}

export async function launchInstanceSoftware(
  instanceId: number,
  appId: string,
): Promise<LaunchSoftwareJob> {
  return invokeSafe<LaunchSoftwareJob>("launch_instance_software", {
    instanceId,
    appId,
  });
}

export function restoreInstanceSoftware(
  instanceId: number,
  appId: string,
  bundleId: string,
  profileId: string,
): Promise<LaunchSoftwareJob> {
  return invokeSafe<LaunchSoftwareJob>("restore_instance_software", {
    instanceId, appId, bundleId, profileId,
  });
}

export async function getLaunchInstanceSoftwareJob(
  jobId: string,
): Promise<LaunchSoftwareJob> {
  return invokeSafe<LaunchSoftwareJob>("get_launch_instance_software_job", {
    jobId,
  });
}

export async function getSoftwareArtwork(
  name: string,
): Promise<SoftwareArtworkResult> {
  return invokeSafe<SoftwareArtworkResult>("get_software_artwork", { name });
}

export async function updateIgdbCredentials(
  payload: IgdbCredentialsUpdate,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("update_igdb_credentials", { payload });
}


export async function setupWireguardClient(): Promise<string> {
  return invokeSafe<string>("setup_wireguard_client");
}

export async function reconnectLocalWireguardClientQuick(): Promise<string> {
  return invokeSafe<string>("reconnect_local_wireguard_client_quick");
}

export async function setupWireguardAppHandoff(): Promise<PostWireGuardSetupState> {
  return invokeSafe<PostWireGuardSetupState>(
    "setup_wireguard_app_handoff_command",
  );
}

export async function verifyWireguard(): Promise<ReachabilityResult> {
  return invokeSafe<ReachabilityResult>("verify_wireguard");
}


export async function getSetupStatus(): Promise<PostWireGuardSetupState> {
  return invokeSafe<PostWireGuardSetupState>("get_setup_status_command");
}

export async function verifySunshine(): Promise<SunshineVerificationResult> {
  return invokeSafe<SunshineVerificationResult>("verify_sunshine");
}


export async function setupMoonlightSunshine(): Promise<PostWireGuardSetupState> {
  return invokeSafe<PostWireGuardSetupState>(
    "setup_moonlight_sunshine_command",
  );
}

export async function retrySetupStage(
  stage: SetupStage,
): Promise<PostWireGuardSetupState> {
  return invokeSafe<PostWireGuardSetupState>("retry_setup_stage_command", {
    stage,
  });
}

export async function startLocalSleepPrevention(): Promise<string> {
  return invokeSafe<string>("start_local_sleep_prevention");
}

export async function stopLocalSleepPrevention(): Promise<string> {
  return invokeSafe<string>("stop_local_sleep_prevention");
}

export async function getProvisioningLogs(): Promise<ProvisioningEvent[]> {
  return invokeSafe<ProvisioningEvent[]>("get_provisioning_logs");
}

export async function runSystemHealthCheck(): Promise<SystemHealthReport> {
  return invokeSafe<SystemHealthReport>("system_health_check");
}

export async function exportDiagnosticReport(input?: {
  reason?: string;
  frontendError?: string;
}): Promise<DiagnosticReportResponse> {
  return invokeSafe<DiagnosticReportResponse>("export_diagnostic_report", {
    input: input ?? null,
  });
}


export async function getRentedInstances(): Promise<RentedInstanceSummary[]> {
  return invokeSafe<RentedInstanceSummary[]>("get_rented_instances");
}

export async function setInstancePerformanceOverlay(instanceId: number, enabled: boolean): Promise<boolean> {
  return invokeSafe<boolean>("set_instance_performance_overlay", { instanceId, enabled });
}

export async function updateVastApiKey(
  apiKey: string,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("update_vast_api_key", { apiKey });
}


export async function getVastWalletSummary(): Promise<VastWalletSummary> {
  return invokeSafe<VastWalletSummary>("get_vast_wallet_summary");
}


export async function updatePlatformCredentials(
  payload: PlatformCredentialsUpdate,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("update_platform_credentials", {
    payload,
  });
}

export async function getCloudflareTurnSettings(): Promise<CloudflareTurnSettingsResponse> {
  return invokeSafe<CloudflareTurnSettingsResponse>("get_cloudflare_turn_settings");
}

export async function testCloudflareTurnSettings(
  payload: CloudflareTurnSettingsUpdate,
): Promise<CloudflareTurnTestResult> {
  return invokeSafe<CloudflareTurnTestResult>("test_cloudflare_turn_settings", { payload });
}

export async function saveCloudflareTurnSettings(
  payload: CloudflareTurnSettingsUpdate,
): Promise<CloudflareTurnSettingsResponse> {
  return invokeSafe<CloudflareTurnSettingsResponse>("save_cloudflare_turn_settings", { payload });
}

export async function clearCloudflareTurnSettings(): Promise<CloudflareTurnSettingsResponse> {
  return invokeSafe<CloudflareTurnSettingsResponse>("clear_cloudflare_turn_settings");
}

export async function getInstanceConnectionStatus(
  instanceId: number,
): Promise<InstanceConnectionStatusResponse> {
  return invokeSafe<InstanceConnectionStatusResponse>("get_instance_connection_status", {
    instanceId,
  });
}

export async function setInstanceConnectionPreference(
  instanceId: number,
  preference: ConnectionPreference,
): Promise<InstanceConnectionStatusResponse> {
  return invokeSafe<InstanceConnectionStatusResponse>("set_instance_connection_preference", {
    payload: { instanceId, preference },
  });
}

export async function repairInstanceConnection(
  instanceId: number,
): Promise<InstanceConnectionStatusResponse> {
  return invokeSafe<InstanceConnectionStatusResponse>("repair_instance_connection", {
    instanceId,
  });
}

export async function updateServerPreferences(
  payload: ServerPreferencesUpdate,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("update_server_preferences", {
    payload,
  });
}

export async function moonlightGetDecoderSelectionSupport(): Promise<MoonlightDecoderSelectionSupport> {
  return invokeSafe<MoonlightDecoderSelectionSupport>("moonlight_get_decoder_selection_support");
}

export async function updateMoonlightPreferences(
  payload: MoonlightPreferences,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("update_moonlight_preferences", {
    payload,
  });
}

export async function setInstanceMoonlightPipelineEnabled(
  instanceId: number,
  enabled: boolean,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("set_instance_moonlight_pipeline_enabled", {
    instanceId,
    enabled,
  });
}

export async function getInstanceMoonlightPipelineStatus(
  instanceId: number,
): Promise<EmbeddedMoonlightInstanceStatus> {
  return invokeSafe<EmbeddedMoonlightInstanceStatus>(
    "moonlight_get_instance_pipeline_status",
    { instanceId },
  );
}

export async function prepareInstanceMoonlightPairing(
  instanceId: number,
): Promise<MoonlightPairingSessionResponse> {
  return invokeSafe<MoonlightPairingSessionResponse>(
    "moonlight_prepare_instance_pairing",
    { instanceId },
  );
}

export async function completeInstanceMoonlightPairing(
  instanceId: number,
  sessionId: string,
): Promise<{ hostId: string; persisted: boolean }> {
  return invokeSafe<{ hostId: string; persisted: boolean }>(
    "moonlight_complete_instance_pairing",
    { instanceId, input: { sessionId } },
  );
}

export async function moonlightGetActiveInputMode(): Promise<
  "relative" | "absolute" | null
> {
  const response = await invokeSafe<{ mouseMode: "relative" | "absolute" | null }>(
    "moonlight_get_active_input_mode",
  );
  return response.mouseMode;
}

export async function moonlightStartInputCapture(
  mode: "relative" | "absolute",
): Promise<boolean> {
  return invokeSafe<boolean>("moonlight_start_input_capture", {
    input: { mode },
  });
}

export async function moonlightStopInputCapture(): Promise<boolean> {
  return invokeSafe<boolean>("moonlight_stop_input_capture");
}

export async function moonlightUpdateVideoGeometry(input: {
  left: number;
  top: number;
  width: number;
  height: number;
}): Promise<void> {
  await invokeSafe<void>("moonlight_update_video_geometry", {
    input: {
      left: input.left,
      top: input.top,
      width: input.width,
      height: input.height,
    },
  });
}

export async function moonlightActivateNativeMouseCapture(): Promise<boolean> {
  return invokeSafe<boolean>("moonlight_activate_native_mouse_capture");
}

export async function moonlightDeactivateNativeMouseCapture(): Promise<boolean> {
  return invokeSafe<boolean>("moonlight_deactivate_native_mouse_capture");
}

export async function moonlightDisconnectStream(): Promise<{
  state: string;
}> {
  return invokeSafe<{ state: string }>("moonlight_disconnect_stream");
}

export interface ClipboardTransferResponse {
  id: string;
  byteCount: number;
}

export async function moonlightSendClipboardToRemote(): Promise<ClipboardTransferResponse> {
  return invokeSafe<ClipboardTransferResponse>("moonlight_send_clipboard_to_remote");
}

export async function moonlightGetClipboardFromRemote(): Promise<ClipboardTransferResponse> {
  return invokeSafe<ClipboardTransferResponse>("moonlight_get_clipboard_from_remote");
}

export async function moonlightSendRelativeMouse(input: {
  deltaX: number;
  deltaY: number;
}): Promise<void> {
  await invokeSafe<void>("moonlight_send_relative_mouse", {
    input: {
      delta_x: input.deltaX,
      delta_y: input.deltaY,
    },
  });
}

export async function moonlightSendAbsoluteMouse(input: {
  x: number;
  y: number;
  referenceWidth: number;
  referenceHeight: number;
}): Promise<void> {
  await invokeSafe<void>("moonlight_send_absolute_mouse", {
    input: {
      x: input.x,
      y: input.y,
      reference_width: input.referenceWidth,
      reference_height: input.referenceHeight,
    },
  });
}

export async function moonlightSendMouseButton(input: {
  button: number;
  pressed: boolean;
}): Promise<void> {
  await invokeSafe<void>("moonlight_send_mouse_button", {
    input: {
      button: input.button,
      pressed: input.pressed,
    },
  });
}

export async function moonlightSendKeyboard(input: {
  virtualKey: number;
  pressed: boolean;
  modifiers: number;
}): Promise<void> {
  await invokeSafe<void>("moonlight_send_keyboard", {
    input: {
      virtual_key: input.virtualKey,
      pressed: input.pressed,
      modifiers: input.modifiers,
    },
  });
}

export async function moonlightGetInputDebugState(): Promise<{
  captureActive: boolean;
  captureMode: number;
  captureRequests: number;
  nativeMouseMoves: number;
  nativeMouseDowns: number;
  nativeMouseUps: number;
  nativeKeys: number;
  rustRelativeCallbacks: number;
  rustAbsoluteCallbacks: number;
  rustButtonCallbacks: number;
  rustKeyCallbacks: number;
  relativeSendAttempts: number;
  absoluteSendAttempts: number;
  buttonSendAttempts: number;
  keySendAttempts: number;
  scrollSendAttempts: number;
  sendErrors: number;
}> {
  return invokeSafe("moonlight_get_input_debug_state");
}

export async function moonlightGetSessionState(): Promise<{
  state: string;
}> {
  return invokeSafe<{ state: string }>("moonlight_get_session_state");
}

export async function getNetworkMonitorState(): Promise<Record<string, unknown> | null> {
  return invokeSafe<Record<string, unknown> | null>("network_monitor_get_state");
}

export async function moonlightGetHostLatencyPreferences(
  hostId: string,
): Promise<MoonlightHostLatencyPreferencesResponse> {
  return invokeSafe<MoonlightHostLatencyPreferencesResponse>(
    "moonlight_get_host_latency_preferences",
    { hostId },
  );
}

export async function moonlightUpdateHostLatencyPreferences(
  hostId: string,
  latency: Partial<NolandLatencyConfig>,
): Promise<MoonlightHostLatencyPreferencesResponse> {
  return invokeSafe<MoonlightHostLatencyPreferencesResponse>(
    "moonlight_update_host_latency_preferences",
    { hostId, latency },
  );
}

export async function regenerateEdid(payload: {
  mode: "auto_detect" | "mac_hardware" | "manual";
  refreshRateHz: number;
}): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("regenerate_edid", { payload });
}

export async function updateSshCredentials(
  payload: SshCredentialsUpdate,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("update_ssh_credentials", { payload });
}

export async function subscribeProvisioningEvents(
  callback: (event: ProvisioningEvent) => void,
): Promise<() => void> {
  const unlisten = await listen<ProvisioningEvent>(
    "orchestration:progress",
    ({ payload }) => {
      callback(payload);
    },
  );

  return () => {
    unlisten();
  };
}

export async function getSharedStorageSettings(): Promise<SharedStorageSettingsResponse> {
  return invokeSafe<SharedStorageSettingsResponse>(
    "get_shared_storage_settings",
  );
}

export async function saveSharedStorageSettings(
  payload: SharedStorageSettingsUpdate,
): Promise<PersistedAppState> {
  return invokeSafe<PersistedAppState>("save_shared_storage_settings", {
    payload,
  });
}

export async function testSharedStorageConfig(): Promise<string> {
  return invokeSafe<string>("test_shared_storage_config");
}

export async function listStorageProviders(): Promise<ProviderDefinition[]> {
  return invokeSafe<ProviderDefinition[]>("list_storage_providers");
}

export async function saveStaticProviderCredentials(
  provider: string,
  credentialsJson: string,
  bucket: string | null,
  prefix: string | null,
  displayName: string,
): Promise<SharedStorageProfile> {
  return invokeSafe<SharedStorageProfile>("save_static_provider_credentials", {
    provider,
    credentialsJson,
    bucket,
    prefix,
    displayName,
  });
}

// Use a distinct invoke: an older desktop binary must not fall back to a write-capable probe.
export async function transferStorageConnections(passphrase: string, token?: string): Promise<number> {
  return invokeSafe<number>("transfer_storage_connections", { passphrase, token });
}

export async function checkSharedStorageBucketAccess(profileId: string): Promise<string | null> {
  return invokeSafe<string | null>("check_shared_storage_bucket_access", { profileId });
}

export async function testSharedStorageConnection(
  profileId: string,
  prepareDestination = false,
): Promise<SharedStorageTestResult> {
  return invokeSafe<SharedStorageTestResult>("test_shared_storage_connection", {
    profileId,
    prepareDestination,
  });
}

export async function getSharedStorageProfiles(): Promise<ProfileReference[]> {
  return invokeSafe<ProfileReference[]>("get_shared_storage_profiles");
}

export async function setActiveSharedStorageProfile(
  profileId: string,
): Promise<void> {
  return invokeSafe<void>("set_active_shared_storage_profile", { profileId });
}

export async function disconnectSharedStorageProfile(
  profileId: string,
): Promise<void> {
  return invokeSafe<void>("disconnect_shared_storage_profile", { profileId });
}

export interface OAuthBeginResponse {
  sessionId: string;
  authorizationUrl: string;
  providerLabel: string;
}

export interface OAuthCompleteResponse {
  profile: SharedStorageProfile;
  accountEmail: string | null;
}

export async function beginOauthAuthorization(
  provider: string,
  displayName: string,
  clientId: string,
  clientSecret: string | null,
  providerFieldsJson?: string | null,
): Promise<OAuthBeginResponse> {
  return invokeSafe<OAuthBeginResponse>("begin_oauth_authorization", {
    provider,
    displayName,
    clientId,
    clientSecret,
    providerFieldsJson: providerFieldsJson ?? null,
    locale: getActiveLocale(),
  });
}

export async function cancelOauthAuthorization(sessionId: string): Promise<void> {
  return invokeSafe<void>("cancel_oauth_authorization", { sessionId });
}

export async function completeOauthAuthorization(
  sessionId: string,
): Promise<OAuthCompleteResponse> {
  return invokeSafe<OAuthCompleteResponse>("complete_oauth_authorization", {
    sessionId,
  });
}

export async function triggerInstanceBackup(): Promise<BackupStatusResponse> {
  return invokeSafe<BackupStatusResponse>("trigger_instance_backup");
}

export async function triggerInstanceBackupFor(
  instanceId: number,
): Promise<BackupStatusResponse> {
  return invokeSafe<BackupStatusResponse>("trigger_instance_backup_for", {
    instanceId,
  });
}

export async function syncInstanceFromSharedStorage(
  instanceId: number,
): Promise<string> {
  return invokeSafe<string>("sync_instance_from_shared_storage", {
    instanceId,
  });
}

export async function listInstanceSharedStorageObjects(instanceId: number) {
  return invokeSafe<SharedStorageObjectEntry[]>(
    "list_instance_shared_storage_objects",
    { instanceId },
  );
}

export async function getInstanceStorageBrowseSnapshot(
  instanceId: number,
  target: SharedStorageBrowseTarget,
  refresh = false,
  pickerOnly = false,
): Promise<SharedStorageBrowseSnapshot> {
  return invokeSafe<SharedStorageBrowseSnapshot>("get_instance_storage_browse_snapshot", {
    instanceId, target, refresh, ...(pickerOnly ? { pickerOnly } : {}),
  });
}

export async function prepareInstanceStorageHelper(instanceId: number): Promise<void> {
  return invokeSafe<void>("prepare_instance_storage_helper", { instanceId });
}

export async function syncInstanceFromSharedStorageSelected(
  instanceId: number,
  selectedPaths: string[],
  persistAnalytics = false,
): Promise<string> {
  return invokeSafe<string>("sync_instance_from_shared_storage_selected", {
    instanceId,
    payload: { selectedPaths, persistAnalytics },
  });
}

export async function listInstanceExportableStorageObjects(instanceId: number) {
  return invokeSafe<SharedStorageObjectEntry[]>(
    "list_instance_exportable_storage_objects",
    { instanceId },
  );
}

export interface StorageDeletionPreview {
  planId: string;
  target: "remote_pc" | "cloud";
  names: string[];
  items: number;
  bytes: number;
  skipped: number;
  retainsSharedPacks: boolean;
  fullDeletion?: boolean;
  physicalBytes?: number;
  packCount?: number;
  dependentBundles?: number;
  samplePaths: string[];
}

export async function prepareStorageDeletion(instanceId: number, target: StorageDeletionPreview["target"], selectedPaths: string[]) {
  return invokeSafe<StorageDeletionPreview>("prepare_storage_deletion", { instanceId, target, selectedPaths });
}

export async function confirmStorageDeletion(instanceId: number, preview: StorageDeletionPreview) {
  return invokeSafe<unknown>("confirm_storage_deletion", { instanceId, target: preview.target, planId: preview.planId });
}

export async function subscribeSharedStorageRestoreCompleted(
  callback: (event: SharedStorageRestoreCompletedEvent) => void,
): Promise<() => void> {
  const unlisten = await listen<SharedStorageRestoreCompletedEvent>(
    "shared-storage:restore-completed",
    ({ payload }) => {
      callback(payload);
    },
  );
  return () => {
    unlisten();
  };
}

export async function subscribeSharedStorageProgress(
  callback: (event: SharedStorageProgressEvent) => void,
): Promise<() => void> {
  const unlisten = await listen<SharedStorageProgressEvent>(
    "shared-storage:progress",
    ({ payload }) => {
      callback(payload);
    },
  );
  return () => {
    unlisten();
  };
}

export async function cancelSharedStorageOperation(
  instanceId: number,
  operationId?: string | null,
): Promise<string> {
  return invokeSafe<string>("cancel_shared_storage_operation", { instanceId, operationId });
}

export async function saveInstanceToSharedStorageSelected(
  instanceId: number,
  selectedPaths: string[],
  persistAnalytics = false,
): Promise<string> {
  return invokeSafe<string>("save_instance_to_shared_storage_selected", {
    instanceId,
    payload: { selectedPaths, persistAnalytics },
  });
}

export async function getInstanceBackupStatus(): Promise<SharedStorageInstanceStatus> {
  return invokeSafe<SharedStorageInstanceStatus>("get_instance_backup_status");
}

export async function setupInstanceBackupSchedule(): Promise<string> {
  return invokeSafe<string>("setup_instance_backup_schedule");
}

export async function removeInstanceBackupSchedule(): Promise<string> {
  return invokeSafe<string>("remove_instance_backup_schedule");
}

export async function getInstanceSunshineSettings(
  instanceId: number,
  sunshineUsername: string,
  sunshinePassword: string,
): Promise<SunshineSettingsResponse> {
  return invokeSafe<SunshineSettingsResponse>(
    "get_instance_sunshine_settings",
    {
      instanceId,
      sunshineUsername,
      sunshinePassword,
    },
  );
}

export async function updateInstanceSunshineSettings(
  instanceId: number,
  settings: Record<string, unknown>,
  sunshineUsername: string,
  sunshinePassword: string,
): Promise<void> {
  return invokeSafe<void>("update_instance_sunshine_settings", {
    instanceId,
    settings,
    sunshineUsername,
    sunshinePassword,
  });
}

export async function resetInstanceSunshineSettings(
  instanceId: number,
  sunshineUsername: string,
  sunshinePassword: string,
): Promise<void> {
  return invokeSafe<void>("reset_instance_sunshine_settings", {
    instanceId,
    sunshineUsername,
    sunshinePassword,
  });
}



export async function getInstanceDisplayStatus(
  instanceId: number,
): Promise<InstanceDisplayStatus> {
  return invokeSafe<InstanceDisplayStatus>("get_instance_display_status", {
    instanceId,
  });
}

export async function applyInstanceDisplayMode(
  instanceId: number,
  mode: DisplayModeSpec,
): Promise<ApplyDisplayModeResult> {
  return invokeSafe<ApplyDisplayModeResult>("apply_instance_display_mode", {
    instanceId,
    mode,
  });
}

export async function rebootInstanceServices(
  instanceId: number,
): Promise<string> {
  return invokeSafe<string>("reboot_instance_services", { instanceId });
}


export async function destroyInstance(instanceId: number): Promise<void> {
  return invokeSafe<void>("destroy_instance", { instanceId });
}



export async function getInstanceMicConfig(
  instanceId: number,
): Promise<InstanceMicConfig> {
  return invokeSafe<InstanceMicConfig>("get_instance_mic_config", {
    instanceId,
  });
}

export async function updateInstanceMicSettings(
  instanceId: number,
  payload: MicSettingsUpdate,
): Promise<InstanceMicConfig> {
  return invokeSafe<InstanceMicConfig>("update_instance_mic_settings", {
    instanceId,
    payload,
  });
}

export async function enableInstanceMic(
  instanceId: number,
  qualityProfile?: MicQualityProfile,
): Promise<MicSessionResponse> {
  return invokeSafe<MicSessionResponse>("enable_instance_mic", {
    instanceId,
    qualityProfile,
  });
}

export async function disableInstanceMic(instanceId: number): Promise<void> {
  return invokeSafe<void>("disable_instance_mic", { instanceId });
}

export async function reconnectInstanceMic(
  instanceId: number,
): Promise<MicSessionResponse> {
  return invokeSafe<MicSessionResponse>("reconnect_instance_mic", {
    instanceId,
  });
}

export async function muteInstanceMic(instanceId: number): Promise<void> {
  return invokeSafe<void>("mute_instance_mic", { instanceId });
}

export async function unmuteInstanceMic(instanceId: number): Promise<void> {
  return invokeSafe<void>("unmute_instance_mic", { instanceId });
}

export async function getInstanceMicMetrics(
  instanceId: number,
): Promise<MicSidecarMetrics> {
  return invokeSafe<MicSidecarMetrics>("get_instance_mic_metrics", {
    instanceId,
  });
}

export async function recreateInstanceMicDevice(
  instanceId: number,
): Promise<void> {
  return invokeSafe<void>("recreate_instance_mic_device", { instanceId });
}

export async function getInstanceMicStatus(
  instanceId: number,
): Promise<InstanceMicRuntimeStatus> {
  return invokeSafe<InstanceMicRuntimeStatus>("get_instance_mic_status", {
    instanceId,
  });
}

let microphoneListCache:
  | { fetchedAt: number; devices: MicrophoneDevice[] }
  | null = null;
let microphoneListInFlight: Promise<MicrophoneDevice[]> | null = null;
const microphoneListTimeoutMs = 12_000;

function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  message: string,
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(() => {
      reject(new Error(message));
    }, timeoutMs);

    promise.then(
      (value) => {
        window.clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        window.clearTimeout(timer);
        reject(error);
      },
    );
  });
}

export async function listMicrophones(
  options?: { forceRefresh?: boolean },
): Promise<MicrophoneDevice[]> {
  const forceRefresh = options?.forceRefresh ?? false;
  const now = Date.now();
  const cacheTtlMs = 30_000;

  if (
    !forceRefresh &&
    microphoneListCache &&
    now - microphoneListCache.fetchedAt < cacheTtlMs
  ) {
    return microphoneListCache.devices;
  }

  if (!forceRefresh && microphoneListInFlight) {
    return microphoneListInFlight;
  }

  const request = withTimeout(
    invokeSafe<MicrophoneDevice[]>("list_microphones"),
    microphoneListTimeoutMs,
    translate("error.microphones.timeout"),
  )
    .then((devices) => {
      microphoneListCache = { fetchedAt: Date.now(), devices };
      return devices;
    })
    .finally(() => {
      if (microphoneListInFlight === request) {
        microphoneListInFlight = null;
      }
    });

  microphoneListInFlight = request;
  return request;
}

export interface StateAgentIndexRefreshResult {
  appsReconciled: number;
  pathsReconciled: number;
  excludedFlagsCleared: number;
  processedEvents: number;
  lossStateCleared: boolean;
}

interface RawStateAgentIndexRefreshResult {
  apps_reconciled: number;
  paths_reconciled: number;
  excluded_flags_cleared: number;
  processed_events: number;
  loss_state_cleared: boolean;
}

export async function refreshStateAgentIndex(
  instanceId: number,
): Promise<StateAgentIndexRefreshResult> {
  const result = await invokeSafe<RawStateAgentIndexRefreshResult>(
    "refresh_state_agent_index",
    { instanceId },
  );
  return {
    appsReconciled: result.apps_reconciled,
    pathsReconciled: result.paths_reconciled,
    excludedFlagsCleared: result.excluded_flags_cleared,
    processedEvents: result.processed_events,
    lossStateCleared: result.loss_state_cleared,
  };
}
