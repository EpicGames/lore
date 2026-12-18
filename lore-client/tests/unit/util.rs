// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod targets_file_tests {
    use std::path::Path;

    use lore_base::test_util::TempDir;
    use lore_client::util::read_targets_file;
    use lore_client::util::resolve_targets_file_path;

    #[test]
    fn resolves_relative_and_preserves_absolute_paths() {
        let base = Path::new("project/targets");
        assert_eq!(
            resolve_targets_file_path(base, "assets/hero".to_owned()),
            base.join("assets/hero").to_string_lossy()
        );
        let dir = TempDir::new("absolute-target-");
        let target = dir.child("hero").to_string_lossy().into_owned();
        assert_eq!(resolve_targets_file_path(base, target.clone()), target);
    }

    /// A targets file named without a directory lies in the working directory,
    /// which a relative entry already resolves from.
    #[test]
    fn preserves_a_relative_path_when_the_base_is_empty() {
        assert_eq!(
            resolve_targets_file_path(Path::new(""), "assets/hero".to_owned()),
            "assets/hero"
        );
    }

    #[test]
    fn reads_targets_relative_to_real_file_and_skips_blank_lines() {
        let dir = TempDir::new("targets-file-");
        let file = dir.child("targets.txt");
        std::fs::write(&file, "assets/hero\n\n  \t\nassets/other\n").unwrap();
        let actual = read_targets_file(&file.to_string_lossy().into_owned());
        assert_eq!(
            actual,
            vec![
                dir.child("assets/hero").to_string_lossy().into_owned(),
                dir.child("assets/other").to_string_lossy().into_owned()
            ]
        );
    }
}

mod termination_signal_tests {
    #[cfg(unix)]
    use std::time::Duration;

    #[cfg(unix)]
    use lore_client::util::TerminationSignals;

    /// What registering ahead of the socket relies on: the handler is what holds
    /// a signal, so one delivered between registering and waiting reaches the
    /// wait rather than ending the process.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_delivered_before_the_wait_still_ends_it() {
        let mut signals = TerminationSignals::register().expect("the handlers must register");

        // Safety: raises a signal in this process, which the handler registered
        // above now holds rather than the default disposition that would end it.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);

        tokio::time::timeout(Duration::from_secs(5), signals.recv())
            .await
            .expect("a signal delivered before the wait must still end it");
    }
}

mod rfc2822_display_tests {
    use lore_client::util::rfc2822_display;

    #[test]
    fn a_timestamp_displays_as_rfc2822_in_utc() {
        assert_eq!(
            rfc2822_display(1_795_351_520_303).as_deref(),
            Some("Sun, 22 Nov 2026 12:45:20 +0000")
        );
    }

    /// The timestamp is read as signed, so the largest one is a millisecond before the epoch.
    #[test]
    fn a_timestamp_past_the_signed_range_displays_before_the_epoch() {
        assert_eq!(
            rfc2822_display(u64::MAX).as_deref(),
            Some("Wed, 31 Dec 1969 23:59:59 +0000")
        );
    }

    #[test]
    fn a_timestamp_past_the_year_9999_displays_nothing() {
        assert_eq!(rfc2822_display(253_402_300_800_000), None);
        assert_eq!(rfc2822_display(1 << 63), None);
    }
}

mod metadata_entry_tests {
    use lore_client::util::parse_metadata_entry;

    /// The value starts after the first `=`, so it may hold `=` itself or be empty.
    #[test]
    fn splits_at_the_first_equals_sign() {
        let entry = |key: &str, value: &str| Ok((key.to_string(), value.to_string()));
        assert_eq!(
            parse_metadata_entry("merged-by=a@b"),
            entry("merged-by", "a@b")
        );
        assert_eq!(parse_metadata_entry("links=a=b=c"), entry("links", "a=b=c"));
        assert_eq!(parse_metadata_entry("empty="), entry("empty", ""));
    }

    /// An entry without `=`, or without a key before it, is refused.
    #[test]
    fn refuses_an_entry_without_a_key() {
        for entry in ["merged-by", "=value", ""] {
            assert!(parse_metadata_entry(entry).is_err(), "{entry:?}");
        }
    }
}
