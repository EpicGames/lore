// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore::auth::LoreAuthLoginWithTokenArgs;
use lore::auth::login_with_token;
use lore::interface::LoreString;
use lore_base::error::NotAuthorized;
use lore_base::types::RepositoryId;
use lore_revision::interface::LoreGlobalArgs;
use lore_transport::auth::AuthEndpoint;
use lore_transport::auth::exchange::exchange;
use lore_transport::test_util::auth_stub::AUTHN_ONE;
use lore_transport::test_util::auth_stub::StubAuthentication;

/// Its own host under example.com, since the tests share the process's caches.
const AUTH_URL: &str = "ucs-auth://login-forgets-refusals.example.com";

/// A login with a token forgets the refusals remembered for its identity, at its auth service
/// however the login names it, so the next exchange asks again. Another identity's refusal stays.
#[tokio::test]
async fn a_login_forgets_the_refusals_of_its_identity() {
    let refusing = StubAuthentication::failing_exchanges(|| NotAuthorized.into());
    let endpoint = AuthEndpoint::new(AUTH_URL.to_string(), refusing.clone());
    let repository: RepositoryId = "00112233445566778899aabbccddeeff"
        .parse()
        .expect("a valid repository id");
    let refused = async |identity| {
        exchange(
            &endpoint,
            identity,
            repository,
            "example.com".to_string(),
            AUTHN_ONE,
            "",
        )
        .await
        .is_err_and(|err| err.is_not_authorized())
    };
    for identity in ["alice", "bob", "alice"] {
        assert!(refused(identity).await);
    }
    assert_eq!(refusing.exchanges(), 2);

    let args = LoreAuthLoginWithTokenArgs {
        remote_url: LoreString::default(),
        token: LoreString::from(AUTHN_ONE),
        token_type: LoreString::from("lore"),
        auth_url: LoreString::from(format!("{AUTH_URL}/").as_str()),
        client_id: LoreString::default(),
        client_secret: LoreString::default(),
    };
    assert_eq!(
        login_with_token(LoreGlobalArgs::default(), args, None).await,
        0
    );

    for identity in ["alice", "bob"] {
        assert!(refused(identity).await);
    }
    assert_eq!(refusing.exchanges(), 3);
}
