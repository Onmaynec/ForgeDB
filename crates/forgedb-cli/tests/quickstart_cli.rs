use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> std::io::Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "forgedb-cli-quickstart-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli(command: &str, path: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_forgedb"))
        .arg(command)
        .arg(path)
        .args(args)
        .output()
}

fn successful(output: Output) -> Output {
    assert!(
        output.status.success(),
        "status: {}, stdout: {}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn quickstart_put_get_delete_across_processes() -> std::io::Result<()> {
    let root = TempRoot::new()?;
    let db = root.0.join("quickstart database");
    assert!(!db.exists());

    successful(cli("put", &db, &["order", "pending", "--sync"])?);
    successful(cli("put", &db, &["color", "green", "--sync"])?);
    assert_eq!(
        successful(cli("get", &db, &["order"])?).stdout,
        b"pending\n"
    );

    successful(cli("put", &db, &["order", "paid", "--sync"])?);
    assert_eq!(successful(cli("get", &db, &["order"])?).stdout, b"paid\n");

    // Invalid arguments must fail without modifying the existing value.
    let invalid = cli("put", &db, &["order"])?;
    assert_eq!(invalid.status.code(), Some(2));
    assert!(!invalid.stderr.is_empty());
    assert_eq!(successful(cli("get", &db, &["order"])?).stdout, b"paid\n");

    successful(cli("delete", &db, &["order", "--sync"])?);
    // Each command opens the database in a new process. A missing key is not an error.
    assert!(successful(cli("get", &db, &["order"])?).stdout.is_empty());
    assert_eq!(successful(cli("get", &db, &["color"])?).stdout, b"green\n");

    let missing = root.0.join("missing database");
    let failed = cli("get", &missing, &["order"])?;
    assert!(failed.status.code().is_some_and(|code| code != 0));
    assert!(failed.stdout.is_empty());
    assert!(!failed.stderr.is_empty());
    assert!(!missing.exists());
    Ok(())
}
