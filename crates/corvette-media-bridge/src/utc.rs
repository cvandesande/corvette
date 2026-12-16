//! Calendar parts of a Unix-millisecond timestamp in UTC, from the days-from-civil algorithm.

/// The UTC year, month, day and hour one Unix-millisecond timestamp lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtcParts {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: i64,
}

/// Returns the UTC calendar date and hour of `unix_ms`.
#[must_use]
pub fn utc_parts(unix_ms: i64) -> UtcParts {
    let (year, month, day, hour) = calendar_from_millis(unix_ms);
    UtcParts {
        year,
        month,
        day,
        hour,
    }
}

fn calendar_from_millis(unix_ms: i64) -> (i64, i64, i64, i64) {
    let ms_per_hour = 3_600_000;
    let ms_per_day = 24 * ms_per_hour;
    let days = unix_ms.div_euclid(ms_per_day);
    let hour = unix_ms.rem_euclid(ms_per_day) / ms_per_hour;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour)
}

// Every value derives from an i64 day count (|days| ≤ 1.1e11): intermediates stay below 3e8, so no saturating arm fires.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days_to_civil_epoch = 719_468; // days from 0000-03-01 to the Unix epoch
    let days_per_400_year_gregorian_cycle = 146_097;
    let z = days.saturating_add(days_to_civil_epoch);
    let era = z.div_euclid(days_per_400_year_gregorian_cycle);
    let day_of_era = z.rem_euclid(days_per_400_year_gregorian_cycle);
    let year_of_era = (day_of_era
        .saturating_sub(day_of_era / 1460)
        .saturating_add(day_of_era / 36_524)
        .saturating_sub(day_of_era / 146_096))
        / 365;
    let year = year_of_era.saturating_add(era.saturating_mul(400));
    let day_of_year = day_of_era.saturating_sub(
        365_i64
            .saturating_mul(year_of_era)
            .saturating_add(year_of_era / 4)
            .saturating_sub(year_of_era / 100),
    );
    let shifted_month = (5_i64.saturating_mul(day_of_year).saturating_add(2)) / 153;
    let day = day_of_year
        .saturating_sub((153_i64.saturating_mul(shifted_month).saturating_add(2)) / 5)
        .saturating_add(1);
    let month = if shifted_month < 10 {
        shifted_month.saturating_add(3)
    } else {
        shifted_month.saturating_sub(9)
    };
    (year.saturating_add(i64::from(month <= 2)), month, day)
}

/// The Unix-millisecond instant `year-month-day hour:00` starts at in UTC; `None` when a
/// part is out of range or the instant does not fit an `i64`.
#[must_use]
pub fn hour_start_ms(year: i64, month: i64, day: i64, hour: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(0..=23).contains(&hour) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let ms_per_hour: i64 = 3_600_000;
    days.checked_mul(24 * ms_per_hour)?
        .checked_add(hour.checked_mul(ms_per_hour)?)
}

// Only the final era product can reach the i64 edge; a saturated day count never survives the caller's checked_mul, so an unrepresentable year reads as None.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted = year.saturating_sub(i64::from(month <= 2));
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted.saturating_sub(399)
    } / 400;
    let year_of_era = shifted.saturating_sub(era.saturating_mul(400));
    let shifted_month = if month > 2 {
        month.saturating_sub(3)
    } else {
        month.saturating_add(9)
    };
    let day_of_year = ((153_i64.saturating_mul(shifted_month).saturating_add(2)) / 5)
        .saturating_add(day)
        .saturating_sub(1);
    let day_of_era = year_of_era
        .saturating_mul(365)
        .saturating_add(year_of_era / 4)
        .saturating_sub(year_of_era / 100)
        .saturating_add(day_of_year);
    era.saturating_mul(146_097)
        .saturating_add(day_of_era)
        .saturating_sub(719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_match_head_literals_across_the_date_table() {
        let rows: [(i64, i64, i64, i64, i64); 16] = [
            (0, 1970, 1, 1, 0),
            (-1, 1969, 12, 31, 23),
            (86_399_999, 1970, 1, 1, 23),
            (-86_400_000, 1969, 12, 31, 0),
            (951_782_400_000, 2000, 2, 29, 0),
            (1_709_164_800_000, 2024, 2, 29, 0),
            (2_147_483_647_000, 2038, 1, 19, 3),
            (2_147_483_648_000, 2038, 1, 19, 3),
            (-2_147_483_648_000, 1901, 12, 13, 20),
            (-13_096_800_000, 1969, 8, 2, 10),
            (253_402_300_799_999, 9999, 12, 31, 23),
            (253_402_244_400_000, 9999, 12, 31, 8),
            (1_000_000_000_000_000, 33658, 9, 27, 1),
            (9_223_372_036_854_775, 294_247, 1, 10, 4),
            (i64::MAX, 292_278_994, 8, 17, 7),
            (i64::MIN, -292_275_055, 5, 16, 16),
        ];
        for (ms, year, month, day, hour) in rows {
            assert_eq!(
                utc_parts(ms),
                UtcParts {
                    year,
                    month,
                    day,
                    hour
                },
                "{ms} keeps HEAD's parts"
            );
        }
    }

    type HourRow = ((i64, i64, i64, i64), Option<i64>);

    #[test]
    fn hour_start_matches_head_literals_across_the_date_table() {
        let rows: [HourRow; 12] = [
            ((1970, 1, 1, 0), Some(0)),
            ((2000, 2, 29, 23), Some(951_865_200_000)),
            ((2038, 1, 19, 3), Some(2_147_482_800_000)),
            ((2024, 2, 29, 0), Some(1_709_164_800_000)),
            ((9999, 12, 31, 23), Some(253_402_297_200_000)),
            ((1, 1, 1, 0), Some(-62_135_596_800_000)),
            ((0, 2, 29, 12), Some(-62_162_078_400_000)),
            ((-1, 6, 1, 5), Some(-62_185_690_800_000)),
            ((i64::MIN, 1, 1, 0), None),
            ((i64::MAX, 12, 31, 23), None),
            ((2026, 13, 1, 0), None),
            ((2026, 2, 30, 0), Some(1_772_409_600_000)),
        ];
        for ((year, month, day, hour), want) in rows {
            assert_eq!(
                hour_start_ms(year, month, day, hour),
                want,
                "{year}-{month:02}-{day:02} {hour} keeps HEAD's instant"
            );
        }
    }

    #[test]
    fn hour_start_ms_floors_every_instant_to_its_own_hour() {
        for ms in [
            0,
            1,
            -1,
            3_599_999,
            1_795_510_800_000,
            -2_000_000_000_000,
            4_107_542_400_000,
        ] {
            let parts = utc_parts(ms);
            assert_eq!(
                hour_start_ms(parts.year, parts.month, parts.day, parts.hour),
                Some(ms - ms.rem_euclid(3_600_000)),
                "{ms} names its own hour start"
            );
        }
    }

    #[test]
    fn hour_start_ms_matches_known_instants_and_refuses_bad_parts() {
        assert_eq!(hour_start_ms(1970, 1, 1, 0), Some(0));
        assert_eq!(hour_start_ms(2000, 2, 29, 23), Some(951_865_200_000));
        assert_eq!(hour_start_ms(2026, 11, 24, 9), Some(1_795_510_800_000));
        assert_eq!(hour_start_ms(2026, 13, 1, 0), None);
        assert_eq!(hour_start_ms(2026, 1, 32, 0), None);
        assert_eq!(hour_start_ms(2026, 1, 1, 24), None);
    }

    #[test]
    fn epoch_millisecond_is_1970_01_01_hour_00() {
        assert_eq!(
            utc_parts(0),
            UtcParts {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0
            }
        );
    }

    #[test]
    fn reads_2026_11_24_09_00_utc() {
        let known_ms = 1_795_510_800_000;
        assert_eq!(
            utc_parts(known_ms),
            UtcParts {
                year: 2026,
                month: 11,
                day: 24,
                hour: 9
            }
        );
    }

    #[test]
    fn reads_the_2024_leap_day() {
        let leap_day_ms = 1_709_164_800_000;
        assert_eq!(
            utc_parts(leap_day_ms),
            UtcParts {
                year: 2024,
                month: 2,
                day: 29,
                hour: 0
            }
        );
    }

    #[test]
    fn reads_the_day_after_1900_rule_february_in_2100() {
        let far_ms = 4_107_542_400_000;
        assert_eq!(
            utc_parts(far_ms),
            UtcParts {
                year: 2100,
                month: 3,
                day: 1,
                hour: 0
            }
        );
    }

    #[test]
    fn last_millisecond_of_an_hour_keeps_the_hour() {
        let last_ms = 1_795_514_399_999;
        assert_eq!(
            utc_parts(last_ms),
            UtcParts {
                year: 2026,
                month: 11,
                day: 24,
                hour: 9
            }
        );
    }

    #[test]
    fn last_millisecond_before_the_epoch_is_the_day_and_hour_before_it() {
        assert_eq!(
            utc_parts(-1),
            UtcParts {
                year: 1969,
                month: 12,
                day: 31,
                hour: 23
            }
        );
    }
}
