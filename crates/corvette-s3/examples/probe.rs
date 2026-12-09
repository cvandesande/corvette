//! Operator-run one-object put against a real endpoint; the library reads no environment.

use std::env;
use std::process::ExitCode;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use corvette_s3::client::{Addressing, Client, Config, Endpoint, Outcome, Timeouts, Trust};
use corvette_s3::signer::{Credentials, Timestamp};

const VARS: [&str; 5] = [
    "CORVETTE_S3_ENDPOINT",
    "CORVETTE_S3_REGION",
    "CORVETTE_S3_BUCKET",
    "CORVETTE_S3_ACCESS_KEY_ID",
    "CORVETTE_S3_SECRET_ACCESS_KEY",
];
const WRONG_SECRET: &str = "deliberately-wrong-secret";
const BODY: &[u8] = b"corvette probe object\n";

fn probe_plan(get: &dyn Fn(&str) -> Option<String>, args: &[String]) -> Result<Client, ProbeError> {
    let missing: Vec<&'static str> = VARS
        .iter()
        .copied()
        .filter(|name| get(name).is_none_or(|value| value.is_empty()))
        .collect();
    if !missing.is_empty() {
        return Err(ProbeError::Missing(missing));
    }
    let raw_endpoint = get(VARS[0]).unwrap_or_default();
    let Some(host) = raw_endpoint.strip_prefix("https://").map(str::to_owned) else {
        return Err(ProbeError::EndpointNotHttps);
    };
    if host.is_empty() || host.contains('/') {
        return Err(ProbeError::EndpointNotHttps);
    }
    let secret = if args.iter().any(|a| a == "--wrong-secret") {
        WRONG_SECRET.to_owned()
    } else {
        get(VARS[4]).unwrap_or_default()
    };
    let config = Config {
        endpoint: Endpoint {
            host,
            port: None,
            region: get(VARS[1]).unwrap_or_default(),
            bucket: get(VARS[2]).unwrap_or_default(),
            addressing: Addressing::Path,
        },
        credentials: Credentials::with(get(VARS[3]).unwrap_or_default(), secret),
        trust: Trust::System,
        timeouts: Timeouts::default(),
    };
    Client::new(config).map_err(|_err| ProbeError::TlsSetupFailed)
}

#[derive(Debug)]
enum ProbeError {
    Missing(Vec<&'static str>),
    EndpointNotHttps,
    TlsSetupFailed,
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let want_rejected = args.iter().any(|a| a == "--wrong-secret");
    let client = match probe_plan(&|name| env::var(name).ok(), &args) {
        Ok(client) => client,
        Err(ProbeError::Missing(names)) => {
            eprintln!("missing environment variables: {}", names.join(", "));
            return ExitCode::FAILURE;
        }
        Err(ProbeError::EndpointNotHttps) => {
            eprintln!("CORVETTE_S3_ENDPOINT must be an https URL of the form https://host");
            return ExitCode::FAILURE;
        }
        Err(ProbeError::TlsSetupFailed) => {
            eprintln!("the system trust store could not be loaded for tls");
            return ExitCode::FAILURE;
        }
    };
    let unix_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let key = format!("corvette-probe-{unix_seconds}.txt");
    let started = Instant::now();
    let outcome = runtime().block_on(client.put_object(&key, BODY, utc_timestamp(unix_seconds)));
    println!(
        "probe outcome: {outcome}; elapsed_ms {}",
        started.elapsed().as_millis()
    );
    let expected = matches!(
        (&outcome, want_rejected),
        (Outcome::Stored, false) | (Outcome::Rejected { .. }, true)
    );
    if expected {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("probe runtime")
}

// Unix seconds to UTC calendar fields (civil-from-days, days since 1970-01-01).
fn utc_timestamp(unix_seconds: u64) -> Timestamp {
    let days = i64::try_from(unix_seconds / 86_400).unwrap_or(i64::MAX);
    let rest = unix_seconds % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    Timestamp::new(
        u16::try_from(year).unwrap_or(1970),
        u8::try_from(month).unwrap_or(1),
        u8::try_from(day).unwrap_or(1),
        (rest / 3_600) as u8,
        ((rest % 3_600) / 60) as u8,
        (rest % 60) as u8,
    )
    .expect("civil fields are in range for any post-1970 unix time")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_present(name: &str) -> Option<String> {
        match name {
            "CORVETTE_S3_ENDPOINT" => Some("https://de-s3.storage.bunnycdn.com".to_owned()),
            "CORVETTE_S3_REGION" => Some("de".to_owned()),
            "CORVETTE_S3_BUCKET" => Some("zone".to_owned()),
            "CORVETTE_S3_ACCESS_KEY_ID" => Some("zone".to_owned()),
            "CORVETTE_S3_SECRET_ACCESS_KEY" => Some("test-secret".to_owned()),
            _ => None,
        }
    }

    #[test]
    fn missing_variables_are_listed_by_name() {
        let err = probe_plan(&|_| None, &[]).expect_err("empty environment refuses");
        match err {
            ProbeError::Missing(names) => assert_eq!(names, VARS),
            other => panic!("wrong refusal: {other:?}"),
        }
    }

    #[test]
    fn an_empty_variable_counts_as_missing() {
        let get = |name: &str| {
            if name == VARS[0] {
                Some("https://host.example".to_owned())
            } else {
                Some(String::new())
            }
        };
        let err = probe_plan(&get, &[]).expect_err("empty values refuse");
        match err {
            ProbeError::Missing(names) => assert_eq!(names.len(), 4),
            other => panic!("wrong refusal: {other:?}"),
        }
    }

    #[test]
    fn a_plain_http_endpoint_is_refused() {
        let get = |name: &str| {
            if name == VARS[0] {
                Some("http://example.invalid".to_owned())
            } else {
                all_present(name)
            }
        };
        let err = probe_plan(&get, &[]).expect_err("plain http refuses");
        assert!(matches!(err, ProbeError::EndpointNotHttps));
    }

    #[test]
    fn a_complete_https_environment_builds_a_client() {
        assert!(probe_plan(&all_present, &[]).is_ok());
        assert!(probe_plan(&all_present, &["--wrong-secret".to_owned()]).is_ok());
    }

    #[test]
    fn utc_seconds_converts_a_known_epoch() {
        let t = utc_timestamp(1_764_000_000);
        assert_eq!(t.amz(), "20251124T160000Z");
        assert_eq!(utc_timestamp(0).amz(), "19700101T000000Z");
    }
}
