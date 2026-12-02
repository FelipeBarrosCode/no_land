import { useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui/Button";
import { Card } from "../../components/ui/Card";
import { translate } from "../../lib/i18n";
import { invokeSafe } from "../../lib/tauri";
import type { FrontendError, OfferCandidate, OfferSearchCoverage, ServerPreferences } from "../../lib/types";

type TestOffer = { offer: OfferCandidate; hourlyMicrousd: number };
type Quotes = {
  quoteId: string;
  templateHash: string;
  launchMode: string;
  storageGb: number;
  offers: TestOffer[];
  coverage: OfferSearchCoverage;
};
type SearchResult = { key: string; quotes: Quotes | null } | { key: string; error: string };

function errorMessage(error: Partial<FrontendError> | undefined) {
  return error?.details || error?.message || translate("offers.docker.error");
}

function price(hourlyMicrousd: number) {
  return (hourlyMicrousd / 1_000_000).toFixed(6).replace(/0{1,2}$/, "");
}

export function DockerOfferPreview({ preferences, busy, onRented, onRefreshRentals }: {
  preferences: ServerPreferences;
  busy: boolean;
  onRented: (instanceId: string) => void;
  onRefreshRentals: () => Promise<void>;
}) {
  const [result, setResult] = useState<SearchResult | null>(null);
  const [selection, setSelection] = useState<{ quoteId: string; candidateKey: string } | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [renting, setRenting] = useState(false);
  const [rentalError, setRentalError] = useState<string | null>(null);
  const submitting = useRef(false);
  const hash = preferences.dockerTemplateHash;
  const searchKey = JSON.stringify([preferences, refresh]);
  const localDev = typeof window !== "undefined" && window.location?.protocol === "http:" &&
    ["localhost", "127.0.0.1", "[::1]"].includes(window.location.hostname);

  useEffect(() => {
    if (!localDev || !hash) return;
    let active = true;
    const timer = window.setTimeout(() => {
      void invokeSafe<Quotes | null>("search_docker_test_offers").then((quotes) => {
        if (active) setResult({ key: searchKey, quotes });
      }).catch((error: Partial<FrontendError> | undefined) => {
        if (active) setResult({ key: searchKey, error: errorMessage(error) });
      });
    }, 200);
    return () => { active = false; window.clearTimeout(timer); };
  }, [hash, localDev, searchKey]);

  if (!localDev || !hash) return null;
  const current = result?.key === searchKey ? result : null;
  const quotes = current && "quotes" in current ? current.quotes : null;
  if (current && "quotes" in current && !quotes) return null;

  async function confirm(quoteId: string, candidateKey: string) {
    if (submitting.current || busy) return;
    submitting.current = true;
    setRenting(true);
    setRentalError(null);
    try {
      const instanceId = await invokeSafe<string>("rent_docker_test_offer", { quoteId, candidateKey });
      onRented(instanceId);
    } catch (error) {
      setRentalError(errorMessage(error as Partial<FrontendError> | undefined));
      setSelection(null);
      setRefresh((value) => value + 1);
      void onRefreshRentals();
    } finally {
      submitting.current = false;
      setRenting(false);
    }
  }


  return (
    <Card className="mb-3 space-y-2" aria-label={translate("offers.docker.preview")}>
      <h3 className="font-display text-sm text-neon-cyan">{translate("offers.docker.preview")}</h3>
      <p>{translate("offers.docker.unverified")}</p>
      {rentalError && <p role="alert" className="break-words text-[#ffd78a]">{rentalError}</p>}

      {!current ? <p role="status">{translate("generated.bbe907781f630060")}</p>
        : "error" in current ? <p role="alert" className="break-words text-[#ffd78a]">{current.error}</p>
        : quotes && <>
          {quotes.coverage.partitions.some(({ failed, truncated }) => failed || truncated) &&
            <p role="status" className="text-[#ffd78a]">{translate("offers.coverage.partial")}</p>}
          {quotes.offers.length === 0 ? <p>{translate("offers.docker.empty")}</p> : (
            <ul className="grid gap-2 md:grid-cols-2">
              {quotes.offers.map(({ offer, hourlyMicrousd }) => (
                <li key={offer.candidateKey} className="min-w-0 rounded border border-[#3a4068] px-3 py-2">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span><strong>{offer.gpuName}</strong> · {offer.locationLabel} · {translate("offers.docker.price", { price: price(hourlyMicrousd) })}</span>
                    <Button variant="secondary" disabled={busy || renting} onClick={() => {
                      setRentalError(null);
                      setSelection({ quoteId: quotes.quoteId, candidateKey: offer.candidateKey });
                    }}>{translate("offers.docker.rent")}</Button>
                  </div>
                  {selection?.quoteId === quotes.quoteId && selection.candidateKey === offer.candidateKey && (
                    <div className="mt-2 space-y-2 border-t border-neon-cyan/50 pt-2">
                      <p className="break-words text-sm">{quotes.storageGb} {translate("generated.b4043b0b8297e379")} · {quotes.launchMode} · <code>{quotes.templateHash}</code></p>
                      <p className="text-sm text-[#ffd78a]">{translate("offers.docker.cost")}</p>
                      <div className="flex flex-wrap gap-2">
                        <Button variant="ghost" disabled={renting} onClick={() => setSelection(null)}>{translate("generated.19766ed6ccb2f4a3")}</Button>
                        <Button variant="secondary" disabled={busy || renting} loading={renting} loadingText={translate("offers.docker.renting")}
                          onClick={() => void confirm(quotes.quoteId, offer.candidateKey)}>
                          {translate("offers.docker.confirm")}
                        </Button>
                      </div>
                    </div>
                  )}
                </li>
              ))}
            </ul>
          )}
        </>}
    </Card>
  );
}
