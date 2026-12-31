use std::{fs, process::Command};
use uuid::Uuid;

#[test]
fn compare_independent_files_without_echoing_data() {
    let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
    fs::create_dir(&dir).unwrap();
    let release = dir.join("release.json");
    let runtime = dir.join("runtime.json");
    let valid=serde_json::json!({"schema_version":1,"revision":"a".repeat(40),"platform":"linux/amd64","manifest_digest":format!("sha256:{}","b".repeat(64))}).to_string();
    fs::write(&release, &valid).unwrap();
    let check = |status: i32| {
        let out = Command::new(env!("CARGO_BIN_EXE_compare-release"))
            .args([&release, &runtime])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(status));
        assert_eq!(
            out.stdout,
            ["match\n", "mismatch\n", "unknown\n"][status as usize].as_bytes()
        );
        assert!(out.stderr.is_empty());
    };
    check(2);
    fs::write(&runtime, &valid).unwrap();
    check(0);
    for different in [
        valid.replace("amd64", "arm64"),
        valid.replace("aaaa", "cccc"),
        valid.replace("bbbb", "cccc"),
    ] {
        fs::write(&runtime, different).unwrap();
        check(1);
    }
    for bad in [
        format!(
            r#"[1,"{}","linux/amd64","sha256:{}"]"#,
            "a".repeat(40),
            "b".repeat(64)
        ),
        valid.replace("sha256:", "SHA256:"),
        valid.replace("linux/amd64", "linux/amd64:latest"),
        valid.replace("\"schema_version\":1", "\"schema_version\":1.0"),
        valid.replace("\"schema_version\":1", "\"schema_version\":2"),
        valid.replace("\"schema_version\":1", "\"schema_version\":\"1\""),
        valid.replace("aaaa", "AAAA"),
        "".into(),
        "sensitive raw input".into(),
        "{}".into(),
        valid.replace("aaaa", "0000"),
        valid.replace("bbbb", "0000"),
        valid.replace("bbbb", "BBBB"),
        valid.replace("sha256:", "tag:"),
        valid.replace("amd64", "unknown"),
        valid.replace("\"schema_version\":1", "\"schema_version\":true"),
        valid.replace("schema_version", "other"),
        valid.replacen('{', "{\"revision\":\"secret\",", 1),
        valid.replacen('{', "{\"extra\":\"sensitive\",", 1),
        valid.replace(&"a".repeat(40), "unknown"),
        valid.replace(&"b".repeat(64), "short"),
        valid.replace("manifest_digest", "archive_digest"),
    ] {
        fs::write(&runtime, bad).unwrap();
        check(2);
    }
    fs::write(&runtime, valid).unwrap();
    fs::write(&release, "{}").unwrap();
    check(2);
    fs::remove_dir_all(dir).unwrap();
}
