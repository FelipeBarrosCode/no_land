import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui/Button";
import { Card } from "../../components/ui/Card";
import { translate, translateSource } from "../../lib/i18n";
import { invokeSafe } from "../../lib/tauri";
import { FastStoreTransferTest, type FastStoreTransferDirection } from "./FastStoreTransferTest";

interface QuickSaveAccount {
  id: string;
  email: string;
  displayName: string | null;
  deviceId: string;
}

type AccountAction = "status" | "connect" | "disconnect";

const ERROR_MESSAGES: Record<AccountAction, string> = {
  status: "Could not check the staging account on this device. Try again.",
  connect: "Could not connect the staging account. Try signing in again.",
  disconnect: "Could not disconnect the staging account on this device. Try again.",
};

interface Props {
  remoteInstanceId?: number;
  transferDirection?: FastStoreTransferDirection;
  onTransferBusyChange?: (busy: boolean) => void;
}

export function QuickSaveAccountCard(props: Props) {
  if (!import.meta.env.DEV) return null;
  return <StagingAccountCard {...props} />;
}

function StagingAccountCard({ remoteInstanceId, transferDirection, onTransferBusyChange }: Props) {
  // Undefined means the local status is unknown, not disconnected.
  const [account, setAccount] = useState<QuickSaveAccount | null>();
  const [pending, setPending] = useState<AccountAction | null>("status");
  const [failedAction, setFailedAction] = useState<AccountAction | null>(null);
  const [transferring, setTransferring] = useState(false);
  const requestRef = useRef<symbol | null>(null);

  const handleTransferBusyChange = useCallback((busy: boolean) => {
    setTransferring(busy);
    onTransferBusyChange?.(busy);
  }, [onTransferBusyChange]);

  const run = useCallback(async (action: AccountAction) => {
    if (requestRef.current !== null) return;
    const request = Symbol();
    requestRef.current = request;
    setPending(action);
    setFailedAction(null);

    try {
      let nextAccount: QuickSaveAccount | null = null;
      switch (action) {
        case "status":
          nextAccount = await invokeSafe<QuickSaveAccount | null>("quicksave_staging_status");
          break;
        case "connect":
          nextAccount = await invokeSafe<QuickSaveAccount>("quicksave_staging_connect");
          break;
        case "disconnect":
          await invokeSafe<void>("quicksave_staging_disconnect");
          break;
      }
      if (requestRef.current === request) setAccount(nextAccount);
    } catch {
      // Keep browser sign-in error details out of the UI and global diagnostics.
      if (requestRef.current === request) setFailedAction(action);
    } finally {
      if (requestRef.current === request) {
        requestRef.current = null;
        setPending(null);
      }
    }
  }, []);

  useEffect(() => {
    void run("status");
    return () => { requestRef.current = null; };
  }, [run]);

  const status = pending === "status"
    ? translate("common.loading")
    : pending === "connect"
      ? translateSource("Sign in to FastStore in your browser, then return to No Land.")
      : account === undefined
        ? null
        : translate(account ? "common.connected" : "common.disconnected");

  return (
    <Card className="space-y-4 p-6">
      <div className="flex flex-wrap items-center gap-2">
        <h3 className="text-lg font-display text-neon-cyan">
          {translateSource("FastStore account")}
        </h3>
        <span className="text-xs uppercase tracking-wide text-amber-300">
          {translateSource("Staging only")}
        </span>
      </div>
      <p className="text-sm text-gray-400">
        {translateSource("This connects your FastStore staging account. It does not activate managed backup storage or change your existing storage providers and keys.")}
      </p>
      <p role="status" className="text-sm text-gray-200 empty:hidden">{status}</p>
      {account && (
        <div className="space-y-1 text-sm text-gray-400">
          {account.displayName && account.displayName !== account.email && (
            <p className="break-words text-gray-200">{account.displayName}</p>
          )}
          <p className="break-words text-gray-200">{account.email}</p>
          <dl className="flex flex-wrap items-baseline gap-x-2">
            <dt>{translateSource("Device ID")}</dt>
            <dd className="break-all font-mono">{account.deviceId}</dd>
          </dl>
        </div>
      )}
      {failedAction && (
        <p role="alert" className="rounded border border-red-500/50 bg-red-900/30 p-3 text-sm text-red-300">
          {translateSource(ERROR_MESSAGES[failedAction])}
        </p>
      )}
      {failedAction === "status" ? (
        <Button type="button" variant="ghost" onClick={() => void run("status")}>
          {translate("common.retry")}
        </Button>
      ) : account ? (
        <Button
          type="button"
          variant="ghost"
          onClick={() => void run("disconnect")}
          disabled={pending !== null || transferring}
          loading={pending === "disconnect"}
          loadingText={translateSource("Disconnecting…")}
        >
          {translateSource("Disconnect on this device")}
        </Button>
      ) : (
        <Button
          type="button"
          onClick={() => void run("connect")}
          disabled={pending !== null || account === undefined}
          loading={pending === "connect"}
          loadingText={translateSource("Signing in…")}
        >
          {translateSource("Sign in with FastStore")}
        </Button>
      )}
      {account && (
        <FastStoreTransferTest
          key={`${account.id}:${account.deviceId}`}
          accountId={account.id}
          deviceId={account.deviceId}
          remoteInstanceId={remoteInstanceId}
          direction={transferDirection}
          onTransferBusyChange={handleTransferBusyChange}
        />
      )}
    </Card>
  );
}
