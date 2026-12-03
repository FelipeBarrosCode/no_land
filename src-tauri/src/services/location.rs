use serde_json::Value;

use crate::{
    errors::{AppError, AppResult},
    models::app_state::{LocationSource, LocationState, ManualLocationInput},
};

#[derive(Clone)]
pub struct LocationService {
    client: reqwest::Client,
}

impl LocationService {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    pub async fn detect_ip_location(&self) -> AppResult<LocationState> {
        let primary = self
            .client
            .get("https://ipapi.co/json/")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(AppError::from)?
            .json::<Value>()
            .await
            .map_err(AppError::from);

        if let Ok(value) = primary {
            let (latitude, longitude) = coordinates_from_fields(&value).unwrap_or_default();
            return Ok(LocationState {
                source: LocationSource::Ip,
                city: value
                    .get("city")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                region: value
                    .get("region")
                    .or_else(|| value.get("region_code"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                country: country_from_fields(&value, &["country_code", "country", "country_name"]),
                latitude,
                longitude,
            });
        }

        let fallback = self
            .client
            .get("https://ipinfo.io/json")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(AppError::from)?
            .json::<Value>()
            .await
            .map_err(AppError::from)?;

        let (lat, lon) = fallback
            .get("loc")
            .and_then(Value::as_str)
            .and_then(|loc| {
                let (lat, lon) = loc.split_once(',')?;
                known_coordinates(lat.trim().parse().ok()?, lon.trim().parse().ok()?)
            })
            .unwrap_or_default();

        Ok(LocationState {
            source: LocationSource::Ip,
            city: fallback
                .get("city")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            region: fallback
                .get("region")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            country: country_from_fields(&fallback, &["country"]),
            latitude: lat,
            longitude: lon,
        })
    }

    pub fn from_manual(input: ManualLocationInput) -> AppResult<LocationState> {
        if !coordinates_in_range(input.latitude, input.longitude) {
            return Err(AppError::InvalidInput(
                "Manual coordinates must be within valid latitude and longitude ranges".into(),
            ));
        }

        Ok(LocationState {
            source: LocationSource::Manual,
            city: input.city,
            region: input.region,
            country: input.country,
            latitude: input.latitude,
            longitude: input.longitude,
        })
    }

    pub async fn resolve_os_location(
        &self,
        input: ManualLocationInput,
    ) -> AppResult<LocationState> {
        if !coordinates_in_range(input.latitude, input.longitude) {
            return Err(AppError::InvalidInput(
                "OS coordinates must be within valid latitude and longitude ranges".into(),
            ));
        }

        let from_api = if let Some((lat, lon)) = known_coordinates(input.latitude, input.longitude)
        {
            self.reverse_geocode(lat, lon).await.ok()
        } else {
            None
        };

        let city = input.city.trim().to_string();
        let region = input.region.trim().to_string();
        let country = input.country.trim().to_string();

        let city = if city.is_empty() {
            from_api
                .as_ref()
                .map(|loc| loc.city.clone())
                .unwrap_or_default()
        } else {
            city
        };
        let region = if region.is_empty() {
            from_api
                .as_ref()
                .map(|loc| loc.region.clone())
                .unwrap_or_default()
        } else {
            region
        };
        let country = if country.is_empty() {
            from_api
                .as_ref()
                .map(|loc| loc.country.clone())
                .unwrap_or_default()
        } else {
            country
        };

        Ok(LocationState {
            source: LocationSource::Os,
            city,
            region,
            country,
            latitude: input.latitude,
            longitude: input.longitude,
        })
    }

    async fn reverse_geocode(&self, latitude: f64, longitude: f64) -> AppResult<LocationState> {
        let primary_url = format!(
            "https://nominatim.openstreetmap.org/reverse?format=jsonv2&lat={latitude}&lon={longitude}&zoom=10&addressdetails=1"
        );

        let primary = self
            .client
            .get(primary_url)
            .header(reqwest::header::USER_AGENT, "noland-connect/0.1")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(AppError::from)?
            .json::<Value>()
            .await
            .map_err(AppError::from);

        if let Ok(value) = primary {
            let address = value.get("address").cloned().unwrap_or(Value::Null);
            let city = address
                .get("city")
                .or_else(|| address.get("town"))
                .or_else(|| address.get("village"))
                .or_else(|| address.get("hamlet"))
                .or_else(|| address.get("county"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let region = address
                .get("state")
                .or_else(|| address.get("state_district"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let country = country_from_fields(&address, &["country_code", "country"]);

            if !city.is_empty() || !region.is_empty() || !country.is_empty() {
                return Ok(LocationState {
                    source: LocationSource::Os,
                    city,
                    region,
                    country,
                    latitude,
                    longitude,
                });
            }
        }

        let fallback_url = format!(
            "https://api.bigdatacloud.net/data/reverse-geocode-client?latitude={latitude}&longitude={longitude}&localityLanguage=en"
        );
        let fallback = self
            .client
            .get(fallback_url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(AppError::from)?
            .json::<Value>()
            .await
            .map_err(AppError::from)?;

        Ok(LocationState {
            source: LocationSource::Os,
            city: fallback
                .get("city")
                .or_else(|| fallback.get("locality"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            region: fallback
                .get("principalSubdivision")
                .or_else(|| fallback.get("region"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            country: country_from_fields(&fallback, &["countryCode", "countryName", "country"]),
            latitude,
            longitude,
        })
    }

    pub fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
        let earth_radius_km = 6371.0;
        let dlat = (lat2 - lat1).to_radians();
        let dlon = (lon2 - lon1).to_radians();
        let lat1_rad = lat1.to_radians();
        let lat2_rad = lat2.to_radians();

        let a = (dlat / 2.0).sin().powi(2)
            + lat1_rad.cos() * lat2_rad.cos() * (dlon / 2.0).sin().powi(2);
        let a = a.clamp(0.0, 1.0);
        let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
        earth_radius_km * c
    }
}

fn coordinates_in_range(lat: f64, lon: f64) -> bool {
    (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
}

pub(super) fn known_coordinates(lat: f64, lon: f64) -> Option<(f64, f64)> {
    // Both zeroes are the legacy missing-coordinate sentinel. Either axis alone may be zero.
    (coordinates_in_range(lat, lon) && (lat != 0.0 || lon != 0.0)).then_some((lat, lon))
}

pub(super) fn coordinates_from_fields(value: &Value) -> Option<(f64, f64)> {
    let number = |primary, alias| {
        value
            .get(primary)
            .and_then(Value::as_f64)
            .or_else(|| value.get(alias).and_then(Value::as_f64))
    };
    known_coordinates(number("latitude", "lat")?, number("longitude", "lon")?)
}

fn country_from_fields(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .find_map(canonical_country)
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn normalized_place(value: &str) -> Option<String> {
    let normalized: String = value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    (!matches!(
        normalized.as_str(),
        "" | "na"
            | "unknown"
            | "none"
            | "null"
            | "unspecified"
            | "notavailable"
            | "global"
            | "worldwide"
    ))
    .then_some(normalized)
}

// ISO 3166-1 alpha-2. Non-country placeholders (including EU, XX, and ZZ)
// must not qualify as a same-country match.
const COUNTRY_CODES: &str = "\
AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ
BL BM BN BO BQ BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR
CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR
GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU
ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ
LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ
MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF
PG PH PK PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI
SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR
TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS YE YT ZA ZM ZW";

pub(crate) fn market_country_codes() -> impl Iterator<Item = &'static str> {
    COUNTRY_CODES.split_ascii_whitespace()
}

pub(super) fn canonical_country(value: &str) -> Option<&'static str> {
    let value = value.trim();
    if value.len() == 2 && !value.eq_ignore_ascii_case("UK") {
        return market_country_codes().find(|code| value.eq_ignore_ascii_case(code));
    }
    // Prefer ISO codes when a source provides them; names are aliases for
    // common manual/stored locations and provider labels, not an adjacency heuristic.
    Some(match normalized_place(value)?.as_str() {
        "us" | "usa" | "unitedstates" | "unitedstatesofamerica" => "US",
        "canada" => "CA",
        "mexico" | "méxico" => "MX",
        "argentina" => "AR",
        "brazil" | "brasil" => "BR",
        "chile" => "CL",
        "colombia" => "CO",
        "paraguay" => "PY",
        "peru" | "perú" => "PE",
        "uruguay" => "UY",
        "uk" | "unitedkingdom" | "greatbritain" => "GB",
        "ireland" => "IE",
        "austria" | "österreich" => "AT",
        "belgium" => "BE",
        "croatia" => "HR",
        "czechia" | "czechrepublic" => "CZ",
        "denmark" => "DK",
        "estonia" => "EE",
        "finland" => "FI",
        "france" => "FR",
        "germany" | "deutschland" => "DE",
        "greece" => "GR",
        "hungary" => "HU",
        "iceland" => "IS",
        "italy" | "italia" => "IT",
        "latvia" => "LV",
        "lithuania" => "LT",
        "luxembourg" => "LU",
        "netherlands" | "thenetherlands" => "NL",
        "norway" => "NO",
        "poland" => "PL",
        "portugal" => "PT",
        "romania" => "RO",
        "slovakia" => "SK",
        "slovenia" => "SI",
        "spain" | "españa" => "ES",
        "sweden" => "SE",
        "switzerland" => "CH",
        "turkey" | "türkiye" => "TR",
        "ukraine" => "UA",
        "china" => "CN",
        "hongkong" | "hongkongsarchina" => "HK",
        "india" => "IN",
        "indonesia" => "ID",
        "japan" => "JP",
        "malaysia" => "MY",
        "newzealand" => "NZ",
        "pakistan" => "PK",
        "philippines" => "PH",
        "singapore" => "SG",
        "southkorea" | "republicofkorea" => "KR",
        "taiwan" => "TW",
        "thailand" => "TH",
        "vietnam" => "VN",
        "australia" => "AU",
        "southafrica" => "ZA",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coordinates_require_a_known_pair_but_can_touch_either_axis() {
        for invalid in [
            json!({}),
            json!({"longitude": 5.0}),
            json!({"latitude": 5.0, "longitude": null}),
            json!({"latitude": 0.0, "longitude": -0.0}),
            json!({"latitude": 91.0, "longitude": 3.0}),
            json!({"latitude": 3.0, "longitude": 181.0}),
        ] {
            assert_eq!(coordinates_from_fields(&invalid), None);
        }
        assert_eq!(
            coordinates_from_fields(&json!({"lat": 0.0, "lon": 8.0})),
            Some((0.0, 8.0))
        );
        assert_eq!(known_coordinates(49.0, 0.0), Some((49.0, 0.0)));
        assert_eq!(known_coordinates(f64::NAN, 5.0), None);
    }

    #[test]
    fn country_codes_and_names_are_not_confused_with_unknown_or_vague_regions() {
        assert_eq!(canonical_country(" UK "), Some("GB"));
        assert_eq!(canonical_country("United States of America"), Some("US"));
        assert_eq!(canonical_country("na"), Some("NA"));
        assert_eq!(canonical_country("Bélgica"), None);
        for missing in ["", "Unknown", "N/A", "ZZ", "GLOBAL", "EU", "Europe"] {
            assert_eq!(canonical_country(missing), None, "{missing}");
        }
        let provider = json!({"country_name": "Bélgica", "country_code": "BE"});
        assert_eq!(
            country_from_fields(&provider, &["country_code", "country_name"]),
            "BE"
        );
    }

    #[test]
    fn great_circle_distance_is_finite_across_the_dateline_and_antipodes() {
        let dateline = LocationService::haversine_km(0.0, 179.9, 0.0, -179.9);
        assert!((22.0..23.0).contains(&dateline));
        let antipodal = LocationService::haversine_km(61.0, 12.5, -61.0, -167.5);
        assert!((20_014.0..20_016.0).contains(&antipodal));
    }
}
