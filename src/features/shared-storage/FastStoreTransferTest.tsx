import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui/Button";
import { translate, translateSource } from "../../lib/i18n";
import { invokeSafe } from "../../lib/tauri";

interface AccountBinding {
  accountId: string;
  deviceId: string;
}

export type FastStoreTransferDirection = "upload" | "download";

interface Props extends AccountBinding {
  remoteInstanceId?: number;
  direction?: FastStoreTransferDirection;
  onTransferBusyChange?: (busy: boolean) => void;
}

interface TransferStats {
  sizeBytes: number;
  elapsedMs: number;
  sha256: string;
}

type Action = "status" | FastStoreTransferDirection;
const COMMANDS: Record<Action, string> = {
  status: "faststore_transfer_test_status",
  upload: "faststore_transfer_test_upload",
  download: "faststore_transfer_test_download",
};
const ERRORS: Record<string, string> = {
  busy: "Another storage or power operation is already running. Wait for it to finish before testing FastStore.",
  sign_in: "Reconnect your FastStore account to run file tests.",
  not_enabled: "The staging server has not enabled FastStore file transfers. Encrypted game transfers still use your Shared Storage provider.",
  not_allowed: "This account or device is not authorized for the FastStore file test.",
  rate_limited: "Too many FastStore requests. Wait a minute and try again.",
  bad_file: "Choose a regular, non-empty test file no larger than 64 MiB. For a cloud PC, enter its file name in Downloads.",
  destination_exists: "Choose a new file name. No Land will not overwrite an existing file.",
  save_failed: "Could not save the test file. Check space and permissions, then try another folder.",
  no_file: "There is no test file to download. Upload one first.",
  upload_unconfirmed: "FastStore could not confirm the upload. Check by downloading the last test file before trying again.",
  download_failed: "Could not download the FastStore test file.",
  integrity: "The downloaded file did not pass verification. No file was saved.",
  remote_unavailable: "Could not reach the selected cloud PC or its Downloads folder. Check that the PC is running.",
  source_changed: "The test file changed before upload. Wait for it to finish writing, then try again.",
  unavailable: "The FastStore file test is currently unavailable.",
};

function describeError(error: unknown) {
  const key = typeof error === "string" && Object.prototype.hasOwnProperty.call(ERRORS, error)
    ? error
    : "unavailable";
  return translateSource(ERRORS[key]);
}

function formatNumber(value: number, maximumFractionDigits = 2) {
  return new Intl.NumberFormat(undefined, { maximumFractionDigits }).format(value);
}

export function FastStoreTransferTest({ accountId, deviceId, remoteInstanceId, direction, onTransferBusyChange }: Props) {
  const [pending, setPending] = useState<Action | null>("status");
  const [maxBytes, setMaxBytes] = useState<number | null>(null);
  const [error, setTransferError] = useState<unknown>();
  const [uploaded, setUploaded] = useState<TransferStats | null>(null);
  const [downloaded, setDownloaded] = useState<TransferStats | null>(null);
  const [fileName, setFileName] = useState(direction === "download" ? "faststore-test.bin" : "");
  const remote = remoteInstanceId !== undefined;
  const request = useRef<symbol | null>(null);

  const run = useCallback(async (action: Action, remoteName?: string) => {
    if (request.current !== null) return;
    const id = Symbol();
    request.current = id;
    setPending(action);
    setTransferError(undefined);
    if (action !== "status") onTransferBusyChange?.(true);
    try {
      const args = { accountId, deviceId };
      if (action === "status") {
        const result = await invokeSafe<{ maxBytes: number }>(COMMANDS.status, args);
        if (request.current === id) setMaxBytes(result.maxBytes);
      } else {
        const result = remoteInstanceId === undefined
          ? await invokeSafe<TransferStats | null>(COMMANDS[action], args)
          : await invokeSafe<TransferStats>("faststore_transfer_test_remote", {
            ...args, instanceId: remoteInstanceId, direction: action, fileName: remoteName,
          });
        if (result && request.current === id) {
          if (action === "upload") {
            setUploaded(result);
            setDownloaded(null);
          } else {
            setDownloaded(result);
          }
        }
      }
    } catch (error) {
      if (request.current === id) {
        if (action === "status" || error === "not_enabled" || error === "sign_in" || error === "not_allowed") setMaxBytes(null);
        setTransferError(error);
      }
    } finally {
      if (request.current === id) {
        request.current = null;
        setPending(null);
        if (action !== "status") onTransferBusyChange?.(false);
      }
    }
  }, [accountId, deviceId, remoteInstanceId, onTransferBusyChange]);

  useEffect(() => {
    void run("status");
    return () => { request.current = null; };
  }, [run]);

  const disabled = pending !== null || maxBytes === null || (remote && !fileName);
  return (
    <section className="space-y-3 border-t border-[#30365d] pt-4" aria-labelledby="faststore-transfer-test-title" aria-busy={pending !== null}>
      <h4 id="faststore-transfer-test-title" className="font-display text-sm text-neon-cyan">
        {translateSource("FastStore file transfer test")}
      </h4>
      <p className="text-sm text-gray-400">
        {remote
          ? translateSource("This test transfers directly between FastStore and the selected cloud PC. Use only disposable files. Each upload replaces the last staging test file for this account.")
          : translateSource("Test directly from this computer, separately from backups and restores. Use only disposable test files. This is not an encrypted backup: each upload replaces the last test file for this staging account.")}
      </p>
      {maxBytes !== null && (
        <p className="text-xs text-gray-400">{translateSource("File limit:")} {formatNumber(maxBytes / 1024 ** 2)} {translateSource("MiB")}</p>
      )}
      {remote && (
        <label className="grid gap-1 text-sm text-gray-300">
          {direction === "download"
            ? translateSource("Save as in the cloud PC’s Downloads folder")
            : translateSource("File name in the cloud PC’s Downloads folder")}
          <input
            className="rounded border border-[#30365d] bg-[#11162a] px-2 py-1 text-white"
            value={fileName}
            maxLength={255}
            disabled={pending === "upload" || pending === "download"}
            onChange={(event) => setFileName(event.target.value)}
          />
        </label>
      )}
      <div className="flex flex-wrap gap-2">
        {direction !== "download" && <Button type="button" variant="secondary" disabled={disabled} loading={pending === "upload"} loadingText={translateSource("Testing upload…")} onClick={() => void run("upload", fileName)}>
          {translateSource("Upload test file")}
        </Button>}
        {direction !== "upload" && <Button type="button" variant="secondary" disabled={disabled} loading={pending === "download"} loadingText={translateSource("Testing download…")} onClick={() => void run("download", fileName)}>
          {translateSource("Download last test file")}
        </Button>}
        {maxBytes === null && (
          <Button type="button" variant="ghost" disabled={pending !== null} loading={pending === "status"} loadingText={translate("common.loading")} onClick={() => void run("status")}>
            {translate("common.retry")}
          </Button>
        )}
      </div>
      {error !== undefined && <p role="alert" className="text-sm text-red-300">{describeError(error)}</p>}
      <div aria-live="polite" className="space-y-2">
        {uploaded && <TestResult title={translateSource("Upload accepted by R2")} stats={uploaded} />}
        {downloaded && <TestResult title={translateSource("Download verified and saved")} stats={downloaded} />}
        {uploaded && downloaded && (
          <p className="text-xs text-gray-300">
            {uploaded.sha256 === downloaded.sha256
              ? translateSource("The downloaded bytes match this session’s last successful upload.")
              : translateSource("The download passed verification but differs from this session’s last upload. The test slot may have been replaced.")}
          </p>
        )}
      </div>
    </section>
  );
}

function TestResult({ title, stats }: { title: string; stats: TransferStats }) {
  const mib = stats.sizeBytes / 1024 ** 2;
  const seconds = stats.elapsedMs / 1_000;
  return (
    <div className="space-y-1 rounded border border-[#304e59] bg-[#101c2b] p-3 text-sm text-gray-200">
      <p>{title}</p>
      <p className="text-xs text-gray-400">
              {formatNumber(stats.sizeBytes, 0)} {translateSource("bytes")} · {formatNumber(seconds, 3)} {translateSource("s")} · {formatNumber(mib / seconds)} {translateSource("MiB/s")}
            </p>
      <p className="break-all font-mono text-xs text-gray-400">{translateSource("SHA-256:")} {stats.sha256}</p>
    </div>
  );
}
