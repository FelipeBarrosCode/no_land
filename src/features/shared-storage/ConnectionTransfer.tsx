import { useState } from "react";
import { Button } from "../../components/ui/Button";
import { Card } from "../../components/ui/Card";
import { InputField } from "../../components/ui/InputField";
import { transferStorageConnections } from "../../lib/backend";
import { translateSource } from "../../lib/i18n";

interface Props {
  busy: boolean;
  canCopy: boolean;
  hasFastStore: boolean;
  onImported: () => Promise<void>;
}

export function ConnectionTransfer({ busy, canCopy, hasFastStore, onImported }: Props) {
  const [mode, setMode] = useState<"copy" | "import" | null>(null);
  const [pending, setPending] = useState(false);
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const importing = mode === "import";
  const disabled = busy || pending;

  function select(next: typeof mode) {
    setMode(next);
    setError("");
    setMessage("");
  }

  async function submit(form: HTMLFormElement) {
    if (disabled || !mode) return;
    const data = new FormData(form);
    const passphrase = String(data.get("passphrase") ?? "");
    const token = String(data.get("token") ?? "").trim();
    if (passphrase.trim().length < 12 || (importing && !token)) {
      setError(translateSource("Use a passphrase of at least 12 characters and fill in all fields."));
      return;
    }
    form.reset();
    setPending(true);
    setError("");
    try {
      const count = await transferStorageConnections(passphrase, importing ? token : undefined);
      setMode(null);
      setMessage(!importing ? translateSource("Encrypted token copied. Send the passphrase separately.")
        : count === 0 ? translateSource("These connections are already saved.")
          : translateSource("Connections added. Verify their destinations before backing up."));
      if (importing && count > 0) {
        await onImported().catch(() => setError(translateSource("Reopen Cloud Storage to refresh your connections.")));
      }
    } catch (reason) {
      setError(reason === "Transfer canceled." ? translateSource("Transfer canceled.")
        : importing ? translateSource("Could not import connections. Check the token, passphrase and local secret storage.")
          : translateSource("Could not copy the token. Check saved connections, local secret storage and clipboard access."));
    } finally {
      setPending(false);
    }
  }

  return (
    <Card className="space-y-4 p-6">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div>
          <h3 className="font-display text-lg text-neon-cyan">{translateSource("Transfer connections")}</h3>
          <p className="mt-1 text-sm text-gray-400">{translateSource("Copy cloud sign-ins and backup keys to another computer. Use the same app on both computers or switch between QuickSave and No Land.")}</p>
          {hasFastStore && <p className="text-sm text-gray-400">{translateSource("FastStore requires a separate sign-in.")}</p>}
        </div>
        {!mode && <div className="ml-auto flex flex-wrap justify-end gap-3">
          <Button variant="secondary" disabled={!canCopy || disabled} onClick={() => select("copy")}>{translateSource("Copy token")}</Button>
          <Button disabled={disabled} onClick={() => select("import")}>{translateSource("Import token")}</Button>
        </div>}
      </div>
      {mode && <form className="space-y-4" autoComplete="off" onSubmit={event => { event.preventDefault(); void submit(event.currentTarget); }}>
        <p className="text-sm text-gray-300">{importing
          ? translateSource("Paste a trusted token. Each connection keeps its own key. Your main key and existing connections stay in place.")
          : translateSource("Choose a new passphrase. Anyone with both the token and passphrase can access all included accounts and backups.")}</p>
        <div className="grid gap-4 sm:grid-cols-2">
          {importing && <InputField type="password" required name="token" autoComplete="off" spellCheck={false}
            label={translateSource("Transfer token")} placeholder={translateSource("Paste encrypted token")} />}
          <InputField type="password" name="passphrase" required minLength={12} maxLength={256} autoComplete="new-password"
            label={importing ? translateSource("Transfer passphrase") : translateSource("New transfer passphrase")}
            placeholder={translateSource("At least 12 characters")} />
        </div>
        <div className="flex flex-wrap justify-end gap-3">
          <Button type="button" variant="ghost" disabled={disabled} onClick={() => select(null)}>{translateSource("Cancel")}</Button>
          <Button type="submit" disabled={disabled} loading={pending}>{importing ? translateSource("Add connections") : translateSource("Encrypt and copy")}</Button>
        </div>
      </form>}
      {message && <p role="status" className="text-sm text-neon-lime">{message}</p>}
      {error && <p role="alert" className="text-sm text-red-300">{error}</p>}
    </Card>
  );
}
