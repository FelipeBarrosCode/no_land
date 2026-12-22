import { useEffect, useState } from "react";
import { Button } from "../../components/ui/Button";
import { translateSource } from "../../lib/i18n";
import { invokeSafe } from "../../lib/tauri";

type Setup = { ready?: boolean; code?: string; recover?: boolean };

export function FastStoreBackupSetup({ profileId, disabled }: { profileId: string; disabled: boolean }) {
  const [installed, setInstalled] = useState<boolean>();
  const [draft, setDraft] = useState<Setup>();
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    setInstalled(undefined);
    setDraft(undefined);
    setCode("");
    setError("");
    invokeSafe<boolean>("faststore_key_installed", { profileId })
      .then(value => { if (active) setInstalled(value); })
      .catch(() => { if (active) setInstalled(false); });
    return () => { active = false; };
  }, [profileId]);
  useEffect(() => {
    if (!draft) return;
    const timer = window.setTimeout(() => {
      setDraft(undefined);
      setCode("");
      setError(translateSource("Setup expired. Start again to enable backups."));
    }, 600000);
    return () => window.clearTimeout(timer);
  }, [draft]);

  async function submit() {
    setBusy(true);
    setError("");
    try {
      if (!draft) {
        const next = await invokeSafe<Setup>("begin_faststore_backup_setup", { profileId });
        if (next.ready) setInstalled(true);
        else setDraft(next);
      } else {
        await invokeSafe("finish_faststore_backup_setup", { profileId, code });
        setDraft(undefined);
        setInstalled(true);
      }
    } catch {
      setDraft(undefined);
      setError(draft ? translateSource("Could not confirm the backup key. Keep your saved recovery code and restart setup.")
        : translateSource("Could not enable backups. Sign in with the connected account and check FastStore storage access."));
    } finally {
      setCode("");
      setBusy(false);
    }
  }

  if (installed === undefined) return null;
  if (installed) return <p className="my-3 text-sm text-gray-300">{translateSource("Backup key installed. Select FastStore when uploading an application.")}</p>;
  return <div className="my-3 grid gap-2 text-sm text-gray-300">
    {draft && <>
      {draft.code && <>
        <p>{translateSource("Save this recovery code in your password manager. You’ll need it on another device. Never share it.")}</p>
        <code className="select-text break-all rounded bg-black/50 p-2">{draft.code}</code>
      </>}
      <label>{draft.recover ? translateSource("Enter your existing FastStore recovery code") : translateSource("Re-enter the saved code")}
        <input type="password" autoComplete="off" spellCheck={false} value={code} onChange={event => setCode(event.target.value)}
          className="mt-2 w-full rounded border border-gray-500 bg-black/60 p-2" />
      </label>
      <Button variant="ghost" disabled={busy} onClick={() => {setDraft(undefined); setCode("");}}>{translateSource("Cancel")}</Button>
    </>}
    {error && <p role="alert" className="text-amber-300">{error}</p>}
    <Button variant="primary" disabled={disabled || busy || (!!draft && !/^QS2-[A-Za-z0-9_-]{43}$/.test(code.trim()))} onClick={submit}>
      {busy ? translateSource("Verifying…") : draft ? translateSource("Confirm recovery code") : translateSource("Enable backups")}
    </Button>
  </div>;
}
