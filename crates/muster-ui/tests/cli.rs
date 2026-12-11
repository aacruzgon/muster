//! The binary's start: what a broken `ui.toml` does to `render`.

use std::process::Command;

#[test]
fn render_warns_of_a_broken_ui_toml_and_draws_vivid() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let conf = dir.path().join("muster");
    std::fs::create_dir(&conf).expect("made");
    let ui = conf.join("ui.toml");
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/task-view.json");
    let render = |out: &std::path::Path, style: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_muster-ui"));
        cmd.env("XDG_CONFIG_HOME", dir.path())
            .args(["render", "overview", "--size", "700x560", "--cell", "7x14"])
            .args(["--tz", "UTC", "--task", "mus-88", "--snapshot"])
            .arg(&fixture)
            .arg("--out")
            .arg(out);
        if let Some(style) = style {
            cmd.args(["--style", style]);
        }
        cmd.output().expect("muster-ui runs")
    };
    let vivid = dir.path().join("vivid.png");
    let given = render(&vivid, Some("vivid"));
    assert!(given.status.success(), "{given:?}");
    assert!(given.stderr.is_empty(), "{given:?}");
    for broken in ["style = [", "style = \"loud\"", "style = 3"] {
        std::fs::write(&ui, broken).expect("written");
        let out = dir.path().join("broken.png");
        let run = render(&out, None);
        assert!(run.status.success(), "{broken}: {run:?}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains(&ui.display().to_string()), "{stderr}");
        assert!(stderr.contains("vivid"), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert_eq!(
            std::fs::read(&out).expect("drawn"),
            std::fs::read(&vivid).expect("drawn"),
            "{broken}: not drawn vivid"
        );
        // Nothing was written over the broken file.
        assert_eq!(std::fs::read_to_string(&ui).expect("read"), broken);
    }
}
