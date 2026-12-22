import { ask } from "@tauri-apps/plugin-dialog";
import { translate, translateSource } from "../../lib/i18n";
import { useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui/Button";
import { Card } from "../../components/ui/Card";
import { InputField } from "../../components/ui/InputField";
import { AIPromptHelper } from "../../components/ui/AIPromptHelper";
import { checkSharedStorageBucketAccess } from "../../lib/backend";
import { useAppStore } from "../../store/appStore";
import type {
  ProviderDefinition,
  SharedStorageTestResult,
  ProfileReference,
} from "../../lib/types";
import { Dropdown, DropdownOption } from "../../components/ui/Dropdown";
import { QuickSaveAccountCard } from "./QuickSaveAccountCard";
import { FastStoreBackupSetup } from "./FastStoreBackupSetup";
import { ConnectionTransfer } from "./ConnectionTransfer";

interface Props {
  busy: boolean;
  providers: ProviderDefinition[];
  profiles: ProfileReference[];
  testResult: SharedStorageTestResult | null;
  oauthSessionId: string | null;
  onConnectProvider: (
    provider: string,
    credentials: Record<string, string>,
    bucket: string | null,
    prefix: string | null,
    displayName: string,
  ) => Promise<boolean>;
  onTestConnection: (profileId: string, prepareDestination?: boolean) => Promise<void>;
  onSetActiveProfile: (profileId: string) => Promise<void>;
  onDisconnect: (profileId: string) => Promise<void>;
  onLoadProviders: () => Promise<void>;
  onLoadProfiles: () => Promise<void>;
  onBeginOauthFlow: (provider: string, displayName: string, clientId?: string, clientSecret?: string | null, providerFields?: Record<string, string>) => Promise<string | null>;
  onCompleteOauthFlow: (sessionId: string) => Promise<void>;
  onCancelOauthFlow: (sessionId: string) => Promise<void>;
}

export function SharedStorageSettingsV2({
  busy,
  providers,
  profiles,
  testResult,
  oauthSessionId,
  onConnectProvider,
  onTestConnection,
  onSetActiveProfile,
  onDisconnect,
  onLoadProviders,
  onLoadProfiles,
  onBeginOauthFlow,
  onCompleteOauthFlow,
  onCancelOauthFlow,
}: Props) {
  const [selectedProvider, setSelectedProvider] = useState<ProviderDefinition | null>(null);
  const [showProviderPicker, setShowProviderPicker] = useState(false);
  const [formValues, setFormValues] = useState<Record<string, string>>({});
  const [displayName, setDisplayName] = useState("");
  const [bucketAccess, setBucketAccess] = useState<{ key: string; error: string | null } | null>(null);

  // Track the end of an OAuth session so completing authorization can land on
  // the connected-provider card instead of bouncing back to the initial form.
  const prevOauthSessionIdRef = useRef<string | null>(oauthSessionId);
  const [oauthJustCompleted, setOauthJustCompleted] = useState(false);

  // Read the global store error so we can surface it contextually inside
  // the OAuth panel.  The global error banner is easy to miss; showing the
  // message right next to the "Complete Authorization" button makes it
  // obvious why the flow reset.
  const storeError = useAppStore((state) => state.error);
  const clearStoreError = useAppStore((state) => state.clearError);

  useEffect(() => {
    void onLoadProviders();
    void onLoadProfiles();
  }, [onLoadProviders, onLoadProfiles]);

  useEffect(() => {
    const hadActiveSession = prevOauthSessionIdRef.current !== null;
    prevOauthSessionIdRef.current = oauthSessionId;

    if (hadActiveSession && oauthSessionId === null && !storeError) {
      // The OAuth token exchange finished without an error. Wait for the
      // refreshed profile list before switching to the connected card.
      setOauthJustCompleted(true);
    }
  }, [oauthSessionId, storeError]);

  useEffect(() => {
    if (!oauthJustCompleted || profiles.length === 0) {
      return;
    }

    setOauthJustCompleted(false);
    setSelectedProvider(null);
    setFormValues({});
    setDisplayName("");
  }, [oauthJustCompleted, profiles]);

  const connectedProfile = profiles.find((profile) => profile.active) ?? profiles[0] ?? null;
  const destinationReady = connectedProfile?.destinationReady === true;
  const profileTestResult = testResult?.profileId === connectedProfile?.id ? testResult : null;
  const driveVerification = useRef<string | null>(null);
  const driveVerificationKey = connectedProfile?.provider === "google_drive"
    ? JSON.stringify([connectedProfile.id, connectedProfile.prefix]) : null;
  useEffect(() => {
    if (busy || !connectedProfile || !driveVerificationKey ||
        driveVerification.current === driveVerificationKey) return;
    driveVerification.current = driveVerificationKey;
    void onTestConnection(connectedProfile.id, false);
  }, [busy, connectedProfile, driveVerificationKey, onTestConnection]);
  const selectedProviderFields = selectedProvider?.fields ?? [];
  const destinationField = selectedProviderFields.find(
    (field) => ["bucket", "space_name", "container"].includes(field.key),
  );
  const missingFields = selectedProviderFields.filter((field) => field.required && !formValues[field.key]?.trim());
  const destinationName = destinationField ? (formValues[destinationField.key]?.trim() ?? "") : "";
  let destinationError: string | undefined;
  if (destinationName && ([".", ".."].includes(destinationName) || /[\s\p{Cc}/\\:]/u.test(destinationName))) {
    destinationError = "Enter a destination name without spaces, slashes, or a URL.";
  } else if (destinationName && selectedProvider?.provider === "backblaze_b2" && (
    !/^[a-z0-9.-]{6,63}$/i.test(destinationName) || /^b2-|^\.|\.$|\.\./i.test(destinationName)
    || /^\d+(\.\d+){3}$/.test(destinationName)
  )) {
    destinationError = "Enter a valid Backblaze bucket name: 6–63 letters, digits, hyphens, or periods.";
  }
  const prefix = formValues.prefix?.trim().replace(/^\/+|\/+$/g, "") ?? "";
  const prefixError = destinationField && prefix && (
    /[\\\p{Cc}]/u.test(prefix) || prefix.split("/").some((part) => ["", ".", ".."].includes(part))
  ) ? "Use a prefix without empty segments, dot segments, or backslashes." : undefined;
  const canConnect = !busy && displayName.trim().length >= 2 && missingFields.length === 0
    && !destinationError && !prefixError;
  const showFallbackPrefix = !selectedProviderFields.some(
    (field) => ["prefix", "folder", "remote_path"].includes(field.key),
  );
  const oauthProviderFields = selectedProviderFields.filter(
    (field) => !["client_id", "client_secret"].includes(field.key),
  );

  const bucketProfileId = !selectedProvider && connectedProfile?.bucket ? connectedProfile.id : null;
  const bucketAccessKey = bucketProfileId && JSON.stringify([
    bucketProfileId, connectedProfile?.provider, connectedProfile?.bucket, connectedProfile?.prefix,
  ]);
  const currentBucketAccess = bucketAccess?.key === bucketAccessKey ? bucketAccess : null;

  useEffect(() => {
    if (!bucketProfileId || !bucketAccessKey) return;
    setBucketAccess(null);
    let stale = false;
    const timer = setTimeout(() => {
      void checkSharedStorageBucketAccess(bucketProfileId).then(
        (error) => { if (!stale) setBucketAccess({ key: bucketAccessKey, error }); },
        () => {
          if (!stale) {
            setBucketAccess({ key: bucketAccessKey, error: "Automatic bucket access checking is unavailable in this app session." });
          }
        },
      );
    }, 0);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  }, [bucketProfileId, bucketAccessKey]);

  const PROVIDER_PROMPT_MAP: Record<string, string> = {};

  function handleProviderSelect(provider: ProviderDefinition) {
    setSelectedProvider(provider);
    const defaults: Record<string, string> = {};
    if (!provider.isOauth) {
      for (const { key, fieldType } of provider.fields) {
        if (typeof fieldType === "object" && fieldType !== null && fieldType.options[0]) {
          defaults[key] = fieldType.options[0].value;
        }
      }
    }
    setFormValues(defaults);
    setDisplayName(provider.label);
    setShowProviderPicker(false);
  }

  function handleFieldChange(key: string, value: string) {
    setFormValues((prev) => ({ ...prev, [key]: value }));
  }

  async function handleConnect() {
    if (!selectedProvider || !canConnect) return;
    const fields = { ...formValues };
    const effectiveBucket = destinationName || null;
    const effectivePrefix = fields.prefix?.trim() || null;
    if (destinationField && effectiveBucket) fields[destinationField.key] = effectiveBucket;
    if (effectivePrefix) fields.prefix = effectivePrefix;
    const saved = await onConnectProvider(
      selectedProvider.provider,
      fields,
      effectiveBucket,
      effectivePrefix,
      displayName.trim(),
    );
    if (saved) {
      setSelectedProvider(null);
      setFormValues({});
    }
  }

  async function handleDestinationAction(profile: ProfileReference) {
    try {
      if (profile.provider === "fast_store") {
        await onTestConnection(profile.id, false);
        return;
      }
      if (profile.provider === "google_drive") {
        await onTestConnection(profile.id, !profile.destinationReady);
        return;
      }
      const target = [profile.bucket, profile.prefix].filter(Boolean).join("/");
      const action = profile.destinationReady
        ? translateSource("Verify backup access again")
        : translateSource("Create or verify storage destination");
      const message = profile.destinationReady
        ? translateSource("No Land will send the saved credential to the selected instance to upload, verify, and remove one disposable test file. Provider charges may apply. Continue?")
        : translateSource("No Land will send the saved credential to the selected instance. If the destination is missing and the credential allows creation, it will create it. It will upload, verify, and remove one disposable test file. Provider charges may apply. Continue?");
      const approved = await ask(
        [profile.displayName, target, message].filter(Boolean).join("\n\n"),
        { title: action, kind: "warning" },
      );
      if (approved) await onTestConnection(profile.id, !profile.destinationReady);
    } catch {
      // A failed or dismissed native confirmation grants no creation request.
    }
  }

  return (
    <div className="space-y-6">
      {/* Empty state */}
      {!connectedProfile && !selectedProvider && (
        <Card className="p-6">
          <div className="flex items-center gap-2 mb-4">
            <h3 className="text-lg font-display text-neon-cyan">
              {translate("generated.2ec3eb563477a32a")}
            </h3>
            <AIPromptHelper
              topic={translate("generated.fb3a504381de3b14")}
              promptText={`# Cloud Storage

Noland Cloud Storage keeps your games, applications, saves, settings, and mods available across your Noland instances.

## Choosing a provider

- **Object Storage** (B2, S3, R2): Best for frequent backups. Pay per GB stored.
- **Cloud Drives** (Google Drive, OneDrive, Dropbox): Convenient if you already have an account.
- **Enterprise / Self-hosted** (Azure, GCS, SFTP, WebDAV): For advanced setups.

All data is encrypted before upload and can only be decrypted with your repository key.`}
              variant="icon"
            />
          </div>
          <p className="text-sm text-gray-400 mb-6">
            {translate("generated.1d70042e1ff9b60f")}
          </p>
          <p className="text-sm text-gray-500 mb-4">
            {translate("generated.567127c5b616cc02")}
          </p>
          <Button variant="primary" onClick={() => setShowProviderPicker(true)} disabled={busy}>
            {translateSource("Add provider")}
          </Button>
        </Card>
      )}

      {profiles.length > 1 && (
        <Card className="p-6">
          <div className="mb-4 flex flex-wrap items-center justify-between gap-3">
            <h3 className="text-lg font-display text-neon-cyan">{translateSource("Connected providers")}</h3>
            <Button variant="primary" onClick={() => setShowProviderPicker(true)} disabled={busy || selectedProvider !== null}>
              {translateSource("Add provider")}
            </Button>
          </div>
          <p className="mb-4 text-sm text-gray-400">
            {translateSource("Choose an upload destination or download source for each transfer. Adding a provider keeps your existing connections.")}
          </p>
          <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,21rem),1fr))] gap-3">
            {profiles.map(profile => (
              <div key={profile.id} className="flex min-w-0 flex-col rounded border border-[#3f476c] bg-[#0b0f23]/60 p-4">
                <p className="break-words text-sm font-medium text-gray-100">{profile.displayName}</p>
                <p className="text-xs text-gray-400">{profile.providerLabel}
                  {profile.id.startsWith("token-") && <> · {translateSource("Imported key")}</>}
                </p>
                <p className="mt-2 break-all text-xs text-gray-400">{[profile.bucket, profile.prefix].filter(Boolean).join("/")}</p>
                <p className={profile.destinationReady ? "mt-2 text-xs text-green-400" : "mt-2 text-xs text-amber-300"}>
                  {profile.provider === "fast_store" ? translateSource("FastStore staging") : profile.destinationReady ? translateSource("Destination verified") : translateSource("Destination setup required")}
                </p>
                {profile.provider === "fast_store" && <FastStoreBackupSetup profileId={profile.id} disabled={busy || selectedProvider !== null} />}
                <div className="mt-auto grid grid-cols-2 gap-3 pt-4">
                  <Button className="col-span-2" variant="secondary" onClick={() => handleDestinationAction(profile)} disabled={busy || selectedProvider !== null}>
                    {profile.provider === "fast_store" ? translateSource("Test bucket listing") : profile.destinationReady ? translateSource("Verify backup access again") : translateSource("Create or verify storage destination")}
                  </Button>
                  {profile.active ? (
                    <span className="self-center text-center text-xs uppercase tracking-wide text-neon-lime">{translateSource("Default provider")}</span>
                  ) : (
                    <Button variant="secondary" onClick={() => onSetActiveProfile(profile.id)} disabled={busy || selectedProvider !== null}>
                      {translateSource("Set as default")}
                    </Button>
                  )}
                  <Button variant="ghost" className="text-red-400" onClick={() => onDisconnect(profile.id)} disabled={busy || selectedProvider !== null}>
                    {translate("generated.acfc5be785a9bb3d")}
                  </Button>
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}

      {/* Default provider details */}
      {profiles.length === 1 && connectedProfile && !selectedProvider && (
        <Card className="p-6">
          <h3 className="text-lg font-display text-neon-cyan mb-4">
            {translateSource("Default provider details")}
          </h3>
          <div className="space-y-3 mb-6">
            <div className="flex items-center justify-between">
              <span className="text-sm text-gray-400">{translate("generated.472590ae974d4c1f")}</span>
              <span className="text-sm text-neon-lime">{connectedProfile.providerLabel}
                {connectedProfile.id.startsWith("token-") && <> · {translateSource("Imported key")}</>}
              </span>
            </div>
            <div className="flex items-center justify-between">
              <span className="text-sm text-gray-400">{translate("generated.920e413c7d411b61")}</span>
              <span className={destinationReady ? "text-sm text-green-400" : "text-sm text-amber-300"}>
                {connectedProfile.provider === "fast_store" ? translateSource("FastStore staging") : destinationReady ? translateSource("Destination verified") : translateSource("Destination setup required")}
              </span>
            </div>
            <div className="flex items-center justify-between">
              <span className="text-sm text-gray-400">{translate("generated.13d6ff07b8a5d792")}</span>
              <span className="text-sm text-gray-200 font-mono">{connectedProfile.id.substring(0, 12)}...</span>
            </div>
            <div className="flex items-center justify-between">
              <span className="text-sm text-gray-400">{translate("generated.18d67c992b71ce69")}</span>
              <span className="text-sm text-gray-200">{connectedProfile.displayName}</span>
            </div>
            <div className="flex items-center justify-between">
              <span className="text-sm text-gray-400">{translate("generated.5608b89a81125b78")}</span>
              <span className="text-sm text-gray-200">{connectedProfile.active ? translate("generated.85a39ab345d672ff") : translate("generated.1ea442a134b2a184")}</span>
            </div>
          </div>

          {bucketProfileId && (
            <p role="status" className="mb-4 rounded border border-[#3f476c] bg-[#0b0f23]/60 p-3 text-sm text-gray-200">
              {!currentBucketAccess
                ? translateSource("Checking list access from this computer…")
                : currentBucketAccess.error
                  ? translateSource(currentBucketAccess.error)
                  : translateSource("List access confirmed from this computer. This does not verify backup access from an instance.")}
            </p>
          )}

          {profileTestResult && (
            <div className={`mb-4 p-3 rounded border text-sm ${
              profileTestResult.error
                ? "bg-red-900/30 border-red-500/50 text-red-300"
                : "bg-green-900/30 border-green-500/50 text-green-300"
            }`}>
              {profileTestResult.error || (connectedProfile.provider === "fast_store" ? translateSource("Bucket listing succeeded. Uploads were not tested.") : translateSource("Destination checks passed"))}
              {profileTestResult.latencyMs != null && (
                <span className="ml-2 text-gray-400">
                  ({profileTestResult.latencyMs}{translate("generated.abe01774f0229206")}
                </span>
              )}
            </div>
          )}

          <div className="mb-4 rounded border border-[#3f476c] bg-[#0b0f23]/60 p-3">
            <p className="text-sm text-gray-200">{translate("generated.9e83165e2700b8bc")}</p>
            <p className="mt-1 text-xs text-gray-500">
              {translate("generated.eba933bf191e8079")}
            </p>
          </div>

          {connectedProfile.provider === "fast_store" && <FastStoreBackupSetup key={connectedProfile.id} profileId={connectedProfile.id} disabled={busy} />}
          {!destinationReady && <p className="mb-3 text-sm text-gray-300">
            {translateSource("Create or verify the destination before starting a backup. Google Drive verification checks the configured folder and repository subfolders directly.")}
          </p>}
          <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,12rem),1fr))] gap-3">
            <Button variant="primary" onClick={() => setShowProviderPicker(true)} disabled={busy}>
              {translateSource("Add provider")}
            </Button>
            {!connectedProfile.active && (
              <Button variant="secondary" onClick={() => onSetActiveProfile(connectedProfile.id)} disabled={busy}>
                {translateSource("Set as default")}
              </Button>
            )}
            <Button
              variant="secondary"
              onClick={() => handleDestinationAction(connectedProfile)}
              disabled={busy}
            >
              {connectedProfile.provider === "fast_store" ? translateSource("Test bucket listing") : destinationReady ? translateSource("Verify backup access again") : translateSource("Create or verify storage destination")}
            </Button>
            <Button variant="ghost" className="text-red-400" onClick={() => onDisconnect(connectedProfile.id)} disabled={busy}>
              {translate("generated.acfc5be785a9bb3d")}
            </Button>
          </div>
        </Card>
      )}

      {!selectedProvider && !showProviderPicker && (
        <ConnectionTransfer
          busy={busy}
          canCopy={profiles.some(profile => profile.provider !== "fast_store")}
          hasFastStore={profiles.some(profile => profile.provider === "fast_store")}
          onImported={onLoadProfiles}
        />
      )}

      {/* Provider picker */}
      {showProviderPicker && (
        <Card className="p-6">
          <div className="flex items-center justify-between mb-4">
            <h3 className="text-lg font-display text-neon-cyan">{translateSource("Add provider")}</h3>
            <Button variant="ghost" onClick={() => setShowProviderPicker(false)}>
              {translate("generated.76900f1bfd16c8d4")}
            </Button>
          </div>
          <Dropdown
            value=""
            aria-label={translateSource("Storage provider")}
            disabled={busy}
            onValueChange={value => {
              const provider = providers.find(item => item.provider === value);
              if (provider) handleProviderSelect(provider);
            }}
          >
            <DropdownOption value="" disabled>{translateSource("Choose a provider")}</DropdownOption>
            {providers.map(provider => (
              <DropdownOption key={provider.provider} value={provider.provider}>
                {translateSource(provider.label)}
              </DropdownOption>
            ))}
          </Dropdown>
        </Card>
      )}

      {/* Provider form - static credentials */}
      {import.meta.env.NOLAND_FASTSTORE_ENABLED && selectedProvider?.provider === "fast_store" && (
        <QuickSaveAccountCard
          onConnected={() => setSelectedProvider(null)}
          onCancel={() => setSelectedProvider(null)}
        />
      )}
      {selectedProvider && selectedProvider.provider !== "fast_store" && !selectedProvider.isOauth && (
        <Card className="p-6">
          <div className="flex items-center justify-between mb-4">
            <div className="flex items-center gap-2">
              <h3 className="text-lg font-display text-neon-cyan">
                {translate("generated.6defafa2caa65304")} {selectedProvider.label}
              </h3>
              {PROVIDER_PROMPT_MAP[selectedProvider.provider] && (
                <AIPromptHelper
                  topic={translate("storage.provider.setup.topic", { provider: selectedProvider.label })}
                  promptText={PROVIDER_PROMPT_MAP[selectedProvider.provider]}
                  variant="icon"
                />
              )}
            </div>
            <Button variant="ghost" onClick={() => setSelectedProvider(null)}>
              {translate("generated.9f73d5ebe9024c6b")}
            </Button>
          </div>

          <div className="space-y-4">
            <InputField
              label={translate("generated.18d67c992b71ce69")}
              value={displayName}
              onChange={(e) => setDisplayName(e.currentTarget.value)}
              placeholder={translate("generated.7bad6ea57de19d52")}
            />

            {selectedProviderFields.map((field) => {
              if (field.key === "private_key") {
                return (
                  <label key={field.key} className="flex flex-col gap-2 text-base">
                    <span className="font-display text-[10px] uppercase tracking-[0.14em] text-[#9ad9ff]">{translateSource(field.label)}</span>
                    <textarea
                      className="border border-[#3f476c] bg-[#0b0f23] px-3 py-2 font-mono text-sm text-[#dff8ff] outline-none focus:border-neon-cyan"
                      rows={6}
                      value={formValues[field.key] || ""}
                      onChange={(e) => handleFieldChange(field.key, e.currentTarget.value)}
                      placeholder={field.placeholder || ""}
                      autoComplete="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      disabled={busy}
                    />
                    {field.helpText && <span className="text-xs text-gray-400">{translateSource(field.helpText)}</span>}
                  </label>
                );
              }
              if (typeof field.fieldType === "object" && field.fieldType !== null && "options" in field.fieldType) {
                return (
                  <label key={field.key} className="flex flex-col gap-2 text-base">
                    <span className="font-display text-[10px] uppercase tracking-[0.14em] text-[#9ad9ff]">{translateSource(field.label)}</span>
                    <Dropdown
                      value={formValues[field.key] || field.fieldType.options[0]?.value || ""}
                      onValueChange={(nextValue) => handleFieldChange(field.key, nextValue)}
                      disabled={busy}
                    >
                      {field.fieldType.options.map((option) => (
                        <DropdownOption key={option.value} value={option.value}>
                          {translateSource(option.label)}
                        </DropdownOption>
                      ))}
                    </Dropdown>
                  </label>
                );
              }
              if (field.fieldType === "toggle") {
                return (
                  <label key={field.key} className="flex items-center justify-between rounded border border-[#3f476c] bg-[#0b0f23] px-3 py-2 text-sm text-[#dff8ff]">
                    <span>{translateSource(field.label)}</span>
                    <input
                      type="checkbox"
                      checked={(formValues[field.key] || "false") === "true"}
                      onChange={(e) => handleFieldChange(field.key, e.currentTarget.checked ? "true" : "false")}
                      disabled={busy}
                    />
                  </label>
                );
              }
              return (
                <InputField
                  key={field.key}
                  label={translateSource(field.label)}
                  value={formValues[field.key] || ""}
                  onChange={(e) => handleFieldChange(field.key, e.currentTarget.value)}
                  placeholder={field.placeholder ? translateSource(field.placeholder) : ""}
                  type={typeof field.fieldType === "string" && field.fieldType === "password" ? "password" : "text"}
                  required={field.required}
                  error={field.key === destinationField?.key ? destinationError : field.key === "prefix" ? prefixError : undefined}
                  disabled={busy}
                />
              );
            })}

            {showFallbackPrefix && (
              <InputField
                label={translate("generated.9eb94e768d3f763e")}
                value={formValues.prefix || ""}
                onChange={(e) => handleFieldChange("prefix", e.currentTarget.value)}
                placeholder={translate("generated.d00182a96d461ba3")}
                error={prefixError}
                disabled={busy}
              />
            )}

            {missingFields.length > 0 && (
              <p className="text-sm text-gray-400">
                {translateSource("Required fields:")} {missingFields.map((field) => translateSource(field.label)).join(", ")}
              </p>
            )}
            {destinationField && (
              <p className="text-sm text-gray-400">
                {translateSource("After you connect, No Land checks list access from this computer without writing to storage.")}
              </p>
            )}
            {storeError && <p role="alert" className="text-sm text-red-300">{storeError}</p>}
            <Button
              variant="primary"
              onClick={handleConnect}
              disabled={!canConnect}
              loading={busy}
              loadingText={translate("generated.5f04ae9ed6a865bb")}
            >
              {translate("generated.1a2303ede07493ac")} {selectedProvider.label}
            </Button>
          </div>
        </Card>
      )}

      {/* Provider form - OAuth */}
      {selectedProvider && selectedProvider.isOauth && (
        <Card className="p-6">
          <div className="flex items-center justify-between mb-4">
            <div className="flex items-center gap-2">
              <h3 className="text-lg font-display text-neon-cyan">
                {translate("generated.b6741b4ccf6d675a")} {selectedProvider.label}
              </h3>
              {PROVIDER_PROMPT_MAP[selectedProvider.provider] && (
                <AIPromptHelper
                  topic={translate("storage.provider.setup.topic", { provider: selectedProvider.label })}
                  promptText={PROVIDER_PROMPT_MAP[selectedProvider.provider]}
                  variant="icon"
                />
              )}
            </div>
            <Button variant="ghost" onClick={() => setSelectedProvider(null)}>
              {translate("generated.9f73d5ebe9024c6b")}
            </Button>
          </div>

          <p className="text-sm text-gray-400 mb-4">
            {selectedProvider.label} {translate("generated.1bb25cdb464ff46a")}
          </p>

          {!oauthSessionId && (
            <div className="space-y-4 mb-4">
              <InputField
                label={translate("generated.18d67c992b71ce69")}
                value={displayName}
                onChange={(e) => setDisplayName(e.currentTarget.value)}
                placeholder={translate("generated.a6689cd30e6831c7")}
              />
              <InputField
                label={translate("generated.8726db013948f070")}
                value={formValues["client_id"] || ""}
                onChange={(e) => handleFieldChange("client_id", e.currentTarget.value)}
                placeholder={translate("generated.c85f2a53bfb9575b")}
              />
              <InputField
                label={translate("generated.ae21cf6d24b8ca46")}
                value={formValues["client_secret"] || ""}
                onChange={(e) => handleFieldChange("client_secret", e.currentTarget.value)}
                placeholder={translate("generated.245c6b7190118758")}
                type="password"
              />
              {oauthProviderFields.map((field) => {
                if (typeof field.fieldType === "object" && field.fieldType !== null && "options" in field.fieldType) {
                  return (
                    <label key={field.key} className="flex flex-col gap-2 text-base">
                      <span className="font-display text-[10px] uppercase tracking-[0.14em] text-[#9ad9ff]">{translateSource(field.label)}</span>
                      <Dropdown
                        value={formValues[field.key] || field.fieldType.options[0]?.value || ""}
                        onValueChange={(nextValue) => handleFieldChange(field.key, nextValue)}
                        disabled={busy}
                      >
                        {field.fieldType.options.map((option) => (
                          <DropdownOption key={option.value} value={option.value}>
                            {translateSource(option.label)}
                          </DropdownOption>
                        ))}
                      </Dropdown>
                      {field.helpText && <span className="text-xs text-gray-400">{translateSource(field.helpText)}</span>}
                    </label>
                  );
                }
                return (
                  <InputField
                    key={field.key}
                    label={translateSource(field.label)}
                    value={formValues[field.key] || ""}
                    onChange={(e) => handleFieldChange(field.key, e.currentTarget.value)}
                    placeholder={field.placeholder ? translateSource(field.placeholder) : ""}
                    type={typeof field.fieldType === "string" && field.fieldType === "password" ? "password" : "text"}
                    disabled={busy}
                  />
                );
              })}
            </div>
          )}

          {oauthSessionId ? (
            <div className="space-y-4">
              <div className="p-3 bg-yellow-900/30 border border-yellow-500/50 rounded text-yellow-300 text-sm">
                {translate("generated.e16e0b5717baf8a9")}
              </div>
              {storeError && (
                <div className="p-3 bg-red-900/30 border border-red-500/50 rounded text-red-300 text-sm space-y-2">
                  <p>{storeError}</p>
                  {storeError.toLowerCase().includes("still in progress") ? (
                    <p className="text-red-200">
                      {translate("generated.ed2d84eef1dc37cc")}
                    </p>
                  ) : (
                    <p className="text-red-200">
                      {translate("generated.00fb9e51e0f2476b")}
                    </p>
                  )}
                  <button
                    type="button"
                    className="text-xs underline text-red-400 hover:text-red-200"
                    onClick={clearStoreError}
                  >
                    {translate("generated.48845bff334a50a5")}
                  </button>
                </div>
              )}
              <div className="flex gap-2">
                <Button
                  variant="primary"
                  onClick={() => onCompleteOauthFlow(oauthSessionId)}
                  disabled={busy}
                  loading={busy}
                  loadingText={translate("generated.6196d07de6390a38")}
                >
                  {translate("generated.dcd37480d04ed6ce")}
                </Button>
                <Button
                  variant="ghost"
                  onClick={async () => {
                    clearStoreError();
                    await onCancelOauthFlow(oauthSessionId);
                  }}
                  disabled={busy}
                >
                  {translate("generated.130cba879fa80380")}
                </Button>
              </div>
            </div>
          ) : (
            <Button
              variant="primary"
              onClick={async () => {
                const clientId = formValues["client_id"] || "";
                const clientSecret = formValues["client_secret"] || null;
                if (!clientId.trim()) return;
                await onBeginOauthFlow(
                  selectedProvider.provider,
                  displayName || selectedProvider.label,
                  clientId.trim(),
                  clientSecret?.trim() || null,
                  Object.fromEntries(
                    Object.entries(formValues).filter(([key]) => !["client_id", "client_secret"].includes(key)),
                  ),
                );
              }}
              disabled={busy || !(formValues["client_id"] || "").trim()}
              loading={busy}
              loadingText={translate("generated.814c72d767dc6efb")}
            >
              {translate("generated.d2b79489c9e61b64")} {selectedProvider.label}
            </Button>
          )}
        </Card>
      )}
    </div>
  );
}
