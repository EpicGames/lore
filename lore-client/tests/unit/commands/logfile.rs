use lore_client::commands::logfile::list_log_files;
use lore_client::commands::logfile::logfile_info_error_exit_code;

#[test]
fn a_missing_log_directory_returns_success_exit_code() {
    let error = std::io::Error::from(std::io::ErrorKind::NotFound);

    assert_eq!(logfile_info_error_exit_code(&error), 0);
}

#[test]
fn other_log_directory_errors_return_failure_exit_code() {
    let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

    assert_eq!(logfile_info_error_exit_code(&error), 1);
}

/// An empty log directory has no files to report.
#[test]
fn an_empty_log_directory_returns_no_files() {
    let temp_dir = tempfile::tempdir().expect("temporary directory must be created");

    let files = list_log_files(temp_dir.path()).expect("log directory must be readable");

    assert!(files.is_empty());
}
/// A missing log directory must return a not-found error.
#[test]
fn a_missing_log_directory_returns_not_found() {
    let temp_dir = tempfile::tempdir().expect("temporary directory must be created");

    let missing_path = temp_dir.path().join("missing");

    let error = list_log_files(&missing_path).expect_err("missing directory must return an error");

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

/// Log files are reported with their names and sizes.
#[test]
fn log_files_are_listed_with_their_names_and_sizes() {
    let temp_dir = tempfile::tempdir().expect("temporary directory must be created");

    std::fs::write(temp_dir.path().join("lore.log"), "hello").expect("log file must be created");

    std::fs::write(temp_dir.path().join("application.log"), "hello world")
        .expect("log file must be created");

    std::fs::write(temp_dir.path().join("lock"), "").expect("empty file must be created");

    let files = list_log_files(temp_dir.path()).expect("log directory must be readable");

    assert_eq!(files.len(), 3);

    assert!(
        files
            .iter()
            .any(|file| { file.name == "lore.log" && file.size == 5 })
    );

    assert!(
        files
            .iter()
            .any(|file| { file.name == "application.log" && file.size == 11 })
    );

    assert!(
        files
            .iter()
            .any(|file| { file.name == "lock" && file.size == 0 })
    );
}

/// Nested directories are excluded.
#[test]
fn nested_directories_are_excluded_from_log_files() {
    let temp_dir = tempfile::tempdir().expect("temporary directory must be created");

    std::fs::write(temp_dir.path().join("lore.log"), "hello").expect("log file must be created");

    let nested_temp_dir =
        tempfile::tempdir_in(temp_dir.path()).expect("temporary directory must be created");

    std::fs::write(nested_temp_dir.path().join("nested_lore.log"), "hello")
        .expect("log file must be created");

    let files = list_log_files(temp_dir.path()).expect("log directory must be readable");

    assert_eq!(files.len(), 1);

    assert!(
        files
            .iter()
            .any(|file| { file.name == "lore.log" && file.size == 5 })
    );
}
