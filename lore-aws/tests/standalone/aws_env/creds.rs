// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-FileCopyrightText: 2026 Nils DEYBACH
// SPDX-License-Identifier: MIT
use lore_aws::aws::creds::*;
use lore_aws::aws::error::AwsCallError;
use lore_aws::clients::AwsClientBuilder;
use lore_aws::clients::HttpClientSettings;
use lore_aws::s3::S3;
use lore_base::test_util::TempDir;
use lore_base::test_util::TempFile;

use crate::test_server::StubResponse;
use crate::test_server::StubServer;

#[tokio::test]
async fn a_client_with_a_missing_or_empty_profile_never_uses_ambient_keys() {
    lore_base::own_process!();
    let file = TempFile::with_contents(
        "profiles-",
        b"[objects]\n[other] # separate account\naws_access_key_id = A\naws_secret_access_key = B\n",
    );
    let server = StubServer::start(vec![StubResponse::empty(200)]).await;
    temp_env::async_with_vars(
        [
            ("AWS_SHARED_CREDENTIALS_FILE", Some(file.path().as_os_str())),
            ("AWS_ACCESS_KEY_ID", Some("ambient".as_ref())),
            ("AWS_SECRET_ACCESS_KEY", Some("test".as_ref())),
        ],
        async {
            for profile in ["missing", "objects"] {
                // The test facade is a mock. Exercise the real client passed to its constructor.
                let (send, mut receive) = tokio::sync::oneshot::channel();
                let new = S3::new_context();
                new.expect().return_once(move |client, _| {
                    send.send(client).unwrap();
                    S3::default()
                });
                AwsClientBuilder::builder()
                    .with_http_settings(&HttpClientSettings::default())
                    .region("us-east-1")
                    .endpoint(server.endpoint().as_str())
                    .maybe_profile(Some(profile.into()))
                    .build_config()
                    .s3_with_path_style(true)
                    .build()
                    .await
                    .unwrap();
                let error = receive
                    .try_recv()
                    .unwrap()
                    .bucket_exists("bucket")
                    .await
                    .expect_err("a broken profile must not fall back");
                assert!(
                    matches!(
                        error,
                        AwsCallError::Credentials {
                            transient: false,
                            ..
                        }
                    ),
                    "got: {error:?}"
                );
            }
        },
    )
    .await;
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn a_named_profile_requires_its_own_static_keys() {
    lore_base::own_process!();
    let file = TempFile::with_contents(
        "profiles-",
        b"[ambient]\naws_access_key_id = A\naws_secret_access_key = B\n\
          [incomplete]\naws_access_key_id = C\n\
          [role]\nrole_arn = arn:aws:iam::1:role/R\n",
    );
    temp_env::async_with_vars(
        [
            ("AWS_SHARED_CREDENTIALS_FILE", Some(file.path().as_os_str())),
            ("AWS_PROFILE", Some("ambient".as_ref())),
        ],
        async {
            let ambient = ProfileProvider::default().provide().await.unwrap();
            assert_eq!(&*ambient.access_key_id, "A");
            for name in ["missing", "incomplete", ""] {
                let error = ProfileProvider::named(name.into())
                    .provide()
                    .await
                    .expect_err("missing or incomplete profile must fail");
                assert!(
                    matches!(
                        error,
                        CredentialsError::Failed {
                            provider: "profile",
                            ..
                        }
                    ),
                    "got: {error:?}"
                );
            }
            let error = ProfileProvider::named("role".into())
                .provide()
                .await
                .expect_err("role_arn is unsupported");
            assert!(
                matches!(
                    error,
                    CredentialsError::Unsupported {
                        provider: "profile",
                        ..
                    }
                ),
                "got: {error:?}"
            );
        },
    )
    .await;
}

#[tokio::test]
async fn only_an_explicit_profile_requires_a_readable_credentials_file() {
    lore_base::own_process!();
    let dir = TempDir::new("profiles-");
    let aws = dir.child(".aws");
    std::fs::create_dir(&aws).unwrap();
    std::fs::write(
        aws.join("credentials"),
        b"[objects]\naws_access_key_id = A\naws_secret_access_key = B\n",
    )
    .unwrap();
    // A non-Unicode path must still override HOME, even on a file system that refuses the name.
    #[cfg(unix)]
    let missing = {
        use std::os::unix::ffi::OsStrExt;
        dir.path()
            .join(std::ffi::OsStr::from_bytes(b"missing-\xff"))
    };
    #[cfg(not(unix))]
    let missing = dir.child("missing");
    for (path, home) in [
        (Some(missing.as_os_str()), Some(dir.path().as_os_str())),
        (None, None),
    ] {
        temp_env::async_with_vars(
            [
                ("AWS_SHARED_CREDENTIALS_FILE", path),
                ("HOME", home),
                ("USERPROFILE", None),
                ("AWS_PROFILE", Some("objects".as_ref())),
            ],
            async {
                assert!(matches!(
                    ProfileProvider::default().provide().await,
                    Err(CredentialsError::NotProvided("profile"))
                ));
                let error = ProfileProvider::named("objects".into())
                    .provide()
                    .await
                    .expect_err("unreadable credentials file must fail");
                assert!(
                    matches!(
                        error,
                        CredentialsError::Failed {
                            provider: "profile",
                            ..
                        }
                    ),
                    "got: {error:?}"
                );
            },
        )
        .await;
    }
}

/// A variable set to nothing is how a wrapper clears it, so it reads as unset. Reading it as an
/// id whose secret has gone missing would warn on every resolution and, when nothing later in
/// the chain answers either, report that as the cause.
#[tokio::test]
#[serial_test::serial]
async fn the_environment_declines_when_cleared_and_fails_when_half_set() {
    lore_base::own_process!();
    temp_env::async_with_vars(
        [
            ("AWS_ACCESS_KEY_ID", Some("AKIDENV")),
            ("AWS_SECRET_ACCESS_KEY", Some("secret-env")),
            ("AWS_SESSION_TOKEN", None),
        ],
        async {
            let resolved = EnvProvider.provide().await.expect("a full pair resolves");

            assert_eq!(&*resolved.access_key_id, "AKIDENV");
            assert_eq!(resolved.session_token, None);
        },
    )
    .await;

    temp_env::async_with_vars(
        [
            ("AWS_ACCESS_KEY_ID", Some("")),
            ("AWS_SECRET_ACCESS_KEY", None),
        ],
        async {
            assert!(matches!(
                EnvProvider.provide().await,
                Err(CredentialsError::NotProvided("env"))
            ));
        },
    )
    .await;

    temp_env::async_with_vars(
        [
            ("AWS_ACCESS_KEY_ID", Some("AKIDENV")),
            ("AWS_SECRET_ACCESS_KEY", None),
        ],
        async {
            let error = EnvProvider.provide().await.expect_err("half configured");

            assert!(
                matches!(
                    error,
                    CredentialsError::Failed {
                        provider: "env",
                        ..
                    }
                ),
                "got: {error:?}"
            );
        },
    )
    .await;
}
