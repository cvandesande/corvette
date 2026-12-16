//! Engine contract, fatal exit path and socket serve loop of the Corvette detection worker.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::missing_asserts_for_indexing,
    clippy::let_underscore_must_use,
    clippy::arithmetic_side_effects
)]

mod engine;
mod fatal;
mod model_report;
mod ncnn;
mod serve;
mod usage;

pub use engine::{Engine, EngineError};
pub use fatal::{
    EXIT_DEADLINE_OVERRUN, EXIT_DEVICE_LOST, FatalReason, ProcessExit, Terminator, fatal,
};
pub use model_report::{model_load_line, model_name};
pub use ncnn::NcnnEngine;
pub use serve::{ServeEnd, serve};
pub use usage::{FIGURE_ABSENT, WorkerUsage};

const _: () = assert!(
    corvette_detect_proto::RAW_VALUES == corvette_yolo::decode::RAW_LEN
        && corvette_detect_proto::TENSOR_BYTES == corvette_yolo::RGB_BYTES
        && corvette_detect_proto::MAX_ROWS == corvette_yolo::decode::MAX_DETECTIONS
);
