//! Exercise the real CLI startup path with an isolated home and library.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

fn snapshot(home: &Path) -> Vec<(std::path::PathBuf, SystemTime, Vec<u8>)> {
    walkdir::WalkDir::new(home)
        .sort_by_file_name()
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let path = entry.into_path();
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            let bytes = fs::read(&path).unwrap();
            (path, modified, bytes)
        })
        .collect()
}

#[test]
fn local_preview_leaves_a_closed_library_untouched_and_apply_survives_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let root = home.join("library");
    let source = home.join("original");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("SKILL.md"), "---\nname: example\n---\n").unwrap();
    let run = |args: &[&str], success: bool| {
        let output = Command::new(env!("CARGO_BIN_EXE_skills-manager-cli"))
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .current_dir(home)
            .arg("--skills-root")
            .arg(&root)
            .args(["--json", "skills"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{output:?}");
        serde_json::from_slice::<Value>(if success {
            &output.stdout
        } else {
            &output.stderr
        })
        .unwrap()
    };
    let preview = [
        "set-source",
        "example",
        "--local-path",
        "~/moved",
        "--dry-run",
    ];
    let empty = snapshot(home);
    run(&preview, false);
    assert_eq!(snapshot(home), empty);
    let installed = run(&["install", "--local", "original"], true);
    fs::rename(&source, home.join("moved")).unwrap();
    let before = snapshot(home);
    let plan = run(&preview, true);
    assert_eq!(plan["skill_id"], installed["skill_id"]);
    assert_eq!(plan["can_apply"], true);
    assert_eq!(plan["applied"], false);
    assert_eq!(snapshot(home), before);
    let applied = run(&preview[..4], true);
    assert_eq!(applied["applied"], true);
    run(&["list"], true);
    let retry = run(&preview[..4], true);
    assert_eq!(retry["previous_source_ref"], plan["local_path"]);
    assert_eq!(retry["applied"], false);
    fs::write(root.join("example/SKILL.md"), "edited in the library").unwrap();
    let edited = snapshot(home);
    let conflict = run(&preview, true);
    assert_eq!(conflict["can_apply"], false);
    assert_eq!(conflict["recorded_hash_stale"], true);
    assert_eq!(snapshot(home), edited);
    assert_eq!(run(&preview[..4], false)["ok"], false);
    assert_eq!(
        fs::read_to_string(root.join("example/SKILL.md")).unwrap(),
        "edited in the library"
    );
}
