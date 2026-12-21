use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const PROJECT: &str = "-path-to-project";
const FIRST: &str = "b9924da5-3a3e-4a9a-86c8-5ac68b7abf3c";
const SECOND: &str = "884cd753-1830-4f76-aca7-d78b8c81caf0";
const ORIGINAL: &str = r#"{"type":"user","message":{"content":"example"}}"#;

fn write_session(profile: &Path, project: &str, id: &str, content: &str) {
    let dir = profile.join("projects").join(project);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{id}.jsonl")), content).unwrap();
}

fn import(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cc-rotate-ctl"))
        .env("CC_ROTATE_DATA_DIR", root.join("data"))
        .arg("--profile")
        .arg(root.join("rotation"))
        .arg("import-conversations")
        .arg("--from")
        .arg(root.join("source"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn imports_project_and_preserves_existing_conversations_across_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let rotation = tmp.path().join("rotation");
    fs::create_dir(&rotation).unwrap();
    write_session(&source, PROJECT, FIRST, ORIGINAL);
    write_session(&source, PROJECT, SECOND, ORIGINAL);
    write_session(&source, "-unrelated-project", FIRST, ORIGINAL);
    write_session(&rotation, "-other-project", SECOND, "existing copy");

    assert_eq!(
        stdout(import(tmp.path(), &[])),
        "-path-to-project\n-unrelated-project\n"
    );
    assert!(
        stdout(import(tmp.path(), &["--", PROJECT]))
            .contains("Imported 1 conversation(s); skipped 1")
    );
    let dest = rotation
        .join("projects")
        .join(PROJECT)
        .join(format!("{FIRST}.jsonl"));
    assert_eq!(fs::read_to_string(&dest).unwrap(), ORIGINAL);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(!rotation.join("projects/-unrelated-project").exists());
    assert!(!dest.with_file_name(format!("{SECOND}.jsonl")).exists());

    fs::write(&dest, "continued in rotation").unwrap();
    assert!(
        stdout(import(tmp.path(), &["--", PROJECT]))
            .contains("Imported 0 conversation(s); skipped 2")
    );
    assert_eq!(fs::read_to_string(dest).unwrap(), "continued in rotation");
    let original = source
        .join("projects")
        .join(PROJECT)
        .join(format!("{FIRST}.jsonl"));
    assert_eq!(fs::read_to_string(original).unwrap(), ORIGINAL);
}

#[test]
fn imports_only_the_selected_session_and_never_publishes_an_incomplete_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let rotation = tmp.path().join("rotation");
    fs::create_dir(&rotation).unwrap();
    write_session(&source, PROJECT, FIRST, ORIGINAL);
    write_session(&source, PROJECT, SECOND, "{\"partial");
    assert!(
        !import(tmp.path(), &["--session", SECOND, "--", PROJECT])
            .status
            .success()
    );
    let project = rotation.join("projects").join(PROJECT);
    assert_eq!(fs::read_dir(&project).unwrap().count(), 0);
    assert!(
        stdout(import(tmp.path(), &["--session", FIRST, "--", PROJECT])).contains("Imported 1")
    );
    assert_eq!(fs::read_dir(project).unwrap().count(), 1);
    assert!(!import(tmp.path(), &["--", "../outside"]).status.success());
}

#[cfg(unix)]
#[test]
fn refuses_a_linked_destination_project() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let rotation = tmp.path().join("rotation/projects");
    fs::create_dir_all(&rotation).unwrap();
    write_session(&source, PROJECT, FIRST, ORIGINAL);
    std::os::unix::fs::symlink(
        source.join("projects").join(PROJECT),
        rotation.join(PROJECT),
    )
    .unwrap();
    assert!(!import(tmp.path(), &["--", PROJECT]).status.success());
}

#[test]
fn simultaneous_imports_do_not_duplicate_a_session() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let rotation = tmp.path().join("rotation");
    fs::create_dir(&rotation).unwrap();
    write_session(&source, PROJECT, FIRST, ORIGINAL);
    write_session(&source, "-another-project", FIRST, ORIGINAL);
    // Initialize the store before testing concurrent imports into the profile.
    stdout(import(tmp.path(), &[]));
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| stdout(import(tmp.path(), &["--", PROJECT])));
        let second = scope.spawn(|| stdout(import(tmp.path(), &["--", "-another-project"])));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(first.contains("Imported 1"), second.contains("Imported 1"));
    let projects = rotation.join("projects");
    assert_ne!(
        projects
            .join(PROJECT)
            .join(format!("{FIRST}.jsonl"))
            .exists(),
        projects
            .join("-another-project")
            .join(format!("{FIRST}.jsonl"))
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn refuses_to_import_into_the_source_profile_without_changing_it() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    write_session(&source, PROJECT, FIRST, ORIGINAL);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_cc-rotate-ctl"))
        .arg("--profile")
        .arg(&source)
        .arg("import-conversations")
        .arg("--from")
        .arg(&source)
        .args(["--", PROJECT])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_to_string(
            source
                .join("projects")
                .join(PROJECT)
                .join(format!("{FIRST}.jsonl"))
        )
        .unwrap(),
        ORIGINAL
    );
}
