use corvette_log::{UtcTime, utc_time};

#[test]
fn epoch_seconds_split_across_century_and_millennium_leap_rules() {
    let table: &[(u64, UtcTime)] = &[
        (
            0,
            UtcTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
        ),
        (
            86_399,
            UtcTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 23,
                minute: 59,
                second: 59,
            },
        ),
        (
            951_782_400,
            UtcTime {
                year: 2000,
                month: 2,
                day: 29,
                hour: 0,
                minute: 0,
                second: 0,
            },
        ),
        (
            951_868_800,
            UtcTime {
                year: 2000,
                month: 3,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
        ),
        (
            4_107_542_399,
            UtcTime {
                year: 2100,
                month: 2,
                day: 28,
                hour: 23,
                minute: 59,
                second: 59,
            },
        ),
        (
            4_107_542_400,
            UtcTime {
                year: 2100,
                month: 3,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
        ),
    ];
    for (seconds, want) in table {
        assert_eq!(utc_time(*seconds), *want, "epoch {seconds}");
    }
}

#[test]
fn epoch_seconds_split_across_modern_epochs_and_the_year_10000_boundary() {
    let table: &[(u64, UtcTime)] = &[
        (
            2_147_483_647,
            UtcTime {
                year: 2038,
                month: 1,
                day: 19,
                hour: 3,
                minute: 14,
                second: 7,
            },
        ),
        (
            1_000_000_000,
            UtcTime {
                year: 2001,
                month: 9,
                day: 9,
                hour: 1,
                minute: 46,
                second: 40,
            },
        ),
        (
            1_709_208_000,
            UtcTime {
                year: 2024,
                month: 2,
                day: 29,
                hour: 12,
                minute: 0,
                second: 0,
            },
        ),
        (
            253_402_300_799,
            UtcTime {
                year: 9999,
                month: 12,
                day: 31,
                hour: 23,
                minute: 59,
                second: 59,
            },
        ),
        (
            253_402_300_800,
            UtcTime {
                year: 10_000,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
        ),
    ];
    for (seconds, want) in table {
        assert_eq!(utc_time(*seconds), *want, "epoch {seconds}");
    }
}
