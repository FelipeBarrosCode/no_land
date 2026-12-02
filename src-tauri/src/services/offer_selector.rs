use crate::{
    models::{
        app_state::{LocationState, OfferCandidate},
        vast::{region_to_code, VastOffer},
    },
    services::{
        app_config::OfferScoring,
        location::{canonical_country, known_coordinates, normalized_place, LocationService},
    },
};

/// Legacy `OfferCandidate` value for an unavailable estimate, not a distance measurement.
pub const UNKNOWN_DISTANCE_KM: f64 = 99_999.0;
const DEFAULT_DISTANCE_BANDS_KM: &[f64] = &[100.0, 500.0, 1_500.0];

#[derive(Debug, Clone)]
pub struct OfferSelector {
    pub scoring: OfferScoring,
}

impl OfferSelector {
    pub fn rank_offers(
        &self,
        offers: Vec<VastOffer>,
        location: &LocationState,
    ) -> Vec<OfferCandidate> {
        self.rank_offers_with_distance_bands(offers, location, DEFAULT_DISTANCE_BANDS_KM)
    }

    /// Ranks only the supplied pool; this cannot widen a provider country filter.
    /// Bands are ascending, inclusive bounds in km, starting with the nearby tier.
    /// An empty or invalid policy falls back to the default bands.
    pub fn rank_offers_with_distance_bands(
        &self,
        offers: Vec<VastOffer>,
        location: &LocationState,
        bands_km: &[f64],
    ) -> Vec<OfferCandidate> {
        self.rank_backend_offers(
            offers,
            location,
            bands_km,
            crate::models::app_state::ExecutionBackend::Kvm,
        )
    }

    pub fn rank_backend_offers(
        &self,
        offers: Vec<VastOffer>,
        location: &LocationState,
        bands_km: &[f64],
        execution_backend: crate::models::app_state::ExecutionBackend,
    ) -> Vec<OfferCandidate> {
        let bands_km = if valid_bands(bands_km) {
            bands_km
        } else {
            DEFAULT_DISTANCE_BANDS_KM
        };
        let user = Locality::new(
            &location.city,
            &location.region,
            &location.country,
            location.latitude,
            location.longitude,
        );
        let mut candidates: Vec<_> = offers
            .into_iter()
            .map(|offer| {
                let locality = Locality::new(
                    &offer.city,
                    &offer.region,
                    &offer.country,
                    offer.latitude,
                    offer.longitude,
                );
                let distance_km = user.distance_to(&locality);
                let tier = user.tier(&locality, distance_km, bands_km);
                let score = self.score_offer(distance_km, offer.hourly_price, offer.gpu_ram_mb);
                let (latitude, longitude) = locality.coordinates.unwrap_or_default();
                let mut candidate = OfferCandidate {
                    id: offer.id,
                    candidate_key: String::new(),
                    execution_backend,
                    location_label: format_location_label(&offer),
                    machine_id: offer.machine_id,
                    host_id: offer.host_id,
                    host_label: offer.host_label,
                    city: offer.city,
                    region: offer.region,
                    country: offer.country,
                    latitude,
                    longitude,
                    reliability: offer.reliability,
                    gpu_name: offer.gpu_name,
                    gpu_ram_mb: offer.gpu_ram_mb,
                    gpu_count: offer.gpu_count,
                    cpu_name: offer.cpu_name,
                    cpu_cores: offer.cpu_cores,
                    internet_down_mbps: offer.internet_down_mbps,
                    internet_up_mbps: offer.internet_up_mbps,
                    hourly_price: offer.hourly_price,
                    compute_hourly_price: offer.compute_hourly_price,
                    storage_hourly_price: offer.storage_hourly_price,
                    available_storage_gb: offer.available_storage_gb,
                    estimated_distance_km: distance_km.unwrap_or(UNKNOWN_DISTANCE_KM),
                    score,
                    time_remaining_hours: offer.time_remaining_hours,
                    is_verified: offer.is_verified,
                    is_datacenter: offer.is_datacenter,
                    offer_type: offer.offer_type,
                    has_static_ip: offer.has_static_ip,
                    has_avx: offer.has_avx,
                };
                candidate.candidate_key = candidate.candidate_key();
                (tier, candidate)
            })
            .collect();

        // Within a geographic tier, use the displayed weighted score first. Break ties by
        // reliability, then distance, effective price, VRAM, download throughput and offer ID.
        // Neither geographic distance nor advertised throughput is a measured route RTT.
        candidates.sort_by(|(left_tier, left), (right_tier, right)| {
            left_tier
                .cmp(right_tier)
                .then_with(|| right.score.total_cmp(&left.score))
                .then_with(|| right.reliability.total_cmp(&left.reliability))
                .then_with(|| {
                    left.estimated_distance_km
                        .total_cmp(&right.estimated_distance_km)
                })
                .then_with(|| {
                    sortable_price(left.hourly_price).total_cmp(&sortable_price(right.hourly_price))
                })
                .then_with(|| right.gpu_ram_mb.cmp(&left.gpu_ram_mb))
                .then_with(|| right.internet_down_mbps.total_cmp(&left.internet_down_mbps))
                .then_with(|| left.id.cmp(&right.id))
        });

        candidates
            .into_iter()
            .map(|(_, candidate)| candidate)
            .collect()
    }

    fn score_offer(&self, distance_km: Option<f64>, hourly_price: f64, vram_mb: u64) -> f64 {
        // Decay across regional distances; at 500 km the distance term is half strength.
        let distance_fit = distance_km.map_or(0.0, |km| (1.0 + km / 500.0).recip());
        let price_fit = (1.0 + sortable_price(hourly_price)).recip();
        let vram_fit = (vram_mb as f64 / 24_576.0).min(2.0);

        distance_fit * self.scoring.distance_weight
            + price_fit * self.scoring.price_weight
            + vram_fit * self.scoring.vram_weight
    }
}

fn sortable_price(hourly_price: f64) -> f64 {
    if hourly_price.is_finite() && hourly_price > 0.0 {
        hourly_price
    } else {
        // The provider model defaults a missing price to zero. It isn't a free offer.
        f64::INFINITY
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum GeographicTier {
    Local,
    DomesticBand(usize),
    DomesticRegionWithoutDistance,
    DomesticWithoutDistance,
    NeighboringCountry,
    Wider,
    UnknownCountry,
}

struct Locality {
    city: Option<String>,
    region: Option<String>,
    country: Option<&'static str>,
    coordinates: Option<(f64, f64)>,
}

impl Locality {
    fn new(city: &str, region: &str, country: &str, lat: f64, lon: f64) -> Self {
        let country = canonical_country(country);
        Self {
            city: normalized_place(city),
            region: country.and_then(|country| region_key(region, country)),
            country,
            coordinates: known_coordinates(lat, lon),
        }
    }

    fn distance_to(&self, offer: &Self) -> Option<f64> {
        let ((lat1, lon1), (lat2, lon2)) = self.coordinates.zip(offer.coordinates)?;
        Some(LocationService::haversine_km(lat1, lon1, lat2, lon2))
    }

    fn tier(&self, offer: &Self, distance_km: Option<f64>, bands_km: &[f64]) -> GeographicTier {
        let Some(user_country) = self.country else {
            // Without a country, rank on available distance and score without inferring locality.
            return GeographicTier::Wider;
        };
        let Some(offer_country) = offer.country else {
            return GeographicTier::UnknownCountry;
        };
        if user_country == offer_country {
            if let Some(km) = distance_km {
                // Coordinates take precedence if the provider's text and distance disagree.
                let band = bands_km.partition_point(|upper| *upper < km);
                return if band == 0 {
                    GeographicTier::Local
                } else {
                    GeographicTier::DomesticBand(band)
                };
            }
            if self.region.is_some() && self.region == offer.region {
                if self.city.is_some() && self.city == offer.city {
                    return GeographicTier::Local;
                }
                return GeographicTier::DomesticRegionWithoutDistance;
            }
            return GeographicTier::DomesticWithoutDistance;
        }
        if neighboring_countries(user_country, offer_country) {
            GeographicTier::NeighboringCountry
        } else {
            GeographicTier::Wider
        }
    }
}

fn valid_bands(bands: &[f64]) -> bool {
    !bands.is_empty()
        && bands.iter().all(|band| band.is_finite() && *band > 0.0)
        && bands.windows(2).all(|pair| pair[0] < pair[1])
}

fn region_key(region: &str, country: &str) -> Option<String> {
    let region = region.trim();
    let region = match region.split_once('-') {
        Some((prefix, suffix)) if prefix.len() == 2 && suffix.len() <= 3 => {
            if !prefix.eq_ignore_ascii_case(country) {
                return None;
            }
            suffix
        }
        _ => region,
    };
    let key = if matches!(country, "CA" | "US") {
        normalized_place(&region_to_code(region))
    } else {
        normalized_place(region)
    }?;
    if country == "CA" && matches!(key.as_str(), "quebec" | "québec") {
        Some("qc".into())
    } else {
        Some(key)
    }
}

// Only explicit country pairs get the neighboring tier. This list targets common marketplace
// regions, not every land border; unmapped places still rank by available distance and score.
const LAND_NEIGHBORS: &[(&str, &[&str])] = &[
    ("US", &["CA", "MX"]),
    ("MX", &["BZ", "GT"]),
    (
        "BR",
        &["AR", "BO", "CO", "GY", "PE", "PY", "SR", "UY", "VE"],
    ),
    ("AR", &["BO", "CL", "PY", "UY"]),
    ("GB", &["IE"]),
    (
        "DE",
        &["AT", "BE", "CH", "CZ", "DK", "FR", "LU", "NL", "PL"],
    ),
    ("FR", &["AD", "BE", "CH", "ES", "IT", "LU", "MC"]),
    ("ES", &["AD", "PT"]),
    ("AT", &["CH", "CZ", "HU", "IT", "LI", "SI", "SK"]),
    ("BE", &["LU", "NL"]),
    ("CH", &["IT", "LI"]),
    ("CZ", &["PL", "SK"]),
    ("PL", &["LT", "SK", "UA"]),
    ("SI", &["HR", "HU", "IT"]),
    ("NO", &["FI", "SE"]),
    ("SE", &["FI"]),
    ("EE", &["LV"]),
    ("LV", &["LT"]),
    ("IN", &["BD", "BT", "CN", "MM", "NP", "PK"]),
    ("TH", &["KH", "LA", "MM", "MY"]),
    ("VN", &["CN", "KH", "LA"]),
    ("ZA", &["BW", "LS", "MZ", "NA", "SZ", "ZW"]),
];

// Explicit nearby overseas/causeway choices, not implicit continent or region-name matches.
const NEARBY_ACROSS_WATER: &[(&str, &[&str])] = &[
    ("GB", &["FR"]),
    ("JP", &["KR"]),
    ("SG", &["MY", "ID"]),
    ("NZ", &["AU"]),
];

fn neighboring_countries(left: &str, right: &str) -> bool {
    LAND_NEIGHBORS
        .iter()
        .chain(NEARBY_ACROSS_WATER)
        .any(|&(country, neighbors)| {
            (left == country && neighbors.contains(&right))
                || (right == country && neighbors.contains(&left))
        })
}

fn format_location_label(offer: &VastOffer) -> String {
    let mut parts = Vec::new();
    if !offer.city.is_empty() {
        parts.push(offer.city.clone());
    }
    if !offer.region.is_empty() {
        parts.push(region_to_code(&offer.region));
    }
    if !offer.country.is_empty() {
        parts.push(offer.country.clone());
    }

    if parts.is_empty() {
        "Unknown region".to_string()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::app_state::LocationSource;
    use serde_json::json;

    fn selector(distance_weight: f64, price_weight: f64, vram_weight: f64) -> OfferSelector {
        OfferSelector {
            scoring: OfferScoring {
                distance_weight,
                price_weight,
                vram_weight,
            },
        }
    }

    fn location(
        city: &str,
        region: &str,
        country: &str,
        latitude: f64,
        longitude: f64,
    ) -> LocationState {
        LocationState {
            source: LocationSource::Manual,
            city: city.into(),
            region: region.into(),
            country: country.into(),
            latitude,
            longitude,
        }
    }

    fn offer(id: u64, geo: &str, price: f64, lat: f64, lon: f64) -> VastOffer {
        VastOffer::from_value(&json!({
            "id": id, "geolocation": geo, "dph_total": price, "latitude": lat, "longitude": lon
        }))
        .unwrap()
    }

    fn ids(candidates: &[OfferCandidate]) -> Vec<u64> {
        candidates.iter().map(|candidate| candidate.id).collect()
    }

    #[test]
    fn the_same_offer_id_produces_distinct_exact_backend_keys() {
        use crate::models::app_state::ExecutionBackend;
        let selector = selector(0.0, 1.0, 0.0);
        let row = offer(9_007_199_254_740_993, "US", 1.0, 0.0, 0.0);
        let location = LocationState::default();
        let kvm = selector.rank_offers(vec![row.clone()], &location);
        let docker = selector.rank_backend_offers(
            vec![row],
            &location,
            DEFAULT_DISTANCE_BANDS_KM,
            ExecutionBackend::Docker,
        );
        assert_eq!(kvm[0].id, docker[0].id);
        assert_eq!(kvm[0].candidate_key, "vast:kvm:9007199254740993:on-demand");
        assert_eq!(
            docker[0].candidate_key,
            "vast:docker:9007199254740993:on-demand"
        );
    }

    #[test]
    fn same_city_text_requires_known_country_and_matching_subdivision() {
        let selector = selector(0.0, 1.0, 0.0);
        let offers = vec![
            offer(1, "Springfield, Illinois, Unknown", 0.1, 0.0, 0.0),
            offer(2, "Springfield, Illinois, CA", 0.1, 0.0, 0.0),
            offer(3, "Springfield, Missouri, US", 0.1, 0.0, 0.0),
            offer(4, "Springfield, US-IL, US", 1.0, 0.0, 0.0),
        ];
        let user = location("Springfield", "Illinois", "United States", 0.0, 0.0);
        let ranked = selector.rank_offers(offers.clone(), &user);
        assert_eq!(ids(&ranked), [4, 3, 2, 1]);
        assert_eq!(ranked[0].estimated_distance_km, UNKNOWN_DISTANCE_KM);

        let user = LocationState {
            country: String::new(),
            ..user
        };
        assert_eq!(ids(&selector.rank_offers(offers, &user)), [1, 2, 3, 4]);
    }

    #[test]
    fn nearby_then_domestic_bands_then_neighboring_countries() {
        let user = location("Seattle", "WA", "US", 47.6062, -122.3321);
        let offers = vec![
            offer(1, "London, England, GB", 0.05, 51.5074, -0.1278),
            offer(2, "Vancouver, BC, CA", 0.05, 49.2827, -123.1207),
            offer(3, "Seattle, WA, US", 0.05, 25.7617, -80.1918),
            offer(4, "Portland, OR, US", 0.1, 45.5152, -122.6784),
            offer(5, "Tacoma, WA, US", 1.0, 47.2529, -122.4443),
        ];
        let selector = selector(0.0, 1.0, 0.0);
        assert_eq!(
            ids(&selector.rank_offers(offers.clone(), &user)),
            [5, 4, 3, 2, 1]
        );
        assert_eq!(
            ids(&selector.rank_offers_with_distance_bands(offers.clone(), &user, &[300.0, 500.0])),
            [4, 5, 3, 2, 1]
        );
        assert_eq!(
            ids(&selector.rank_offers_with_distance_bands(offers, &user, &[300.0, 100.0])),
            [5, 4, 3, 2, 1]
        );
        assert!(neighboring_countries("JP", "KR"));
        assert!(neighboring_countries("KR", "JP"));
        assert!(!neighboring_countries("JP", "MY"));
    }

    #[test]
    fn weight_drives_ranking_before_price_or_gpu_name_and_ties_are_stable() {
        let mut good = offer(34, "US", 1.0, 0.0, 0.0);
        good.gpu_name = "NVIDIA A40".into();
        good.gpu_ram_mb = 48_000;
        good.reliability = 0.99;
        let mut twin = good.clone();
        twin.id = 33;
        let mut unreliable = good.clone();
        unreliable.id = 31;
        unreliable.reliability = 0.8;
        let mut cheap = offer(32, "US", 0.12, 0.0, 0.0);
        cheap.gpu_name = "RTX 4060".into();
        cheap.gpu_ram_mb = 8_192;
        let offers = vec![good, unreliable, cheap, twin];
        let origin = LocationState::default();
        let ranked = selector(0.0, 0.0, 1.0).rank_offers(offers.clone(), &origin);
        assert_eq!(ids(&ranked), [33, 34, 31, 32]);
        assert!(ranked[0].score > ranked[3].score);
        assert_eq!(
            ids(&selector(0.0, 1.0, 0.0).rank_offers(offers, &origin)),
            [32, 33, 34, 31]
        );
    }

    #[test]
    fn unknown_coordinates_and_price_earn_no_score_bonus() {
        let origin = location("", "", "", 0.0, 10.0);
        let ranked = selector(1.0, 0.5, 0.0).rank_offers(
            vec![
                offer(1, "", 0.0, 0.0, 0.0),
                offer(2, "", 0.25, 0.0, 0.0),
                offer(3, "", 0.25, 0.0, 10.0),
            ],
            &origin,
        );
        assert_eq!(ids(&ranked), [3, 2, 1]);
        assert_eq!(ranked[0].estimated_distance_km, 0.0);
        assert_eq!(ranked[1].estimated_distance_km, UNKNOWN_DISTANCE_KM);
        assert_eq!(ranked[2].score, 0.0);
    }
}
