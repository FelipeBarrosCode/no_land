import type { FeedbackProgramState } from "./feedbackTypes";

export type LocationSource = "os" | "ip" | "manual";

export type OrchestrationState =
  | "Idle"
  | "Onboarding"
  | "SelectingServer"
  | "ServerSelected"
  | "GeneratingSshKey"
  | "UploadingSshKeyToVast"
  | "CreatingInstance"
  | "WaitingForInstance"
  | "VerifyingReservation"
  | "ConnectingSsh"
  | "ConfiguringRemote"
  | "ConfiguringWireGuard"
  | "ConfiguringSunshine"
  | "ConfiguringNvidiaHeadless"
  | "WireGuardConfigGenerated"
  | "WireGuardAppHandoffStarted"
  | "WireGuardWaitingForImport"
  | "WireGuardWaitingForActivation"
  | "WireGuardVerifying"
  | "WireGuardConnected"
  | "MoonlightSunshineReadyToSetup"
  | "SunshineCredentialsConfiguring"
  | "SunshineVerifying"
  | "MoonlightDetecting"
  | "MoonlightPairingStarted"
  | "MoonlightPinReceived"
  | "SunshinePinSubmitting"
  | "MoonlightSunshinePaired"
  | "ConfiguringMoonlight"
  | "AwaitingPairPin"
  | "Pairing"
  | "Ready"
  | "Error";

export type SetupStage =
  | "pre_wireguard_existing_flow"
  | "wireguard_config_generated"
  | "wireguard_app_handoff_started"
  | "wireguard_waiting_for_import"
  | "wireguard_waiting_for_activation"
  | "wireguard_verifying"
  | "wireguard_connected"
  | "moonlight_sunshine_ready_to_setup"
  | "sunshine_credentials_configuring"
  | "sunshine_verifying"
  | "moonlight_detecting"
  | "moonlight_pairing_started"
  | "moonlight_pin_received"
  | "sunshine_pin_submitting"
  | "moonlight_sunshine_paired"
  | "setup_complete"
  | "failed";

export type WireGuardSetupMode = "embedded_gotatun";

export type WireGuardSetupStatus =
  | "not_started"
  | "config_generated"
  | "app_handoff_started"
  | "waiting_for_user_import"
  | "waiting_for_user_activation"
  | "verifying"
  | "connected"
  | "failed";

export interface SetupErrorState {
  code: string;
  message: string;
  stage: SetupStage;
  retryable: boolean;
  details: string | null;
}

export interface PostWireGuardSetupState {
  stage: SetupStage;
  wireguardSetupMode: WireGuardSetupMode;
  wireguardSetupStatus: WireGuardSetupStatus;
  currentInstanceId: number | null;
  wireguardExportPath: string;
  wireguardConfig: string;
  wireguardVerifiedHost: string;
  wireguardReachablePorts: number[];
  sunshineUsername: string;
  moonlightHost: string;
  moonlightInstalled: boolean;
  paired: boolean;
  setupComplete: boolean;
  lastError: SetupErrorState | null;
}

export type ConnectionProvider = "wireguard";

export type ConnectionPreference = "auto" | "direct" | "cloudflare_turn";
export type TransportKind = "direct" | "cloudflare_turn";
export type PathAvailability =
  | "unknown"
  | "preparing"
  | "ready"
  | "degraded"
  | "unavailable";
export type TransitionPhase =
  | "idle"
  | "validating_target"
  | "applying_endpoint"
  | "validating_tunnel"
  | "committing"
  | "rolling_back"
  | "completed"
  | "failed";
export type EvaluationReason =
  | "relay_lower_latency"
  | "relay_more_stable"
  | "relay_wins_both"
  | "direct_lower_latency"
  | "direct_more_stable"
  | "direct_wins_both"
  | "paths_equivalent"
  | "insufficient_samples"
  | "direct_unavailable"
  | "relay_unavailable"
  | "manual_preference"
  | "emergency_failover";

export interface NetworkEndpoint {
  host: string;
  port: number;
}

export interface PathMetrics {
  sampleCount: number;
  sentCount: number;
  receivedCount: number;
  lostCount: number;
  sampleAgeMs: number;
  medianRttMs: number | null;
  p95RttMs: number | null;
  p99RttMs: number | null;
  jitterMs: number;
  lossPercent: number;
  spikePercent: number;
  reorderingPercent: number | null;
}

export interface PathEvaluation {
  metrics: PathMetrics;
  stabilityPenalty: number;
  confidence: number;
  scoreable: boolean;
}

export interface ConnectionEvaluation {
  evaluationId: string;
  policyVersion: string;
  evaluatedAt: string;
  selected: TransportKind | null;
  reason: EvaluationReason;
  direct: PathEvaluation;
  cloudflareTurn: PathEvaluation;
  comparison: {
    latencyAdvantage: number;
    stabilityAdvantage: number;
    latencyWeight: number;
    stabilityWeight: number;
    confidence: number;
    turnAdvantage: number;
  };
}

export interface ConnectionNetworkError {
  code: string;
  message: string;
  retryable: boolean;
  transport: TransportKind | null;
  transitionId: string | null;
  details: string | null;
}

export interface ConnectionTransition {
  transitionId: string;
  requestedTransport: TransportKind;
  previousTransport: TransportKind | null;
  effectiveTransport: TransportKind | null;
  phase: TransitionPhase;
  startedAt: string;
  completedAt: string | null;
  error: ConnectionNetworkError | null;
}

export interface InstanceNetworkState {
  schemaVersion: number;
  clientRevision: number;
  updatedAt: string | null;
  preference: ConnectionPreference;
  activeTransport: TransportKind | null;
  fallbackReason: EvaluationReason | null;
  direct: {
    endpoint: NetworkEndpoint | null;
    probeEndpoint: NetworkEndpoint | null;
    effectiveMtu: number | null;
    availability: PathAvailability;
  };
  cloudflareTurn: {
    enabled: boolean;
    credentialRef: string | null;
    relayEndpoint: NetworkEndpoint | null;
    allocationGeneration: number;
    allocationExpiresAt: string | null;
    credentialExpiresAt: string | null;
    effectiveMtu: number | null;
    availability: PathAvailability;
  };
  lastEvaluation: ConnectionEvaluation | null;
  lastTransition: ConnectionTransition | null;
  connectionProfile: {
    schemaVersion: number;
    instanceId: string;
    profileRevision: number;
    transitionId: string;
    desiredTransport: TransportKind;
    endpoint: NetworkEndpoint;
    allocationGeneration: number | null;
    innerMtu: number;
    packetLimits: {
      forwardPayloadCeiling: number | null;
      reversePayloadCeiling: number | null;
      verifiedInnerMtu: number | null;
      observedClientMtu: number | null;
      observedHostMtu: number | null;
      confidence: number;
      measurementMethod: string;
    };
    requestedMediaPacketSize: number | null;
    mediaSessionGeneration: number | null;
    createdAt: string;
  } | null;
}

// Nested relay diagnostics retain the Rust supervisor's snake_case wire names.
export interface DockerRelayMediaCounters {
  local_udp_received: number;
  quic_datagrams_queued: number;
  quic_datagrams_received: number;
  local_udp_sent: number;
  oversize_drops: number;
  invalid_media_drops: number;
  unowned_peer_drops: number;
  no_local_peer_drops: number;
  local_send_timeout_drops: number;
  local_send_error_drops: number;
  local_receive_refused: number;
  quic_too_large_drops: number;
  quic_send_errors: number;
  send_queue_pressure_events: number;
}

export interface DockerRelaySnapshot {
  version: number;
  sequence: number;
  elapsed_ms: number;
  state: "starting" | "active" | "stopped" | "failed";
  failure: "session_failed" | "datagrams_unavailable" | "capacity_below_budget" | "lifetime_expired"
    | "turn_allocation_failed" | "turn_transport_failed" | "quic_setup_failed" | null;
  route?: "direct" | "cloudflare_turn";
  rtt_us: number | null;
  sampled_rtt_change_us: number | null;
  max_datagram_bytes: number | null;
  max_media_payload_bytes: number | null;
  required_datagram_bytes: number;
  gamestream_packet_ceiling: number;
  quic_path_udp_payload_mtu: number | null;
  quic_path_sent_packets: number;
  // Cumulative desktop outbound packets declared lost by QUIC, not video loss.
  quic_path_lost_packets: number;
  quic_path_lost_bytes: number;
  quic_path_congestion_events: number;
  quic_path_sent_pmtud_probes: number;
  quic_path_lost_pmtud_probes: number;
  media: DockerRelayMediaCounters;
}

export interface DockerRelaySessionDiagnostics {
  generation: string;
  running: boolean;
  sample_age_ms: number | null;
  issue: "missing" | "invalid" | "unsupported_version" | "read_timed_out" | "stale" | "helper_exited" | "lease_closed" | null;
  snapshot: DockerRelaySnapshot | null;
}

export interface InstanceConnectionStatusResponse {
  instanceId: number;
  network: InstanceNetworkState;
  manualTurnSwitchingEnabled: boolean;
  automaticSelectionEnabled: boolean;
  dockerPreference?: ConnectionPreference | null;
  dockerRelay?: DockerRelaySessionDiagnostics | null;
}

export interface CloudflareTurnSettingsState {
  enabled: boolean;
  credentialRef: string;
  lastValidatedAt: string | null;
  lastError: string | null;
}

export interface CloudflareTurnSettingsUpdate {
  enabled: boolean;
  keyId: string;
  apiToken: string;
}

export interface CloudflareTurnSettingsResponse {
  enabled: boolean;
  status: "disabled" | "valid" | "missing";
  keyIdHint: string | null;
  tokenSet: boolean;
  credentialRef: string;
  lastValidatedAt: string | null;
  lastError: string | null;
}

export interface CloudflareTurnTestResult {
  valid: boolean;
  udpUrls: string[];
  credentialExpiresAt: string;
}

export interface CredentialsState {
  appUsername: string;
  appPassword: string;
  vastApiKey: string;
  twitchClientId: string;
  twitchClientSecret: string;
}

export interface SshState {
  keyName: string;
  privateKeyPath: string;
  publicKeyPath: string;
  uploadedToVast: boolean;
  sshUsername: string;
  sshPassword: string;
}

export interface LocationState {
  source: LocationSource;
  city: string;
  region: string;
  country: string;
  latitude: number;
  longitude: number;
}

export interface ServerPreferences {
  minReliability: number;
  storageGb: number;
  templateHash: string;
  dockerTemplateHash: string;
  maxHourlyPrice: number;
  minHourlyPrice: number;
  requireVerified: boolean;
  requireDatacenter: boolean;
  includeOnDemand: boolean;
  includeInterruptible: boolean;
  includeReserved: boolean;
  requireStaticIp: boolean;
  requireAvx: boolean;
  minGpuCount: number;
  minGpuRamGb: number;
  minCpuCores: number;
  minInetDownMbps: number;
  minInetUpMbps: number;
  geolocationCountryCode: string;
}

export interface OfferCountryAvailability {
  code: string;
  offerCount: number;
}

export type ExecutionBackend = "kvm" | "docker";

export interface OfferSearchCoverage {
  executionBackend: ExecutionBackend;
  fetchedAt: string;
  countryCode: string | null;
  returnedRows: number;
  uniqueOffers: number;
  uniquePhysicalMachines: number;
  rowsWithoutMachineId: number;
  partitions: {
    category: string;
    limit: number;
    returnedRows: number | null;
    uniquePhysicalMachines: number | null;
    rowsWithoutMachineId: number | null;
    truncated: boolean;
    failed: boolean;
  }[];
}

export interface OfferSearchPage {
  offers: OfferCandidate[];
  coverage: OfferSearchCoverage;
  hasNextPage: boolean;
}

export interface OfferCandidate {
  id: number;
  candidateKey: string;
  executionBackend: ExecutionBackend;
  machineId: string | null;
  hostId: number | null;
  hostLabel: string;
  locationLabel: string;
  city: string;
  region: string;
  country: string;
  latitude: number;
  longitude: number;
  reliability: number;
  gpuName: string;
  gpuRamMb: number;
  gpuCount: number;
  cpuName: string;
  cpuCores: number;
  internetDownMbps: number;
  internetUpMbps: number;
  hourlyPrice: number;
  computeHourlyPrice: number;
  storageHourlyPrice: number;
  availableStorageGb: number;
  estimatedDistanceKm: number;
  score: number;
  timeRemainingHours: number;
  isVerified: boolean;
  isDatacenter: boolean;
  offerType: string;
  hasStaticIp: boolean;
  hasAvx: boolean;
}

export interface InstanceState {
  instanceId: number | null;
  executionBackend?: ExecutionBackend | null;
  machineId: string | null;
  feedbackSessionId?: string | null;
  feedbackJournalRef?: string | null;
  offerId: number | null;
  status: string;
  sshHost: string;
  sshPort: number;
  sshUser: string;
  sshCommand: string;
  hourlyPrice: number;
  computeHourlyPrice: number;
  storageHourlyPrice: number;
}

export interface WireGuardState {
  serverIp: string;
  clientIp: string;
  serverPublicKey: string;
  clientPublicKey: string;
  configPath: string;
  clientPrivateKeyFingerprint: string;
  clientPublicKeyFingerprint: string;
  serverPublicKeyFingerprint: string;
  endpointHost: string;
  endpointPort: number;
  lastRuntimeInterface: string;
}

export interface SunshineState {
  configured: boolean;
  headlessEdidBase64: string;
  edidMode: "auto_detect" | "mac_hardware" | "manual";
  edidRefreshRateHz: number;
  edidSourceLabel: string;
}

export interface MoonlightState {
  configured: boolean;
  hostAddress: string;
  sessionState: string;
  lastError: string | null;
}

export interface ProvisionedServerSteps {
  sshKeyReady: boolean;
  sshKeyUploadedToVast: boolean;
  instanceCreated: boolean;
  instanceReady: boolean;
  sshConnected: boolean;
  desktopPasswordConfigured?: boolean;
  nvidiaHeadlessConfigured: boolean;
  sunshineConfigured: boolean;
  lowLatencyAudioConfigured: boolean;
  micReceiverInstalled: boolean;
  wireguardConfigured: boolean;
  moonlightConfigured: boolean;
  awaitingPairPin: boolean;
  pairingCompleted: boolean;
}

export interface DisplayModeSpec {
  width: number;
  height: number;
  refreshMillihz: number;
}

export interface DisplayProfile {
  preferredMode: DisplayModeSpec;
  advertisedModes: DisplayModeSpec[];
  sourceLabel: string;
}

export interface RemoteDisplayState {
  desiredProfileHash: string;
  installedProfileHash: string;
  advertisedModes: DisplayModeSpec[];
  selectedMode: DisplayModeSpec | null;
  activeMode: DisplayModeSpec | null;
  outputName: string | null;
  appliedAt: string | null;
  lastApplyError: string | null;
}

export interface InstanceDisplayStatus {
  desiredProfile: DisplayProfile;
  desiredProfileHash: string;
  installedProfileHash: string;
  outputName: string | null;
  activeMode: DisplayModeSpec | null;
  selectedMode: DisplayModeSpec | null;
  availableModes?: DisplayModeSpec[];
  xorgActive: boolean;
  sunshineActive: boolean;
  profileUpdateRequired: boolean;
}

export interface ApplyDisplayModeResult {
  status: InstanceDisplayStatus;
  xorgRestarted: boolean;
}

export interface ProvisionedServerState {
  instanceId: number;
  executionBackend?: ExecutionBackend | null;
  machineId: string | null;
  feedbackSessionId?: string | null;
  feedbackJournalRef?: string | null;
  offerId: number | null;
  sshHost: string;
  sshPort: number;
  status: string;
  sshCommand: string;
  hourlyPrice: number;
  computeHourlyPrice: number;
  storageHourlyPrice: number;
  wireguardServerIp: string;
  wireguardClientIp: string;
  wireguardServerPublicKey: string;
  wireguardClientPublicKey: string;
  wireguardConfigPath: string;
  moonlightHostAddress: string;
  connectionProvider: ConnectionProvider;
  embeddedMoonlightPipelineEnabled: boolean;
  embeddedMoonlightHostId: string;
  embeddedMoonlightPaired: boolean;
  micDeviceId: string;
  micDeviceName: string;
  micQualityProfile: MicQualityProfile;
  micForwardingEnabled: boolean;
  micAutoConnect: boolean;
  display: RemoteDisplayState;
  network: InstanceNetworkState;
  dockerConnectionPreference?: ConnectionPreference;
  lastState: OrchestrationState;
  lastError: string | null;
  steps: ProvisionedServerSteps;
}

export interface MoonlightPreferences {
  bitrate: number;
  fps: number;
  refreshRateMode: string;
  width: number;
  height: number;
  displayOutput: string | null;
  aspectRatio: string | null;
  hostaudio: number;
  showperfoverlay: number;
  keepawake: number;
  framepacing: number;
  vsync: number;
  hdr: number;
  videocfg: number;
  videodec: number;
  yuv444: number;
  gameopts: number;
  gamepadmouse: number;
  detectnetblocking: number;
  showInputDebugHud: number;
}

export type MoonlightPacingMode =
  | "off"
  | "automatic"
  | "software"
  | "hardwareMultiple";

export type MoonlightFrameBufferMode =
  | "off"
  | "oneFrame"
  | "twoFrames"
  | "threeFrames";

export type MoonlightRemoteStreamMode =
  | "auto"
  | "forceRemote"
  | "forceLocal";

export interface NolandLatencyConfig {
  telemetryEnabled: boolean;
  adaptiveLateFrameDropEnabled: boolean;
  adaptivePacketSizeEnabled: boolean;
  decoderBackpressurePolicyEnabled: boolean;
  pacingMode: MoonlightPacingMode;
  frameBufferMode: MoonlightFrameBufferMode;
  autoReconnectOnUnexpectedTermination: boolean;
  remoteStreamMode: MoonlightRemoteStreamMode;
  remotePacketSize: number;
  lateFrameToleranceUs: number;
  vsyncEnabled: boolean;
}

export type MoonlightDecoderPreference = "automatic" | "software" | "hardware";

export interface MoonlightDecoderSelectionSupport {
  decoderSelectionSupported: boolean;
}

export interface MoonlightVideoPreferences {
  width: number;
  height: number;
  fps: number;
  bitrateKbps: number;
  codecPreference: Array<"h264" | "hevc" | "av1">;
  decoderPreference: MoonlightDecoderPreference;
  hdr: boolean;
  yuv444: boolean;
}

export interface MoonlightAudioPreferences {
  configuration: "stereo" | "surround51" | "surround71";
  playOnHost: boolean;
  targetBufferMs: number;
  maximumBufferMs: number;
}

export interface MoonlightHostLatencyPreferencesResponse {
  hostId: string;
  effective: {
    video: MoonlightVideoPreferences;
    audio: MoonlightAudioPreferences;
    latency: NolandLatencyConfig;
  };
  overrides: {
    video?: Partial<MoonlightVideoPreferences> | null;
    audio?: Partial<MoonlightAudioPreferences> | null;
    latency?: Partial<NolandLatencyConfig> | null;
  } | null;
}

export interface RentedInstanceSummary {
  executionBackend?: ExecutionBackend | null;
  performanceOverlayEnabled: boolean;
  instanceId: number;
  label: string;
  status: string;
  gpuName: string;
  sshHost: string;
  sshPort: number;
  publicIp: string;
  embeddedMoonlightPipelineEnabled: boolean;
  embeddedMoonlightSessionState?: string | null;
  embeddedMoonlightLastError?: string | null;
  embeddedMoonlightLastRuntimeEvent?: string | null;
  embeddedMoonlightRuntimeConnected?: boolean | null;
  embeddedMoonlightRendererReady?: boolean | null;
  embeddedMoonlightVideoSessionActive?: boolean | null;
  embeddedMoonlightVideoFrameCount?: number | null;
  embeddedMoonlightRendererSubmittedFrameCount?: number | null;
  embeddedMoonlightRendererDroppedFrameCount?: number | null;
  embeddedMoonlightAudioSampleCount?: number | null;
  embeddedMoonlightPaired?: boolean | null;
}

export interface RuntimeStatus {
  enabled: boolean;
  releaseConfigured: boolean;
  details: {
    installed: boolean;
    runtimeId: string | null;
    previousId: string | null;
    compatibility: string;
    progress: { phase: string; message: string; error: string | null } | null;
    apps: { id: string; name: string; file: string; profile: string }[];
  } | null;
}

export interface RuntimePlan {
  requiredBytes: number;
  manifest: { id: string; sha256: string; downloadBytes: number; extractedBytes: number };
}

export interface LaunchLibraryItem {
  appId: string;
  displayName: string;
  aliases: string[];
  installed: boolean;
  targetState: "verified" | "missing" | "unknown";
  inSharedStorage: boolean;
  latestBundleId: string | null;
  sourceLabels: string[];
  launchable: boolean;
  launchMethod: string;
  restoreRequired: boolean;
  artworkKey: string;
}

export interface LaunchLibraryResponse {
  instanceId: number;
  launchPcAvailable: boolean;
  cloudCatalogState: "notChecked" | "available" | "empty" | "failed";
  catalogUnavailableReason?: string;
  inventoryUnavailableReason?: string;
  catalogReadOnly?: boolean;
  items: LaunchLibraryItem[];
}

export interface LaunchLibraryRestore {
  requestId: string;
  instanceId: number;
  appId: string;
  displayName: string;
  bundleId: string;
  profileId: string;
  job: LaunchSoftwareJob | null;
  progress: SharedStorageProgressEvent | null;
  error: string | null;
  dismissed: boolean;
}

export interface LaunchSoftwareJob {
  jobId: string;
  instanceId: number;
  appId: string;
  status: string;
  restorePerformed: boolean;
  streamStarted: boolean;
  message: string;
  error: string | null;
  startedAt: string;
  finishedAt: string | null;
}

export interface SoftwareArtworkResult {
  key: string;
  imageUrl: string | null;
  source: string;
}

export interface ServerPreferencesUpdate {
  minReliability: number;
  storageGb: number;
  templateHash: string;
  dockerTemplateHash?: string;
  maxHourlyPrice: number;
  minHourlyPrice: number;
  requireVerified: boolean;
  requireDatacenter: boolean;
  includeOnDemand: boolean;
  includeInterruptible: boolean;
  includeReserved: boolean;
  requireStaticIp: boolean;
  requireAvx: boolean;
  minGpuCount: number;
  minGpuRamGb: number;
  minCpuCores: number;
  minInetDownMbps: number;
  minInetUpMbps: number;
  geolocationCountryCode: string;
}

export interface SshCredentialsUpdate {
  sshUsername: string;
  sshPassword: string;
}

export interface PlatformCredentialsUpdate {
  appUsername: string;
  appPassword: string;
}

export interface IgdbCredentialsUpdate {
  twitchClientId: string;
  twitchClientSecret: string;
}

export type VastBrowserBillingAction =
  | "snapshot"
  | "open-add-credit"
  | "open-auto-topup";


export interface VastWalletSummary {
  available: boolean;
  balanceUsd: number | null;
  displayAmount: string;
  source: "vast_api" | "browser_artifact" | "unavailable";
  lastUpdatedAt: string | null;
}

export interface AutoShutdownSettings {
  enabled: boolean;
  inactivityHours: number;
  backupAppLimit: number;
}

export interface AutoShutdownState {
  settings: AutoShutdownSettings;
  lastRunAt: string | null;
  lastStatus: string;
  lastError: string | null;
}

export interface PersistedAppState {
  feedbackProgram: FeedbackProgramState;
  version: number;
  onboardingCompleted: boolean;
  hasCompletedGuidedSetup: boolean;
  credentials: CredentialsState;
  ssh: SshState;
  location: LocationState;
  serverPreferences: ServerPreferences;
  selectedOffer: OfferCandidate | null;
  instance: InstanceState;
  wireguard: WireGuardState;
  sunshine: SunshineState;
  moonlight: MoonlightState;
  moonlightPreferences: MoonlightPreferences;
  moonlightPreferencesApplyToEmbedded?: boolean;
  sharedStorage: SharedStorageState;
  sharedStorageProfiles?: ProfileReference[];
  autoShutdown: AutoShutdownState;
  cloudflareTurn: CloudflareTurnSettingsState;
  provisionedServers: ProvisionedServerState[];
  postWireguardSetup: PostWireGuardSetupState;
  orchestrationState: OrchestrationState;
  connectionProvider: ConnectionProvider;
  lastError: string | null;
}

export interface LifecycleRankedApp {
  appId: string;
  foregroundActiveMs: number;
  processRuntimeMs: number;
  launchCount: number;
  lastActiveAt: string;
}

export interface LifecycleAgentStatus {
  enabled: boolean;
  state: string;
  lastActivityAt: string | null;
  idleDurationMs: number;
  timeoutMs: number;
  timeRemainingMs: number;
  timeoutReachedAt: string | null;
  activeRunId: string | null;
  rankedApps: LifecycleRankedApp[];
  lastError: string | null;
}

export interface SharedStorageState {
  settings: SharedStorageSettings;
  lastBackupStartedAt: string | null;
  lastBackupFinishedAt: string | null;
  lastBackupStatus: string;
  lastBackupError: string | null;
  lastBackupTrigger: string;
}

export interface OnboardingPayload {
  appUsername: string;
  appPassword: string;
  vastApiKey: string;
}

export interface ManualLocationInput {
  city: string;
  region: string;
  country: string;
  latitude: number;
  longitude: number;
}

export interface SearchOffersRequest {
  limit: number;
}

export interface ProvisioningEvent {
  instanceId?: number | null;
  state: OrchestrationState;
  message: string;
  details?: string;
  timestamp: string;
  isError: boolean;
}

export interface FrontendError {
  code: string;
  message: string;
  details?: string;
  retryable: boolean;
}

export type HealthProbeStatus = "ok" | "warning" | "failed";

export interface HealthProbe {
  id: string;
  label: string;
  category: string;
  status: HealthProbeStatus;
  summary: string;
  details: string | null;
  fixHint: string | null;
}

export interface SystemHealthReport {
  ok: boolean;
  checkedAtUnix: number;
  os: string;
  arch: string;
  summary: string;
  probes: HealthProbe[];
}

export interface DiagnosticReportResponse {
  path: string;
  summary: string;
  reportMarkdown: string;
}

export interface MoonlightCodecSupport {
  h264: boolean;
  hevc: boolean;
  av1: boolean;
}

export interface MoonlightAppliedSetting {
  key: string;
  value: string;
}

export interface MoonlightConfigureResult {
  installed: boolean;
  success: boolean;
  platform: string;
  settingsLocation: string | null;
  backupPath: string | null;
  displayResolution: string;
  refreshRateHz: number;
  networkType: string;
  codecSupport: MoonlightCodecSupport;
  selectedSettings: MoonlightAppliedSetting[];
  staticDefaults: MoonlightAppliedSetting[];
  preservedSettings: string[];
  warnings: string[];
  error: string | null;
  canLaunchAnyway: boolean;
}

export interface ReachabilityResult {
  reachable: boolean;
  host: string;
  checkedPorts: number[];
  reachablePorts: number[];
  error?: string;
}


export interface MoonlightPairingSessionResponse {
  sessionId: string;
  hostId: string;
  pin: string;
  expiresInSeconds: number;
}

export interface EmbeddedMoonlightInstanceStatus {
  instanceId: number;
  enabled: boolean;
  hostId: string;
  paired: boolean;
  hostAddress: string;
  sessionState: string;
  lastError: string | null;
  runtimeConnected: boolean;
  rendererReady: boolean;
  videoSessionActive: boolean;
  videoFrameCount: number;
  rendererSubmittedFrameCount: number;
  rendererDroppedFrameCount: number;
  audioSampleCount: number;
  lastRuntimeEvent: string | null;
}

export interface SunshineVerificationResult {
  reachable: boolean;
  authenticated: boolean;
  host: string;
  port: number;
  error?: string;
}

export interface SharedStorageSettings {
  enabled: boolean;
  backblazeKeyId: string;
  bucketName: string;
  remoteName: string;
  destinationPrefix: string;
}

export interface SharedStorageSettingsResponse {
  enabled: boolean;
  backblazeKeyId: string;
  bucketName: string;
  remoteName: string;
  destinationPrefix: string;
  cryptPasswordSet: boolean;
}

export interface SharedStorageSettingsUpdate {
  enabled: boolean;
  backblazeKeyId: string;
  backblazeApplicationKey: string;
  bucketName: string;
  remoteName: string;
  destinationPrefix: string;
  cryptPassword?: string;
}

export type StorageProvider =
  | "amazon_s3"
  | "backblaze_b2"
  | "cloudflare_r2"
  | "fast_store"
  | "wasabi"
  | "digital_ocean_spaces"
  | "generic_s3"
  | "google_drive"
  | "google_cloud_storage"
  | "microsoft_one_drive"
  | "dropbox"
  | "box"
  | "azure_blob"
  | "sftp"
  | "webdav";

export interface SharedStorageProfile {
  id: string;
  displayName: string;
  provider: StorageProvider;
  providerLabel: string;
  bucket: string | null;
  prefix: string | null;
  credentialVaultReference: string;
  repositoryId: string;
  status: string;
  lastVerifiedAt: number | null;
  protectedBundlesCount: number;
  totalStoredBytes: number;
}

export interface SharedStorageTestResult {
  profileId?: string;
  authenticated: boolean;
  canList: boolean;
  canWrite: boolean;
  canRead: boolean;
  canDeleteTestObject: boolean;
  repositoryAccessible: boolean;
  latencyMs: number | null;
  error: string | null;
}

export interface ProviderSelectOption {
  value: string;
  label: string;
}

export type ProviderFieldType =
  | "text"
  | "password"
  | "number"
  | "toggle"
  | { options: ProviderSelectOption[] };

export interface ProviderField {
  key: string;
  label: string;
  fieldType: ProviderFieldType;
  required: boolean;
  placeholder: string | null;
  helpText: string | null;
}

export interface ProviderDefinition {
  provider: StorageProvider;
  label: string;
  category: string;
  isOauth: boolean;
  description: string;
  fields: ProviderField[];
}

export interface ProfileReference {
  id: string;
  displayName: string;
  providerLabel: string;
  provider?: StorageProvider | null;
  bucket?: string | null;
  prefix?: string | null;
  active?: boolean;
  destinationReady?: boolean;
}

export interface BackupStatusResponse {
  lastBackupStartedAt: string | null;
  lastBackupFinishedAt: string | null;
  lastBackupStatus: string;
  lastBackupError: string | null;
  lastBackupTrigger?: string;
}

export interface SharedStorageInstanceStatus {
  instanceId: number;
  backupRunning: boolean;
  lastBackupStartedAt: string | null;
  lastBackupFinishedAt: string | null;
  lastBackupStatus: string;
  lastBackupError: string | null;
}

export interface SharedStorageObjectEntry {
  path: string;
  name: string;
  parentPath: string;
  isDir: boolean;
  uploadUnavailableReason?: string;
}

export type SharedStorageBrowseTarget = "cloud" | "remote_pc";

export interface SharedStorageBrowseSnapshot {
  entries: SharedStorageObjectEntry[];
  /** Opaque native repository/account/instance binding, never credentials. */
  scope: string;
  observedAt: string | null;
  freshness: "cached" | "fresh" | "unavailable";
}

export interface SharedStorageSyncSelectionRequest {
  selectedPaths: string[];
}

export interface SharedStorageRestoreCompletedEvent {
  operationId: string;
  instanceId: number;
  kind: string;
  appId: string;
  displayName: string;
  bundleId: string;
}

export interface StorageDeletionProgress {
  phase: string;
  validated_packs: number;
  completed_objects: number;
  total_objects: number;
  verified_objects?: number;
  completed_packs: number;
  total_packs: number;
  verified_absent_bytes: number;
  total_bytes: number;
  last_success_at: string | null;
  elapsed_ms: number;
  concurrency: number;
  storage_metrics: {
    rclone_invocations: number;
    remote_stat_calls: number;
    remote_list_calls: number;
    remote_download_calls?: number;
    bytes_downloaded?: number;
  };
  phases?: {
    phase: string;
    elapsed_ms: number;
    storage: StorageDeletionProgress["storage_metrics"];
    commands: {
      attempts: number;
      command_ms: number;
      retry_wait_ms: number;
      retries: number;
      deletes: number;
    };
  }[];
}

export type BackupFinalizationStage =
  | "publishing_manifest"
  | "publishing_catalog"
  | "verifying_backup_history"
  | "caching_backup_metadata"
  | "saving_backup_index"
  | "writing_local_checkpoint"
  | "releasing_repository";

export interface BackupFinalizationProgress {
  version: 1;
  stage: BackupFinalizationStage;
  started_at: string;
  stages: Partial<Record<BackupFinalizationStage, {
    started_at?: string;
    elapsed_ms?: number;
    outcome: "running" | "completed" | "failed" | "cleanup_required" | "unconfirmed";
    storage_io?: Record<string, number>;
    metadata_reads?: Record<string, number>;
  }>>;
}

export interface SharedStorageProgressEvent {
  operationId: string;
  instanceId: number;
  kind: string;
  state: string;
  phase: string | null;
  message: string | null;
  completedUnits: number | null;
  totalUnits: number | null;
  unit: string | null;
  fraction: number | null;
  completedObjects?: number | null;
  totalObjects?: number | null;
  objectUnit?: string | null;
  completedBytes?: number | null;
  totalBytes?: number | null;
  transferredBytes?: number | null;
  deletion?: StorageDeletionProgress | null;
  backupFinalization?: BackupFinalizationProgress | null;
  backupPipeline?: {
    selected_files: number;
    source_total_bytes: number;
    reused_files: number;
    reused_bytes: number;
    capture_total_bytes: number;
    durable_bytes: number;
    completed_files: number;
    prepared_bytes: number;
    active_readers: number;
    active_codecs: number;
    inflight_uploads: number;
    upload_limit: number;
    waiting_on: string;
    capture_complete?: boolean;
  } | null;
  readyToLaunch: boolean;
  cancelRequested: boolean;
  cancellable: boolean;
}

export interface DirectUploadProgressEvent {
  operationId: string;
  instanceId: number;
  state: "uploading" | "completed" | "failed";
  message: string;
  currentItem: string | null;
  completedObjects: number;
  totalObjects: number;
  completedBytes: number;
  totalBytes: number;
  fraction: number;
}

export interface DirectUploadResult {
  operationId: string;
  destination: string;
  uploadedObjects: number;
  uploadedBytes: number;
}

export interface SunshineSetting {
  key: string;
  value: unknown;
  label: string;
  description?: string;
  category: string;
  valueType: string;
  requiresRestart: boolean;
}

export interface SunshineSettingsResponse {
  settings: SunshineSetting[];
  raw: Record<string, unknown>;
}


// ============================================================
// Microphone Passthrough types
// ============================================================

export type MicQualityProfile = "standard" | "lowLatency" | "highQuality";

export interface InstanceMicConfig {
  instanceId: number;
  enabled: boolean;
  forwardingEnabled: boolean;
  autoConnect: boolean;
  transport: string;
  codec: string;
  sampleRate: number;
  channels: number;
  vmWireguardIp: string;
  rtpPort: number;
  rtcpPort: number;
  localRtcpPort: number;
  rtpPayloadType: number;
  deviceId: string;
  deviceName: string;
  qualityProfile: MicQualityProfile;
  sessionId: string | null;
  sessionToken: string | null;
  ssrc: number | null;
  lastEnabledAt: string | null;
  lastDisabledAt: string | null;
}

export type MicState =
  | "disabled"
  | "starting"
  | "connecting"
  | "streaming"
  | "no_audio_detected"
  | "wireguard_disconnected"
  | "vm_agent_unreachable"
  | "cloud_mic_missing"
  | "packet_loss_high"
  | "pipewire_unavailable"
  | "no_microphone"
  | "capture_failure"
  | "pipeline_failure"
  | "network_failure"
  | "reconnecting"
  | "degraded"
  | "error";

export interface InstanceMicRuntimeStatus {
  enabled: boolean;
  state: MicState;
  reconnectCount: number;
  vmAgentReachable: boolean;
  deviceReady: boolean;
  receivingAudio: boolean;
  transport: string;
  sampleRate: number;
  channels: number;
  bitrateKbps: number;
  frameMs: number;
  packetLossPercent: number;
  jitterMs: number;
  bufferDepthMs: number;
  lastPacketMsAgo: number | null;
  pipewireConnected: boolean;
  defaultSource: boolean;
  muted: boolean;
  sidecarHealthy: boolean;
  captureSampleRate: number;
  captureOverruns: number;
  ringFillMs: number;
  appsrcQueueMs: number;
  opusPacketsSent: number;
  bytesSent: number;
  error: string | null;
}

export interface MicSessionResponse {
  sessionId: string;
  sessionToken: string;
  ssrc: number;
  vmWireguardIp: string;
  rtpPort: number;
  rtcpPort: number;
  localRtcpPort: number;
  rtpPayloadType: number;
  sampleRate: number;
  channels: number;
  frameMs: number;
  bitrateKbps: number;
}

export interface MicSidecarMetrics {
  capturedSamples: number;
  consumedSamples: number;
  droppedStaleSamples: number;
  overruns: number;
  underruns: number;
  silenceSamples: number;
  buffersPushed: number;
  captureRestarts: number;
  captureErrors: number;
  pipelineErrors: number;
  ringDepthSamples: number;
  appsrcQueueMs: number;
  opusPacketsSent: number;
  bytesSent: number;
  currentRtpSequence: number | null;
  sampledAtUnixMs: number;
}

export interface MicSettingsUpdate {
  deviceId?: string;
  qualityProfile?: MicQualityProfile;
  forwardingEnabled?: boolean;
  autoConnect?: boolean;
}

export interface MicrophoneDevice {
  id: string;
  name: string;
  isDefault: boolean;
  sampleRates: number[];
  channels: number;
}

export interface BudgetSettings {
  monthlyBudgetUsd: number;
  warnAtPercent: number;
  autoStopAtBudget: boolean;
}

export interface InstanceSpend {
  provider: string;
  instanceId: number;
  label: string;
  gpuName: string;
  running: boolean;
  currentHourlyUsd: number;
  sessionUsd: number;
  sessionStartedAt: string | null;
  monthToDateUsd: number;
}

export interface MonthlySpend {
  month: string;
  totalUsd: number;
  runningHours: number;
}

export type BudgetStatus = "disabled" | "ok" | "warning" | "exceeded";

export interface SpendSummary {
  month: string;
  monthToDateUsd: number;
  currentBurnUsdPerHour: number;
  projectedMonthUsd: number;
  budget: BudgetSettings;
  budgetStatus: BudgetStatus;
  budgetUsedPercent: number | null;
  instances: InstanceSpend[];
  months: MonthlySpend[];
}

export interface SpendAlert {
  id: string;
  kind: "warning" | "exceeded" | "auto_stopped" | "auto_stop_failed";
  monthToDateUsd: number;
  budgetUsd: number;
  instanceId: number | null;
  message: string;
}
