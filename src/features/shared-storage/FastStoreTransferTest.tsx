import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui/Button";
import { translate, translateSource } from "../../lib/i18n";
import { invokeSafe } from "../../lib/tauri";

interface AccountBinding {
  accountId: string;
  deviceId: string;
}

interface TransferStats {
  sizeBytes: number;
  elapsedMs: number;
  sha256: string;
}

type Action = "status" | "upload" | "download";
const COMMANDS: Record<Action, string> = {
  status: "faststore_transfer_test_status",
  upload: "faststore_transfer_test_upload",
  download: "faststore_transfer_test_download",
};
const ERRORS: Record<string, string> = {
  busy: "Another FastStore file test is already running.",
  sign_in: "Reconnect your FastStore account to run file tests.",
  not_enabled: "The FastStore file test is not enabled on staging yet.",
  not_allowed: "This account or device is not authorized for the FastStore file test.",
  rate_limited: "Too many FastStore requests. Wait a minute and try again.",
  bad_file: "Choose a regular, non-empty local file no larger than 64 MiB.",
  destination_exists: "Choose a new file name. No Land will not overwrite an existing file.",
  save_failed: "Could not save the test file. Check space and permissions, then try another folder.",
  no_file: "There is no test file to download. Upload one first.",
  upload_unconfirmed: "FastStore could not confirm the upload. Check by downloading the last test file before trying again.",
  download_failed: "Could not download the FastStore test file.",
  integrity: "The downloaded file did not pass verification. No file was saved.",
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

export function FastStoreTransferTest({ accountId, deviceId }: AccountBinding) {
  const [pending, setPending] = useState<Action | null>("status");
  const [maxBytes, setMaxBytes] = useState<number | null>(null);
  const [error, setTransferError] = useState<unknown>();
  const [uploaded, setUploaded] = useState<TransferStats | null>(null);
  const [downloaded, setDownloaded] = useState<TransferStats | null>(null);
  const request = useRef<symbol | null>(null);

  const run = useCallback(async (action: Action) => {
    if (request.current !== null) return;
    const id = Symbol();
    request.current = id;
    setPending(action);
    setTransferError(undefined);
    try {
      const args = { accountId, deviceId };
      if (action === "status") {
        const result = await invokeSafe<{ maxBytes: number }>(COMMANDS.status, args);
        if (request.current === id) setMaxBytes(result.maxBytes);
      } else {
        const result = await invokeSafe<TransferStats | null>(COMMANDS[action], args);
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
      }
    }
  }, [accountId, deviceId]);

  useEffect(() => {
    void run("status");
    return () => { request.current = null; };
  }, [run]);

  const disabled = pending !== null || maxBytes === null;
  return (
    <section className="space-y-3 border-t border-[#30365d] pt-4" aria-labelledby="faststore-transfer-test-title" aria-busy={pending !== null}>
      <h4 id="faststore-transfer-test-title" className="font-display text-sm text-neon-cyan">
        {translateSource("FastStore file transfer test")}
      </h4>
      <p className="text-sm text-gray-400">
        {translateSource("Test directly from this computer, separately from backups and restores. Use only disposable test files. This is not an encrypted backup: each upload replaces the last test file for this staging account.")}
      </p>
      {maxBytes !== null && (
        <p className="text-xs text-gray-400">{translateSource("File limit:")} {formatNumber(maxBytes / 1024 ** 2)} {translateSource("MiB")}</p>
      )}
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="secondary" disabled={disabled} loading={pending === "upload"} loadingText={translateSource("Testing upload…")} onClick={() => void run("upload")}>
          {translateSource("Upload test file")}
        </Button>
        <Button type="button" variant="secondary" disabled={disabled} loading={pending === "download"} loadingText={translateSource("Testing download…")} onClick={() => void run("download")}>
          {translateSource("Download last test file")}
        </Button>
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
