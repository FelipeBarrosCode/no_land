import { useState } from "react";
import { Button } from "../../components/ui/Button";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import { translate, translateSource } from "../../lib/i18n";
import { QuickSaveAccountCard } from "../shared-storage/QuickSaveAccountCard";
import type { FastStoreTransferDirection } from "../shared-storage/FastStoreTransferTest";

export type StorageTransferProvider = "shared-storage" | "faststore-test";

interface ProviderProps {
  provider: StorageTransferProvider;
  onChange: (provider: StorageTransferProvider) => void;
  disabled: boolean;
}

export function StorageTransferProviderSelect({ provider, onChange, disabled }: ProviderProps) {
  if (!import.meta.env.DEV) return null;
  return (
    <label className="mb-4 grid gap-1 text-sm text-[#b4c8de]">
      {translateSource("Transfer provider")}
      <select
        className="rounded border border-[#30365d] bg-[#11162a] px-2 py-1 text-white"
        value={provider}
        disabled={disabled}
        onChange={(event) => onChange(event.target.value === "faststore-test" ? "faststore-test" : "shared-storage")}
      >
        <option value="shared-storage">{translateSource("Current Shared Storage provider")}</option>
        <option value="faststore-test">{translateSource("FastStore — staging file test")}</option>
      </select>
    </label>
  );
}

interface ModalProps {
  instanceId: number;
  direction: FastStoreTransferDirection;
  onChangeProvider: ProviderProps["onChange"];
  onClose: () => void;
}

export function FastStoreTransferModal({ instanceId, direction, onChangeProvider, onClose }: ModalProps) {
  const [transferring, setTransferring] = useState(false);
  return (
    <ModalFrame panelClassName="glass-panel pixel-frame max-w-3xl" labelledBy="faststore-transfer-modal-title">
      <div className="flex shrink-0 items-center justify-between border-b-2 border-[#3e4270] px-5 py-4">
        <h2 id="faststore-transfer-modal-title" className="font-display text-base text-white">
          {direction === "upload" ? translateSource("FastStore test upload") : translateSource("FastStore test download")}
        </h2>
        <Button variant="ghost" onClick={onClose} disabled={transferring}>{translate("common.close")}</Button>
      </div>
      <ModalBody className="px-5 py-4">
        <StorageTransferProviderSelect provider="faststore-test" onChange={onChangeProvider} disabled={transferring} />
        <QuickSaveAccountCard
          remoteInstanceId={instanceId}
          transferDirection={direction}
          onTransferBusyChange={setTransferring}
        />
      </ModalBody>
    </ModalFrame>
  );
}
