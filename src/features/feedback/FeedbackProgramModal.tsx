import { useEffect, useState } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { Button } from "../../components/ui/Button";
import { translate } from "../../lib/i18n";
import { feedbackProgramNotices } from "../../lib/feedbackBackend";
import { canJoinFeedback } from "../../lib/feedbackModel";
import type { FeedbackOptionalProfile, FeedbackProgramDocument } from "../../lib/feedbackTypes";
import { FeedbackDialog } from "./FeedbackDialog";
import { useFeedbackStore } from "./feedbackStore";
import { Dropdown, DropdownOption } from "../../components/ui/Dropdown";

const inputClass = "mt-1 w-full border border-[#495188] bg-[#0b0f23] p-2 text-[#dff8ff]";
const noticeRetryIntervalMs = 10_000;

export function FeedbackProgramModal({ onClose }: { onClose: () => void }) {
  const status = useFeedbackStore((s) => s.status);
  const statusError = useFeedbackStore((s) => s.statusError);
  const controlError = useFeedbackStore((s) => s.controlError);
  const busy = useFeedbackStore((s) => s.controlBusy);
  const refreshStatus = useFeedbackStore((s) => s.refreshStatus);
  const enroll = useFeedbackStore((s) => s.enroll);
  const consent = useFeedbackStore((s) => s.consent);
  const deleteContributions = useFeedbackStore((s) => s.deleteContributions);
  const [notices, setNotices] = useState<FeedbackProgramDocument | null>(null);
  const [noticeError, setNoticeError] = useState<string | null>(null);
  const [loadingNotices, setLoadingNotices] = useState(false);
  const [accepted, setAccepted] = useState(false);
  const [optionalContext, setOptionalContext] = useState(false);
  const [profile, setProfile] = useState<FeedbackOptionalProfile>({});

  const [confirmDelete, setConfirmDelete] = useState(false);
  const [linkError, setLinkError] = useState<string | null>(null);

  useEffect(() => { void refreshStatus(); }, [refreshStatus]);

  // Only an open dialog reads notices. Recheck an unavailable response on focus, not while the user is accepting a valid one.
  useEffect(() => {
    setNotices(null);
    setNoticeError(null);
    setLoadingNotices(false);
    setAccepted(false);
    if (!status.configured) return;

    let disposed = false;
    let inFlight = false;
    let available = false;
    let lastAttemptAt = -Infinity;
    async function loadNotices() {
      if (disposed || inFlight || available || Date.now() - lastAttemptAt < noticeRetryIntervalMs) return;
      inFlight = true;
      lastAttemptAt = Date.now();
      setLoadingNotices(true);
      setNoticeError(null);
      setNotices(null);
      try {
        const document = await feedbackProgramNotices();
        if (disposed) return;
        available = document.available && !document.collectionPaused;
        setNotices(document);
      } catch {
        if (!disposed) setNoticeError(translate("feedback.program.noticeError"));
      } finally {
        inFlight = false;
        if (!disposed) setLoadingNotices(false);
      }
    }
    const onFocus = () => { void loadNotices(); };
    void loadNotices();
    if (typeof window !== "undefined") window.addEventListener("focus", onFocus);
    return () => {
      disposed = true;
      if (typeof window !== "undefined") window.removeEventListener("focus", onFocus);
    };
  }, [status.configured]);

  useEffect(() => {
    setOptionalContext(false);
    setAccepted(false);
    setProfile({});

  }, [status.enrollmentStatus, status.consentEpoch]);

  const hasIdentity = status.userId !== null || status.installationId !== null;
  const enrolled = status.enrollmentStatus === "enrolled";
  const deletionAcknowledged = status.enrollmentStatus === "deleted" && status.receiptStatus === "completed" &&
    status.pendingControlAction === null && !hasIdentity && !status.credentialRef && !status.deletionCodeRef;
  const deleting = status.pendingControlAction?.kind === "delete" ||
    ((status.enrollmentStatus === "deleted" || !!status.receiptId) && !deletionAcknowledged);
  const joining = status.rentalEnrollment === "required" && !deleting;
  const upgrade = enrolled && (status.privacyVersion !== "2" || status.termsVersion !== "2");
  const retryAcceptance = !deleting && (status.enrollmentStatus === "pending" ||
    (status.pendingControlAction?.kind === "accept_v2" && !status.pendingControlAction.withdrawAfterAcknowledgement));
  const manageContext = enrolled && status.rentalEnrollment === "ready";
  const profileValid = !optionalContext || !profile.country || profile.country.length === 2;
  const joinNoticesReady = joining && canJoinFeedback(status, notices);
  const canJoin = joinNoticesReady && profileValid;
  const joinBlockedReason = !status.configured ? translate("feedback.program.notConfigured") :
    !status.supported ? translate("feedback.program.notSupported") :
    loadingNotices || (!notices && !noticeError) ? translate("feedback.program.loading") :
    noticeError ?? (notices?.collectionPaused ? translate("feedback.program.enrollmentPaused") :
      translate("feedback.program.unavailable"));
  async function join() {
    if (!accepted || !canJoin || !notices) return;
    const optionalProfile = optionalContext && !enrolled
      ? Object.fromEntries(Object.entries(profile).filter(([, value]) => value?.trim())) as FeedbackOptionalProfile : {};
    await enroll({ privacyVersion: notices.privacyVersion, termsVersion: notices.termsVersion,
      participationAccepted: true, optionalContextEnabled: optionalContext, optionalProfile });
    setAccepted(false);
  }
  async function showPolicy(url: string) {
    setLinkError(null);
    try { await openUrl(url); }
    catch { setLinkError(translate("feedback.program.linkError")); }
  }
  const setProfileValue = (key: keyof FeedbackOptionalProfile, value: string) => setProfile((old) => ({ ...old, [key]: value }));

  return (
    <FeedbackDialog title={translate("feedback.program")} onClose={onClose}>
      <section className="space-y-2 rounded border border-[#495188] bg-[#0b0f23] p-3">
        <h3 className="font-display text-xs text-neon-cyan">{translate("feedback.program.heading")}</h3>
        <p>{translate("feedback.program.participationOptional")}</p>
        <p>{translate("feedback.program.collected")}</p>
        <p>{translate("feedback.program.identityBefore")} <strong>{translate("feedback.program.pseudonymous")}</strong>{translate("feedback.program.identityAfter")}</p>
        <p>{translate("feedback.program.visibility")}</p>
        <p>{translate("feedback.program.retention")}</p>
        <p>{translate("feedback.program.readPolicies")}</p>
      </section>

      <section className="space-y-2" aria-label={translate("feedback.program.status")} aria-live="polite">
        <p><strong>{status.enabled ? translate("feedback.program.contributing") : translate("feedback.program.notContributing")}</strong></p>
        <p>{!status.configured ? translate("feedback.program.notConfigured") :
          !status.supported ? translate("feedback.program.notSupported") :
          translate("feedback.program.enrollment", { status: status.enrollmentStatus.replace(/_/g, " ") })}</p>
        {status.collectionPaused && <p className="text-[#ffd78a]">{translate("feedback.program.paused")}</p>}
        {status.statusMessage && <p className="break-words text-[#ffd78a]">{status.statusMessage}</p>}
        {status.pendingControlAction && <p className="rounded border border-[#ffd78a] p-2 text-[#ffd78a]">
          {translate("feedback.program.pendingControl", { action: status.pendingControlAction.kind === "delete" ? translate("feedback.program.deletion") :
            !status.pendingControlAction.enabled || status.pendingControlAction.withdrawAfterAcknowledgement ? translate("feedback.program.withdrawal") :
            translate("feedback.program.consentChange") })}
        </p>}
        <p>{translate("feedback.program.pendingSummaries", { count: status.pendingSessions })}</p>
        {status.receiptId && <p className="break-all">{translate("feedback.program.receipt", { receipt: status.receiptId, status: status.receiptStatus || translate("feedback.program.unconfirmed") })}</p>}
        {statusError && <p role="alert" className="text-[#ffd78a]">{statusError}</p>}
        {controlError && <p role="alert" className="text-[#ffd78a]">{controlError}</p>}
        {status.rentalEnrollment === "ready" && <p>{translate("feedback.program.joined")}</p>}
        {status.rentalEnrollment === "unavailable" && <p role="alert" className="text-[#ffd78a]">{translate("feedback.program.unverified")}</p>}
        {busy && <p role="status">{translate("feedback.program.busy")}</p>}
      </section>

      <section className="space-y-2" aria-label={translate("feedback.program.policies")}>
        {!joining && loadingNotices && <p role="status">{translate("feedback.program.loading")}</p>}
        {!joining && noticeError && <p role="alert" className="text-[#ffd78a]">{noticeError}</p>}
        {notices && <>
          {!notices.available && <p className="text-[#ffd78a]">{translate("feedback.program.unavailable")}</p>}
          {notices.collectionPaused && <p className="text-[#ffd78a]">{translate("feedback.program.enrollmentPaused")}</p>}
          <p className="whitespace-pre-wrap break-words">{notices.disclosure}</p>
          <p className="break-words">{translate("feedback.program.contact", { contact: notices.contact || translate("feedback.program.noContact") })}</p>
          <div className="flex flex-wrap gap-2">
            {[[translate("feedback.program.privacy"), notices.privacyUrl], [translate("feedback.program.terms"), notices.termsUrl], [translate("feedback.program.deletionResource"), notices.deletionUrl]].map(([label, url]) =>
              url ? <Button key={label} variant="ghost" onClick={() => void showPolicy(url)}>{label}</Button> : <span key={label}>{translate("feedback.program.policyUnavailable", { label })}</span>)}
          </div>
          <p className="text-sm">{translate("feedback.program.versions", { privacy: notices.privacyVersion, terms: notices.termsVersion })}</p>
        </>}
        {linkError && <p role="alert" className="text-[#ffd78a]">{linkError}</p>}
      </section>

      {joinNoticesReady && <fieldset disabled={busy} className="space-y-3 border border-[#495188] p-3">
        <legend>{translate("feedback.program.context")}</legend>
        <label className="flex items-start gap-2">
          <input type="checkbox" className="mt-1 h-5 w-5 shrink-0" checked={optionalContext}
            onChange={(e) => { setOptionalContext(e.target.checked); if (!e.target.checked) setProfile({}); }} />
          <span>{translate("feedback.program.contextConsent")}</span>
        </label>
        {!enrolled && optionalContext && <div className="grid gap-3 sm:grid-cols-2">
          <label>{translate("feedback.program.country")}
            <input className={inputClass} maxLength={2} placeholder={translate("feedback.program.countryExample")} value={profile.country ?? ""}
              onChange={(e) => setProfileValue("country", e.target.value.toUpperCase().replace(/[^A-Z]/g, ""))} />
          </label>
          <label>{translate("feedback.program.region")}
            <Dropdown value={profile.region ?? ""} onValueChange={(nextValue) => setProfileValue("region", nextValue)}>
              <DropdownOption value="">{translate("feedback.program.preferNot")}</DropdownOption>
              {["Africa", "Asia", "Europe", "North America", "South America", "Oceania"].map((value) => <DropdownOption key={value}>{value}</DropdownOption>)}
            </Dropdown>
          </label>
          <label>{translate("feedback.program.connection")}
            <Dropdown value={profile.connectionCategory ?? ""} onValueChange={(nextValue) => setProfileValue("connectionCategory", nextValue)}>
              <DropdownOption value="">{translate("feedback.program.preferNot")}</DropdownOption>
              {["ethernet", "wifi", "cellular", "other", "unknown"].map((value) => <DropdownOption key={value} value={value}>{value}</DropdownOption>)}
            </Dropdown>
          </label>
          <label>{translate("feedback.program.bandwidth")}
            <Dropdown value={profile.bandwidthTier ?? ""} onValueChange={(nextValue) => setProfileValue("bandwidthTier", nextValue)}>
              <DropdownOption value="">{translate("feedback.program.preferNot")}</DropdownOption>
              {["under_25_mbps", "25_100_mbps", "100_300_mbps", "over_300_mbps", "unknown"].map((value) => <DropdownOption key={value} value={value}>{value.replace(/_/g, " ")}</DropdownOption>)}
            </Dropdown>
          </label>
        </div>}
      </fieldset>}

      {manageContext && <section className="space-y-3 border border-[#495188] p-3">
        <h3 className="font-display text-xs">{translate("feedback.program.context")}</h3>
        <p>{translate("feedback.program.contextRemoval")}</p>
        <Button variant="secondary" disabled={busy || status.pendingControlAction !== null}
          onClick={() => void consent(true, !status.optionalContextEnabled)}>{status.optionalContextEnabled ?
            translate("feedback.program.removeContext") : translate("feedback.program.shareContext")}</Button>
      </section>}

      {retryAcceptance && <section className="space-y-2">
        {status.enrollmentStatus === "pending" && <p className="text-[#ffd78a]">{translate("feedback.program.recovery")}</p>}
        <Button variant="secondary" disabled={busy} onClick={() => void enroll(null)}>{translate("feedback.program.retryAcceptance")}</Button>
      </section>}

      {joining && <section className="space-y-3">
        {deletionAcknowledged && <p>{translate("feedback.program.deleted")}</p>}
        {!profileValid && <p role="alert" className="text-[#ffd78a]">{translate("feedback.program.invalidCountry")}</p>}
        {upgrade ? <p>{translate("feedback.program.policyChanged")}</p> : enrolled && <p>{translate("feedback.program.rejoining")}</p>}
        {joinNoticesReady ? <label className="flex items-start gap-2">
          <input type="checkbox" className="mt-1 h-5 w-5 shrink-0" checked={accepted} disabled={busy}
            onChange={(e) => setAccepted(e.target.checked)} />
          <span>{translate("feedback.program.participationConsent")}</span>
        </label> : <p role="status" className="text-[#ffd78a]">{joinBlockedReason}</p>}
        <div className="flex flex-wrap gap-2">
          {joinNoticesReady && <Button disabled={!canJoin || !accepted || busy} loading={busy} onClick={() => void join()}>{upgrade ? translate("feedback.program.acceptUpdated") : enrolled ? translate("feedback.program.rejoin") : deletionAcknowledged ? translate("feedback.program.joinAgain") : translate("feedback.program.join")}</Button>}
          <Button variant="ghost" disabled={busy} onClick={onClose}>{translate("feedback.program.notNow")}</Button>
        </div>
      </section>}

      {hasIdentity && <section className="space-y-3 border-t border-[#495188] pt-3">
        <h3 className="font-display text-xs">{translate("feedback.program.stopOrDelete")}</h3>
        {!deleting && enrolled && <Button variant="ghost" disabled={busy} onClick={() => void consent(false, false)}>{translate("feedback.program.stop")}</Button>}
        {joining && status.enabled && status.optionalContextEnabled && <>
          <p>{translate("feedback.program.contextRemoval")}</p>
          <Button variant="ghost" disabled={busy} onClick={() => void consent(true, false)}>{translate("feedback.program.removeContext")}</Button>
        </>}
        <p>{translate("feedback.program.deleteHelp")}</p>
        {!confirmDelete ? <Button variant="danger" disabled={busy} onClick={() => setConfirmDelete(true)}>{translate("feedback.program.delete")}</Button> : <div className="space-y-2 rounded border border-[#ff8ca2] p-3">
          <p>{translate("feedback.program.deleteConfirmHelp")}</p>
          <div className="flex flex-wrap gap-2">
            <Button variant="danger" disabled={busy} onClick={() => { void deleteContributions().then(() => setConfirmDelete(false)); }}>{translate("feedback.program.deleteConfirm")}</Button>
            <Button variant="ghost" disabled={busy} onClick={() => setConfirmDelete(false)}>{translate("common.cancel")}</Button>
          </div>
        </div>}
      </section>}
    </FeedbackDialog>
  );
}
