//! Decide whether a staged piece may leave the staging directory: a piece drops only when detection has proved it covered the piece and nothing in the index matched it.

use crate::record_config::{Gating, WhenDetectionDown};

/// Extra wait past the lead-in before a drop can be proved, chosen to exceed the worst-case review close lag (a 40 s alert cutoff, the sweep period and the refresh throttle).
const SETTLE_EXTRA_MS: i64 = 90_000;
/// Past settle plus this grace an unproven piece stops waiting, so staged memory stays bounded.
const GRACE_MS: i64 = 60_000;

/// A finished piece waiting in the staging directory under `<staging>/<camera>/`, named `{start_ms}-{seq}-{end_ms}.mp4`.
#[derive(Debug, Clone)]
pub struct StagedPiece {
    pub camera: String,
    pub start_ms: i64,
    pub seq: u64,
    pub end_ms: i64,
}

fn lead_in_ms(gating: &Gating) -> i64 {
    i64::from(gating.pre_roll_seconds).saturating_mul(1_000)
}

impl StagedPiece {
    /// The span checked against review and motion rows: the piece end extended by the lead-in, so an item opening just after the piece reaches back into it.
    #[must_use]
    pub fn match_span(&self, gating: &Gating) -> (i64, i64) {
        (
            self.start_ms,
            self.end_ms.saturating_add(lead_in_ms(gating)),
        )
    }

    /// The span whose coverage must be unbroken before a drop: the piece start moved back by the lead-in through the settled time.
    #[must_use]
    pub fn proof_span(&self, gating: &Gating) -> (i64, i64) {
        (
            self.start_ms.saturating_sub(lead_in_ms(gating)),
            self.settled_at(gating),
        )
    }

    /// The first moment the piece's drop proof can hold: piece end plus lead-in plus [`SETTLE_EXTRA_MS`].
    #[must_use]
    pub fn settled_at(&self, gating: &Gating) -> i64 {
        self.end_ms
            .saturating_add(lead_in_ms(gating))
            .saturating_add(SETTLE_EXTRA_MS)
    }

    /// The last moment anything can hold the piece in staging: the settle deadline plus [`GRACE_MS`], the one deadline both the drop proof and the picture run wait on.
    #[must_use]
    pub fn grace_deadline(&self, gating: &Gating) -> i64 {
        self.settled_at(gating).saturating_add(GRACE_MS)
    }
}

/// What one decision pass observed for a piece: `now_ms` from the caller's clock, `processed_ms` how far detection proved it processed, `covered` over the piece's proof span, and the review and motion overlap answers (motion only consulted while `keep_motion`).
#[derive(Debug, Clone, Copy)]
pub struct GateInputs {
    pub now_ms: i64,
    pub processed_ms: i64,
    pub covered: bool,
    pub review_match: bool,
    pub motion_match: bool,
}

/// Why a piece is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Review,
    Motion,
    /// Detection never proved the span before the grace ran out.
    Unproven,
}

/// What the pass does with one staged piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Keep(Reason),
    Drop,
    /// The drop case while `gate_enforce` is false: move to disk and log the would-drop reason.
    WouldDrop,
    Wait,
}

/// Decide one staged piece. A match always keeps; a piece drops only once detection's processed time has passed the settle deadline and coverage spans the padded range; an unproven piece waits until the grace runs out, then keeps or drops per `when_detection_down`.
#[must_use]
pub fn decide(piece: &StagedPiece, inputs: &GateInputs, gating: &Gating) -> Decision {
    if inputs.review_match {
        return Decision::Keep(Reason::Review);
    }
    if gating.keep_motion && inputs.motion_match {
        return Decision::Keep(Reason::Motion);
    }
    let settled_at = piece.settled_at(gating);
    let drop_ready = inputs.processed_ms >= settled_at && inputs.covered;
    if drop_ready {
        return enforce(gating);
    }
    if inputs.now_ms < piece.grace_deadline(gating) {
        return Decision::Wait;
    }
    if gating.when_detection_down == WhenDetectionDown::Drop {
        return enforce(gating);
    }
    Decision::Keep(Reason::Unproven)
}

const fn enforce(gating: &Gating) -> Decision {
    if gating.gate_enforce {
        Decision::Drop
    } else {
        Decision::WouldDrop
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage::Coverage;
    use crate::index::{Index, IndexWrite, ReviewActivity, ReviewOverlap, apply_write};
    use crate::record_config::{RecordKeep, RecordMode};
    use crate::reviews::ReviewCutoffs;
    use std::collections::HashMap;

    const S: i64 = 1_000;
    const START: i64 = 100 * S;
    const END: i64 = 200 * S;
    const NOW: i64 = 260 * S;

    fn gating() -> Gating {
        Gating {
            mode: RecordMode::Events,
            keep: RecordKeep::Detections,
            keep_motion: false,
            pre_roll_seconds: 5,
            when_detection_down: WhenDetectionDown::Keep,
            gate_enforce: true,
        }
    }

    fn piece() -> StagedPiece {
        StagedPiece {
            camera: "front".to_owned(),
            start_ms: START,
            seq: 7,
            end_ms: END,
        }
    }

    fn inputs(now_ms: i64, processed_ms: i64, covered: bool) -> GateInputs {
        GateInputs {
            now_ms,
            processed_ms,
            covered,
            review_match: false,
            motion_match: false,
        }
    }

    fn open_index(name: &str) -> Index {
        let root =
            std::env::temp_dir().join(format!("corvette-gate-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root created");
        let cameras = [
            "front",
            "open",
            "leadin",
            "alert",
            "detection",
            "late",
            "tick",
        ]
        .iter()
        .map(|camera| ((*camera).to_owned(), 4u32))
        .collect::<Vec<_>>();
        Index::open(&root.join("index.sqlite"), &cameras).expect("index opens")
    }

    fn activity(camera: &str, activity_ts: i64, is_alert: bool) -> ReviewActivity {
        ReviewActivity {
            camera: camera.to_owned(),
            activity_ts,
            is_alert,
            cutoffs: ReviewCutoffs::DEFAULT,
        }
    }

    fn sweep(index: &mut Index, coverage: &Coverage, now_ms: i64) {
        apply_write(
            index,
            coverage,
            IndexWrite::Sweep {
                now_ms,
                reviews: HashMap::new(),
            },
        );
    }

    fn gating_with(change: impl FnOnce(&mut Gating)) -> Gating {
        let mut gate = gating();
        change(&mut gate);
        gate
    }

    #[test]
    fn decide_table() {
        let piece = piece();
        let settled = END + 95 * S;
        let mut review_probe = inputs(settled + S, settled + S, true);
        review_probe.review_match = true;
        let mut motion_probe = inputs(settled + S, settled + S, true);
        motion_probe.motion_match = true;
        let unproven = inputs(settled + 60 * S, settled - S, false);
        let cases = [
            (
                "every drop condition holds",
                gating(),
                inputs(settled + S, settled, true),
                Decision::Drop,
            ),
            (
                "settle not reached",
                gating(),
                inputs(settled + S, settled - S, true),
                Decision::Wait,
            ),
            (
                "coverage broken over the padded span",
                gating(),
                inputs(settled + S, settled + S, false),
                Decision::Wait,
            ),
            (
                "review overlap keeps",
                gating(),
                review_probe,
                Decision::Keep(Reason::Review),
            ),
            (
                "review keeps without enforcement",
                gating_with(|g| g.gate_enforce = false),
                review_probe,
                Decision::Keep(Reason::Review),
            ),
            (
                "motion overlap keeps while motion is kept",
                gating_with(|g| g.keep_motion = true),
                motion_probe,
                Decision::Keep(Reason::Motion),
            ),
            (
                "motion overlap ignored unless motion is kept",
                gating(),
                motion_probe,
                Decision::Drop,
            ),
            (
                "grace passed unproven keeps by default",
                gating(),
                unproven,
                Decision::Keep(Reason::Unproven),
            ),
            (
                "grace passed unproven drops on the drop setting",
                gating_with(|g| g.when_detection_down = WhenDetectionDown::Drop),
                unproven,
                Decision::Drop,
            ),
            (
                "unproven after grace unenforced would-drops",
                gating_with(|g| {
                    g.when_detection_down = WhenDetectionDown::Drop;
                    g.gate_enforce = false;
                }),
                unproven,
                Decision::WouldDrop,
            ),
            (
                "drop case without enforcement would-drops",
                gating_with(|g| g.gate_enforce = false),
                inputs(settled + S, settled, true),
                Decision::WouldDrop,
            ),
        ];
        for (name, gate, probe, want) in cases {
            assert_eq!(decide(&piece, &probe, &gate), want, "case: {name}");
        }
    }

    #[test]
    fn settle_edge_drops_only_once_processed_reaches_the_deadline() {
        let piece = piece();
        let gate = gating();
        let settled = piece.settled_at(&gate);
        assert_eq!(settled, END + 95 * S, "settle is the lead-in plus 90 s");
        let mut on_edge = inputs(settled + S, settled, true);
        assert_eq!(
            decide(&piece, &on_edge, &gate),
            Decision::Drop,
            "processed time exactly at the deadline proves settle"
        );
        on_edge.processed_ms -= 1;
        assert_eq!(
            decide(&piece, &on_edge, &gate),
            Decision::Wait,
            "one millisecond short has proved nothing yet"
        );
    }

    #[test]
    fn proof_span_pads_the_piece_by_the_lead_in_and_settle() {
        let piece = piece();
        let gate = gating();
        assert_eq!(piece.match_span(&gate), (START, END + 5 * S));
        assert_eq!(piece.proof_span(&gate), (START - 5 * S, END + 95 * S));
    }

    #[test]
    fn an_open_review_ending_now_holds_the_piece() {
        let mut index = open_index("open-review");
        index
            .apply_review_activity(&activity("front", 50 * S, false))
            .expect("review opens");
        let piece = piece();
        let gate = gating();
        let (from, to) = piece.match_span(&gate);
        let matched = index
            .has_review_overlap(&ReviewOverlap {
                camera: "front",
                from_ms: from,
                to_ms: to,
                now_ms: NOW,
                alerts_only: false,
            })
            .expect("overlap query runs");
        assert!(
            matched,
            "the open item has no end yet, so now ends it and it reaches the piece"
        );
        let inputs = GateInputs {
            now_ms: NOW,
            processed_ms: END + 95 * S,
            covered: true,
            review_match: matched,
            motion_match: false,
        };
        assert_eq!(
            decide(&piece, &inputs, &gate),
            Decision::Keep(Reason::Review),
            "the open item's footage moves to disk, never drops"
        );
    }

    #[test]
    fn a_closed_review_overlapping_by_the_lead_in_only_holds_the_piece() {
        let mut index = open_index("lead-in");
        let coverage = Coverage::new();
        index
            .apply_review_activity(&activity("front", 202 * S, false))
            .expect("review opens");
        sweep(&mut index, &coverage, NOW);
        let matched = index
            .has_review_overlap(&ReviewOverlap {
                camera: "front",
                from_ms: START,
                to_ms: END + 5 * S,
                now_ms: NOW,
                alerts_only: false,
            })
            .expect("overlap query runs");
        assert!(
            matched,
            "the review starts after the piece end but inside the lead-in"
        );
    }

    #[test]
    fn a_motion_tick_holds_the_piece_only_when_motion_is_kept() {
        let mut index = open_index("motion");
        let coverage = Coverage::new();
        apply_write(
            &mut index,
            &coverage,
            IndexWrite::Motion {
                camera: "front".to_owned(),
                second: 100,
            },
        );
        let piece = piece();
        let gate = gating();
        let (from, to) = piece.match_span(&gate);
        let matched = index
            .has_motion_overlap("front", from, to)
            .expect("motion overlap runs");
        assert!(matched, "the tick at the piece start lands inside the span");
        assert_eq!(
            decide(
                &piece,
                &GateInputs {
                    now_ms: END + 96 * S,
                    processed_ms: END + 95 * S,
                    covered: true,
                    review_match: false,
                    motion_match: matched,
                },
                &gating(),
            ),
            Decision::Drop,
            "without keep_motion the tick changes nothing"
        );
        assert_eq!(
            decide(
                &piece,
                &GateInputs {
                    now_ms: END + 96 * S,
                    processed_ms: END + 95 * S,
                    covered: true,
                    review_match: false,
                    motion_match: matched,
                },
                &Gating {
                    keep_motion: true,
                    ..gating()
                },
            ),
            Decision::Keep(Reason::Motion)
        );
    }

    #[test]
    fn review_overlap_queries_answer_one_row_per_condition() {
        let mut index = open_index("tables");
        let coverage = Coverage::new();
        for (camera, at_ms, is_alert) in [
            ("leadin", 202 * S, false),
            ("alert", 150 * S, true),
            ("detection", 150 * S, false),
            ("late", 206 * S, false),
        ] {
            index
                .apply_review_activity(&activity(camera, at_ms, is_alert))
                .expect("review opens");
        }
        sweep(&mut index, &coverage, NOW);
        index
            .apply_review_activity(&activity("open", 50 * S, false))
            .expect("open review opens after the sweep");
        let cases = [
            ("leadin", false, true),
            ("alert", true, true),
            ("alert", false, true),
            ("detection", true, false),
            ("detection", false, true),
            ("late", false, false),
        ];
        for (camera, alerts_only, want) in cases {
            let found = index
                .has_review_overlap(&ReviewOverlap {
                    camera,
                    from_ms: START,
                    to_ms: END + 5 * S,
                    now_ms: NOW,
                    alerts_only,
                })
                .expect("review overlap runs");
            assert_eq!(found, want, "camera {camera}, alerts_only {alerts_only}");
        }
    }

    #[test]
    fn motion_overlap_query_answers_by_the_tick_seconds() {
        let mut index = open_index("ticks");
        let coverage = Coverage::new();
        for second in [100_i64, 204] {
            apply_write(
                &mut index,
                &coverage,
                IndexWrite::Motion {
                    camera: "tick".to_owned(),
                    second,
                },
            );
        }
        assert!(
            index
                .has_motion_overlap("tick", START, END + 5 * S)
                .expect("tick overlap runs"),
            "ticks inside the padded span match, including one in the lead-in"
        );
        assert!(
            !index
                .has_motion_overlap("front", START, END + 5 * S)
                .expect("empty motion runs"),
            "no rows match nothing"
        );
    }
}
