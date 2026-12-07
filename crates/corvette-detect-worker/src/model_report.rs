//! The worker's model-load lines: what the load is doing, and which model finished loading.

use std::path::Path;
use std::time::Duration;

/// Plain sentence for the begin line: what the load does and why it can be slow.
pub const MODEL_LOAD_DOING: &str = "loading the detection model onto the graphics card and compiling its shaders; the first run can take up to a minute";

/// One line naming the loaded model: its name, both files with byte counts, the input geometry, the device used and the load time.
#[must_use]
pub fn model_load_line(param: &Path, bin: &Path, device: &str, elapsed: Duration) -> String {
    let file_name = |path: &Path| {
        path.file_name()
            .map_or(String::new(), |name| name.to_string_lossy().into_owned())
    };
    let bytes = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
    let model =
        Path::file_stem(param).map_or(String::new(), |stem| stem.to_string_lossy().into_owned());
    format!(
        "corvette-detect-worker: model={model} loaded device={device} param={} param_bytes={} bin={} bin_bytes={} input={}x{} classes={} load_ms={}",
        file_name(param),
        bytes(param),
        file_name(bin),
        bytes(bin),
        corvette_yolo::WIDTH,
        corvette_yolo::HEIGHT,
        corvette_yolo::decode::CLASSES,
        elapsed.as_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn fixture(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "corvette-model-report-{tag}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fixture dir created");
        let param = dir.join("net-fixture.param");
        let bin = dir.join("net-fixture.bin");
        fs::write(&param, b"7.0 param text").expect("param fixture written");
        fs::write(&bin, b"\x00\x01\x02").expect("bin fixture written");
        (param, bin)
    }

    #[test]
    fn the_loaded_line_carries_every_field_from_the_fixture_files() {
        let (param, bin) = fixture("fields");
        let line = model_load_line(&param, &bin, "0 Radeon", Duration::from_millis(3456));
        assert!(line.starts_with("corvette-detect-worker: "), "{line}");
        assert!(line.contains("model=net-fixture"), "{line}");
        assert!(line.contains("device=0 Radeon"), "{line}");
        assert!(line.contains("param=net-fixture.param"), "{line}");
        assert!(
            line.contains(&format!(
                "param_bytes={}",
                fs::metadata(&param).expect("param readable").len()
            )),
            "{line}"
        );
        assert!(line.contains("bin=net-fixture.bin"), "{line}");
        assert!(line.contains("bin_bytes=3"), "{line}");
        assert!(line.contains("input=640x640"), "{line}");
        assert!(line.contains("classes=46"), "{line}");
        assert!(line.contains("load_ms=3456"), "{line}");
        fs::remove_dir_all(param.parent().expect("fixture parent")).expect("fixture removed");
    }
}
