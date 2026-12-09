import { translateSource } from "../../lib/i18n";
import { useAppStore } from "../../store/appStore";
import { Dropdown, DropdownOption } from "../../components/ui/Dropdown";

/** Select the repository used by the normal game upload/catalog/restore flow. */
export function StorageTransferProviderSelect({ disabled }: { disabled: boolean }) {
  const profiles = useAppStore(state => state.sharedStorageProfiles);
  const activate = useAppStore(state => state.setActiveStorageProfile);
  const active = profiles.find(profile => profile.active) ?? profiles[0];

  return (
    <div className="mb-4 grid gap-1 text-sm text-[#b4c8de]">
      {translateSource("Transfer provider")}
      <Dropdown
        aria-label={translateSource("Transfer provider")}
        className="rounded border border-[#30365d] bg-[#11162a] px-2 py-1 text-white"
        value={active?.id ?? ""}
        disabled={disabled || profiles.length === 0}
        onValueChange={value => void activate(value)}
      >
        {profiles.length === 0 && <DropdownOption value="">{translateSource("Connect a storage provider in Settings")}</DropdownOption>}
        {profiles.map(profile => (
          <DropdownOption key={profile.id} value={profile.id}>
            {profile.displayName} — {profile.providerLabel}
          </DropdownOption>
        ))}
      </Dropdown>
    </div>
  );
}
