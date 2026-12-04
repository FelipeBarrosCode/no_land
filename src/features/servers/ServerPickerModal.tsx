import { translate, translateSource } from "../../lib/i18n";
import { useEffect, useMemo, useRef, useState } from "react";
import { AIPromptHelper } from "../../components/ui/AIPromptHelper";
import { Button } from "../../components/ui/Button";
import { Card } from "../../components/ui/Card";
import { ModalBody, ModalFrame } from "../../components/ui/ModalFrame";
import type {
  OfferCandidate,
  OfferCountryAvailability,
  OfferSearchCoverage,
  ServerPreferences,
} from "../../lib/types";
import { APP_PROMPTS } from "../../prompts/appPrompts";
import { feedbackMachineId } from "../../lib/feedbackModel";
import { MachineFeedback } from "../feedback/MachineFeedback";
import { MachineReviewsModal } from "../feedback/MachineReviewsModal";
import { useFeedbackSummaries } from "../feedback/useFeedbackSummaries";
import { useFeedbackStore } from "../feedback/feedbackStore";
import { MIN_STORAGE_GB, storageAllocationLimit, isValidStorageAllocation } from "../../lib/storageAllocation";
import { Dropdown, DropdownOption } from "../../components/ui/Dropdown";
import { invokeSafe } from "../../lib/tauri";
import { FeedbackProgramModal } from "../feedback/FeedbackProgramModal";
import { dockerRentalError, useDockerStorageQuote, useDockerTestOffers } from "./useDockerTestOffers";

interface Props {
  open: boolean;
  onClose: () => void;
  offers: OfferCandidate[];
  offersCoverage: OfferSearchCoverage | null;
  selectedOfferKey: string | null;
  serverPreferences: ServerPreferences;
  storageGb: number;
  availableCountries: OfferCountryAvailability[];
  searchingOffers: boolean;
  offersPage: number;
  offersHasNextPage: boolean;
  busy: boolean;
  onSearchOffers: (page?: number) => Promise<void>;
  onNextPage: () => Promise<void>;
  onPreviousPage: () => Promise<void>;
  onManualLocationSave: (payload: {
    city: string;
    region: string;
    country: string;
    latitude: number;
    longitude: number;
  }) => Promise<void>;
  onSelectOffer: (candidateKey: string, storageGb: number) => Promise<void>;
  onDockerTestRent: (request: Promise<string>) => void;
  onUpdateServerPreferences: (
    payload: Partial<ServerPreferences>,
  ) => Promise<void>;
}

type CountryOption = {
  code: string;
  label: string;
  offerCount: number | null;
};

type SortMode =
  | "recommended"
  | "priceAsc"
  | "priceDesc"
  | "reliabilityDesc"
  | "reliabilityAsc";

const GLOBAL_COUNTRY_CODE = "GLOBAL";

/* Fallback shown while Vast availability is loading (or when it fails). */
const FALLBACK_COUNTRIES: CountryOption[] = [
  { code: GLOBAL_COUNTRY_CODE, label: "Global", offerCount: null },
  { code: "AU", label: "Australia", offerCount: null },
  { code: "BR", label: "Brazil", offerCount: null },
  { code: "CA", label: "Canada", offerCount: null },
  { code: "FR", label: "France", offerCount: null },
  { code: "DE", label: "Germany", offerCount: null },
  { code: "IT", label: "Italy", offerCount: null },
  { code: "JP", label: "Japan", offerCount: null },
  { code: "NL", label: "Netherlands", offerCount: null },
  { code: "NO", label: "Norway", offerCount: null },
  { code: "PL", label: "Poland", offerCount: null },
  { code: "SG", label: "Singapore", offerCount: null },
  { code: "ES", label: "Spain", offerCount: null },
  { code: "SE", label: "Sweden", offerCount: null },
  { code: "GB", label: "United Kingdom", offerCount: null },
  { code: "US", label: "United States", offerCount: null },
];

function countryLabel(code: string): string {
  if (!code || code.toUpperCase() === GLOBAL_COUNTRY_CODE) {
    return translate("generated.a258b30f88c30650");
  }

  try {
    const displayNames = new Intl.DisplayNames(["en"], { type: "region" });
    const label = displayNames.of(code.toUpperCase());
    if (label && label !== code.toUpperCase()) {
      return label;
    }
  } catch {
    // Older webviews fall through to the raw code.
  }
  return code.toUpperCase();
}

function runtimeLabel(offer: OfferCandidate): string {
  return offer.executionBackend === "docker" ? translate("runtime.docker") : translate("runtime.kvm");
}

function formatHourlyPrice(price: number, exact = false): string {
  if (!Number.isFinite(price) || price <= 0) {
    return translate("generated.a683c5c5349f6f7f");
  }

  return translate("offers.rental.price", { price: exact ? price.toFixed(6).replace(/0{1,2}$/, "") : price.toFixed(4) });
}

function parseOptionalNumber(value: string): number | null {
  if (value.trim().length === 0) {
    return null;
  }

  const parsed = Number(value);
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : null;
}

function clampPercent(value: number): number {
  return Math.min(100, Math.max(0, value));
}

function normalizedRange(minValue: string, maxValue: string, clamp?: (value: number) => number) {
  const rawMin = parseOptionalNumber(minValue);
  const rawMax = parseOptionalNumber(maxValue);
  const min = rawMin === null ? null : clamp ? clamp(rawMin) : rawMin;
  const max = rawMax === null ? null : clamp ? clamp(rawMax) : rawMax;

  if (min !== null && max !== null && min > max) {
    return { min: max, max: min, swapped: true };
  }

  return { min, max, swapped: false };
}

function sortModeLabel(sortMode: SortMode): string {
  switch (sortMode) {
    case "priceAsc":
      return translate("generated.1d24d4892d460d35");
    case "priceDesc":
      return translate("generated.62bb459519624447");
    case "reliabilityDesc":
      return translate("feedback.vast.highest");
    case "reliabilityAsc":
      return translate("feedback.vast.lowest");
    case "recommended":
    default:
      return translate("generated.b72924fa4d04fdea");
  }
}

function filterButtonVariant(active: boolean): "ghost" | "secondary" {
  return active ? "secondary" : "ghost";
}

function formatSpeed(mbps: number): string {
  if (!Number.isFinite(mbps) || mbps <= 0) {
    return translate("generated.a683c5c5349f6f7f");
  }

  return `${Math.round(mbps)} Mbps`;
}

function formatTimeRemaining(hours: number): string {
  if (hours <= 0) {
    return translate("generated.b764cdc0eab71374");
  }

  const days = Math.floor(hours / 24);
  const remainingHours = Math.floor(hours % 24);
  return days > 0 ? `${days}d ${remainingHours}h` : `${remainingHours}h`;
}


export function ServerPickerModal({
  open,
  onClose,
  offers: kvmOffers,
  offersCoverage: kvmCoverage,
  selectedOfferKey,
  serverPreferences,
  storageGb,
  availableCountries,
  searchingOffers,
  offersPage,
  offersHasNextPage,
  busy,
  onSearchOffers,
  onNextPage,
  onPreviousPage,
  onManualLocationSave,
  onSelectOffer,
  onDockerTestRent,
  onUpdateServerPreferences,
}: Props) {
  const [pendingCountry, setPendingCountry] = useState<string | null>(null);
  const countryUpdate = useRef(false);
  const countryCode = pendingCountry ?? (serverPreferences.geolocationCountryCode || GLOBAL_COUNTRY_CODE);
  const [marketCountryCodes, setMarketCountryCodes] = useState<string[] | null>(null);
  const [sortMode, setSortMode] = useState<SortMode>("recommended");
  const [minPriceInput, setMinPriceInput] = useState("");
  const [maxPriceInput, setMaxPriceInput] = useState("");
  const [minReliabilityInput, setMinReliabilityInput] = useState("");
  const [maxReliabilityInput, setMaxReliabilityInput] = useState("");
  const [storageInput, setStorageInput] = useState(
    String(serverPreferences.storageGb || storageGb || ""),
  );
  const storageInputRef = useRef(storageInput);
  const [market, setMarket] = useState<"kvm" | "docker">("kvm");
  const [selection, setSelection] = useState<{ candidateKey: string; marketId: string | null } | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const submission = useRef(false);
  const [rentalError, setRentalError] = useState<string | null>(null);
  const [reviewOffer, setReviewOffer] = useState<OfferCandidate | null>(null);
  const [reviewFeedback, setReviewFeedback] = useState(false);
  const retryFeedbackReads = useFeedbackStore((state) => state.retryReads);
  const enrollment = useFeedbackStore((state) => state.status.rentalEnrollment);
  const enrollmentBlocked = enrollment === "required" || enrollment === "pending" || enrollment === "unavailable";
  const docker = useDockerTestOffers(open && market === "docker", serverPreferences);
  const dockerMarket = docker.available && market === "docker";
  const offers = useMemo(() => dockerMarket
    ? (docker.market?.offers ?? []).map(({ offer, hourlyMicrousd }) => ({ ...offer, hourlyPrice: hourlyMicrousd / 1_000_000 }))
    : kvmOffers, [docker.market, dockerMarket, kvmOffers]);
  const offersCoverage = dockerMarket ? docker.market?.coverage : kvmCoverage;
  const marketSearching = dockerMarket ? docker.loading : searchingOffers;
  const marketPage = dockerMarket ? docker.page : offersPage;
  const marketHasNextPage = dockerMarket ? docker.market?.hasNextPage : offersHasNextPage;

  useEffect(() => {
    if (!open || marketCountryCodes) return;
    let active = true;
    void invokeSafe<string[]>("list_market_country_codes").then((codes) => {
      if (active) setMarketCountryCodes(codes);
    }).catch(() => {});
    return () => { active = false; };
  }, [open, marketCountryCodes]);

  const countryOptions = useMemo<CountryOption[]>(() => {
    const counts = new Map(availableCountries.map(({ code, offerCount }) => [code.toUpperCase(), offerCount]));
    const codes = new Set([
      ...(marketCountryCodes ?? FALLBACK_COUNTRIES.map(({ code }) => code)),
      ...counts.keys(),
      countryCode.toUpperCase(),
    ]);
    const countries = [...codes].filter((code) => /^[A-Z]{2}$/.test(code)).map((code) => ({
      code,
      label: countryLabel(code),
      // The VM availability query does not describe Docker or unobserved countries.
      offerCount: dockerMarket ? null : counts.get(code) ?? null,
    }));
    return [
      { code: GLOBAL_COUNTRY_CODE, label: countryLabel(GLOBAL_COUNTRY_CODE), offerCount: null },
      ...countries.sort((left, right) => left.label.localeCompare(right.label)),
    ];
  }, [availableCountries, countryCode, dockerMarket, marketCountryCodes]);

  useEffect(() => {
    const nextStorage = String(serverPreferences.storageGb || "");
    setStorageInput(nextStorage);
    storageInputRef.current = nextStorage;
  }, [serverPreferences.storageGb]);

  const activeFilterCount = useMemo(
    () =>
      [minPriceInput, maxPriceInput, minReliabilityInput, maxReliabilityInput].filter(
        (value) => value.trim().length > 0,
      ).length,
    [maxPriceInput, maxReliabilityInput, minPriceInput, minReliabilityInput],
  );

  const priceRange = useMemo(
    () => normalizedRange(minPriceInput, maxPriceInput),
    [maxPriceInput, minPriceInput],
  );

  const reliabilityRange = useMemo(
    () => normalizedRange(minReliabilityInput, maxReliabilityInput, clampPercent),
    [maxReliabilityInput, minReliabilityInput],
  );

  const displayedOffers = useMemo(() => {
    const filtered = offers.filter((offer) => {
      const reliabilityPercent = offer.reliability * 100;
      if (priceRange.min !== null && offer.hourlyPrice < priceRange.min) {
        return false;
      }
      if (priceRange.max !== null && offer.hourlyPrice > priceRange.max) {
        return false;
      }
      if (
        reliabilityRange.min !== null &&
        reliabilityPercent < reliabilityRange.min
      ) {
        return false;
      }
      if (
        reliabilityRange.max !== null &&
        reliabilityPercent > reliabilityRange.max
      ) {
        return false;
      }
      return true;
    });

    return [...filtered].sort((left, right) => {
      switch (sortMode) {
        case "priceAsc":
          return left.hourlyPrice - right.hourlyPrice;
        case "priceDesc":
          return right.hourlyPrice - left.hourlyPrice;
        case "reliabilityDesc":
          return right.reliability - left.reliability;
        case "reliabilityAsc":
          return left.reliability - right.reliability;
        case "recommended":
        default:
          // The native order already includes locality tiers and score tie-breakers.
          return 0;
      }
    });
  }, [
    offers,
    priceRange.max,
    priceRange.min,
    reliabilityRange.max,
    reliabilityRange.min,
    sortMode,
  ]);

  // Enrichment never participates in the provider-based filter/sort above.
  const feedback = useFeedbackSummaries(displayedOffers.map((offer) => offer.machineId), open && !dockerMarket);

  const pendingOffer = offers.find((offer) => offer.candidateKey === selection?.candidateKey);
  const dockerSelection = pendingOffer?.executionBackend === "docker";
  const minStorageGb = dockerSelection ? docker.market?.minimumStorageGb ?? MIN_STORAGE_GB : MIN_STORAGE_GB;
  const maxStorageGb = storageAllocationLimit(pendingOffer?.availableStorageGb ?? 0);
  const storageValid = !!pendingOffer && isValidStorageAllocation(storageInput, maxStorageGb, minStorageGb);
  const marketId = selection?.marketId;
  const dockerPricing = useDockerStorageQuote(open && dockerSelection && storageValid && marketId && marketId === docker.market?.marketId
    ? { marketId, candidateKey: pendingOffer.candidateKey, storageGb: Number(storageInput) }
    : null);
  const dockerQuote = dockerPricing.quote;
  const quoteReady = !dockerSelection || dockerQuote?.storageGb === Number(storageInput);

  async function confirmProvisioning() {
    if (busy || countryUpdate.current || submission.current || reviewFeedback || enrollmentBlocked || !pendingOffer || !storageValid || !quoteReady) return;
    const effectiveStorage = Number(storageInputRef.current);
    if (!isValidStorageAllocation(storageInputRef.current, maxStorageGb, minStorageGb)
      || (dockerSelection && dockerQuote?.storageGb !== effectiveStorage)) return;
    submission.current = true;
    setSubmitting(true);
    setRentalError(null);
    try {
      if (pendingOffer.executionBackend === "docker") {
        if (!dockerQuote) return;
        const request = invokeSafe<string>("rent_docker_test_offer", {
          quoteId: dockerQuote.quoteId, candidateKey: pendingOffer.candidateKey,
        });
        onDockerTestRent(request);
        await request.catch(() => {}); // The provisioning route owns this outcome.
      } else {
        await onSelectOffer(pendingOffer.candidateKey, effectiveStorage);
      }
    } catch (error) {
      setRentalError(dockerRentalError(error));
      if (dockerSelection) docker.refresh();
    } finally {
      setSelection(null);
      submission.current = false;
      setSubmitting(false);
    }
  }

  useEffect(() => {
    if (!open) {
      setReviewOffer(null);
      setReviewFeedback(false);
      setSelection(null);
      setRentalError(null);
    }
  }, [open]);

  useEffect(() => {
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape" && open && !reviewOffer && !reviewFeedback && !submission.current) {
        if (selection) setSelection(null);
        else onClose();
      }
    }

    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [open, onClose, reviewOffer, reviewFeedback, selection]);


  if (!open) {
    return null;
  }

  async function runCountrySearch(nextCountry: string) {
    if (countryUpdate.current || busy || submission.current || nextCountry === countryCode) return;
    countryUpdate.current = true;
    setPendingCountry(nextCountry);
    setSelection(null);
    setRentalError(null);
    try {
      if (nextCountry !== GLOBAL_COUNTRY_CODE) {
        await onManualLocationSave({ city: "", region: "", country: countryLabel(nextCountry), latitude: 0, longitude: 0 });
      }
      await onUpdateServerPreferences({ geolocationCountryCode: nextCountry });
      await onSearchOffers(1);
    } finally {
      countryUpdate.current = false;
      setPendingCountry(null);
    }
  }

  function changePage(direction: -1 | 1) {
    if (busy || submitting || marketSearching || pendingCountry) return;
    setSelection(null);
    setRentalError(null);
    if (dockerMarket) docker.setPage(marketPage + direction);
    else void (direction === -1 ? onPreviousPage() : onNextPage());
  }

  return (
    <ModalFrame panelClassName="glass-panel pixel-frame max-w-6xl">
      <div className="flex shrink-0 items-center justify-between border-b-2 border-[#3e4270] px-5 py-4">
        <div className="flex items-center gap-3">
          <div>
            <h2
              className="pixel-heading glitch-title font-display text-sm text-white md:text-base"
              data-text={translate("generated.7f67df7f92611db8")}
            >
              {translate("generated.7f67df7f92611db8")}
            </h2>
            <p className="text-[1.05rem] leading-none text-[#b4c8de]">
              {translate("generated.cabd2ed15ee04b2f")}
            </p>
          </div>
          <AIPromptHelper
            topic={translate("generated.12068e7621eda4b7")}
            promptText={APP_PROMPTS.serverPickerModalHeader}
            variant="icon"
          />
        </div>
        <Button variant="ghost" disabled={submitting} onClick={onClose}>
          {translate("generated.7d9eb7acb13e2462")}
        </Button>
      </div>

      <ModalBody className="px-5 py-4">
        {(pendingCountry || busy || marketSearching) && (
          <p
            className="mb-4 text-[1.1rem] text-[#9ec4df]"
            aria-live="polite"
            aria-busy="true"
          >
            {marketSearching
              ? translate("generated.bbe907781f630060")
              : translate("generated.4a0663e7879751f8")}
          </p>
        )}

        {docker.available && (
          <div className="mb-3 flex gap-2">
            <Button variant={dockerMarket ? "ghost" : "secondary"} aria-pressed={!dockerMarket} disabled={submitting || busy}
              onClick={() => { setMarket("kvm"); setSelection(null); setRentalError(null); }}>
              {translate("runtime.kvm")}
            </Button>
            <Button variant={dockerMarket ? "secondary" : "ghost"} aria-pressed={dockerMarket} disabled={submitting || busy}
              onClick={() => { setMarket("docker"); setSelection(null); setRentalError(null); }}>
              {translate("runtime.docker")}
            </Button>
          </div>
        )}
        <div className="mb-3 rounded border border-[#3e4270] p-3">
          <label className="flex min-w-0 flex-col justify-end">
            <span className="block pb-1 text-[1.2rem] leading-none text-[#b4c8de]">
              {translate("generated.701d021d08c54579")}
            </span>
            <Dropdown
              value={countryCode}
              aria-label={translate("generated.701d021d08c54579")}
              disabled={busy || submitting || !!pendingCountry}
              onValueChange={(nextValue) => void runCountrySearch(nextValue)}
            >
              {countryOptions.map((option) => (
                <DropdownOption key={option.code} value={option.code}>
                  {translateSource(option.label)} ({option.code})
                  {option.offerCount !== null
                    ? ` · ${option.offerCount.toLocaleString()} offers`
                    : ""}
                </DropdownOption>
              ))}
            </Dropdown>
          </label>

        </div>

        <details className="mb-3 rounded border border-[#3e4270] bg-[#0b0f23]/50 p-3">
          <summary className="cursor-pointer list-none">
            <div className="flex items-center justify-between gap-3">
              <div>
                <p className="font-display text-[10px] uppercase tracking-[0.12em] text-[#9ad9ff]">
                  {translate("generated.bdfb07edac6d2501")}
                </p>
                <p className="mt-1 text-[1rem] leading-none text-[#9ec4df]">
                  {activeFilterCount} {translate("generated.dfc3376b8266c66e")}{activeFilterCount === 1 ? "" : translate("generated.043a718774c572bd")} · {sortModeLabel(sortMode)}
                </p>
              </div>
              <span className="border border-[#3f476c] px-3 py-2 font-display text-[10px] uppercase tracking-[0.12em] text-[#9ec4df]">
                {translate("generated.0df6f1cad36c49da")}
              </span>
            </div>
          </summary>

          <div className="mt-3 flex justify-end">
            <Button
              variant="ghost"
              onClick={() => {
                setSortMode("recommended");
                setMinPriceInput("");
                setMaxPriceInput("");
                setMinReliabilityInput("");
                setMaxReliabilityInput("");
              }}
            >
              {translate("generated.10afa98480f2d06c")}
            </Button>
          </div>

          <div className="mt-3 grid gap-2 md:grid-cols-2 xl:grid-cols-4">
            <div className="rounded border border-[#3e4270] bg-[#0b0f23]/70 p-3">
              <p className="font-display text-[10px] uppercase tracking-[0.12em] text-[#9ad9ff]">
                {translate("generated.eff8a3ba818f2198")}
              </p>
              <div className="mt-3 grid gap-2">
                <Button
                  variant={sortMode === "priceAsc" ? "secondary" : "ghost"}
                  onClick={() => setSortMode("priceAsc")}
                >
                  {translate("generated.37e042ef8b1b624b")}
                </Button>
                <Button
                  variant={sortMode === "priceDesc" ? "secondary" : "ghost"}
                  onClick={() => setSortMode("priceDesc")}
                >
                  {translate("generated.8aab1d885b60a9a0")}
                </Button>
              </div>
            </div>

            <div className="rounded border border-[#3e4270] bg-[#0b0f23]/70 p-3">
              <p className="font-display text-[10px] uppercase tracking-[0.12em] text-[#9ad9ff]">
                {translate("feedback.vast.sorting")}
              </p>
              <div className="mt-3 grid gap-2">
                <Button
                  variant={sortMode === "reliabilityDesc" ? "secondary" : "ghost"}
                  onClick={() => setSortMode("reliabilityDesc")}
                >
                  {translate("feedback.vast.highest")}
                </Button>
                <Button
                  variant={sortMode === "reliabilityAsc" ? "secondary" : "ghost"}
                  onClick={() => setSortMode("reliabilityAsc")}
                >
                  {translate("feedback.vast.lowest")}
                </Button>
              </div>
            </div>

            <div className="rounded border border-[#3e4270] bg-[#0b0f23]/70 p-3">
              <p className="font-display text-[10px] uppercase tracking-[0.12em] text-[#9ad9ff]">
                {translate("generated.d5d33915e75c2b05")}
              </p>
              {priceRange.swapped && (
                <p className="mt-1 text-[1rem] leading-none text-[#ffd78a]">
                  {translate("generated.cf181f3bfed0115a")}{priceRange.min?.toFixed(2)}–${priceRange.max?.toFixed(2)}.
                </p>
              )}
              <div className="mt-3 grid grid-cols-2 gap-2">
                <label className="text-[1.05rem] text-[#b4c8de]">
                  {translate("generated.7097bce16b44bcc9")}
                  <input
                    type="number"
                    min={0}
                    step={0.01}
                    placeholder="0.20"
                    className="mt-1 h-9 w-full border border-[#3f476c] bg-[#0b0f23] px-2 text-[1.15rem] text-[#dff8ff]"
                    value={minPriceInput}
                    onChange={(event) => setMinPriceInput(event.target.value)}
                  />
                </label>
                <label className="text-[1.05rem] text-[#b4c8de]">
                  {translate("generated.f1bdea23a5588aff")}
                  <input
                    type="number"
                    min={0}
                    step={0.01}
                    placeholder="0.60"
                    className="mt-1 h-9 w-full border border-[#3f476c] bg-[#0b0f23] px-2 text-[1.15rem] text-[#dff8ff]"
                    value={maxPriceInput}
                    onChange={(event) => setMaxPriceInput(event.target.value)}
                  />
                </label>
              </div>
              <div className="mt-3 grid grid-cols-3 gap-2">
                <Button
                  variant={filterButtonVariant(minPriceInput === "" && maxPriceInput === "0.30")}
                  onClick={() => {
                    setMinPriceInput("");
                    setMaxPriceInput("0.30");
                  }}
                >
                  {translate("generated.adc186ecb55acfe5")}
                </Button>
                <Button
                  variant={filterButtonVariant(minPriceInput === "" && maxPriceInput === "0.50")}
                  onClick={() => {
                    setMinPriceInput("");
                    setMaxPriceInput("0.50");
                  }}
                >
                  {translate("generated.efdc6a0b6055619a")}
                </Button>
                <Button
                  variant={filterButtonVariant(minPriceInput === "" && maxPriceInput === "")}
                  onClick={() => {
                    setMinPriceInput("");
                    setMaxPriceInput("");
                  }}
                >
                  {translate("generated.83b12c2216efb4fd")}
                </Button>
              </div>
            </div>

            <div className="rounded border border-[#3e4270] bg-[#0b0f23]/70 p-3">
              <p className="font-display text-[10px] uppercase tracking-[0.12em] text-[#9ad9ff]">
                {translate("feedback.vast.range")}
              </p>
              {reliabilityRange.swapped && (
                <p className="mt-1 text-[1rem] leading-none text-[#ffd78a]">
                  {translate("generated.9a563ed72cb28a5d")} {reliabilityRange.min?.toFixed(0)}–{reliabilityRange.max?.toFixed(0)}%.
                </p>
              )}
              <div className="mt-3 grid grid-cols-2 gap-2">
                <label className="text-[1.05rem] text-[#b4c8de]">
                  {translate("generated.865dfae5104a1411")}
                  <input
                    type="number"
                    min={0}
                    max={100}
                    step={1}
                    placeholder="95"
                    className="mt-1 h-9 w-full border border-[#3f476c] bg-[#0b0f23] px-2 text-[1.15rem] text-[#dff8ff]"
                    value={minReliabilityInput}
                    onChange={(event) => setMinReliabilityInput(event.target.value)}
                  />
                </label>
                <label className="text-[1.05rem] text-[#b4c8de]">
                  {translate("generated.946a0aa6108ce0b2")}
                  <input
                    type="number"
                    min={0}
                    max={100}
                    step={1}
                    placeholder="100"
                    className="mt-1 h-9 w-full border border-[#3f476c] bg-[#0b0f23] px-2 text-[1.15rem] text-[#dff8ff]"
                    value={maxReliabilityInput}
                    onChange={(event) => setMaxReliabilityInput(event.target.value)}
                  />
                </label>
              </div>
              <div className="mt-3 grid grid-cols-3 gap-2">
                <Button
                  variant={filterButtonVariant(minReliabilityInput === "95" && maxReliabilityInput === "")}
                  onClick={() => {
                    setMinReliabilityInput("95");
                    setMaxReliabilityInput("");
                  }}
                >
                  95%+
                </Button>
                <Button
                  variant={filterButtonVariant(minReliabilityInput === "98" && maxReliabilityInput === "")}
                  onClick={() => {
                    setMinReliabilityInput("98");
                    setMaxReliabilityInput("");
                  }}
                >
                  98%+
                </Button>
                <Button
                  variant={filterButtonVariant(minReliabilityInput === "" && maxReliabilityInput === "")}
                  onClick={() => {
                    setMinReliabilityInput("");
                    setMaxReliabilityInput("");
                  }}
                >
                  {translate("generated.83b12c2216efb4fd")}
                </Button>
              </div>
            </div>
          </div>
        </details>

        {dockerMarket && <p className="mb-3 text-sm text-[#ffd78a]">{translate("offers.docker.unverified")}</p>}
        {dockerMarket && docker.error && <p role="alert" className="mb-3 break-words text-[#ffd78a]">{docker.error}</p>}
        {rentalError && <p role="alert" className="mb-3 break-words text-[#ffd78a]">{rentalError}</p>}
        <p className="mb-3 text-[1rem] text-[#9ec4df]" aria-live="polite">
          {translate("generated.d604310a789a1848")} {displayedOffers.length} {translate("generated.28391d3bc64ec15c")} {docker.market && dockerMarket ? docker.market.totalOffers : offers.length}
          {" "}{translate("generated.80078650c6d04361")} {marketPage}
        </p>

        {offersCoverage?.partitions.some((partition) => partition.truncated || partition.failed) && (
          <p className="mb-3 text-sm text-[#ffd78a]" role="status">{translate("offers.coverage.partial")}</p>
        )}
        <p className="mb-3 text-sm text-[#9ec4df]">{translate("feedback.vast.order")}</p>
        {feedback.enabled && feedback.loading && <p role="status" className="mb-2 text-[#9ec4df]">{translate("feedback.loading")}</p>}
        {feedback.enabled && feedback.error && <div role="status" className="mb-3 flex flex-wrap items-center gap-2 text-[#ffd78a]">
          <p>{feedback.error}</p><Button variant="ghost" onClick={retryFeedbackReads}>{translate("feedback.retry")}</Button>
        </div>}
        <div className="grid gap-3 md:grid-cols-2 xl:grid-cols-3">
          {displayedOffers.length === 0 ? (
            !marketSearching && !(dockerMarket && docker.error) && (
              <Card className="col-span-full text-[1.3rem] text-[#b4c8de]">
                {dockerMarket ? translate("offers.docker.empty") : translate("generated.e335c7d902b4c455")}
              </Card>
            )
          ) : (
            displayedOffers.map((offer) => {
              const isSelected = offer.candidateKey === selectedOfferKey;
              return (
                <Card
                  key={offer.candidateKey}
                  className={`min-w-0 border-2 transition ${
                    isSelected
                      ? "border-neon-lime shadow-[0_0_0_2px_#090a17,inset_0_0_0_2px_#304126]"
                      : "border-[#3a4068]"
                  }`}
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5">
                      <h3 className="font-display text-[11px] leading-[1.45] text-white">
                        {offer.hostLabel}
                      </h3>
                      <AIPromptHelper
                        topic={translate("server.offering.topic", { instance: offer.hostLabel })}
                        promptText={APP_PROMPTS.serverInstanceCard}
                        variant="icon"
                      />
                    </div>
                    <span className="border border-[#43508b] bg-[#1a2042] px-3 py-2 text-right font-display text-[13px] leading-none text-[#9ad9ff] shadow-[0_0_14px_rgba(154,217,255,0.12)]">
                      <span className="block text-[7px] uppercase tracking-[0.12em] text-[#7fa8cc]">
                        {translate("generated.c9b3c38247f744e1")}
                      </span>
                      {formatHourlyPrice(offer.hourlyPrice, offer.executionBackend === "docker")}
                    </span>
                  </div>

                  <p className="mt-2 text-[1.45rem] leading-[1.02] text-neon-cyan">
                    {offer.gpuName}
                  </p>

                  <div className="mt-2 flex flex-wrap gap-1">
                    <span className="border border-neon-cyan/50 bg-neon-cyan/10 px-1.5 py-0.5 text-[10px] text-neon-cyan">
                      {runtimeLabel(offer)}
                    </span>
                    {offer.isVerified && (
                      <span className="border border-neon-lime/50 bg-neon-lime/10 px-1.5 py-0.5 text-[10px] text-neon-lime">
                        {translate("generated.79b46a980fb01f24")}
                      </span>
                    )}
                    <span className="border border-[#5a7fb5]/50 bg-[#5a7fb5]/10 px-1.5 py-0.5 text-[10px] text-[#9ad9ff]">
                      {offer.isDatacenter ? translate("generated.3c3d2235a14f94ca") : translate("generated.470a83895ae8a11a")}
                    </span>
                    <span className="border border-[#f2b84a]/50 bg-[#f2b84a]/10 px-1.5 py-0.5 text-[10px] text-[#ffd78a]">
                      {offer.offerType || "on-demand"}
                    </span>
                    {offer.hasStaticIp && (
                      <span className="border border-[#6ae6ce]/50 bg-[#6ae6ce]/10 px-1.5 py-0.5 text-[10px] text-[#8df1df]">
                        {translate("generated.de836c3071523d8d")}
                      </span>
                    )}
                    {offer.hasAvx && (
                      <span className="border border-[#8ca8ff]/50 bg-[#8ca8ff]/10 px-1.5 py-0.5 text-[10px] text-[#b9c8ff]">
                        {translate("generated.e9ce7c78e5b9c253")}
                      </span>
                    )}
                    {offer.timeRemainingHours > 0 && (
                      <span className="border border-[#ffa500]/50 bg-[#ffa500]/10 px-1.5 py-0.5 text-[10px] text-[#ffa500]">
                        ⏱ {formatTimeRemaining(offer.timeRemainingHours)} {translate("generated.360f84035942243c")}
                      </span>
                    )}
                  </div>

                  <div className="mt-3 grid grid-cols-1 gap-2 break-words text-[1.2rem] leading-snug text-[#c6dbf4] sm:grid-cols-2 [&>p]:min-w-0 [overflow-wrap:anywhere]">
                    <p>{translate("generated.bbdffe25dc7d80cf")} {offer.locationLabel}</p>
                    <p>{translate("generated.2fae22a46ddef58b")} {(offer.gpuRamMb / 1024).toFixed(1)} {translate("generated.b4043b0b8297e379")}</p>
                    <p>{translate("generated.f7c8ba4912aa3e48")} {offer.gpuCount}</p>
                    <p>{translate("generated.81520eb7153da2f9")} {offer.cpuName || "n/a"}</p>
                    <p>
                      {translate("generated.bd63495fdc60fe64")} {offer.cpuCores > 0 ? offer.cpuCores.toFixed(1) : translate("generated.a683c5c5349f6f7f")}
                    </p>
                    <p>{translate("generated.de285d5895c16b9d")} {formatSpeed(offer.internetDownMbps)}</p>
                    <p>{translate("generated.63ff1ae736db3dd6")} {formatSpeed(offer.internetUpMbps)}</p>
                    <MachineFeedback offer={offer} enabled={offer.executionBackend === "kvm" && feedback.enabled} unavailable={!!feedback.error}
                      summary={feedback.summaries[feedbackMachineId(offer.machineId) ?? ""]}
                      onReviews={() => setReviewOffer(offer)} />
                  </div>

                  <Button
                    className="mt-3 w-full"
                    variant={isSelected ? "secondary" : "primary"}
                    disabled={busy || submitting || marketSearching || !!pendingCountry}
                    loading={submitting && selection?.candidateKey === offer.candidateKey}
                    loadingText={translate("generated.091881c9b995c77e")}
                    onClick={() => {
                      const dockerPage = offer.executionBackend === "docker" ? docker.market : null;
                      if (offer.executionBackend === "docker" && !dockerPage) return;
                      const nextStorage = String(dockerPage?.storageGb ?? (serverPreferences.storageGb || storageGb || ""));
                      setStorageInput(nextStorage);
                      storageInputRef.current = nextStorage;
                      setRentalError(null);
                      setSelection({ candidateKey: offer.candidateKey, marketId: dockerPage?.marketId ?? null });
                    }}
                  >
                    {isSelected ? translate("generated.41112adcd22c7aa1") : translate("generated.8187bebd12c29bf6")}
                  </Button>
                </Card>
              );
            })
          )}
        </div>

        <div className="mt-4 flex items-center justify-between gap-3 border-t border-[#3e4270] pt-3">
          <p className="font-display text-[10px] uppercase tracking-[0.12em] text-[#9ec4df]">
            {translate("generated.5621fef29e0239c9")} {marketPage}
          </p>
          <div className="flex items-center gap-2">
            <Button
              variant="ghost"
              disabled={busy || submitting || !!pendingCountry || marketSearching || marketPage <= 1}
              loading={marketSearching}
              loadingText={translate("generated.47d2a515ef2f05b8")}
              onClick={() => changePage(-1)}
            >
              {translate("generated.8af9987aebfb5adf")}
            </Button>
            <Button
              variant="secondary"
              disabled={busy || submitting || !!pendingCountry || marketSearching || !marketHasNextPage}
              loading={marketSearching}
              loadingText={translate("generated.47d2a515ef2f05b8")}
              onClick={() => changePage(1)}
            >
              {translate("generated.6ead5dfdc11ef7da")}
            </Button>
          </div>
        </div>

        {reviewOffer && feedbackMachineId(reviewOffer.machineId) && (
          <MachineReviewsModal machineId={feedbackMachineId(reviewOffer.machineId)!} offer={reviewOffer} onClose={() => setReviewOffer(null)} />
        )}
        {reviewFeedback && <FeedbackProgramModal onClose={() => setReviewFeedback(false)} />}
        {selection && pendingOffer && (
          <ModalFrame
            panelClassName="glass-panel pixel-frame max-w-md"
            zIndexClassName="z-[60]"
            labelledBy="storage-picker-title"
          >
            <ModalBody className="p-5">
              <p className="font-display text-[10px] uppercase tracking-[0.14em] text-neon-cyan">
                {translate("generated.c2b1b8e2e03928e2")}
              </p>
              <h3 id="storage-picker-title" className="mt-1 font-display text-base text-white">
                {translate("generated.caece0c6a7718729")}
              </h3>
              <p className="mt-2 text-[1rem] leading-[1.3] text-[#b4c8de]">
                {runtimeLabel(pendingOffer)} · {pendingOffer.gpuName} · {pendingOffer.locationLabel}
                {!dockerSelection && <> · {formatHourlyPrice(pendingOffer.hourlyPrice)}</>}
                {dockerQuote && <> · {formatHourlyPrice(dockerQuote.hourlyMicrousd / 1_000_000, true)}</>}
              </p>
              {dockerSelection && <div className="mt-2 space-y-1 break-words text-sm text-[#ffd78a]">
                {dockerQuote && <p>{dockerQuote.launchMode} · <code>{dockerQuote.templateHash}</code></p>}
                <p>{translate("offers.docker.cost")}</p>
                <p>{translate("provisioning.docker.compatibilityDisclosure")}</p>
              </div>}
              <label className="mt-4 flex flex-col gap-1.5">
                <span className="font-display text-[11px] uppercase tracking-[0.1em] text-[#9ad9ff]">
                  {translate("generated.a40284164df96090")}
                </span>
                <input
                  autoFocus
                  type="number"
                  disabled={submitting}
                  min={minStorageGb}
                  max={maxStorageGb}
                  step={1}
                  aria-invalid={!storageValid}
                  aria-describedby="storage-allocation-range"
                  title={translate("storage.allocation.range", { min: minStorageGb, max: maxStorageGb })}
                  className="min-h-11 border border-[#3f476c] bg-[#0b0f23] px-3 py-2 text-[1.1rem] text-[#dff8ff] shadow-[inset_0_0_0_2px_#121731]"
                  value={storageInput}
                  onChange={(event) => {
                    const raw = event.target.value;
                    setStorageInput(raw);
                    storageInputRef.current = raw;
                  }}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      void confirmProvisioning();
                    }
                  }}
                />
                <span id="storage-allocation-range" className={`text-[0.95rem] ${storageValid ? "text-[#7fa8cc]" : "text-[#ff8ca2]"}`}>
                  {translate("storage.allocation.range", { min: minStorageGb, max: maxStorageGb })}
                </span>
              </label>
              {dockerSelection && <p className="mt-2 text-sm text-[#b4c8de]">{translate("offers.rental.quotedStorage")}</p>}
              {dockerPricing.loading && <p role="status" className="mt-2 text-sm text-[#9ec4df]">{translate("offers.rental.repricing")}</p>}
              {dockerPricing.error && <p role="alert" className="mt-2 break-words text-sm text-[#ffd78a]">{dockerPricing.error}</p>}
              {enrollmentBlocked && <div role="status" className="mt-4 space-y-2 text-[#ffd78a]">
                <p>{enrollment === "unavailable" ? translate("feedback.program.unverified") : translate("feedback.program.rentalRequired")}</p>
                <Button variant="ghost" onClick={() => setReviewFeedback(true)}>{translate("feedback.program.review")}</Button>
              </div>}
              <div className="mt-5 flex justify-end gap-2">
                <Button variant="ghost" disabled={submitting} onClick={() => setSelection(null)}>
                  {translate("generated.19766ed6ccb2f4a3")}
                </Button>
                <Button
                  variant="secondary"
                  loading={submitting}
                  disabled={busy || !!pendingCountry || !storageValid || !quoteReady || enrollmentBlocked || reviewFeedback}
                  loadingText={translate("generated.091881c9b995c77e")}
                  onClick={() => void confirmProvisioning()}
                >
                  {translate("offers.rental.confirm")}
                </Button>
              </div>
            </ModalBody>
          </ModalFrame>
        )}
      </ModalBody>
    </ModalFrame>
  );
}
