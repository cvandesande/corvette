//! Keep-alive interval derivation and method fallback; `docs/design/api-contracts.md` ("RTSP camera sessions require a real keep-alive margin, not a thin one") records that a camera silently stops sending RTP at its own declared `SETUP` timeout, so the interval is always a fraction of that declared value, never a constant (INV-3).

use rtsp_types::{Method, StatusCode};
use std::time::Duration;

/// RFC 2326 §12.37's own 60 s default, for the `SETUP` responses that omit `timeout=` — no tested camera has ever omitted it.
pub(super) const DEFAULT_DECLARED_TIMEOUT: Duration = Duration::from_mins(1);

const MARGIN_DIVISOR: u32 = 3;

const MAX_INTERVAL_DIVISOR: u32 = 2;

pub(super) fn keep_alive_interval(declared_timeout: Duration) -> Duration {
    let by_ratio = declared_timeout
        .checked_div(MARGIN_DIVISOR)
        .unwrap_or(Duration::ZERO);
    let half = declared_timeout
        .checked_div(MAX_INTERVAL_DIVISOR)
        .unwrap_or(Duration::ZERO);
    by_ratio.min(half)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeepAliveMethod {
    GetParameter,
    Options,
}

impl KeepAliveMethod {
    pub(super) const fn as_rtsp_method(self) -> Method {
        match self {
            Self::GetParameter => Method::GetParameter,
            Self::Options => Method::Options,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct KeepAliveScheduler {
    interval: Duration,
    method: KeepAliveMethod,
}

impl KeepAliveScheduler {
    pub(super) fn new(declared_timeout: Duration) -> Self {
        Self {
            interval: keep_alive_interval(declared_timeout),
            method: KeepAliveMethod::GetParameter,
        }
    }

    pub(super) const fn interval(&self) -> Duration {
        self.interval
    }

    pub(super) const fn method(&self) -> KeepAliveMethod {
        self.method
    }

    /// `OPTIONS` has no further fallback — RFC 2326 requires every RTSP server to implement it — so the guard excludes it.
    pub(super) fn observe_response(&mut self, sent_method: KeepAliveMethod, status: StatusCode) {
        let rejected = matches!(
            status,
            StatusCode::MethodNotAllowed
                | StatusCode::NotImplemented
                | StatusCode::ParameterNotUnderstood
        );
        if sent_method == KeepAliveMethod::GetParameter && rejected {
            self.method = KeepAliveMethod::Options;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_is_a_real_margin_under_several_declared_timeouts() {
        for declared_secs in [30_u64, 65, 120] {
            let declared = Duration::from_secs(declared_secs);
            let interval = keep_alive_interval(declared);
            assert!(
                interval < declared,
                "interval {interval:?} must be strictly less than declared {declared:?}"
            );
            assert!(
                interval <= declared / 2,
                "interval {interval:?} must be no closer than half of declared {declared:?}"
            );
        }
    }

    #[test]
    fn interval_scales_with_the_declared_value_rather_than_a_constant() {
        let short = keep_alive_interval(Duration::from_secs(30));
        let long = keep_alive_interval(Duration::from_mins(2));
        assert!(
            long > short,
            "a longer declared timeout must produce a longer interval, not a fixed one"
        );
    }

    #[test]
    fn falls_back_to_options_after_get_parameter_is_rejected() {
        let mut scheduler = KeepAliveScheduler::new(Duration::from_secs(65));
        assert_eq!(scheduler.method(), KeepAliveMethod::GetParameter);

        scheduler.observe_response(KeepAliveMethod::GetParameter, StatusCode::NotImplemented);
        assert_eq!(scheduler.method(), KeepAliveMethod::Options);
    }

    #[test]
    fn does_not_fall_back_on_get_parameter_success() {
        let mut scheduler = KeepAliveScheduler::new(Duration::from_secs(65));
        scheduler.observe_response(KeepAliveMethod::GetParameter, StatusCode::Ok);
        assert_eq!(scheduler.method(), KeepAliveMethod::GetParameter);
    }
}
