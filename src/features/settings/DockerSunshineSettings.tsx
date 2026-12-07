import { useRef, useState } from "react";
import { Button } from "../../components/ui/Button";
import { InputField } from "../../components/ui/InputField";
import {
  getInstanceSunshineSettings,
  resetInstanceSunshineSettings,
  updateInstanceSunshineSettings,
} from "../../lib/backend";
import { errorMessage } from "../../lib/errorMessage";
import { translateSource } from "../../lib/i18n";

type Props = {
  instanceId: number;
  username: string;
  password: string;
};

const fields = [
  { key: "nvenc_preset", label: "NVENC preset (1–7)", min: 1, max: 7 },
  { key: "fec_percentage", label: "Forward error correction (0–100%)", min: 0, max: 100 },
] as const;

function validValue(value: string, min: number, max: number) {
  return /^\d{1,3}$/.test(value) && Number(value) >= min && Number(value) <= max;
}

export function DockerSunshineSettings({ instanceId, username, password }: Props) {
  const [saved, setSaved] = useState<Record<string, string> | null>(null);
  const [draft, setDraft] = useState<Record<string, string>>({});
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const inFlight = useRef(false);
  const available = Boolean(username && password);

  const changed = fields.filter(({ key }) => draft[key] !== saved?.[key]);
  const valid = changed.length > 0 && changed.every(({ key, min, max }) =>
    validValue(draft[key] ?? "", min, max));

  async function run(action: "read" | "save" | "reset") {
    if (inFlight.current) return;
    inFlight.current = true;
    setBusy(true);
    setError(null);
    try {
      if (action === "save") {
        const values = Object.fromEntries(changed.map(({ key }) => [key, Number(draft[key])]));
        await updateInstanceSunshineSettings(instanceId, values, username, password);
      } else if (action === "reset") {
        await resetInstanceSunshineSettings(instanceId, username, password);
      }
      const { raw } = await getInstanceSunshineSettings(instanceId, username, password);
      const values = Object.fromEntries(fields.map(({ key }) =>
        [key, typeof raw[key] === "number" ? String(raw[key]) : ""]));
      setSaved(values);
      setDraft(values);
    } catch (cause) {
      setSaved(null);
      setError(errorMessage(cause));
    } finally {
      inFlight.current = false;
      setBusy(false);
    }
  }

  return (
    <div className="min-w-0 rounded border border-[#343b61] bg-[#0b1027] p-3">
      <p className="text-white">{translateSource("Rental")} {instanceId}</p>
      <p className="mt-1 text-sm text-[#8fb4d4]">
        {translateSource("Saving or resetting restarts the managed desktop and Sunshine. Stop streaming before applying changes.")}
      </p>
      {saved && (
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          {fields.map(({ key, label, min, max }) => (
            <InputField key={key} label={translateSource(label)} type="number"
              min={min} max={max} step={1} value={draft[key] ?? ""} disabled={busy}
              onChange={(event) => setDraft({ ...draft, [key]: event.target.value })} />
          ))}
        </div>
      )}
      <div className="mt-3 flex flex-wrap gap-2">
        <Button variant="secondary" disabled={busy || !available} onClick={() => void run("read")}>
          {translateSource("Read Sunshine settings")}
        </Button>
        {saved && <>
          <Button disabled={busy || !valid} onClick={() => void run("save")}>
            {translateSource("Save and restart")}
          </Button>
          <Button variant="secondary" disabled={busy} onClick={() => void run("reset")}>
            {translateSource("Reset and restart")}
          </Button>
        </>}
      </div>
      {error && <p role="alert" className="mt-2 text-sm text-[#ffcf8a]">{error}</p>}
    </div>
  );
}
