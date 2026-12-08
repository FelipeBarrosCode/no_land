import { useEffect, useRef, useState } from "react";
import { translate } from "../../lib/i18n";
import { invokeSafe } from "../../lib/tauri";
import type { FrontendError, OfferCandidate, OfferCountryAvailability, OfferSearchCoverage, ServerPreferences } from "../../lib/types";

type MarketPage = {
  marketId: string;
  storageGb: number;
  minimumStorageGb: number;
  offers: { offer: OfferCandidate; hourlyMicrousd: number }[];
  coverage: OfferSearchCoverage;
  page: number;
  totalOffers: number;
  hasNextPage: boolean;
  availableCountries: OfferCountryAvailability[];
};

type QuoteRequest = { marketId: string; candidateKey: string; storageGb: number };
type RentalQuote = { quoteId: string; storageGb: number; hourlyMicrousd: number; templateHash: string; launchMode: string };
type ReadResult<T> = { key: string; value: T } | { key: string; error: string };

export function dockerRentalError(error: unknown) {
  const failure = error as Partial<FrontendError> | undefined;
  return failure?.details || failure?.message || translate("offers.docker.error");
}

export function useDockerTestOffers(open: boolean, preferences: ServerPreferences, paused = false) {
  const [result, setResult] = useState<ReadResult<MarketPage | null> | null>(null);
  const [revision, setRevision] = useState(0);
  const requestedRefresh = useRef(0);
  const freshOpen = useRef(true);
  const [target, setTarget] = useState<{ scope: string; page: number } | null>(null);
  const enabled = Boolean(preferences.dockerTemplateHash) && typeof window !== "undefined" &&
    window.location?.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(window.location.hostname);
  const scope = JSON.stringify(preferences);
  const page = target?.scope === scope ? target.page : 1;
  const key = JSON.stringify([scope, page, revision]);

  useEffect(() => {
    if (!open) {
      freshOpen.current = true;
      setResult(null);
      return;
    }
    if (!enabled) return;
    let active = true;
    const timer = window.setTimeout(() => {
      const refresh = freshOpen.current || revision !== requestedRefresh.current;
      freshOpen.current = false;
      requestedRefresh.current = revision;
      void invokeSafe<MarketPage | null>("search_docker_test_offers", { page, pageSize: 9, refresh }).then((value) => {
        if (active) setResult({ key, value });
      }).catch((error: unknown) => {
        if (active) setResult({ key, error: dockerRentalError(error) });
      });
    }, 200);
    return () => { active = false; window.clearTimeout(timer); };
  }, [open, enabled, key, page, revision]);

  useEffect(() => {
    if (!open || !enabled || paused) return;
    const refresh = () => {
      if (document.visibilityState !== "hidden") setRevision((value) => value + 1);
    };
    const timer = window.setInterval(refresh, 60_000);
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [open, enabled, paused]);

  const current = open && enabled && result?.key === key ? result : null;
  const market = current && "value" in current ? current.value : null;
  return {
    available: enabled && !(current && "value" in current && market === null),
    loading: open && enabled && current === null,
    market,
    page: market?.page ?? page,
    error: current && "error" in current ? current.error : null,
    setPage: (next: number) => setTarget({ scope, page: Math.max(1, next) }),
    refresh: () => setRevision((value) => value + 1),
  };
}

export function useDockerStorageQuote(request: QuoteRequest | null) {
  const [result, setResult] = useState<ReadResult<RentalQuote> | null>(null);
  const { marketId, candidateKey, storageGb } = request ?? {};
  const key = JSON.stringify([marketId, candidateKey, storageGb]);

  useEffect(() => {
    if (!marketId || !candidateKey || storageGb === undefined) {
      setResult(null);
      return;
    }
    let active = true;
    const timer = window.setTimeout(() => {
      void invokeSafe<RentalQuote>("quote_docker_test_offer", { marketId, candidateKey, storageGb }).then((value) => {
        if (active) setResult({ key, value });
      }).catch((error: unknown) => {
        if (active) setResult({ key, error: dockerRentalError(error) });
      });
    }, 300);
    return () => { active = false; window.clearTimeout(timer); };
  }, [key, marketId, candidateKey, storageGb]);

  const current = request && result?.key === key ? result : null;
  return {
    quote: current && "value" in current ? current.value : null,
    loading: request !== null && current === null,
    error: current && "error" in current ? current.error : null,
  };
}
