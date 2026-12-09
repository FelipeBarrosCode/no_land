import { translateSource } from "../../lib/i18n";

export function StorageAnalyticsOption({ checked, disabled, onChange }: {
  checked: boolean;
  disabled: boolean;
  onChange: (checked: boolean) => void;
}) {
  if (!import.meta.env.DEV) return null;
  return (
    <label className="my-3 flex items-center gap-2 text-sm text-[#b4c8de]">
      <input type="checkbox" checked={checked} disabled={disabled}
        onChange={event => onChange(event.target.checked)} />
      {translateSource("Save transfer analytics to database")}
    </label>
  );
}
