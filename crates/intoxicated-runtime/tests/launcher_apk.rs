//! Exercise the real launcher with local ZIP fixtures and isolated cache paths.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fixture(name: &str) -> PathBuf {
    let root =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("apk {name} {}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let bin = root.join("target/release");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(root.join("lib/x86_64")).unwrap();
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::write(root.join("lib/x86_64/libroblox.so"), "engine").unwrap();
    fs::write(root.join("assets/data"), "data").unwrap();
    script(
        &bin.join("intoxicated-run"),
        r#"tar -tf "$4" | grep -q '^assets/data$'"#,
    );
    script(
        &bin.join("intoxicated-fetch"),
        r#"
echo fetch >> "$HOME/downloads"
cd "$HOME"
tar --format zip -cf "$1/candidate-0.apk" lib/x86_64/libroblox.so assets/data
"#,
    );
    root
}

fn launch(root: &Path) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/freebsd/intoxicated"
    ))
    .env_clear()
    .env("HOME", root)
    .env("INTOXICATED_REPO", root)
    .env("INTOXICATED_FPS", "off")
    .env("INTOXICATED_VIDEO_MEMORY", "off")
    .env(
        "PATH",
        format!("{}:/bin:/usr/bin:/usr/local/bin", root.display()),
    );
    cmd
}

#[test]
fn failed_extraction_or_rename_preserves_the_previous_install() {
    for fail in ["extract", "empty", "backup", "publish"] {
        let root = fixture(fail);
        let apk = root.join(".cache/intoxicated/apk");
        fs::create_dir_all(apk.join("lib/x86_64")).unwrap();
        fs::write(apk.join("candidate-0.apk"), "old").unwrap();
        fs::write(apk.join("lib/x86_64/libroblox.so"), "old engine").unwrap();
        script(
            &root.join("unzip"),
            r#"
case "$FAIL" in
  extract) echo partial > "$7/libroblox.so"; exit 1 ;;
  empty) touch "$7/libroblox.so"; exit 0 ;;
esac
exec /usr/bin/unzip "$@"
"#,
        );
        script(
            &root.join("mv"),
            r#"
case "$FAIL:$1:$2" in
  backup:*:*.old|publish:*.new.*:*/apk) exit 1 ;;
esac
exec /bin/mv "$@"
"#,
        );
        let out = launch(&root)
            .arg("--update-apk")
            .env("FAIL", fail)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{fail}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("build installed"));
        assert_eq!(fs::read(apk.join("candidate-0.apk")).unwrap(), b"old");
        assert_eq!(
            fs::read(apk.join("lib/x86_64/libroblox.so")).unwrap(),
            b"old engine"
        );
        assert_eq!(fs::read_dir(apk.parent().unwrap()).unwrap().count(), 1);
        assert!(launch(&root)
            .arg("--update-apk")
            .env("FAIL", "none")
            .status()
            .unwrap()
            .success());
        assert_eq!(
            fs::read(apk.join("lib/x86_64/libroblox.so")).unwrap(),
            b"engine"
        );
    }
}

#[test]
fn simultaneous_first_launches_share_one_download() {
    let root = fixture("concurrent");
    let fetch = root.join("target/release/intoxicated-fetch");
    fs::rename(&fetch, root.join("fetch")).unwrap();
    script(
        &root.join("cargo"),
        r#"
sleep 1
cp "$HOME/fetch" "$HOME/target/release/intoxicated-fetch"
"#,
    );
    let mut first = launch(&root).args(["--profile", "one"]).spawn().unwrap();
    let mut second = launch(&root).args(["--profile", "two"]).spawn().unwrap();
    let results = (first.wait().unwrap(), second.wait().unwrap());
    assert!(results.0.success() && results.1.success(), "{results:?}");
    assert_eq!(
        fs::read_to_string(root.join("downloads")).unwrap(),
        "fetch\n"
    );
}

#[test]
fn split_archives_serve_assets_in_either_order_and_require_real_files() {
    let root = fixture("split");
    script(
        &root.join("target/release/intoxicated-fetch"),
        r#"
cd "$HOME"
tar --format zip -cf "$1/candidate-$ENGINE_INDEX.apk" lib/x86_64/libroblox.so
if [ "$ENGINE_INDEX" = 0 ]; then other=1; else other=0; fi
if [ -n "${EMPTY:-}" ]; then
    tar --format zip --no-recursion -cf "$1/candidate-$other.apk" assets
else
    tar --format zip -cf "$1/candidate-$other.apk" assets/data
fi
"#,
    );
    for index in ["0", "1"] {
        assert!(launch(&root)
            .arg("--update-apk")
            .env("ENGINE_INDEX", index)
            .status()
            .unwrap()
            .success());
        assert!(launch(&root).status().unwrap().success());
    }
    assert!(!launch(&root)
        .arg("--update-apk")
        .env("ENGINE_INDEX", "0")
        .env("EMPTY", "1")
        .status()
        .unwrap()
        .success());
    assert!(launch(&root).status().unwrap().success());
}
