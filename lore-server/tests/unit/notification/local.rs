// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use bytes::Bytes;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_proto::lore::notification;
use lore_proto::lore::notification::LatestAdvanced;
use lore_proto::lore::notification::ScopeChanged;
use lore_proto::lore::notification::event::Event;
use lore_revision::lore::RepositoryId;
use lore_revision::notification::LatestAdvancedFile;
use lore_revision::notification::NotificationSender as _;
use lore_revision::scope::ScopeId;
use lore_revision::scope::ScopeVerb;
use lore_server::notification::local::LATEST_ADVANCED_FILES;
use lore_server::notification::local::NotificationSender;
use rand::random;

/// `count` files with random ids and revisions.
fn advanced_files(count: usize) -> Vec<LatestAdvancedFile> {
    (0..count)
        .map(|_| LatestAdvancedFile {
            file_id: random::<Context>(),
            revision: random::<Hash>(),
        })
        .collect()
}

/// The wire form of `file`.
fn wire_file(file: &LatestAdvancedFile) -> notification::LatestAdvancedFile {
    notification::LatestAdvancedFile {
        file_id: Bytes::copy_from_slice(file.file_id.as_ref()),
        revision: Bytes::copy_from_slice(file.revision.as_ref()),
    }
}

/// A receiver registered for a repository gets one `LatestAdvanced` event for a few files the
/// built-in sender publishes for it, carrying the scope bytes and each file's id and revision
/// bytes in the order given.
#[tokio::test]
async fn a_registered_receiver_gets_latest_advanced_with_each_files_ids() {
    let sender = NotificationSender::default();
    let repository = random::<RepositoryId>();
    let mut receiver = sender.register(repository);
    let scope_id = random::<ScopeId>();
    let files = advanced_files(3);

    sender.latest_advanced(repository, scope_id, &files).await;

    let event = receiver.try_recv().expect("the receiver gets the event");
    assert_eq!(
        event.event,
        Some(Event::LatestAdvanced(LatestAdvanced {
            scope_id: Bytes::copy_from_slice(scope_id.as_ref()),
            files: files.iter().map(wire_file).collect(),
        }))
    );
    assert!(receiver.try_recv().is_err(), "a few files take one event");
}

/// More files than one `LatestAdvanced` event lists arrive over several events, none past the
/// limit, which together list every file once, in the order given.
#[tokio::test]
async fn latest_advanced_splits_files_past_the_event_limit_over_several_events() {
    let sender = NotificationSender::default();
    let repository = random::<RepositoryId>();
    let mut receiver = sender.register(repository);
    let scope_id = random::<ScopeId>();
    let files = advanced_files(2 * LATEST_ADVANCED_FILES + 1);

    sender.latest_advanced(repository, scope_id, &files).await;

    let mut events = 0;
    let mut received = Vec::with_capacity(files.len());
    while let Ok(event) = receiver.try_recv() {
        let Some(Event::LatestAdvanced(event)) = event.event else {
            panic!("the sender publishes only `LatestAdvanced` events");
        };
        assert_eq!(event.scope_id, Bytes::copy_from_slice(scope_id.as_ref()));
        assert!(
            event.files.len() <= LATEST_ADVANCED_FILES,
            "an event lists {} files",
            event.files.len()
        );
        events += 1;
        received.extend(event.files);
    }
    assert_eq!(events, 3);
    assert_eq!(received, files.iter().map(wire_file).collect::<Vec<_>>());
}

/// The built-in sender publishes no event for a call with no files.
#[tokio::test]
async fn latest_advanced_with_no_files_publishes_nothing() {
    let sender = NotificationSender::default();
    let repository = random::<RepositoryId>();
    let mut receiver = sender.register(repository);

    sender
        .latest_advanced(repository, random::<ScopeId>(), &[])
        .await;

    assert!(receiver.try_recv().is_err());
}

/// A receiver registered for a repository gets a `ScopeChanged` event for each lifecycle write the
/// built-in sender publishes for it, carrying the scope bytes the sender was given and the wire
/// value of the write's verb.
#[tokio::test]
async fn a_registered_receiver_gets_scope_changed_with_each_verbs_wire_value() {
    let sender = NotificationSender::default();
    let repository = random::<RepositoryId>();
    let mut receiver = sender.register(repository);

    for (verb, wire) in [
        (ScopeVerb::Create, notification::ScopeVerb::Create),
        (ScopeVerb::Rename, notification::ScopeVerb::Rename),
        (ScopeVerb::Archive, notification::ScopeVerb::Archive),
        (ScopeVerb::Restore, notification::ScopeVerb::Restore),
        (ScopeVerb::Purge, notification::ScopeVerb::Purge),
    ] {
        let scope_id = random::<ScopeId>();

        sender.scope_changed(repository, scope_id, verb).await;

        let event = receiver
            .try_recv()
            .unwrap_or_else(|err| panic!("{verb:?}: the receiver gets the event: {err}"));
        assert_eq!(
            event.event,
            Some(Event::ScopeChanged(ScopeChanged {
                scope_id: Bytes::copy_from_slice(scope_id.as_ref()),
                verb: wire as i32,
            })),
            "{verb:?}"
        );
    }
}
