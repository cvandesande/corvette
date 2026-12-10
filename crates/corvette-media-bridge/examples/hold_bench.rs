use corvette_media_bridge::index::{Index, MOTION_CLASS_SQL, REVIEW_CLASS_SQL, REVIEWS_HOLD_SQL};
use rusqlite::{Connection, params};
use std::time::Instant;

const DAY_MS: i64 = 86_400_000;
const NOW: i64 = 1_790_000_000_000;
const PIECE_MS: i64 = 4_000;
const REVIEW_MS: i64 = 5_000;
const MEMBERSHIP_CEILING_MS: u128 = 500;

fn arg(index: usize, fallback: i64) -> i64 {
    std::env::args()
        .nth(index)
        .and_then(|value| value.parse().ok())
        .unwrap_or(fallback)
}

fn seed(conn: &Connection, pieces: i64, reviews: i64, motion_seconds: i64, window_ms: i64) {
    let mut insert = conn
        .prepare(
            "INSERT INTO pieces (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec)
             VALUES ('front', ?1, ?2, ?3, 4.0, '', 1000, 'h264')",
        )
        .expect("piece insert prepares");
    for seq in 0..pieces {
        let start = NOW - window_ms + seq * PIECE_MS;
        insert
            .execute(params![seq, start, start + PIECE_MS])
            .expect("piece inserted");
    }
    let mut insert = conn
        .prepare(
            "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
             VALUES ('front', 'alert', ?1, ?2, ?2)",
        )
        .expect("review insert prepares");
    for review in 0..reviews {
        let start = NOW - window_ms + (review + 1) * (window_ms / (reviews + 1));
        insert
            .execute(params![start, start + REVIEW_MS])
            .expect("review inserted");
    }
    let mut insert = conn
        .prepare("INSERT INTO motion (camera, second) VALUES ('front', ?1)")
        .expect("motion insert prepares");
    let last_second = NOW / 1000;
    for second in (last_second - motion_seconds)..last_second {
        insert
            .execute(params![second])
            .expect("motion second inserted");
    }
}

fn print_plan(conn: &Connection, label: &str, sql: &str, bind: &[&dyn rusqlite::ToSql]) {
    let mut explain = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("plan prepares");
    let details = explain
        .query_map(bind, |row| row.get::<_, String>(3))
        .expect("plan runs")
        .collect::<Result<Vec<String>, _>>()
        .expect("plan rows read");
    for detail in &details {
        println!("{label} plan: {detail}");
    }
}

fn main() {
    let pieces = arg(1, 100_000);
    let reviews = arg(2, 1_000);
    let motion_seconds = arg(3, 0);
    let dir = std::env::temp_dir().join(format!("corvette-hold-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("bench root created");
    let path = dir.join("index.sqlite");
    let index = Index::open(&path, &[("front".to_owned(), 4)]).expect("index opens");
    let window_ms = pieces * PIECE_MS;
    {
        let conn = Connection::open(&path).expect("raw connection opens");
        conn.execute_batch("BEGIN").expect("transaction begins");
        seed(&conn, pieces, reviews, motion_seconds, window_ms);
        conn.execute_batch("COMMIT").expect("transaction commits");
        let camera = "front".to_owned();
        print_plan(
            &conn,
            "hold",
            REVIEWS_HOLD_SQL,
            &[&camera, &0i64, &4_000i64],
        );
        let severity = "alert".to_owned();
        print_plan(
            &conn,
            "review-class",
            REVIEW_CLASS_SQL,
            &[&camera, &severity, &120_000i64, &0i64],
        );
        print_plan(&conn, "motion-class", MOTION_CLASS_SQL, &[&camera]);
    }
    let floor = NOW - 30 * DAY_MS;
    let started = Instant::now();
    let held = index.held_seqs("front", floor).expect("hold query runs");
    println!(
        "pieces={} reviews={} held={} hold_millis={}",
        pieces,
        reviews,
        held.len(),
        started.elapsed().as_millis()
    );
    let membership_start = Instant::now();
    let detection = index
        .review_class_seqs("front", "detection", Some(floor))
        .expect("detection membership reads");
    let alerts = index
        .review_class_seqs("front", "alert", Some(floor))
        .expect("alert membership reads");
    let motion = index
        .motion_class_seqs("front")
        .expect("motion membership reads");
    let membership_millis = membership_start.elapsed().as_millis();
    println!(
        "pieces={} motion_seconds={} detection_seqs={} alert_seqs={} motion_seqs={} membership_millis={membership_millis}",
        pieces,
        motion_seconds,
        detection.len(),
        alerts.len(),
        motion.len()
    );
    assert!(
        membership_millis <= MEMBERSHIP_CEILING_MS,
        "one pass's membership reads must finish under the {MEMBERSHIP_CEILING_MS} ms ceiling: {membership_millis} ms"
    );
    std::fs::remove_dir_all(&dir).expect("bench root removed");
}
